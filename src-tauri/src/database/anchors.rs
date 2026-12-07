use std::collections::BTreeSet;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

use crate::database::events::Event;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ExtractedAnchor {
    pub anchor_type: String,
    pub verbatim_value: String,
    pub event_timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
#[serde(rename_all = "camelCase")]
pub struct RollupAnchorRow {
    pub id: i64,
    pub rollup_id: String,
    pub anchor_type: String,
    pub verbatim_value: String,
    pub normalized_value: String,
    pub event_timestamp: String,
}

const MAX_ANCHORS_PER_ROLLUP: usize = 64;

/// Deterministically extract technical anchors (file paths, URLs, error codes,
/// ticket IDs, CLI commands, git refs, and code symbols) from raw window titles,
/// URLs, and screen content BEFORE the 72h retention clock nulls `events.content`.
///
/// Zero LLM cost: relies strictly on verbatim substrings present in the raw
/// capture stream so extracted anchors can never be hallucinated.
pub fn extract_anchors_from_events(events: &[Event]) -> Vec<ExtractedAnchor> {
    let file_re = Regex::new(
        r#"(?x)
        \b(
            (?:[A-Za-z0-9_.-]+/)+[A-Za-z0-9_.-]+\.(?:rs|ts|tsx|js|jsx|py|sql|md|json|toml|yaml|yml|go|java|c|cpp|h|hpp|css|html|sh)
            |
            [A-Za-z0-9_-]+\.(?:rs|ts|tsx|js|jsx|py|sql|toml|yaml|yml|go|sh)
        )(?::\d+)?\b
        "#,
    )
    .expect("valid file regex");

    let error_re = Regex::new(
        r#"\b(E\d{4}|LNK\d{4}|ERR_[A-Z0-9_]{3,}|HTTP\s+[45]\d{2}|SQLITE_[A-Z_]{3,}|[A-Z][A-Za-z0-9]+(?:Error|Exception|Panic))\b"#,
    )
    .expect("valid error regex");

    let ticket_re = Regex::new(
        r#"\b([A-Z]{2,10}-\d{1,6}|PR\s*#\d{1,6}|#[1-9]\d{1,5})\b"#,
    )
    .expect("valid ticket regex");

    let cli_re = Regex::new(
        r#"(?m)(?:^[ \t]*(?:\$|>|#)?[ \t]*)((?:cargo|pnpm|npm|yarn|git|python3?|pip|docker|kubectl|gh|supabase|pytest)[ \t]+[A-Za-z0-9_./:@=-]+(?:[ \t]+[A-Za-z0-9_./:@=-]+){0,4})"#,
    )
    .expect("valid cli regex");

    let symbol_re = Regex::new(
        r#"\b([a-z][a-z0-9]+(?:_[a-z0-9]+){1,4}|[A-Za-z][A-Za-z0-9]+::[A-Za-z0-9_:]+)\b"#,
    )
    .expect("valid symbol regex");

    let mut seen_values = BTreeSet::new();
    let mut anchors = Vec::new();

    for event in events {
        if anchors.len() >= MAX_ANCHORS_PER_ROLLUP {
            break;
        }
        let ts = event.timestamp.clone();

        // 1. Verbatim URLs
        if let Some(url) = event.url.as_deref() {
            let trimmed = url.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                let capped: String = trimmed.chars().take(240).collect();
                let norm = capped.to_lowercase();
                if seen_values.insert(("url".to_string(), norm)) {
                    anchors.push(ExtractedAnchor {
                        anchor_type: "url".to_string(),
                        verbatim_value: capped,
                        event_timestamp: ts.clone(),
                    });
                }
            }
        }

        let mut text_sources = Vec::new();
        if let Some(title) = event.window_title.as_deref() {
            if !title.trim().is_empty() {
                text_sources.push(title);
            }
        }
        if let Some(content) = event.content.as_deref() {
            if !content.trim().is_empty() {
                text_sources.push(content);
            }
        }

        for text in text_sources {
            // Bound per-event scan length to keep rollup flush deterministic (<1ms)
            let bounded: String = text.chars().take(4096).collect();

            for cap in file_re.captures_iter(&bounded) {
                if anchors.len() >= MAX_ANCHORS_PER_ROLLUP {
                    break;
                }
                let val = cap[0].trim();
                if val.len() >= 4 && !val.starts_with("http") {
                    let norm = val.to_lowercase();
                    if seen_values.insert(("file_path".to_string(), norm)) {
                        anchors.push(ExtractedAnchor {
                            anchor_type: "file_path".to_string(),
                            verbatim_value: val.to_string(),
                            event_timestamp: ts.clone(),
                        });
                    }
                }
            }

            for cap in error_re.captures_iter(&bounded) {
                if anchors.len() >= MAX_ANCHORS_PER_ROLLUP {
                    break;
                }
                let val = cap[1].trim();
                let norm = val.to_lowercase();
                if seen_values.insert(("error_code".to_string(), norm)) {
                    anchors.push(ExtractedAnchor {
                        anchor_type: "error_code".to_string(),
                        verbatim_value: val.to_string(),
                        event_timestamp: ts.clone(),
                    });
                }
            }

            for cap in ticket_re.captures_iter(&bounded) {
                if anchors.len() >= MAX_ANCHORS_PER_ROLLUP {
                    break;
                }
                let val = cap[1].trim();
                // Skip common hex color false positives like #123456 if 6 hex digits
                if val.starts_with('#') && val.len() == 7 && val[1..].chars().all(|c| c.is_ascii_hexdigit()) {
                    continue;
                }
                let norm = val.to_lowercase();
                if seen_values.insert(("ticket_id".to_string(), norm)) {
                    anchors.push(ExtractedAnchor {
                        anchor_type: "ticket_id".to_string(),
                        verbatim_value: val.to_string(),
                        event_timestamp: ts.clone(),
                    });
                }
            }

            for cap in cli_re.captures_iter(&bounded) {
                if anchors.len() >= MAX_ANCHORS_PER_ROLLUP {
                    break;
                }
                let val = cap[1].trim();
                if val.len() <= 120 {
                    let norm = val.to_lowercase();
                    if seen_values.insert(("cli_command".to_string(), norm)) {
                        anchors.push(ExtractedAnchor {
                            anchor_type: "cli_command".to_string(),
                            verbatim_value: val.to_string(),
                            event_timestamp: ts.clone(),
                        });
                    }
                }
            }

            for cap in symbol_re.captures_iter(&bounded) {
                if anchors.len() >= MAX_ANCHORS_PER_ROLLUP {
                    break;
                }
                let val = cap[1].trim();
                if val.len() >= 6 && val.len() <= 80 {
                    let norm = val.to_lowercase();
                    if seen_values.insert(("symbol".to_string(), norm)) {
                        anchors.push(ExtractedAnchor {
                            anchor_type: "symbol".to_string(),
                            verbatim_value: val.to_string(),
                            event_timestamp: ts.clone(),
                        });
                    }
                }
            }
        }
    }

    anchors
}

/// Format extracted anchors into a space-delimited string for `rollups.anchors`
/// so SQLite FTS5 indexes every verbatim file path, error code, URL, and symbol.
pub fn format_anchors_for_fts(anchors: &[ExtractedAnchor]) -> String {
    anchors
        .iter()
        .map(|a| a.verbatim_value.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Persist extracted anchors into `rollup_anchors` and update `rollups.anchors`
/// (which triggers FTS5 re-indexing automatically).
pub async fn record_rollup_anchors(
    db: &SqlitePool,
    rollup_id: &str,
    anchors: &[ExtractedAnchor],
) -> Result<usize, sqlx::Error> {
    if anchors.is_empty() {
        return Ok(0);
    }

    let mut inserted = 0usize;
    for anchor in anchors {
        let norm = anchor.verbatim_value.to_lowercase();
        sqlx::query(
            r#"
            INSERT INTO rollup_anchors
                (rollup_id, anchor_type, verbatim_value, normalized_value, event_timestamp)
            VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(rollup_id, anchor_type, normalized_value) DO NOTHING
            "#,
        )
        .bind(rollup_id)
        .bind(&anchor.anchor_type)
        .bind(&anchor.verbatim_value)
        .bind(&norm)
        .bind(&anchor.event_timestamp)
        .execute(db)
        .await?;
        inserted += 1;
    }

    let fts_blob = format_anchors_for_fts(anchors);
    sqlx::query("UPDATE rollups SET anchors = ?1 WHERE id = ?2")
        .bind(&fts_blob)
        .bind(rollup_id)
        .execute(db)
        .await?;

    Ok(inserted)
}

/// Fetch verbatim anchors recorded for a specific rollup.
pub async fn get_anchors_for_rollup(
    db: &SqlitePool,
    rollup_id: &str,
    limit: usize,
) -> Result<Vec<RollupAnchorRow>, sqlx::Error> {
    sqlx::query_as::<_, RollupAnchorRow>(
        r#"
        SELECT id, rollup_id, anchor_type, verbatim_value, normalized_value, event_timestamp
        FROM rollup_anchors
        WHERE rollup_id = ?1
        ORDER BY id ASC
        LIMIT ?2
        "#,
    )
    .bind(rollup_id)
    .bind(limit.min(50) as i64)
    .fetch_all(db)
    .await
}

/// Direct exact-anchor lookup across the entire database (O(log N) via B-tree).
/// Returns matching rollup_ids when a query contains exact technical tokens
/// such as `LNK1318`, `ENG-402`, `retrieval.rs`, or `query_graph_memory`.
pub async fn find_rollups_by_exact_anchors(
    db: &SqlitePool,
    candidate_tokens: &[String],
    limit: usize,
) -> Result<Vec<(String, String, String)>, sqlx::Error> {
    if candidate_tokens.is_empty() {
        return Ok(Vec::new());
    }

    let placeholders = candidate_tokens
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        r#"
        SELECT rollup_id, anchor_type, verbatim_value
        FROM rollup_anchors
        WHERE normalized_value IN ({placeholders})
        ORDER BY id DESC
        LIMIT ?
        "#
    );

    let mut q = sqlx::query_as::<_, (String, String, String)>(&sql);
    for tok in candidate_tokens {
        q = q.bind(tok.to_lowercase());
    }
    q = q.bind(limit.min(200) as i64);
    q.fetch_all(db).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(title: &str, content: &str, url: Option<&str>) -> Event {
        Event {
            id: "e1".to_string(),
            task_id: "t1".to_string(),
            event_type: "window_switch".to_string(),
            app_name: Some("Cursor".to_string()),
            window_title: Some(title.to_string()),
            content: Some(content.to_string()),
            url: url.map(ToString::to_string),
            content_type: None,
            capture_method: None,
            is_sanitized: 0,
            chunk_index: 0,
            relevance: 0.0,
            timestamp: "2026-09-18T10:05:00Z".to_string(),
            created_at: "2026-09-18T10:05:00Z".to_string(),
        }
    }

    #[test]
    fn extracts_files_errors_tickets_commands_and_symbols() {
        let ev = sample_event(
            "retrieval.rs - TaskFlow - Cursor",
            "$ cargo test --lib\nerror LNK1318: Unexpected PDB error in src-tauri/src/database/retrieval.rs:98\nFixing ENG-402 in database::query_graph_memory with ERR_TLS_CERT_ALTNAME_INVALID",
            Some("https://github.com/Kaushik4141/TaskFlow/pull/42"),
        );

        let anchors = extract_anchors_from_events(&[ev]);
        let values: Vec<&str> = anchors.iter().map(|a| a.verbatim_value.as_str()).collect();

        assert!(values.contains(&"https://github.com/Kaushik4141/TaskFlow/pull/42"));
        assert!(values.contains(&"retrieval.rs"));
        assert!(values.contains(&"src-tauri/src/database/retrieval.rs:98"));
        assert!(values.contains(&"LNK1318"));
        assert!(values.contains(&"ERR_TLS_CERT_ALTNAME_INVALID"));
        assert!(values.contains(&"ENG-402"));
        assert!(values.contains(&"cargo test --lib"));
        assert!(values.contains(&"database::query_graph_memory"));
    }
}
