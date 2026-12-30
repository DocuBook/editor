//! API-key storage for the web build.
//!
//! Desktop uses the macOS Keychain (`src-tauri/keychain.rs`); the web server
//! runs on Linux where that doesn't exist, so keys live in a JSON file inside
//! the data dir (`keys.json`, mode 0600). Same security model as the desktop
//! build: keys are written by the user, read server-side only, and never sent
//! to the browser.
//!
//! ## Optional encryption at rest (DB_KEYS_PASSPHRASE)
//!
//! - No `DB_KEYS_PASSPHRASE` env → plaintext JSON (backward compatible,
//!   existing behavior unchanged).
//! - Set in the environment → `keys.json` is AES-256-GCM encrypted with a key
//!   derived from the passphrase via Argon2id (fresh random salt per file).
//!   Existing plaintext files migrate to encrypted on first access.
//! - The passphrase is ONLY the storage layer. The real API key still flows
//!   plaintext to the provider `Authorization` header per request — encryption
//!   protects the file at rest, not the request path.
//! - Guard: if the file is encrypted and the passphrase is missing, reads
//!   return empty and writes are REFUSED (never silently overwrite encrypted
//!   keys with a plaintext file).

use std::collections::HashMap;
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::Argon2;

fn keys_file(data_dir: &Path) -> std::path::PathBuf {
    // Resolve configured directory when possible; do not create arbitrary paths
    // from potentially untrusted input in this helper.
    let stable_data_dir = data_dir
        .canonicalize()
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    stable_data_dir.join("keys.json")
}

pub(crate) fn passphrase() -> Option<String> {
    std::env::var("DB_KEYS_PASSPHRASE")
        .ok()
        .filter(|s| !s.is_empty())
}

const ENC_VERSION: u8 = 1;

/** Derivations remembered by `derive_key`: keys.json and the git credential
 *  store each have one salt, and a save replaces it. Tests derive from many
 *  files in parallel, so they get room enough that none evicts another's. */
const MAX_DERIVED_KEYS: usize = if cfg!(test) { 256 } else { 4 };
type DerivedKey = (String, Vec<u8>, [u8; 32]);
static DERIVED_KEYS: std::sync::Mutex<Vec<DerivedKey>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
thread_local! {
    /// Argon2id runs on the calling thread, so a per-thread count stays exact
    /// while other tests derive in parallel.
    static DERIVATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/** Derive a 32-byte AES key from the passphrase + salt (Argon2id).
 *
 *  Argon2id is slow by design (about 13 ms and 19 MiB per derive), and every
 *  key lookup decrypts keys.json: once per model round of every prompt turn.
 *  The result depends only on the passphrase and the file's salt, and each save
 *  writes a fresh salt, so a remembered derivation never decrypts a file it was
 *  not made for. It adds nothing the process lacks: the passphrase is already in
 *  its environment, and the API keys are still decrypted per read. */
fn derive_key(pass: &str, salt: &[u8]) -> Result<[u8; 32], String> {
    let remembered = DERIVED_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, _, key)) = remembered.iter().find(|(p, s, _)| p == pass && s == salt) {
        return Ok(*key);
    }
    drop(remembered);
    #[cfg(test)]
    DERIVATIONS.with(|count| count.set(count.get() + 1));
    // Output buffer is fully overwritten by Argon2id before it is returned.
    let mut key: [u8; 32] = Default::default();
    Argon2::default()
        .hash_password_into(pass.as_bytes(), salt, &mut key)
        .map_err(|e| format!("argon2id kdf failed: {e}"))?;
    let mut remembered = DERIVED_KEYS.lock().unwrap_or_else(|e| e.into_inner());
    if remembered.len() >= MAX_DERIVED_KEYS {
        remembered.remove(0);
    }
    remembered.push((pass.to_string(), salt.to_vec(), key));
    Ok(key)
}

pub(crate) fn encrypt_map(map: &HashMap<String, String>, pass: &str) -> Result<String, String> {
    let plain = serde_json::to_vec(map).map_err(|e| e.to_string())?;
    let salt: [u8; 16] = std::array::from_fn(|_| rand::random());
    let nonce: [u8; 12] = std::array::from_fn(|_| rand::random());
    let cipher = Aes256Gcm::new_from_slice(&derive_key(pass, &salt)?).map_err(|e| e.to_string())?;
    let ct = cipher
        .encrypt(&nonce.into(), plain.as_slice())
        .map_err(|e| e.to_string())?;
    serde_json::to_string(&serde_json::json!({
        "v": ENC_VERSION,
        "kdf": "argon2id",
        "salt": salt.to_vec(),
        "nonce": nonce.to_vec(),
        "data": ct,
    }))
    .map_err(|e| e.to_string())
}

pub(crate) fn decrypt_map(raw: &str, pass: &str) -> Result<HashMap<String, String>, String> {
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let salt: Vec<u8> = v["salt"]
        .as_array()
        .ok_or("keys.json: missing salt")?
        .iter()
        .filter_map(|x| x.as_u64().map(|n| n as u8))
        .collect();
    let nonce: Vec<u8> = v["nonce"]
        .as_array()
        .ok_or("keys.json: missing nonce")?
        .iter()
        .filter_map(|x| x.as_u64().map(|n| n as u8))
        .collect();
    let nonce = Nonce::try_from(nonce.as_slice())
        .map_err(|_| "keys.json: invalid nonce length")?;
    let ct: Vec<u8> = v["data"]
        .as_array()
        .ok_or("keys.json: missing data")?
        .iter()
        .filter_map(|x| x.as_u64().map(|n| n as u8))
        .collect();
    let cipher = Aes256Gcm::new_from_slice(&derive_key(pass, &salt)?).map_err(|e| e.to_string())?;
    let plain = cipher
        .decrypt(&nonce, ct.as_slice())
        .map_err(|e| format!("keys.json decrypt failed — check DB_KEYS_PASSPHRASE: {e}"))?;
    serde_json::from_slice(&plain).map_err(|e| e.to_string())
}

/** Legacy marker for base URLs that used to live in keys.json. Kept only so
 *  `migrate_base_urls` can find and remove them — they are not secrets and now
 *  belong in config.json. */
const BASE_URL_SUFFIX: &str = ":base_url";

/** Envelope detection: `{"v":..,"kdf":..,"salt":..,...}` (encrypted) vs the
 *  plain provider map. Provider ids never collide with `"kdf"`. */
pub(crate) fn looks_like_envelope(raw: &str) -> bool {
    raw.trim_start().starts_with('{') && raw.contains("\"kdf\"")
}

fn load(data_dir: &Path) -> HashMap<String, String> {
    // data_dir is deployer-set config; keys_file resolves it safely.
    load_with(data_dir, passphrase().as_deref())
}

fn load_with(data_dir: &Path, pass: Option<&str>) -> HashMap<String, String> {
    // data_dir is deployer-controlled (env/config); keys_file canonicalizes it.
    let raw = std::fs::read_to_string(keys_file(data_dir)).unwrap_or_default();
    if raw.trim().is_empty() {
        return HashMap::new();
    }
    match pass {
        Some(p) => {
            if looks_like_envelope(&raw) {
                match decrypt_map(&raw, p) {
                    Ok(m) => m,
                    Err(e) => {
                        tracing::error!(event = "keys_load_failure", error_category = "decrypt", error = %e);
                        HashMap::new()
                    }
                }
            } else {
                // Plaintext file + passphrase set → migrate to encrypted now.
                let map: HashMap<String, String> = serde_json::from_str(&raw).unwrap_or_default();
                if let Err(e) = save_with(data_dir, &map, Some(p)) {
                    tracing::error!(event = "keys_migration_failure", error_category = "encryption", error = %e);
                }
                map
            }
        }
        None => {
            if looks_like_envelope(&raw) {
                tracing::error!(
                    event = "keys_load_failure",
                    error_category = "missing_passphrase"
                );
                HashMap::new()
            } else {
                serde_json::from_str(&raw).unwrap_or_default()
            }
        }
    }
}

fn save(data_dir: &Path, map: &HashMap<String, String>) -> Result<(), String> {
    // data_dir is deployer-set config; keys_file resolves it safely.
    save_with(data_dir, map, passphrase().as_deref())
}

fn save_with(
    data_dir: &Path,
    map: &HashMap<String, String>,
    pass: Option<&str>,
) -> Result<(), String> {
    // data_dir is deployer-controlled (env/config); keys_file canonicalizes it.
    let path = keys_file(data_dir);
    // Guard: never overwrite an encrypted file with plaintext when the
    // passphrase is missing (would silently destroy all stored keys).
    let currently_encrypted = std::fs::read_to_string(&path)
        .map(|s| looks_like_envelope(&s))
        .unwrap_or(false);
    if currently_encrypted && pass.is_none() {
        return Err("keys.json is encrypted — set DB_KEYS_PASSPHRASE to modify keys".into());
    }
    let json = match pass {
        Some(p) => encrypt_map(map, p)?,
        None => serde_json::to_string_pretty(map).map_err(|e| e.to_string())?,
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create {}: {}", parent.display(), e))?;
    }
    std::fs::write(&path, json).map_err(|e| {
        format!(
            "Cannot write {}: {} — check the /data volume ownership",
            path.display(),
            e
        )
    })?;
    #[cfg(unix)]
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    Ok(())
}

pub fn get_key(data_dir: &Path, provider: &str) -> Result<String, String> {
    load(data_dir)
        .get(provider)
        .cloned()
        .ok_or_else(|| "not_found".to_string())
}

pub fn set_key(data_dir: &Path, provider: &str, key: &str) -> Result<(), String> {
    let mut map = load(data_dir);
    map.insert(provider.to_string(), key.to_string());
    save(data_dir, &map)
}

pub fn delete_key(data_dir: &Path, provider: &str) -> Result<(), String> {
    let mut map = load(data_dir);
    map.remove(provider);
    save(data_dir, &map)
}

/** Providers that already have a saved key. */
pub fn list_keys(data_dir: &Path, providers: &[String]) -> Vec<String> {
    let map = load(data_dir);
    providers
        .iter()
        .filter(|p| map.contains_key(*p))
        .cloned()
        .collect()
}

/**
 * Every configured provider, regardless of catalog membership.
 *
 * `list_keys` can only confirm providers the caller already knows about, but the
 * server must answer "what is configured?" without trusting a client list — a
 * custom endpoint, or a key saved before the catalog changed, still counts.
 */
pub fn configured_providers(data_dir: &Path) -> Vec<String> {
    load(data_dir).into_keys().collect()
}

/**
 * One-shot migration: pull legacy `<provider>:base_url` entries out of keys.json
 * and return them so the caller can move them into config.json. Returns empty
 * when there is nothing to migrate or the file cannot be read (encrypted with no
 * passphrase). Removes the entries from keys.json when it can write.
 */
pub fn migrate_base_urls(data_dir: &Path) -> HashMap<String, String> {
    let mut map = load(data_dir);
    let legacy: Vec<String> = map
        .keys()
        .filter(|k| k.ends_with(BASE_URL_SUFFIX))
        .cloned()
        .collect();
    if legacy.is_empty() {
        return HashMap::new();
    }
    let mut out = HashMap::new();
    for key in &legacy {
        // `trim_end_matches` eats repeated suffixes too, which keeps a malformed
        // `p:base_url:base_url` from producing a provider id with no credentials.
        let provider = key.trim_end_matches(BASE_URL_SUFFIX).to_string();
        if provider.is_empty() {
            continue;
        }
        if let Some(url) = map.get(key).filter(|u| !u.is_empty()) {
            out.insert(provider, url.clone());
        }
    }
    for key in &legacy {
        map.remove(key);
    }
    // Best-effort: a read-only or encrypted file still migrates in memory, and
    // the leftover suffix entries are harmless (config.json wins from now on).
    if let Err(e) = save(data_dir, &map) {
        tracing::warn!(event = "base_url_migration_failed", error_category = "write", error = %e);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "db-keys-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn plaintext_backward_compat() {
        // No passphrase → plaintext JSON, exactly like before.
        let dir = tmp();
        let mut map = HashMap::new();
        map.insert("openai".to_string(), "sk-abc".to_string());
        save_with(&dir, &map, None).unwrap();
        let raw = std::fs::read_to_string(keys_file(&dir)).unwrap();
        assert!(raw.contains("sk-abc"), "no passphrase must stay plaintext");
        let loaded = load_with(&dir, None);
        assert_eq!(loaded.get("openai").map(|s| s.as_str()), Some("sk-abc"));
        let _ = std::fs::remove_file(keys_file(&dir));
    }

    #[test]
    fn repeated_reads_derive_the_key_once_per_salt() {
        let derivations = || DERIVATIONS.with(|count| count.get());
        let dir = tmp();
        let mut map = HashMap::new();
        map.insert("deepseek".to_string(), "sk-memo".to_string());
        let start = derivations();
        save_with(&dir, &map, Some("memo-pass")).unwrap();
        for _ in 0..3 {
            assert_eq!(load_with(&dir, Some("memo-pass")), map);
        }
        // One derivation for the salt the save wrote; every read reuses it.
        assert_eq!(derivations() - start, 1);

        // A save writes a fresh salt, which is derived once more.
        map.insert("deepseek".to_string(), "sk-memo-2".to_string());
        save_with(&dir, &map, Some("memo-pass")).unwrap();
        assert_eq!(load_with(&dir, Some("memo-pass")), map);
        assert_eq!(derivations() - start, 2);

        // The memo is keyed by passphrase too: a wrong one still fails.
        assert!(load_with(&dir, Some("not-the-pass")).is_empty());
        let _ = std::fs::remove_file(keys_file(&dir));
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let dir = tmp();
        let mut map = HashMap::new();
        map.insert("opencode-go".to_string(), "sk-oc-x".to_string());
        map.insert("openai-compatible".to_string(), "sk-custom-y".to_string());
        save_with(&dir, &map, Some("hunter2")).unwrap();
        let raw = std::fs::read_to_string(keys_file(&dir)).unwrap();
        assert!(!raw.contains("sk-oc-x"), "passphrase set must encrypt");
        assert!(looks_like_envelope(&raw));
        let loaded = load_with(&dir, Some("hunter2"));
        assert_eq!(loaded, map);
        let _ = std::fs::remove_file(keys_file(&dir));
    }

    #[test]
    fn migrate_base_urls_moves_legacy_entries_out() {
        // Base URLs are not secrets: a legacy keys.json must hand them over to
        // config.json and stop storing them, or they keep breaking across browsers.
        let dir = tmp();
        let mut map = HashMap::new();
        map.insert("openai-compatible".to_string(), "sk-x".to_string());
        map.insert(
            "openai-compatible:base_url".to_string(),
            "https://kenari.id/v1".to_string(),
        );
        // Empty URL: nothing to move, but the stray entry is still dropped.
        map.insert("empty:base_url".to_string(), String::new());
        save_with(&dir, &map, None).unwrap();

        let migrated = migrate_base_urls(&dir);
        assert_eq!(
            migrated.get("openai-compatible").map(|s| s.as_str()),
            Some("https://kenari.id/v1")
        );
        assert!(!migrated.contains_key("empty"));
        assert_eq!(migrated.len(), 1);
        // Only the key survives in keys.json.
        assert_eq!(load_with(&dir, None).len(), 1);
        assert!(load_with(&dir, None).contains_key("openai-compatible"));
        // Idempotent: a second run has nothing left to do and does not rewrite.
        assert!(migrate_base_urls(&dir).is_empty());
        let _ = std::fs::remove_file(keys_file(&dir));
    }

    #[test]
    fn migrate_base_urls_returns_empty_without_passphrase() {
        // Encrypted without DB_KEYS_PASSPHRASE: the file cannot be read, so the
        // migration must report nothing rather than pretend it found nothing to do.
        let dir = tmp();
        let mut map = HashMap::new();
        map.insert(
            "openai-compatible:base_url".to_string(),
            "https://kenari.id/v1".to_string(),
        );
        save_with(&dir, &map, Some("secret")).unwrap();
        assert!(migrate_base_urls(&dir).is_empty());
        // Still decryptable — nothing lost.
        assert_eq!(load_with(&dir, Some("secret")).len(), 1);
        let _ = std::fs::remove_file(keys_file(&dir));
    }

    #[test]
    fn wrong_passphrase_fails() {
        let dir = tmp();
        let mut map = HashMap::new();
        map.insert("openai".to_string(), "sk-x".to_string());
        save_with(&dir, &map, Some("right")).unwrap();
        assert!(decrypt_map(&std::fs::read_to_string(keys_file(&dir)).unwrap(), "wrong").is_err());
        let loaded = load_with(&dir, Some("wrong"));
        assert!(
            loaded.is_empty(),
            "wrong passphrase must not return garbage"
        );
        let _ = std::fs::remove_file(keys_file(&dir));
    }

    #[test]
    fn plaintext_migrates_to_encrypted_on_passphrase() {
        let dir = tmp();
        let mut map = HashMap::new();
        map.insert("openai".to_string(), "sk-migrate".to_string());
        save_with(&dir, &map, None).unwrap();
        // First read with a passphrase → file rewritten encrypted.
        let loaded = load_with(&dir, Some("secret"));
        assert_eq!(loaded.get("openai").map(|s| s.as_str()), Some("sk-migrate"));
        let raw = std::fs::read_to_string(keys_file(&dir)).unwrap();
        assert!(looks_like_envelope(&raw), "must migrate to encrypted");
        assert!(load_with(&dir, Some("secret")).contains_key("openai"));
        let _ = std::fs::remove_file(keys_file(&dir));
    }

    #[test]
    fn missing_passphrase_never_overwrites_encrypted() {
        let dir = tmp();
        let mut map = HashMap::new();
        map.insert("openai".to_string(), "sk-x".to_string());
        save_with(&dir, &map, Some("secret")).unwrap();
        // No passphrase: reads empty, writes refused.
        assert!(load_with(&dir, None).is_empty());
        let mut m2 = HashMap::new();
        m2.insert("openai".to_string(), "sk-new".to_string());
        assert!(
            save_with(&dir, &m2, None).is_err(),
            "must refuse to overwrite encrypted file"
        );
        // Original still intact & decryptable.
        assert_eq!(
            load_with(&dir, Some("secret"))
                .get("openai")
                .map(|s| s.as_str()),
            Some("sk-x")
        );
        let _ = std::fs::remove_file(keys_file(&dir));
    }
}
