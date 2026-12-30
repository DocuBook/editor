use super::error::sanitize_ai_error;
use super::requests::CancelToken;
use super::events::{
    AiEvent, StreamSummary, ToolCall, AI_MAX_SECONDS, MAX_AI_BUFFER, MAX_TOOL_ARGS_SIZE,
    MAX_TOOL_CALLS_PER_REQUEST,
};
use eventsource_stream::{EventStreamError, Eventsource};
use futures_util::StreamExt as _;
use reqwest::Response;
use serde_json::Value;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub type EventSender = mpsc::Sender<Result<AiEvent, String>>;

/// Counts the bytes handed over by the underlying stream and trips once `limit` is
/// exceeded.
///
/// The SSE parser buffers a whole event before yielding it, so a limit applied
/// downstream of it only runs after the allocation has already happened. Capping the
/// raw chunks keeps that in-flight buffer bounded no matter what the provider sends.
/// Leading UTF-8 byte order mark. `eventsource-stream` 0.2.3 panics when a stream
/// begins with one (RUSTSEC-2026-0733), and no fixed release is available yet.
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

struct BoundedBytes<S> {
    inner: S,
    seen: usize,
    limit: usize,
    tripped: bool,
    bom_matched: usize,
    bom_done: bool,
}

impl<S> BoundedBytes<S> {
    fn new(inner: S, limit: usize) -> Self {
        Self {
            inner,
            seen: 0,
            limit,
            tripped: false,
            bom_matched: 0,
            bom_done: false,
        }
    }
}

/// Either the transport failed or the cap tripped. The caller matches on the variant
/// so only a real transport error goes through `sanitize_ai_error`.
#[derive(Debug)]
enum BodyError<E> {
    Transport(E),
    TooLarge,
}

impl<E: std::fmt::Display> std::fmt::Display for BodyError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(error) => error.fmt(f),
            Self::TooLarge => f.write_str(TOO_LARGE_MESSAGE),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for BodyError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::TooLarge => None,
        }
    }
}

impl<S, E> futures_util::Stream for BoundedBytes<S>
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
{
    type Item = Result<bytes::Bytes, BodyError<E>>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        // Stay tripped: once the provider is over budget there is nothing left to read
        // that we would hand over, so stop pulling from the socket entirely. The error
        // is yielded exactly once; returning `None` afterwards fuses the stream so a
        // consumer that polls to completion cannot spin on a never-ending error.
        if this.tripped {
            return Poll::Ready(None);
        }
        loop {
            match Pin::new(&mut this.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    this.seen = this.seen.saturating_add(chunk.len());
                    if this.seen > this.limit {
                        this.tripped = true;
                        return Poll::Ready(Some(Err(BodyError::TooLarge)));
                    }
                    if this.bom_done {
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    let mut idx = 0;
                    while idx < chunk.len() && this.bom_matched < UTF8_BOM.len() {
                        if chunk[idx] == UTF8_BOM[this.bom_matched] {
                            this.bom_matched += 1;
                            idx += 1;
                        } else {
                            this.bom_done = true;
                            if this.bom_matched == 0 {
                                return Poll::Ready(Some(Ok(chunk)));
                            }
                            let mut out = bytes::BytesMut::with_capacity(
                                this.bom_matched + (chunk.len() - idx),
                            );
                            out.extend_from_slice(&UTF8_BOM[..this.bom_matched]);
                            out.extend_from_slice(&chunk[idx..]);
                            return Poll::Ready(Some(Ok(out.freeze())));
                        }
                    }
                    if this.bom_matched == UTF8_BOM.len() {
                        this.bom_done = true;
                        let rest = chunk.slice(idx..);
                        if !rest.is_empty() {
                            return Poll::Ready(Some(Ok(rest)));
                        }
                    }
                    // Otherwise the chunk was entirely a full or partial BOM prefix; pull next chunk.
                }
                Poll::Ready(Some(Err(error))) => {
                    return Poll::Ready(Some(Err(BodyError::Transport(error))));
                }
                Poll::Ready(None) => {
                    if !this.bom_done && this.bom_matched > 0 {
                        this.bom_done = true;
                        return Poll::Ready(Some(Ok(bytes::Bytes::copy_from_slice(
                            &UTF8_BOM[..this.bom_matched],
                        ))));
                    }
                    this.bom_done = true;
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// A `BodyError::TooLarge` is ours, not the transport's, so it must not go through
/// `sanitize_ai_error` and lose the size framing.
const TOO_LARGE_MESSAGE: &str = "AI response too large";

/// Resolve once the request should stop producing events: Stop was pressed, or
/// the consumer went away (a closed browser tab drops the web SSE body, and
/// with it the receiver). Without the second arm a disconnected client kept the
/// provider stream — and its token bill — running until the next event failed
/// to send, which during a long prefill is up to the first-chunk timeout.
async fn stop_requested(cancel: &CancelToken, tx: &EventSender) {
    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = tx.closed() => {}
    }
}

/// Send `event` unless the request is cancelled first, including while the
/// channel is full. `false` means the stream should stop.
async fn send_if_live(tx: &EventSender, event: AiEvent, cancel: &CancelToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    tokio::select! {
        result = tx.send(Ok(event)) => result.is_ok(),
        _ = cancel.cancelled() => false,
    }
}

pub async fn stream_chat(
    response: Response,
    provider: String,
    model: String,
    cancel: Arc<CancelToken>,
    started: Instant,
    tx: EventSender,
) {
    let status = response.status();
    if !status.is_success() {
        let body_bytes = response.bytes().await.map(|body| body.len()).unwrap_or(0);
        tracing::warn!(
            event = "ai_request_failure",
            provider = %provider,
            model = %model,
            status = status.as_u16(),
            duration_ms = started.elapsed().as_millis() as u64,
            body_bytes,
            error_category = "provider_http"
        );
        send_error(&tx, format!("AI provider error (HTTP {status})")).await;
        return;
    }

    // The cap counts wire bytes, so it also covers SSE and JSON framing. That is the
    // point: it is what stops the parser from buffering past the budget while it waits
    // for an event to terminate. Budgeting bytes rather than text means the text
    // ceiling sits below `MAX_AI_BUFFER` by the framing ratio, which stays far above
    // what any provider will emit for one response.
    let mut events =
        std::pin::pin!(BoundedBytes::new(response.bytes_stream(), MAX_AI_BUFFER).eventsource());
    let mut summary = StreamSummary {
        provider: provider.clone(),
        text: String::new(),
        tool_calls: Vec::new(),
        truncated: false,
        generating_sent: false,
        reasoning_sent: false,
    };
    let mut saw_event = false;
    let mut cancelled = false;

    loop {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        if started.elapsed().as_secs() >= AI_MAX_SECONDS {
            send_error(
                &tx,
                format!(
                    "AI generation exceeded {AI_MAX_SECONDS}s — try again or use a stronger model"
                ),
            )
            .await;
            return;
        }
        // Only the event carrying the prefill latency is bounded here; a stall later
        // in the stream is the transport's read timeout to catch.
        // Race every read against Stop and consumer disconnect: without this a
        // Stop arriving mid-stall went unobserved until the transport read
        // timeout elapsed.
        let next = if saw_event {
            tokio::select! {
                next = events.next() => next,
                _ = stop_requested(&cancel, &tx) => {
                    cancelled = true;
                    break;
                }
            }
        } else {
            tokio::select! {
                result = tokio::time::timeout(Duration::from_secs(30), events.next()) => {
                    match result {
                        Ok(next) => next,
                        Err(_) => {
                            tracing::warn!(
                                event = "ai_request_failure",
                                provider = %provider,
                                model = %model,
                                status = status.as_u16(),
                                duration_ms = started.elapsed().as_millis() as u64,
                                body_bytes = 0_u64,
                                error_category = "first_chunk_timeout"
                            );
                            send_error(&tx, "AI provider did not respond — try again").await;
                            return;
                        }
                    }
                }
                _ = stop_requested(&cancel, &tx) => {
                    cancelled = true;
                    break;
                }
            }
        };
        match next {
            Some(Ok(event)) => {
                if cancel.is_cancelled() {
                    cancelled = true;
                    break;
                }
                saw_event = true;
                // The provider's end marker. Waiting for EOF instead would hold the
                // tool calls and `Done` behind a gateway that keeps the connection
                // open, until the read timeout.
                if event.data == "[DONE]" {
                    break;
                }
                if let Err(error) = process_sse_data(&event.data, &mut summary, &tx).await {
                    send_error(&tx, error).await;
                    return;
                }
                if summary.text.len() >= MAX_AI_BUFFER {
                    summary.truncated = true;
                }
                if summary.truncated {
                    break;
                }
            }
            Some(Err(error)) => {
                let too_large = matches!(error, EventStreamError::Transport(BodyError::TooLarge));
                tracing::warn!(
                    event = "ai_request_failure",
                    provider = %provider,
                    model = %model,
                    status = status.as_u16(),
                    duration_ms = started.elapsed().as_millis() as u64,
                    body_bytes = summary.text.len(),
                    error_category = if too_large {
                        "response_too_large"
                    } else {
                        "stream_read"
                    }
                );
                let message = if too_large {
                    TOO_LARGE_MESSAGE.to_string()
                } else {
                    sanitize_ai_error(&error.to_string())
                };
                send_error(&tx, message).await;
                return;
            }
            None if !saw_event => {
                send_error(&tx, "AI provider returned an empty response").await;
                return;
            }
            None => break,
        }
    }

    if cancelled {
        // A cancelled stream is not a result. Emitting the buffered tool calls or
        // a `Done` here would hand a superseded turn's output to whoever is
        // listening now — the newer request's listeners included.
        return;
    }

    for (index, tool_call) in summary.tool_calls.iter().enumerate() {
        if !tool_call.provider_id.is_empty() && !tool_call.name.is_empty() {
            let input = serde_json::from_str(&tool_call.arguments).unwrap_or(Value::Null);
            let event = AiEvent::ToolCall {
                tool_call_id: super::events::local_tool_call_id(index),
                provider_tool_call_id: tool_call.provider_id.clone(),
                tool_name: tool_call.name.clone(),
                input,
            };
            if !send_if_live(&tx, event, &cancel).await {
                return;
            }
        }
    }
    if !send_if_live(&tx, AiEvent::ToolsDone, &cancel).await {
        return;
    }
    if summary.text.is_empty() && summary.tool_calls.is_empty() {
        send_error(&tx, "AI returned empty response").await;
        return;
    }
    tracing::info!(
        event = "ai_request_complete",
        provider = %summary.provider,
        model = %model,
        status = status.as_u16(),
        duration_ms = started.elapsed().as_millis() as u64,
        body_bytes = summary.text.len(),
        error_category = "none"
    );
    let _ = send_if_live(
        &tx,
        AiEvent::Done {
            provider: summary.provider,
            truncated: summary.truncated,
        },
        &cancel,
    )
    .await;
}

async fn send_error(tx: &EventSender, message: impl Into<String>) {
    let _ = tx.send(Err(message.into())).await;
}

pub async fn process_sse_data(
    data: &str,
    summary: &mut StreamSummary,
    tx: &EventSender,
) -> Result<(), String> {
    if data == "[DONE]" {
        return Ok(());
    }
    let Ok(value) = serde_json::from_str::<Value>(data) else {
        return Ok(());
    };
    if value["choices"][0]["finish_reason"]
        .as_str()
        .is_some_and(|reason| reason.eq_ignore_ascii_case("length"))
    {
        summary.truncated = true;
    }
    let content = value["choices"][0]["delta"]["content"].as_str();
    if summary
        .text
        .len()
        .checked_add(content.map_or(0, str::len))
        .filter(|size| *size <= MAX_AI_BUFFER)
        .is_none()
    {
        return Err("AI response too large".into());
    }

    // Validate the whole delta against the limits before touching `summary`, so a
    // rejected frame leaves it unchanged. This used to clone every buffered tool
    // call per frame — quadratic in the argument size, since providers stream
    // `applyDocumentOperations` arguments a few bytes per frame.
    let deltas = value["choices"][0]["delta"]["tool_calls"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let tool_call_delta = !deltas.is_empty();
    if tool_call_delta {
        let mut new_calls = 0usize;
        let mut added_bytes = 0usize;
        for (position, tool_call) in deltas.iter().enumerate() {
            let index = tool_call["index"].as_i64().unwrap_or(0);
            let seen = summary.tool_calls.iter().any(|call| call.index == index)
                || deltas[..position]
                    .iter()
                    .any(|earlier| earlier["index"].as_i64().unwrap_or(0) == index);
            if !seen {
                new_calls += 1;
            }
            added_bytes = added_bytes.saturating_add(
                tool_call["function"]["arguments"]
                    .as_str()
                    .map_or(0, str::len),
            );
        }
        let buffered_bytes = summary
            .tool_calls
            .iter()
            .map(|call| call.arguments.len())
            .sum::<usize>();
        if summary.tool_calls.len() + new_calls > MAX_TOOL_CALLS_PER_REQUEST
            || buffered_bytes.saturating_add(added_bytes) > MAX_TOOL_ARGS_SIZE
        {
            return Err("AI response too large".into());
        }
        for tool_call in deltas {
            let index = tool_call["index"].as_i64().unwrap_or(0);
            let id = tool_call["id"].as_str().unwrap_or("");
            let name = tool_call["function"]["name"].as_str().unwrap_or("");
            let arguments = tool_call["function"]["arguments"].as_str().unwrap_or("");
            if let Some(call) = summary.tool_calls.iter_mut().find(|call| call.index == index) {
                if !id.is_empty() {
                    call.provider_id = id.to_string();
                }
                if !name.is_empty() {
                    call.name = name.to_string();
                }
                call.arguments.push_str(arguments);
            } else {
                summary.tool_calls.push(ToolCall {
                    index,
                    provider_id: id.to_string(),
                    name: name.to_string(),
                    arguments: arguments.to_string(),
                });
            }
        }
    }
    let text_delta = content.is_some_and(|delta| !delta.is_empty());
    // Reasoning models stream their thinking before any output: DeepSeek, Qwen,
    // Kimi and vLLM as `reasoning_content`, OpenRouter and Ollama as `reasoning`.
    // The text is not output and is not kept; one signal lets the UI tell a model
    // that is thinking from one that has not answered yet. A frame after the
    // output started is not announced: the UI does not go back to "thinking".
    let reasoning_delta = ["reasoning_content", "reasoning"].iter().any(|field| {
        value["choices"][0]["delta"][field]
            .as_str()
            .is_some_and(|delta| !delta.is_empty())
    });
    if reasoning_delta && !summary.reasoning_sent && !summary.generating_sent {
        summary.reasoning_sent = true;
        tx.send(Ok(AiEvent::Reasoning))
            .await
            .map_err(|_| "AI stream consumer closed".to_string())?;
    }
    // First non-empty delta — prose or tool-call arguments — means the provider has
    // begun writing. One signal per stream, sent before the completed call — without
    // it the UI sits in "thinking" for the whole write and only flips at the end.
    if (tool_call_delta || text_delta) && !summary.generating_sent {
        summary.generating_sent = true;
        tx.send(Ok(AiEvent::Generating))
            .await
            .map_err(|_| "AI stream consumer closed".to_string())?;
    }
    // Role-only and reasoning frames carry `content: ""`; forwarding them would be
    // an IPC round trip (and a fake first token) per frame for nothing.
    if let Some(content) = content.filter(|delta| !delta.is_empty()) {
        summary.text.push_str(content);
        tx.send(Ok(AiEvent::Token(content.to_string())))
            .await
            .map_err(|_| "AI stream consumer closed".to_string())?;
    }
    Ok(())
}

/// Merge the `Token`s already queued behind `first` into it, without waiting
/// for more. Returns the event to deliver and the first queued item that is
/// not a token, which the caller handles next in order.
///
/// On desktop every event is one IPC message, which the webview handles on its
/// main thread. A fast model or a busy webview leaves several tokens queued at
/// once; they go out as one. Nothing is held back: an empty queue returns at once.
pub fn coalesce_tokens(
    first: AiEvent,
    rx: &mut mpsc::Receiver<Result<AiEvent, String>>,
) -> (AiEvent, Option<Result<AiEvent, String>>) {
    let AiEvent::Token(mut text) = first else {
        return (first, None);
    };
    loop {
        match rx.try_recv() {
            Ok(Ok(AiEvent::Token(next))) => text.push_str(&next),
            Ok(other) => return (AiEvent::Token(text), Some(other)),
            Err(_) => return (AiEvent::Token(text), None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn summary() -> StreamSummary {
        StreamSummary {
            provider: "test".into(),
            text: String::new(),
            tool_calls: Vec::new(),
            truncated: false,
            generating_sent: false,
            reasoning_sent: false,
        }
    }

    fn tool_delta(index: i64, arguments: &str) -> String {
        json!({ "choices": [{ "delta": { "tool_calls": [{ "index": index, "id": format!("call-{index}"), "function": { "name": "test", "arguments": arguments } }] } }] }).to_string()
    }

    #[tokio::test]
    async fn first_tool_call_delta_signals_generating_once() {
        use tokio::sync::mpsc::error::TryRecvError;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut state = summary();
        process_sse_data(&tool_delta(0, "{\"operations\""), &mut state, &tx)
            .await
            .unwrap();
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Generating))));

        // Argument deltas of the same call must not repeat the signal.
        process_sse_data(&tool_delta(0, ":[],\"x\":1}"), &mut state, &tx)
            .await
            .unwrap();
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn first_content_delta_signals_generating_once() {
        use tokio::sync::mpsc::error::TryRecvError;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut state = summary();
        let data = json!({ "choices": [{ "delta": { "content": "hi" } }] }).to_string();
        process_sse_data(&data, &mut state, &tx).await.unwrap();
        // Signal first, then the text it announces.
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Generating))));
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Token(token))) if token == "hi"));

        process_sse_data(&data, &mut state, &tx).await.unwrap();
        assert!(matches!(rx.try_recv(), Ok(Ok(AiEvent::Token(_)))));
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn queued_tokens_go_out_as_one_and_order_is_kept() {
        let (tx, mut rx) = mpsc::channel(8);
        for item in [
            Ok(AiEvent::Token("b".into())),
            Ok(AiEvent::Token("c".into())),
            Ok(AiEvent::ToolsDone),
            Ok(AiEvent::Token("d".into())),
        ] {
            tx.send(item).await.unwrap();
        }
        let (merged, next) = coalesce_tokens(AiEvent::Token("a".into()), &mut rx);
        assert_eq!(merged, AiEvent::Token("abc".into()));
        // The first non-token is handed back, not dropped or reordered.
        assert_eq!(next, Some(Ok(AiEvent::ToolsDone)));
        assert_eq!(rx.try_recv().unwrap(), Ok(AiEvent::Token("d".into())));
    }

    #[tokio::test]
    async fn an_error_behind_tokens_is_handed_back_after_them() {
        let (tx, mut rx) = mpsc::channel(8);
        tx.send(Err("boom".into())).await.unwrap();
        let (merged, next) = coalesce_tokens(AiEvent::Token("partial".into()), &mut rx);
        assert_eq!(merged, AiEvent::Token("partial".into()));
        assert_eq!(next, Some(Err("boom".into())));
    }

    #[tokio::test]
    async fn coalescing_never_waits_and_leaves_other_events_alone() {
        let (tx, mut rx) = mpsc::channel::<Result<AiEvent, String>>(8);
        let (merged, next) = coalesce_tokens(AiEvent::Token("only".into()), &mut rx);
        assert_eq!((merged, next), (AiEvent::Token("only".into()), None));
        tx.send(Ok(AiEvent::Token("x".into()))).await.unwrap();
        let (event, next) = coalesce_tokens(AiEvent::Generating, &mut rx);
        assert_eq!((event, next), (AiEvent::Generating, None));
        assert!(
            rx.try_recv().is_ok(),
            "a non-token first event drains nothing"
        );
    }

    #[tokio::test]
    async fn first_reasoning_delta_signals_reasoning_once() {
        use tokio::sync::mpsc::error::TryRecvError;

        // Both spellings providers use, each beside the empty `content` they send.
        for field in ["reasoning_content", "reasoning"] {
            let (tx, mut rx) = tokio::sync::mpsc::channel(8);
            let mut state = summary();
            let data = json!({ "choices": [{ "delta": { "content": "", field: "let me see" } }] })
                .to_string();
            process_sse_data(&data, &mut state, &tx).await.unwrap();
            process_sse_data(&data, &mut state, &tx).await.unwrap();
            assert!(
                matches!(rx.try_recv(), Ok(Ok(AiEvent::Reasoning))),
                "{field}"
            );
            // Once per stream, and the thinking text is neither forwarded nor kept.
            assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)), "{field}");
            assert!(state.text.is_empty());
            assert!(!state.generating_sent);

            let answer = json!({ "choices": [{ "delta": { "content": "hi" } }] }).to_string();
            process_sse_data(&answer, &mut state, &tx).await.unwrap();
            assert!(matches!(rx.try_recv(), Ok(Ok(AiEvent::Generating))));
            assert!(matches!(rx.try_recv(), Ok(Ok(AiEvent::Token(token))) if token == "hi"));
        }
    }

    #[tokio::test]
    async fn reasoning_after_output_started_is_not_announced() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut state = summary();
        let answer = json!({ "choices": [{ "delta": { "content": "hi" } }] }).to_string();
        process_sse_data(&answer, &mut state, &tx).await.unwrap();
        let reasoning =
            json!({ "choices": [{ "delta": { "reasoning_content": "hmm" } }] }).to_string();
        process_sse_data(&reasoning, &mut state, &tx).await.unwrap();
        assert!(matches!(rx.try_recv(), Ok(Ok(AiEvent::Generating))));
        assert!(matches!(rx.try_recv(), Ok(Ok(AiEvent::Token(_)))));
        assert!(rx.try_recv().is_err(), "no Reasoning once output started");
    }

    #[tokio::test]
    async fn empty_leading_delta_does_not_signal_generating() {
        // Providers open with a role-only frame (`content: ""`); announcing
        // "writing" for it would flip the label before any content exists.
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let mut state = summary();
        let data =
            json!({ "choices": [{ "delta": { "role": "assistant", "content": "" } }] }).to_string();
        process_sse_data(&data, &mut state, &tx).await.unwrap();
        assert!(!state.generating_sent);
        // Nor is it forwarded as a token: it carries no text.
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn process_sse_data_enforces_text_limit_before_append() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut state = summary();
        state.text = "x".repeat(MAX_AI_BUFFER);
        let data = json!({ "choices": [{ "delta": { "content": "y" } }] }).to_string();
        assert_eq!(
            process_sse_data(&data, &mut state, &tx).await.unwrap_err(),
            "AI response too large"
        );
        assert_eq!(state.text.len(), MAX_AI_BUFFER);
    }

    #[tokio::test]
    async fn process_sse_data_enforces_tool_limits_transactionally() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut state = summary();
        for index in 0..MAX_TOOL_CALLS_PER_REQUEST {
            process_sse_data(&tool_delta(index as i64, "{}"), &mut state, &tx)
                .await
                .unwrap();
        }
        let before = state.tool_calls.clone();
        assert_eq!(
            process_sse_data(
                &tool_delta(MAX_TOOL_CALLS_PER_REQUEST as i64, "{}"),
                &mut state,
                &tx
            )
            .await
            .unwrap_err(),
            "AI response too large"
        );
        assert_eq!(state.tool_calls, before);

        state.tool_calls = vec![ToolCall {
            index: 0,
            provider_id: "call-0".into(),
            name: "test".into(),
            arguments: "x".repeat(MAX_TOOL_ARGS_SIZE),
        }];
        let before = state.tool_calls.clone();
        assert_eq!(
            process_sse_data(&tool_delta(0, "y"), &mut state, &tx)
                .await
                .unwrap_err(),
            "AI response too large"
        );
        assert_eq!(state.tool_calls, before);
    }

    #[tokio::test]
    async fn finish_reason_length_marks_provider_truncation() {
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut state = summary();
        let data = json!({ "choices": [{ "delta": {}, "finish_reason": "length" }] }).to_string();
        process_sse_data(&data, &mut state, &tx).await.unwrap();
        assert!(state.truncated);
        state.truncated = false;
        let stop = json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }).to_string();
        process_sse_data(&stop, &mut state, &tx).await.unwrap();
        assert!(!state.truncated);
    }

    /// Minimal one-shot HTTP server: answers the first request with an SSE body
    /// delivered in `parts`, one TCP write each (with a short gap between them), so
    /// `stream_chat` sees the body split exactly where the test wants it.
    async fn sse_body_in_parts(parts: Vec<Vec<u8>>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            // Read the request head so the client finishes sending before we reply.
            let mut head = [0_u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut head).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await;
            for (index, part) in parts.iter().enumerate() {
                if index > 0 {
                    // Separate writes get coalesced into one chunk otherwise, which
                    // would hide the chunk-boundary handling under test.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let _ = socket.write_all(part).await;
                let _ = socket.flush().await;
            }
        });
        addr.to_string()
    }

    async fn one_sse_frame(payload: &str) -> String {
        sse_body_in_parts(vec![format!("data: {payload}\n\n").into_bytes()]).await
    }

    async fn get_sse(url: String) -> Response {
        reqwest::Client::new().get(url).send().await.unwrap()
    }

    #[tokio::test]
    async fn cancelled_stream_emits_nothing() {
        // Regression: a cancelled request used to fall through and emit its
        // buffered tool calls plus a `Done`, which a newer request's listeners
        // could not tell apart from their own.
        let addr = one_sse_frame(r#"{"choices":[{"delta":{"content":"hi"}}]}"#).await;
        let response = get_sse(format!("http://{addr}/chat")).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let cancel = Arc::new(CancelToken::cancelled_token());
        stream_chat(
            response,
            "test".into(),
            "test".into(),
            cancel,
            Instant::now(),
            tx,
        )
        .await;

        assert!(
            rx.recv().await.is_none(),
            "a cancelled stream must not deliver tokens, tool calls, or Done"
        );
    }

    #[tokio::test]
    async fn split_utf8_across_chunks_is_reassembled() {
        // A frame (and the é inside it) split across TCP writes must survive:
        // the parser holds the partial sequence instead of decoding per chunk.
        let mut frame = Vec::new();
        frame.extend_from_slice(b"data: {\"choices\":[{\"delta\":{\"content\":\"caf");
        frame.extend_from_slice("é".as_bytes());
        frame.extend_from_slice(b"\"}}]}\n\n");
        let split = frame.iter().position(|byte| *byte == 0xc3).unwrap() + 1;
        let (first, second) = frame.split_at(split);

        let addr = sse_body_in_parts(vec![first.to_vec(), second.to_vec()]).await;
        let response = get_sse(format!("http://{addr}/chat")).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        stream_chat(
            response,
            "test".into(),
            "test".into(),
            Arc::new(CancelToken::new()),
            Instant::now(),
            tx,
        )
        .await;

        // The signal announced by the first delta precedes the text it carries.
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Generating))));
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Token(value))) if value == "café"));
    }

    #[tokio::test]
    async fn done_marker_ends_the_stream_while_the_connection_stays_open() {
        use tokio::io::AsyncWriteExt;

        // Some gateways keep the connection open after `[DONE]`. Waiting for EOF
        // held the result back until the read timeout.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = [0_u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut head).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n\
                      data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n\
                      data: [DONE]\n\n",
                )
                .await;
            let _ = socket.flush().await;
            tokio::time::sleep(Duration::from_secs(60)).await;
            drop(socket);
        });
        let response = get_sse(format!("http://{addr}/chat")).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        tokio::time::timeout(
            Duration::from_secs(5),
            stream_chat(
                response,
                "test".into(),
                "test".into(),
                Arc::new(CancelToken::new()),
                Instant::now(),
                tx,
            ),
        )
        .await
        .expect("`[DONE]` must end the stream without waiting for EOF");

        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Generating))));
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Token(value))) if value == "hi"));
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::ToolsDone))));
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Done { .. }))));
    }

    #[tokio::test]
    async fn unterminated_trailing_event_is_dropped() {
        // Spec behaviour: an event whose blank line never arrives is discarded at
        // EOF. The hand-rolled flush parsed it instead, which shipped half a frame
        // whenever a connection died mid-event.
        let addr = sse_body_in_parts(vec![
            b"data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n".to_vec(),
        ])
        .await;
        let response = get_sse(format!("http://{addr}/chat")).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        stream_chat(
            response,
            "test".into(),
            "test".into(),
            Arc::new(CancelToken::new()),
            Instant::now(),
            tx,
        )
        .await;

        assert_eq!(
            rx.recv().await,
            Some(Err("AI provider returned an empty response".into()))
        );
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn oversized_body_is_rejected_before_the_event_completes() {
        use tokio::io::AsyncWriteExt;

        // Comment lines are ignored by the SSE parser and never reach the text
        // accumulator, so a body made only of comments isolates the byte cap: the
        // event-level text limit in `process_sse_data` cannot be the thing that trips.
        //
        // A single 8 MiB line would exercise the same cap, but the parser rescans its
        // pending line on every poll, which is quadratic and far too slow to assert on.
        //
        // `sse_body_in_parts` is not reused here: it paces writes 20ms apart to force
        // chunk splits, and the ~1000 parts needed to pass 8 MiB would take 20 seconds.
        let comment = format!(": {}\n", "x".repeat(8 * 1024));
        let parts = MAX_AI_BUFFER.div_ceil(comment.len()) + 2;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (mut reader, mut writer) = socket.into_split();
            // Wait for the request head before replying: hyper fails the request with
            // `UnexpectedMessage` if response bytes reach a connection it has not
            // written to yet.
            let mut discard = [0_u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut reader, &mut discard).await;
            // Drain the request in the background so the reply never stalls on a full
            // receive window while we stream padding at the client.
            tokio::spawn(async move {
                loop {
                    // Reading until EOF is the point: the request bytes must leave the
                    // socket or our writes below would stall behind them.
                    let read = tokio::io::AsyncReadExt::read(&mut reader, &mut discard).await;
                    if !matches!(read, Ok(n) if n > 0) {
                        break;
                    }
                }
            });
            let _ = writer
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await;
            for _ in 0..parts {
                if writer.write_all(comment.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let response = get_sse(format!("http://{addr}/chat")).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        stream_chat(
            response,
            "test".into(),
            "test".into(),
            Arc::new(CancelToken::new()),
            Instant::now(),
            tx,
        )
        .await;

        assert_eq!(rx.recv().await, Some(Err("AI response too large".into())));
        assert!(rx.recv().await.is_none());
    }

    /// One-shot server that sends a single SSE frame and then holds the socket
    /// open, so `stream_chat` parks on `events.next()` — the state where a
    /// cancellation flag used to go unobserved until the transport timeout.
    async fn stalled_sse_after_first_event(payload: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let frame = format!("data: {payload}\n\n");
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = [0_u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut head).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = socket.write_all(frame.as_bytes()).await;
            let _ = socket.flush().await;
            // Deliberately no shutdown: keep the body open so the client stays
            // pending until the test's cancellation wins.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        addr.to_string()
    }

    #[tokio::test]
    async fn cancel_is_observed_while_the_stream_is_stalled() {
        // Regression: Stop used to go unread while `events.next().await` was
        // pending, so a stalled provider kept the turn alive until the transport
        // read timeout (120s in both consumers).
        let addr = stalled_sse_after_first_event(r#"{"choices":[{"delta":{"content":"hi"}}]}"#).await;
        let response = get_sse(format!("http://{addr}/chat")).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let cancel = Arc::new(CancelToken::new());
        let task_cancel = Arc::clone(&cancel);
        let handle = tokio::spawn(async move {
            stream_chat(
                response,
                "test".into(),
                "test".into(),
                task_cancel,
                Instant::now(),
                tx,
            )
            .await;
        });

        // Wait until the frame is processed, so the stream is parked on the next
        // read rather than still connecting.
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Generating))));
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Token(value))) if value == "hi"));

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("cancellation must not wait for the transport read timeout")
            .unwrap();

        assert!(
            rx.recv().await.is_none(),
            "a cancelled stream must not emit anything further"
        );
    }

    #[tokio::test]
    async fn a_dropped_consumer_stops_a_stalled_stream() {
        // The web client closed its tab: axum drops the SSE body and with it the
        // receiver. The provider read must end now, not at the next token.
        let addr = stalled_sse_after_first_event(r#"{"choices":[{"delta":{"content":"hi"}}]}"#).await;
        let response = get_sse(format!("http://{addr}/chat")).await;

        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let handle = tokio::spawn(stream_chat(
            response,
            "test".into(),
            "test".into(),
            Arc::new(CancelToken::new()),
            Instant::now(),
            tx,
        ));
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Generating))));
        assert!(matches!(rx.recv().await, Some(Ok(AiEvent::Token(_)))));

        drop(rx);
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("a closed consumer must end the provider stream")
            .unwrap();
    }

    #[tokio::test]
    async fn many_small_argument_deltas_accumulate_in_order() {
        // Providers stream tool arguments a few bytes per frame; accumulation must
        // stay linear (it used to clone every buffered call per frame) and exact.
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let mut state = summary();
        let piece = "{\"x\":1}";
        let frames = 20_000;
        let started = std::time::Instant::now();
        for _ in 0..frames {
            let data = json!({ "choices": [{ "delta": { "tool_calls": [{ "index": 0, "function": { "arguments": piece } }] } }] }).to_string();
            process_sse_data(&data, &mut state, &tx).await.unwrap();
        }
        assert_eq!(state.tool_calls.len(), 1);
        assert_eq!(state.tool_calls[0].arguments.len(), piece.len() * frames);
        assert!(started.elapsed() < Duration::from_secs(5), "accumulation must not be quadratic");
    }

    #[tokio::test]
    async fn repeated_index_within_one_frame_is_one_call() {
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        let mut state = summary();
        let data = json!({ "choices": [{ "delta": { "tool_calls": [
            { "index": 3, "id": "call-3", "function": { "name": "lookup", "arguments": "{\"a\"" } },
            { "index": 3, "function": { "arguments": ":1}" } }
        ] } }] }).to_string();
        process_sse_data(&data, &mut state, &tx).await.unwrap();
        assert_eq!(state.tool_calls.len(), 1);
        assert_eq!(state.tool_calls[0].arguments, "{\"a\":1}");
        assert_eq!(state.tool_calls[0].provider_id, "call-3");
    }

    #[tokio::test]
    async fn oversized_body_stream_is_fused_after_the_error() {
        use futures_util::StreamExt as _;

        // `BoundedBytes` must not keep returning `Ready` forever after tripping:
        // a consumer that polls to completion would spin instead of stopping.
        let inner = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(
            bytes::Bytes::from_static(b"123456789"),
        )]);
        let mut bounded = BoundedBytes::new(inner, 4);

        assert!(matches!(
            bounded.next().await,
            Some(Err(BodyError::TooLarge))
        ));
        assert!(bounded.next().await.is_none());
    }

    #[tokio::test]
    async fn bounded_bytes_strips_leading_utf8_bom() {
        use futures_util::StreamExt as _;

        // Split across three chunks — must drop the BOM completely and pass through payload.
        let inner = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(&[0xEF])),
            Ok(bytes::Bytes::from_static(&[0xBB])),
            Ok(bytes::Bytes::from_static(&[0xBF])),
            Ok(bytes::Bytes::from_static(b"data: ok\n\n")),
        ]);
        let mut events = std::pin::pin!(BoundedBytes::new(inner, 64).eventsource());
        let event = events
            .next()
            .await
            .expect("event expected")
            .expect("BOM must not break SSE parsing");
        assert_eq!(event.data, "ok");

        // Single-chunk BOM followed by data.
        let single = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(
            bytes::Bytes::from_static(b"\xEF\xBB\xBFdata: hi\n\n"),
        )]);
        let mut out = Vec::new();
        let mut bounded = BoundedBytes::new(single, 64);
        while let Some(chunk) = bounded.next().await {
            out.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(out, b"data: hi\n\n");

        // Partial prefix that is NOT a BOM must be preserved intact.
        let partial = futures_util::stream::iter(vec![
            Ok::<_, std::io::Error>(bytes::Bytes::from_static(&[0xEF, 0xBB])),
            Ok(bytes::Bytes::from_static(b"x")),
        ]);
        let mut out = Vec::new();
        let mut bounded = BoundedBytes::new(partial, 64);
        while let Some(chunk) = bounded.next().await {
            out.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(out, b"\xEF\xBBx");

        // Stream ending on a partial BOM prefix must flush those bytes instead of dropping them.
        let truncated = futures_util::stream::iter(vec![Ok::<_, std::io::Error>(
            bytes::Bytes::from_static(&[0xEF, 0xBB]),
        )]);
        let mut out = Vec::new();
        let mut bounded = BoundedBytes::new(truncated, 64);
        while let Some(chunk) = bounded.next().await {
            out.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(out, b"\xEF\xBB");
    }

    #[tokio::test]
    async fn blocked_send_gives_up_when_the_request_is_cancelled() {
        // A full channel blocks the send; Stop must release it instead of
        // letting the event through after the cancel.
        let (tx, _rx) = mpsc::channel(1);
        let _ = tx.send(Ok(AiEvent::ToolsDone)).await;
        let cancel = Arc::new(CancelToken::new());
        let canceller = Arc::clone(&cancel);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            canceller.cancel();
        });
        let sent = tokio::time::timeout(
            Duration::from_secs(2),
            send_if_live(&tx, AiEvent::ToolsDone, &cancel),
        )
        .await
        .expect("send must not stay blocked after cancel");
        assert!(!sent);
    }
}
