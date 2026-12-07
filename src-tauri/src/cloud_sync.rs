use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD}, Engine as _};
use chrono::Utc;
use fernet::Fernet;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::database::vectors::{embed_text_local, rotate_embedding_orthogonal};

const CIPHER_PREFIX: &str = "enc:v1:";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudSyncReport {
    pub success: bool,
    pub rollups_uploaded: usize,
    pub graph_edges_uploaded: usize,
    #[serde(default)]
    pub vault_notes_uploaded: usize,
    pub errors: Vec<String>,
}

const BLIND_STOPWORDS: &[&str] = &[
    "a", "an", "the", "in", "on", "at", "to", "for", "of", "and", "or", "is", "was",
    "with", "by", "that", "this", "it", "from", "as", "be", "how", "what", "why", "where",
    "when", "who", "which", "did", "do", "does", "we", "i", "you", "my", "our", "me", "us",
    "have", "has", "had", "were", "been", "about", "into", "over", "after", "before",
];

/// Standard RFC 2104 HMAC-SHA256 in pure Rust using `sha2::Sha256` (zero extra crates).
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut k_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    let out = outer.finalize();

    let mut result = [0u8; 32];
    result.copy_from_slice(&out);
    result
}

/// Deterministic HMAC-SHA256 blind identifier (`blind_<24hex>`) matching `mcp-cloud/crypto.py`.
pub fn blind_identifier(identifier: &str, key: &[u8]) -> String {
    if identifier.is_empty() {
        return String::new();
    }
    let mac = hmac_sha256(key, identifier.as_bytes());
    let hex_str = hex::encode(mac);
    format!("blind_{}", &hex_str[..24])
}

/// Deterministic HMAC-SHA256 blinded search tokens (`bt_<16hex>`) matching `mcp-cloud/crypto.py`.
pub fn extract_blind_search_tokens(texts: &[&str], key: &[u8], max_tokens: usize) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();

    for text in texts {
        for raw in text.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.' | '/' | ':' | '#')) {
            if out.len() >= max_tokens {
                return out;
            }
            let tok = raw.trim_matches(|c: char| matches!(c, '.' | '_' | '-' | '/' | ':')).to_lowercase();
            if tok.len() <= 1 || BLIND_STOPWORDS.contains(&tok.as_str()) {
                continue;
            }

            let mut cands = vec![tok.as_str()];
            for part in tok.split(|c: char| matches!(c, '/' | ':' | '#' | '.' | '-' | '_')) {
                if part.len() > 2 && !BLIND_STOPWORDS.contains(&part) && part != tok {
                    cands.push(part);
                }
            }

            for cand in cands {
                if out.len() >= max_tokens {
                    return out;
                }
                if seen.insert(cand.to_string()) {
                    let msg = format!("tf-tok:{cand}");
                    let mac = hmac_sha256(key, msg.as_bytes());
                    let hex_str = hex::encode(mac);
                    out.push(format!("bt_{}", &hex_str[..16]));
                }
            }
        }
    }

    out
}

fn normalize_to_fernet_key(raw: &[u8]) -> String {
    if raw.len() == 44 {
        if let Ok(decoded) = URL_SAFE.decode(raw) {
            if decoded.len() == 32 {
                if let Ok(s) = std::str::from_utf8(raw) {
                    return s.to_string();
                }
            }
        }
    }
    let hashed = Sha256::digest(raw);
    URL_SAFE.encode(hashed)
}

/// Resolve the 44-byte URL-safe base64 Fernet vault key (100% compatible with `mcp-cloud/crypto.py`).
fn resolve_vault_key_string(settings: &HashMap<String, String>) -> String {
    if let Ok(env_k) = std::env::var("TASKFLOW_VAULT_KEY").or_else(|_| std::env::var("TASKFLOW_ENCRYPTION_KEY")) {
        if !env_k.trim().is_empty() {
            return normalize_to_fernet_key(env_k.trim().as_bytes());
        }
    }
    if let Some(saved) = settings.get("vault_encryption_key") {
        if !saved.trim().is_empty() {
            return normalize_to_fernet_key(saved.trim().as_bytes());
        }
    }
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "taskflow-local".to_string());
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default-user".to_string());
    let seed = format!("taskflow-vault:{host}:{user}");
    normalize_to_fernet_key(seed.as_bytes())
}

/// Encrypt plaintext with Fernet (AES-128-CBC + HMAC-SHA256), prefixed with `enc:v1:`.
pub fn encrypt_text(plaintext: &str, fernet_key: &str) -> String {
    if plaintext.is_empty() || plaintext.starts_with(CIPHER_PREFIX) {
        return plaintext.to_string();
    }
    match Fernet::new(fernet_key) {
        Some(f) => format!("{CIPHER_PREFIX}{}", f.encrypt(plaintext.as_bytes())),
        None => plaintext.to_string(),
    }
}

/// Encrypt a JSON value into the protected single-element array container matching `mcp-cloud/crypto.py`.
pub fn encrypt_json(val: &serde_json::Value, fernet_key: &str) -> serde_json::Value {
    match serde_json::to_string(val) {
        Ok(serialized) => serde_json::json!([encrypt_text(&serialized, fernet_key)]),
        Err(_) => serde_json::json!([]),
    }
}

/// Returns true if `token` looks like a JWT whose `exp` claim is within `leeway_secs` of now.
fn jwt_is_expired_or_soon(token: &str, now_unix: i64, leeway_secs: i64) -> bool {
    let mut parts = token.split('.');
    let (_header, Some(payload_b64), Some(_sig)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(payload_b64.trim_end_matches('=')) else {
        return false;
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    val.get("exp")
        .and_then(|v| v.as_i64())
        .map(|exp| now_unix + leeway_secs >= exp)
        .unwrap_or(false)
}

/// Exchange `supabase_refresh_token` for a fresh access token via Supabase GoTrue
/// and persist the updated tokens back into SQLite `settings`.
async fn refresh_supabase_session(
    client: &reqwest::Client,
    db: &SqlitePool,
    base_url: &str,
    api_key: &str,
    refresh_token: &mut Option<String>,
) -> Option<String> {
    let rt = refresh_token.as_deref()?.trim();
    if rt.is_empty() {
        return None;
    }

    let endpoint = format!(
        "{}/auth/v1/token?grant_type=refresh_token",
        base_url.trim_end_matches('/')
    );
    let resp = client
        .post(&endpoint)
        .header("apikey", api_key)
        .header("Content-Type", "application/json")
        .json(&serde_json::json!({ "refresh_token": rt }))
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        return None;
    }

    let body: serde_json::Value = resp.json().await.ok()?;
    let new_access = body.get("access_token")?.as_str()?.to_string();
    let new_refresh = body
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let _ = sqlx::query(
        "INSERT INTO settings (key, value) VALUES ('supabase_access_token', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(&new_access)
    .execute(db)
    .await;

    if let Some(ref nr) = new_refresh {
        let _ = sqlx::query(
            "INSERT INTO settings (key, value) VALUES ('supabase_refresh_token', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(nr)
        .execute(db)
        .await;
        *refresh_token = Some(nr.clone());
    }

    Some(new_access)
}

/// POST a JSON upsert chunk to Supabase PostgREST, refreshing the JWT once on HTTP 401.
async fn post_upsert_chunk(
    client: &reqwest::Client,
    db: &SqlitePool,
    base_url: &str,
    endpoint_url: &str,
    api_key: &str,
    bearer: &mut String,
    refresh_token: &mut Option<String>,
    chunk: &[serde_json::Value],
) -> Result<(), String> {
    for attempt in 0..2 {
        let resp = client
            .post(endpoint_url)
            .header("apikey", api_key)
            .header("Authorization", format!("Bearer {bearer}"))
            .header("Prefer", "resolution=merge-duplicates")
            .json(chunk)
            .send()
            .await
            .map_err(|e| format!("network error: {e}"))?;

        if resp.status().is_success() {
            return Ok(());
        }

        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
            if let Some(new_access) =
                refresh_supabase_session(client, db, base_url, api_key, refresh_token).await
            {
                *bearer = new_access;
                continue;
            }
        }
        return Err(format!("HTTP {status}: {body}"));
    }
    Err("HTTP 401 Unauthorized after token refresh".to_string())
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn collect_vault_files(tf_root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let manifest = tf_root.join("manifest.json");
    if manifest.is_file() {
        out.push(("TaskFlow/manifest.json".to_string(), manifest));
    }

    let mut stack = vec![tf_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("md") {
                if let Ok(rel) = path.strip_prefix(tf_root) {
                    let rel_posix = rel
                        .components()
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("/");
                    out.push((format!("TaskFlow/{rel_posix}"), path));
                }
            }
        }
    }
    out
}

/// Pure-Rust incremental Supabase cloud sync engine (zero local Python runtime required).
///
/// Syncs rollups past `supabase_rollup_watermark`, graph edges, and incremental vault notes with:
/// - Automatic GoTrue JWT refresh via `supabase_refresh_token`
/// - HMAC-SHA256 `blind_tokens` for E2EE Postgres GIN lexical search
/// - Client-key orthogonally rotated 384-dim `embedding` for E2EE Postgres HNSW semantic search
/// - Deterministic `source_blind`/`target_blind` graph edges
pub async fn sync_all_to_supabase(db: &SqlitePool) -> Result<CloudSyncReport, String> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM settings")
        .fetch_all(db)
        .await
        .map_err(|e| format!("Failed to read settings: {e}"))?;
    let settings: HashMap<String, String> = rows.into_iter().collect();

    let url = settings
        .get("supabase_url")
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Supabase URL is not configured.".to_string())?;
    let api_key = settings
        .get("supabase_key")
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Supabase API Key is not configured.".to_string())?;

    let user_id = settings.get("supabase_user_id").cloned().filter(|s| !s.trim().is_empty());
    let mut bearer = settings
        .get("supabase_access_token")
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| api_key.clone());
    let mut refresh_token = settings
        .get("supabase_refresh_token")
        .cloned()
        .filter(|s| !s.trim().is_empty());
    let watermark = settings
        .get("supabase_rollup_watermark")
        .cloned()
        .unwrap_or_default();
    let vault_key_str = resolve_vault_key_string(&settings);
    let vault_key = vault_key_str.as_bytes();

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    // Proactively refresh an expired user JWT before sending any chunks.
    if jwt_is_expired_or_soon(&bearer, Utc::now().timestamp(), 60) {
        if let Some(new_access) =
            refresh_supabase_session(&client, db, &url, &api_key, &mut refresh_token).await
        {
            bearer = new_access;
        }
    }

    let base_rest = format!("{}/rest/v1", url.trim_end_matches('/'));
    let mut report = CloudSyncReport {
        success: true,
        rollups_uploaded: 0,
        graph_edges_uploaded: 0,
        vault_notes_uploaded: 0,
        errors: Vec::new(),
    };

    // 1. Fetch incremental rollups past watermark (up to 2500 per sync cycle)
    #[derive(sqlx::FromRow)]
    struct SyncRollupRow {
        id: String,
        window_start: String,
        window_end: String,
        title: String,
        summary_md: String,
        key_points: Option<String>,
        apps: Option<String>,
        resources: Option<String>,
        anchors: Option<String>,
        workstream_slug: Option<String>,
        created_at: String,
    }

    let rollup_rows: Vec<SyncRollupRow> = if watermark.is_empty() {
        sqlx::query_as(
            r#"
            SELECT id, window_start, window_end, title, summary_md,
                   key_points, apps, resources, coalesce(anchors, '') as anchors,
                   workstream_slug, created_at
            FROM rollups
            ORDER BY created_at ASC
            LIMIT 2500
            "#,
        )
        .fetch_all(db)
        .await
        .map_err(|e| format!("Failed reading rollups: {e}"))?
    } else {
        sqlx::query_as(
            r#"
            SELECT id, window_start, window_end, title, summary_md,
                   key_points, apps, resources, coalesce(anchors, '') as anchors,
                   workstream_slug, created_at
            FROM rollups
            WHERE created_at >= ?1
            ORDER BY created_at ASC
            LIMIT 2500
            "#,
        )
        .bind(&watermark)
        .fetch_all(db)
        .await
        .map_err(|e| format!("Failed reading rollups: {e}"))?
    };

    let mut new_watermark = watermark.clone();
    let mut payload_items: Vec<serde_json::Value> = Vec::with_capacity(rollup_rows.len());

    for r in &rollup_rows {
        let anchors_str = r.anchors.as_deref().unwrap_or("");
        let anchor_list: Vec<&str> = anchors_str.split_whitespace().collect();
        let kp_raw = r.key_points.as_deref().unwrap_or("[]");
        let apps_raw = r.apps.as_deref().unwrap_or("[]");
        let res_raw = r.resources.as_deref().unwrap_or("[]");
        let proj = r.workstream_slug.as_deref().unwrap_or("");

        let blind_tokens = extract_blind_search_tokens(
            &[&r.title, anchors_str, kp_raw, &r.summary_md, apps_raw, res_raw, proj],
            &vault_key,
            128,
        );

        let embed_source = format!("{} {} {} {}", r.title, r.summary_md, anchors_str, proj);
        let raw_vec = embed_text_local(&embed_source);
        let rotated_vec = rotate_embedding_orthogonal(&raw_vec, &vault_key);

        let kp_val: serde_json::Value = serde_json::from_str(kp_raw).unwrap_or_else(|_| serde_json::json!([]));
        let apps_val: serde_json::Value = serde_json::from_str(apps_raw).unwrap_or_else(|_| serde_json::json!([]));
        let res_val: serde_json::Value = serde_json::from_str(res_raw).unwrap_or_else(|_| serde_json::json!([]));
        let anchor_val = serde_json::json!(anchor_list);

        let mut obj = serde_json::json!({
            "id": r.id,
            "project_slug": r.workstream_slug,
            "window_start": r.window_start,
            "window_end": r.window_end,
            "title": encrypt_text(&r.title, &vault_key_str),
            "summary_md": encrypt_text(&r.summary_md, &vault_key_str),
            "key_points": encrypt_json(&kp_val, &vault_key_str),
            "apps": encrypt_json(&apps_val, &vault_key_str),
            "resources": encrypt_json(&res_val, &vault_key_str),
            "anchors": encrypt_json(&anchor_val, &vault_key_str),
            "blind_tokens": blind_tokens,
            "embedding": rotated_vec,
        });
        if let Some(uid) = &user_id {
            obj["user_id"] = serde_json::Value::String(uid.clone());
        }
        payload_items.push(obj);

        if r.created_at > new_watermark {
            new_watermark = r.created_at.clone();
        }
    }

    let rollups_url = format!("{base_rest}/cloud_rollups?on_conflict=id");
    for chunk in payload_items.chunks(200) {
        match post_upsert_chunk(
            &client,
            db,
            &url,
            &rollups_url,
            &api_key,
            &mut bearer,
            &mut refresh_token,
            chunk,
        )
        .await
        {
            Ok(()) => report.rollups_uploaded += chunk.len(),
            Err(e) => report.errors.push(format!("cloud_rollups {e}")),
        }
    }

    // 2. Sync Graph Edges with deterministic blind keys
    let edge_rows: Vec<(String, String, String, f64, String, String)> = sqlx::query_as(
        r#"
        SELECT source_entity, target_entity, relation_type, weight, time_bucket, last_seen
        FROM graph_edges
        ORDER BY last_seen DESC, weight DESC
        LIMIT 2000
        "#,
    )
    .fetch_all(db)
    .await
    .unwrap_or_default();

    let mut edge_items: Vec<serde_json::Value> = Vec::with_capacity(edge_rows.len());
    for (src, tgt, rel, weight, bucket, last_seen) in edge_rows {
        let mut obj = serde_json::json!({
            "source_blind": blind_identifier(&src, vault_key),
            "target_blind": blind_identifier(&tgt, vault_key),
            "source_entity": encrypt_text(&src, &vault_key_str),
            "target_entity": encrypt_text(&tgt, &vault_key_str),
            "relation_type": rel,
            "weight": weight,
            "time_bucket": bucket,
            "last_seen": last_seen,
        });
        if let Some(uid) = &user_id {
            obj["user_id"] = serde_json::Value::String(uid.clone());
        }
        edge_items.push(obj);
    }

    let edge_conflict = if user_id.is_some() {
        "user_id,source_blind,target_blind,relation_type,time_bucket"
    } else {
        "source_blind,target_blind,relation_type,time_bucket"
    };

    let edges_url = format!("{base_rest}/cloud_graph_edges?on_conflict={edge_conflict}");
    for chunk in edge_items.chunks(250) {
        match post_upsert_chunk(
            &client,
            db,
            &url,
            &edges_url,
            &api_key,
            &mut bearer,
            &mut refresh_token,
            chunk,
        )
        .await
        {
            Ok(()) => report.graph_edges_uploaded += chunk.len(),
            Err(e) => report.errors.push(format!("cloud_graph_edges {e}")),
        }
    }

    // 3. Sync incremental Vault Notes & TaskFlow/manifest.json (SHA-256 delta check)
    let mut updated_vault_hashes: Option<HashMap<String, String>> = None;
    if let (Some(uid), Some(vault_root_str)) = (
        user_id.as_deref(),
        settings
            .get("obsidian_vault_path")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty()),
    ) {
        let tf_root = Path::new(vault_root_str).join("TaskFlow");
        if tf_root.is_dir() {
            let mut known_hashes: HashMap<String, String> = settings
                .get("supabase_vault_hashes")
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default();

            let mut note_items: Vec<serde_json::Value> = Vec::new();
            let mut pending_hashes: Vec<(String, String)> = Vec::new();

            for (rel_path, abs_path) in collect_vault_files(&tf_root) {
                let Ok(content) = std::fs::read_to_string(&abs_path) else {
                    continue;
                };
                let file_hash = hex::encode(Sha256::digest(content.as_bytes()));
                if known_hashes.get(&rel_path).map(|h| h == &file_hash).unwrap_or(false) {
                    continue;
                }

                let title = abs_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("note")
                    .to_string();
                let blind_tokens = extract_blind_search_tokens(
                    &[&title, &rel_path, truncate_utf8(&content, 4000)],
                    vault_key,
                    96,
                );
                let embed_src = format!("{title} {}", truncate_utf8(&content, 2000));
                let rotated_vec =
                    rotate_embedding_orthogonal(&embed_text_local(&embed_src), vault_key);

                note_items.push(serde_json::json!({
                    "user_id": uid,
                    "path": rel_path,
                    "title": encrypt_text(&title, &vault_key_str),
                    "content": encrypt_text(&content, &vault_key_str),
                    "metadata": {},
                    "blind_tokens": blind_tokens,
                    "embedding": rotated_vec,
                    "file_hash": file_hash,
                }));
                pending_hashes.push((rel_path, file_hash));
            }

            let notes_url = format!("{base_rest}/vault_notes?on_conflict=user_id,path");
            let mut vault_ok = true;
            for (chunk, hash_chunk) in note_items.chunks(25).zip(pending_hashes.chunks(25)) {
                match post_upsert_chunk(
                    &client,
                    db,
                    &url,
                    &notes_url,
                    &api_key,
                    &mut bearer,
                    &mut refresh_token,
                    chunk,
                )
                .await
                {
                    Ok(()) => {
                        report.vault_notes_uploaded += chunk.len();
                        for (p, h) in hash_chunk {
                            known_hashes.insert(p.clone(), h.clone());
                        }
                    }
                    Err(e) => {
                        vault_ok = false;
                        report.errors.push(format!("vault_notes {e}"));
                    }
                }
            }
            if vault_ok && !pending_hashes.is_empty() {
                updated_vault_hashes = Some(known_hashes);
            }
        }
    }

    report.success = report.errors.is_empty();

    // Persist sync stats, incremental watermark, and vault hashes
    let now_iso = Utc::now().to_rfc3339();
    let stats_json = serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_string());
    for (k, v) in [
        ("supabase_last_sync", now_iso.as_str()),
        ("supabase_last_sync_stats", stats_json.as_str()),
    ] {
        let _ = sqlx::query(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(k)
        .bind(v)
        .execute(db)
        .await;
    }
    if report.success && !new_watermark.is_empty() {
        let _ = sqlx::query(
            "INSERT INTO settings (key, value) VALUES ('supabase_rollup_watermark', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(&new_watermark)
        .execute(db)
        .await;
    }
    if let Some(hashes) = updated_vault_hashes {
        if let Ok(hashes_json) = serde_json::to_string(&hashes) {
            let _ = sqlx::query(
                "INSERT INTO settings (key, value) VALUES ('supabase_vault_hashes', ?1) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .bind(&hashes_json)
            .execute(db)
            .await;
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blind_tokens_are_deterministic_and_match_subtokens() {
        let key = b"test-vault-key-123";
        let doc_tokens = extract_blind_search_tokens(
            &["Fixed LNK1318 in src-tauri/src/database/retrieval.rs"],
            key,
            64,
        );
        let q_tokens = extract_blind_search_tokens(&["LNK1318"], key, 64);

        assert!(!q_tokens.is_empty());
        assert!(q_tokens.iter().all(|t| doc_tokens.contains(t)));
        assert!(doc_tokens.iter().all(|t| t.starts_with("bt_")));
    }

    #[test]
    fn fernet_encrypt_round_trip_matches_enc_v1_prefix() {
        let key = normalize_to_fernet_key(b"taskflow-test-vault-secret");
        let plaintext = "Fixed OAuth refresh race in auth_client.rs";
        let ct = encrypt_text(plaintext, &key);
        assert!(ct.starts_with(CIPHER_PREFIX));
        assert_ne!(ct, plaintext);

        // Idempotent: already-encrypted text is not double-encrypted
        assert_eq!(encrypt_text(&ct, &key), ct);

        let f = Fernet::new(&key).expect("valid fernet key");
        let decrypted = f
            .decrypt(ct.strip_prefix(CIPHER_PREFIX).unwrap())
            .expect("decrypt succeeds");
        assert_eq!(String::from_utf8(decrypted).unwrap(), plaintext);
    }

    #[test]
    fn jwt_expiry_check_detects_expired_and_fresh_tokens() {
        let make_jwt = |exp: i64| {
            let hdr = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
            let pay = URL_SAFE_NO_PAD.encode(format!(r#"{{"sub":"u1","exp":{exp}}}"#));
            format!("{hdr}.{pay}.sig")
        };
        assert!(jwt_is_expired_or_soon(&make_jwt(1000), 1000, 60));
        assert!(jwt_is_expired_or_soon(&make_jwt(1050), 1000, 60));
        assert!(!jwt_is_expired_or_soon(&make_jwt(1500), 1000, 60));
        assert!(!jwt_is_expired_or_soon("not-a-jwt", 1000, 60));
    }

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        let s = "hello — world"; // '—' is 3 bytes (bytes 6..9)
        assert_eq!(truncate_utf8(s, 7), "hello ");
        assert_eq!(truncate_utf8(s, 9), "hello —");
        assert_eq!(truncate_utf8(s, 100), s);
    }
}
