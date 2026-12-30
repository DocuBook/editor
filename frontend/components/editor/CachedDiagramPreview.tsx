import { useEffect, useMemo, useState } from 'react'
import { plainContentToString } from '@blocknote/core'
import {
  PreviewPlaceholder,
  SourceBlockWithPreview,
  type ReactCustomBlockRenderProps,
} from '@blocknote/react'
import {
  getDiagramDictionary,
  renderDiagram,
  type DiagramBlockConfig,
} from '@blocknote/diagram-block'
import { Skeleton } from '@mantine/core'
import { SiMermaid } from 'react-icons/si'
import { cacheDiagramSVG, peekDiagramSVG } from '../../utils/mermaidRenderCache'
import { readDiagramStyle } from '../../utils/mermaidTheme'
import { useTheme } from '../../stores/theme'

/** Space held for a diagram whose first render is pending — about a small
 *  flowchart's height, so most diagrams grow from it rather than jump. */
const DIAGRAM_SKELETON_HEIGHT = 160

/** Each preview needs its own element ID when remapping any `bn-diagram-*` IDs
 *  Pele emits in SVG `<defs>` (so duplicate diagrams stay independent). */
let diagramElementId = 0

interface DiagramRenderState {
  svg: string
  error?: string
}

/** A render result tagged with the source it belongs to, so a stale result (or a
 *  stale last-good diagram) can be told apart from the current one during render. */
interface StoredDiagram extends DiagramRenderState {
  source: string
}

/** The cached diagram for `source`, but only one rendered under the current
 *  style: an entry from before a font/theme change carries the old key. */
const svgForPreview = (source: string, previewId: string, styleKey: string): string => {
  const cached = peekDiagramSVG(source)
  if (cached?.styleKey !== styleKey) return ''
  return cached.svg && cached.renderId
    ? cached.svg.replaceAll(cached.renderId, previewId)
    : cached.svg
}

const seed = (source: string, previewId: string, styleKey: string): StoredDiagram => ({
  source,
  svg: svgForPreview(source, previewId, styleKey),
})

/** Diagram preview pipeline using `@blocknote/diagram-block`'s Pele renderer,
 *  with finished SVGs cached by source so tab switches paint immediately
 *  without a skeleton flash. Keeps the last good diagram up while editing. */
function useCachedMermaidSVG(
  source: string,
  theme: string,
  fontFamilyElement?: Element,
): DiagramRenderState {
  const [previewId] = useState(() => `diagram-preview-${diagramElementId++}`)
  // Re-read on every theme switch so font changes invalidate the cached entry
  // (`pele` colors follow CSS custom properties automatically via `svg.pele`).
  // eslint-disable-next-line react-hooks/exhaustive-deps -- `theme` is the trigger; the values come from CSS
  const style = useMemo(() => readDiagramStyle(fontFamilyElement), [theme, fontFamilyElement])
  const [stored, setStored] = useState<StoredDiagram>(() => seed(source, previewId, style.key))

  useEffect(() => {
    // Nothing to fetch while the source is empty; the render below already shows
    // an empty preview, so resetting state here would only cascade a render.
    if (!source.trim()) return

    // Already painted from the cache by the render below.
    const cached = peekDiagramSVG(source)
    if (cached && cached.styleKey === style.key) return

    // Rendering is asynchronous, so bail out if the source changed (or the block
    // was removed) before it finished. `source` is captured here, so the cache
    // write can only ever record the SVG it actually rendered.
    let stale = false
    void (async () => {
      try {
        const result = await renderDiagram(source, {
          fontFamily: style.fontFamily || undefined,
        })
        if (stale) return
        if (result.error !== undefined) {
          // The last good diagram stays up, like the upstream hook: only the error
          // state changes.
          setStored((prev) => ({
            source,
            svg: prev.svg,
            error: result.error,
          }))
          return
        }
        const renderId = result.svg.match(/id="(bn-diagram-\d+)/)?.[1] ?? ''
        cacheDiagramSVG(source, result.svg, style.key, renderId)
        setStored({
          source,
          svg: renderId ? result.svg.replaceAll(renderId, previewId) : result.svg,
        })
      } catch (err) {
        if (stale) return
        setStored((prev) => ({
          source,
          svg: prev.svg,
          error: err instanceof Error ? err.message : String(err),
        }))
      }
    })()

    return () => {
      stale = true
    }
  }, [source, style, previewId])

  // Derived during render, never set from the effect: an empty source, and the
  // last-good carry-over while a changed source renders, both fall out of the
  // current source instead of a `setState` that would schedule another render.
  if (!source.trim()) return { svg: '' }
  if (stored.source === source) return { svg: stored.svg, error: stored.error }
  const cachedSvg = svgForPreview(source, previewId, style.key)
  if (cachedSvg) return { svg: cachedSvg }
  return { svg: stored.svg, error: stored.error }
}

export const CachedDiagramPreviewWithPopup = (
  props: ReactCustomBlockRenderProps<DiagramBlockConfig>,
) => {
  const source = plainContentToString(props.block.content).trim()
  const theme = useTheme((s) => s.name)
  const { svg, error } = useCachedMermaidSVG(source, theme, props.editor.domElement)
  const dict = getDiagramDictionary(props.editor).block

  return (
    <SourceBlockWithPreview
      block={props.block}
      editor={props.editor}
      contentRef={props.contentRef}
      source={source}
      // A skeleton while the first render of this source is still in flight
      // (nothing cached, nothing rendered yet), so the block holds space instead
      // of collapsing to an empty strip until Mermaid resolves. `undefined` once
      // that render failed, so the error state shows instead of a skeleton that
      // would never resolve.
      preview={
        svg ? (
          <div
            // Centers the diagram — Mermaid's SVG is left-aligned otherwise.
            style={{ display: 'flex', justifyContent: 'center' }}
            role="img"
            aria-label={dict.preview_label}
            dangerouslySetInnerHTML={{ __html: svg }}
          />
        ) : error == null ? (
          <Skeleton
            className="diagram-preview-skeleton"
            height={DIAGRAM_SKELETON_HEIGHT}
            radius="sm"
            role="img"
            aria-busy="true"
            aria-label={dict.preview_label}
          />
        ) : undefined
      }
      error={error}
      errorPreview={
        <PreviewPlaceholder
          error
          icon={<SiMermaid />}
          text={dict.preview_error_text}
        />
      }
      emptySourcePlaceholder={
        <PreviewPlaceholder icon={<SiMermaid />} text={dict.add_source_text} />
      }
      sourcePlaceholder={dict.input_placeholder}
    />
  )
}
