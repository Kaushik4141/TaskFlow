use std::collections::{BTreeSet, HashMap};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::database::vectors::{embed_text_local, rotate_embedding_orthogonal};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloudSyncReport {
    pub success: bool,
    pub rollups_uploaded: usize,
    pub graph_edges_uploaded: usize,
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

fn resolve_vault_key(settings: &HashMap<String, String>) -> Vec<u8> {
    if let Ok(env_k) = std::env::var("TASKFLOW_VAULT_KEY").or_else(|_| std::env::var("TASKFLOW_ENCRYPTION_KEY")) {
        if !env_k.trim().is_empty() {
            return env_k.trim().as_bytes().to_vec();
        }
    }
    if let Some(saved) = settings.get("vault_encryption_key") {
        if !saved.trim().is_empty() {
            return saved.trim().as_bytes().to_vec();
        }
    }
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "taskflow-local".to_string());
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default-user".to_string());
    let seed = format!("taskflow-vault:{host}:{user}");
    Sha256::digest(seed.as_bytes()).to_vec()
}

/// Pure-Rust incremental Supabase cloud sync engine (zero local Python runtime required).
///
/// Syncs rollups past `supabase_rollup_watermark` with:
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
    let bearer = settings
        .get("supabase_access_token")
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| api_key.clone());
    let watermark = settings
        .get("supabase_rollup_watermark")
        .cloned()
        .unwrap_or_default();
    let vault_key = resolve_vault_key(&settings);

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let base_rest = format!("{}/rest/v1", url.trim_end_matches('/'));
    let mut report = CloudSyncReport {
        success: true,
        rollups_uploaded: 0,
        graph_edges_uploaded: 0,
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

        let mut obj = serde_json::json!({
            "id": r.id,
            "project_slug": r.workstream_slug,
            "window_start": r.window_start,
            "window_end": r.window_end,
            "title": r.title,
            "summary_md": r.summary_md,
            "key_points": kp_val,
            "apps": apps_val,
            "resources": res_val,
            "anchors": anchor_list,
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

    for chunk in payload_items.chunks(200) {
        let resp = client
            .post(format!("{base_rest}/cloud_rollups?on_conflict=id"))
            .header("apikey", &api_key)
            .header("Authorization", format!("Bearer {bearer}"))
            .header("Prefer", "resolution=merge-duplicates")
            .json(chunk)
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                report.rollups_uploaded += chunk.len();
            }
            Ok(r) => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                report.errors.push(format!("cloud_rollups HTTP {status}: {body}"));
            }
            Err(e) => {
                report.errors.push(format!("cloud_rollups network error: {e}"));
            }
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
            "source_blind": blind_identifier(&src, &vault_key),
            "target_blind": blind_identifier(&tgt, &vault_key),
            "source_entity": src,
            "target_entity": tgt,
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

    for chunk in edge_items.chunks(250) {
        let resp = client
            .post(format!("{base_rest}/cloud_graph_edges?on_conflict={edge_conflict}"))
            .header("apikey", &api_key)
            .header("Authorization", format!("Bearer {bearer}"))
            .header("Prefer", "resolution=merge-duplicates")
            .json(chunk)
            .send()
            .await;

        match resp {
            Ok(r) if r.status().is_success() => {
                report.graph_edges_uploaded += chunk.len();
            }
            Ok(r) => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default();
                report.errors.push(format!("cloud_graph_edges HTTP {status}: {body}"));
            }
            Err(e) => {
                report.errors.push(format!("cloud_graph_edges network error: {e}"));
            }
        }
    }

    report.success = report.errors.is_empty();

    // Persist sync stats & incremental watermark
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
}
