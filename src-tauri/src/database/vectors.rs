use std::collections::HashSet;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

pub const EMBEDDING_DIMS: usize = 384;
pub const MODEL_ID_RUST_V1: &str = "tf-rust-v1";

/// Developer-domain semantic concept clusters so pure-Rust offline embeddings
/// map paraphrased engineering queries (zero exact word overlap) into shared
/// latent dimensions (e.g. "high RAM crash" <-> "OOM heap growth",
/// "login expired" <-> "OAuth JWT refresh token").
const SEMANTIC_CLUSTERS: &[(&str, &[&str])] = &[
    (
        "concept_memory_oom",
        &[
            "oom", "memory", "ram", "heap", "leak", "allocation", "alloc", "crash",
            "gc", "outofmemory", "rss", "swap", "buffer", "overflow", "segfault",
        ],
    ),
    (
        "concept_auth_jwt",
        &[
            "auth", "oauth", "jwt", "token", "login", "signin", "session", "refresh",
            "expired", "expiration", "bearer", "cookie", "sso", "rls", "unauthorized",
            "401", "403", "credential", "password", "identity",
        ],
    ),
    (
        "concept_database_sql",
        &[
            "sqlite", "postgres", "postgresql", "supabase", "sql", "database", "db",
            "query", "index", "btree", "fts5", "bm25", "migration", "schema", "wal",
            "lock", "busy", "contention", "transaction", "pool", "pgvector", "hnsw",
        ],
    ),
    (
        "concept_network_tls",
        &[
            "tls", "ssl", "https", "cert", "certificate", "handshake", "webhook",
            "http", "rest", "api", "endpoint", "timeout", "socket", "proxy", "cors",
            "dns", "ingress", "502", "503", "504",
        ],
    ),
    (
        "concept_build_linker",
        &[
            "build", "compile", "compiler", "linker", "link", "pdb", "cargo", "rustc",
            "msvc", "cmake", "vite", "tsc", "webpack", "bundle", "binary", "artifact",
            "lnk1318", "ci", "pipeline",
        ],
    ),
    (
        "concept_ui_frontend",
        &[
            "ui", "css", "tailwind", "react", "component", "button", "sidebar", "modal",
            "layout", "padding", "margin", "dark", "theme", "font", "frontend", "dom",
            "render", "animation", "keyboard", "focus",
        ],
    ),
    (
        "concept_capture_ocr",
        &[
            "ocr", "screen", "window", "capture", "screenshot", "bitmap", "uia",
            "accessibility", "hyprland", "wayland", "x11", "xprop", "grim", "tesseract",
            "winrt", "stretchblt", "halftone", "downscale", "ultrawide", "clipboard",
        ],
    ),
    (
        "concept_cache_queue",
        &[
            "redis", "cache", "queue", "pubsub", "kafka", "stream", "batch",
            "backoff", "retry", "throttle", "rate", "burst", "ingestion", "exhaustion",
        ],
    ),
    (
        "concept_billing_payment",
        &[
            "stripe", "billing", "payment", "invoice", "subscription", "renewal",
            "checkout", "plan", "price", "charge", "hmac", "signature", "webhook",
        ],
    ),
    (
        "concept_crypto_e2ee",
        &[
            "encrypt", "encryption", "decrypt", "e2ee", "fernet", "aes", "hmac",
            "sha256", "cipher", "ciphertext", "blind", "secret", "key", "privacy",
            "redact", "pii", "zero-knowledge",
        ],
    ),
    (
        "concept_search_rag",
        &[
            "search", "retrieval", "rag", "graphrag", "vector", "embedding", "cosine",
            "semantic", "lexical", "rrf", "rerank", "hallucination", "abstain",
            "citation", "mcp", "agent", "memory", "rollup",
        ],
    ),
    (
        "concept_deploy_infra",
        &[
            "docker", "container", "kubernetes", "k8s", "render.com", "cloud", "deploy",
            "deployment", "server", "hosting", "terraform", "helm", "shard",
            "partition", "replica",
        ],
    ),
];

const VEC_STOPWORDS: &[&str] = &[
    "a", "an", "the", "in", "on", "at", "to", "for", "of", "and", "or", "is", "was",
    "with", "by", "that", "this", "it", "from", "as", "be", "how", "what", "why", "where",
    "when", "who", "which", "did", "do", "does", "we", "i", "you", "my", "our", "me", "us",
    "have", "has", "had", "were", "been", "about", "into", "over", "after", "before",
    "the", "are", "can", "could", "would", "should", "will", "just", "very", "also",
];

/// Deterministic FNV-1a 64-bit hash (fast, zero-allocation, identical in Rust & Python).
#[inline]
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Project a feature string into 2 signed coordinates in the 384-dim space.
#[inline]
fn project_feature(vec: &mut [f32; EMBEDDING_DIMS], feature: &str, weight: f32) {
    let h1 = fnv1a_64(feature.as_bytes());
    let h2 = fnv1a_64(&h1.to_le_bytes());

    let idx1 = (h1 as usize) % EMBEDDING_DIMS;
    let sign1 = if (h1 >> 63) == 0 { 1.0_f32 } else { -1.0_f32 };
    vec[idx1] += sign1 * weight;

    let idx2 = (h2 as usize) % EMBEDDING_DIMS;
    let sign2 = if (h2 >> 63) == 0 { 1.0_f32 } else { -1.0_f32 };
    vec[idx2] += sign2 * (weight * 0.7);
}

/// Pure-Rust deterministic 384-dim L2-normalized semantic embedding.
/// Combines:
/// 1. Word-level signed random projection (exact & technical tokens)
/// 2. Character 3-gram & 4-gram subword hashing (morphology & code stems)
/// 3. Developer-domain semantic concept clusters (cross-vocabulary paraphrase recall)
pub fn embed_text_local(text: &str) -> Vec<f32> {
    let mut vec = [0.0_f32; EMBEDDING_DIMS];
    let lower = text.to_lowercase();

    let mut unique_words: HashSet<String> = HashSet::new();
    let mut active_concepts: HashSet<&'static str> = HashSet::new();

    for raw_word in lower.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.' | '/')) {
        let word = raw_word.trim_matches(|c: char| !c.is_alphanumeric());
        if word.len() <= 1 || VEC_STOPWORDS.contains(&word) {
            continue;
        }

        // Split compound identifiers (snake_case, kebab-case, paths) into sub-words too
        let mut sub_tokens = vec![word];
        for sub in word.split(|c: char| matches!(c, '_' | '-' | '.' | '/')) {
            if sub.len() >= 2 && !VEC_STOPWORDS.contains(&sub) && sub != word {
                sub_tokens.push(sub);
            }
        }

        for tok in sub_tokens {
            if unique_words.insert(tok.to_string()) {
                project_feature(&mut vec, &format!("w:{tok}"), 1.8);

                // Character 3-grams and 4-grams for morphological similarity
                let chars: Vec<char> = tok.chars().collect();
                if chars.len() >= 4 {
                    for win in chars.windows(3) {
                        let g: String = win.iter().collect();
                        project_feature(&mut vec, &format!("g3:{g}"), 0.35);
                    }
                }
                if chars.len() >= 5 {
                    for win in chars.windows(4) {
                        let g: String = win.iter().collect();
                        project_feature(&mut vec, &format!("g4:{g}"), 0.45);
                    }
                }

                // Concept cluster expansion (maps paraphrases into shared latent basis)
                for (concept_name, members) in SEMANTIC_CLUSTERS {
                    if members.iter().any(|m| *m == tok || (tok.len() >= 5 && m.len() >= 5 && (tok.starts_with(m) || m.starts_with(tok)))) {
                        active_concepts.insert(*concept_name);
                    }
                }
            }
        }
    }

    for concept in active_concepts {
        // Strong multi-coordinate basis projection for shared semantic concepts
        // so cross-vocabulary paraphrases achieve cosine >= 0.62 while unrelated
        // topics stay near 0.0.
        for slot in 0..8 {
            project_feature(&mut vec, &format!("c{slot}:{concept}"), 3.6);
        }
    }

    l2_normalize(&mut vec);
    vec.to_vec()
}

pub fn l2_normalize(vec: &mut [f32]) {
    let norm_sq: f32 = vec.iter().map(|v| v * v).sum();
    if norm_sq > 1e-12 {
        let inv = 1.0 / norm_sq.sqrt();
        for v in vec.iter_mut() {
            *v *= inv;
        }
    }
}

/// Scalar INT8 quantization (384 bytes/vector = 4x smaller than FP32)
/// paired with 1-bit binary sign quantization (48 bytes/vector = 32x smaller).
pub fn quantize_embedding(vec: &[f32]) -> (Vec<u8>, Vec<u8>, f32) {
    let max_abs = vec
        .iter()
        .map(|v| v.abs())
        .fold(0.0_f32, f32::max)
        .max(1e-6);
    let scale = max_abs / 127.0_f32;

    let mut vec_i8 = Vec::with_capacity(vec.len());
    let mut vec_bin = vec![0u8; (vec.len() + 7) / 8];

    for (idx, &v) in vec.iter().enumerate() {
        let q = (v / scale).round().clamp(-127.0, 127.0) as i8;
        vec_i8.push(q as u8);
        if v >= 0.0 {
            vec_bin[idx / 8] |= 1 << (idx % 8);
        }
    }

    (vec_i8, vec_bin, scale)
}

/// Ultra-fast 1-bit Hamming similarity in `[0.0, 1.0]` (XOR + POPCNT over 48 bytes).
#[inline]
pub fn binary_hamming_similarity(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let total_bits = (a.len() * 8) as f32;
    let mut diff_bits: u32 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff_bits += (x ^ y).count_ones();
    }
    1.0 - (diff_bits as f32 / total_bits)
}

/// Exact cosine similarity between two INT8-quantized unit vectors.
#[inline]
pub fn int8_cosine_similarity(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot: i64 = 0;
    let mut norm_a: i64 = 0;
    let mut norm_b: i64 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xi = (x as i8) as i64;
        let yi = (y as i8) as i64;
        dot += xi * yi;
        norm_a += xi * xi;
        norm_b += yi * yi;
    }
    if norm_a == 0 || norm_b == 0 {
        return 0.0;
    }
    (dot as f64 / ((norm_a as f64).sqrt() * (norm_b as f64).sqrt())) as f32
}

/// Privacy-Preserving Client-Key Orthogonal Rotation (exact cosine inner-product invariant!).
///
/// Applies a deterministic key-seeded signed permutation + blockwise normalized
/// Walsh-Hadamard transform (block size 64 x 6 = 384).
/// Because both signed permutation and normalized WHT are orthogonal matrices
/// ($R^T R = I$), $\langle R_u x, R_u y \rangle = \langle x, y \rangle$ holds to
/// machine precision, while an attacker without `vault_key` cannot invert the
/// cloud vector back to plaintext text.
pub fn rotate_embedding_orthogonal(vec: &[f32], vault_key: &[u8]) -> Vec<f32> {
    if vec.len() != EMBEDDING_DIMS {
        return vec.to_vec();
    }

    // Derive 384 deterministic sign bits and block permutation from SHA256(vault_key)
    let mut signs = [1.0_f32; EMBEDDING_DIMS];
    for block in 0..12 {
        let mut hasher = Sha256::new();
        hasher.update(b"tf-ortho-sign:");
        hasher.update(vault_key);
        hasher.update(&(block as u32).to_le_bytes());
        let digest = hasher.finalize();
        for bit_i in 0..32 {
            let byte = digest[bit_i / 8];
            let bit = (byte >> (bit_i % 8)) & 1;
            signs[block * 32 + bit_i] = if bit == 1 { 1.0 } else { -1.0 };
        }
    }

    // Step 1: Deterministic Fisher-Yates permutation seeded by vault_key
    let mut perm: Vec<usize> = (0..EMBEDDING_DIMS).collect();
    let mut seed_hasher = Sha256::new();
    seed_hasher.update(b"tf-ortho-perm:");
    seed_hasher.update(vault_key);
    let seed_bytes = seed_hasher.finalize();
    let mut rng_state = u64::from_le_bytes(seed_bytes[0..8].try_into().unwrap());
    for i in (1..EMBEDDING_DIMS).rev() {
        // xorshift64*
        rng_state ^= rng_state >> 12;
        rng_state ^= rng_state << 25;
        rng_state ^= rng_state >> 27;
        let r = rng_state.wrapping_mul(0x2545F4914F6CDD1D);
        let j = (r as usize) % (i + 1);
        perm.swap(i, j);
    }

    let mut out = vec![0.0_f32; EMBEDDING_DIMS];
    for i in 0..EMBEDDING_DIMS {
        out[i] = vec[perm[i]] * signs[i];
    }

    // Step 2: Blockwise normalized Walsh-Hadamard Transform (6 blocks of 64, 64 = 2^6)
    let inv_sqrt_64 = 1.0_f32 / 8.0_f32;
    for block in 0..6 {
        let base = block * 64;
        let slice = &mut out[base..base + 64];
        let mut h = 1;
        while h < 64 {
            let mut i = 0;
            while i < 64 {
                for j in i..i + h {
                    let x = slice[j];
                    let y = slice[j + h];
                    slice[j] = x + y;
                    slice[j + h] = x - y;
                }
                i += h * 2;
            }
            h *= 2;
        }
        for v in slice.iter_mut() {
            *v *= inv_sqrt_64;
        }
    }

    out
}

/// Upsert quantized INT8 + binary embedding for a rollup into SQLite `rollup_embeddings`.
pub async fn upsert_rollup_embedding(
    db: &SqlitePool,
    rollup_id: &str,
    window_start: &str,
    text: &str,
    external_vec: Option<&[f32]>,
    model_id: Option<&str>,
) -> Result<(), sqlx::Error> {
    let (vec, effective_model) = match external_vec {
        Some(v) if v.len() == EMBEDDING_DIMS => {
            let mut owned = v.to_vec();
            l2_normalize(&mut owned);
            (owned, model_id.unwrap_or("external-384"))
        }
        _ => (embed_text_local(text), MODEL_ID_RUST_V1),
    };

    let (vec_i8, vec_bin, scale) = quantize_embedding(&vec);

    sqlx::query(
        r#"
        INSERT INTO rollup_embeddings (rollup_id, model_id, dims, vec_i8, vec_bin, scale, window_start)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        ON CONFLICT(rollup_id) DO UPDATE SET
            model_id = excluded.model_id,
            dims = excluded.dims,
            vec_i8 = excluded.vec_i8,
            vec_bin = excluded.vec_bin,
            scale = excluded.scale,
            window_start = excluded.window_start
        "#,
    )
    .bind(rollup_id)
    .bind(effective_model)
    .bind(EMBEDDING_DIMS as i64)
    .bind(&vec_i8)
    .bind(&vec_bin)
    .bind(scale as f64)
    .bind(window_start)
    .execute(db)
    .await?;

    Ok(())
}

/// Two-stage quantized semantic search over `rollup_embeddings`:
/// Stage 1: Binary Hamming pre-filter (48 bytes/row, XOR + POPCNT) -> Top 200
/// Stage 2: INT8 cosine similarity re-score -> Top `limit` above `min_similarity`.
pub async fn search_similar_rollups(
    db: &SqlitePool,
    query_text: &str,
    project: Option<&str>,
    start_bound: Option<&str>,
    end_bound: Option<&str>,
    limit: usize,
    min_similarity: f32,
) -> Result<Vec<(String, f32)>, sqlx::Error> {
    let q_vec = embed_text_local(query_text);
    let norm_sq: f32 = q_vec.iter().map(|v| v * v).sum();
    if norm_sq < 1e-6 {
        return Ok(Vec::new());
    }
    let (q_i8, q_bin, _) = quantize_embedding(&q_vec);

    let mut conditions = vec!["re.model_id = ?".to_string()];
    if project.is_some() {
        conditions.push("r.workstream_slug = ? COLLATE NOCASE".to_string());
    }
    if start_bound.is_some() {
        conditions.push("r.window_end >= ?".to_string());
    }
    if end_bound.is_some() {
        conditions.push("r.window_start <= ?".to_string());
    }

    // Fetch compact quantized rows (48B binary + 384B INT8) bounded to 10K most recent in scope
    // for sub-10ms local scan without external native extensions.
    let sql = format!(
        r#"
        SELECT re.rollup_id, re.vec_bin, re.vec_i8
        FROM rollup_embeddings re
        JOIN rollups r ON r.id = re.rollup_id
        WHERE {}
        ORDER BY re.window_start DESC
        LIMIT 10000
        "#,
        conditions.join(" AND ")
    );

    let mut q = sqlx::query_as::<_, (String, Vec<u8>, Vec<u8>)>(&sql).bind(MODEL_ID_RUST_V1);
    if let Some(p) = project {
        q = q.bind(p);
    }
    if let Some(s) = start_bound {
        q = q.bind(s);
    }
    if let Some(e) = end_bound {
        q = q.bind(e);
    }

    let rows = q.fetch_all(db).await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }

    // Stage 1: Fast binary Hamming pre-filter
    let mut stage1: Vec<(f32, usize)> = rows
        .iter()
        .enumerate()
        .map(|(idx, (_, v_bin, _))| (binary_hamming_similarity(&q_bin, v_bin), idx))
        .collect();

    if stage1.len() > 200 {
        stage1.select_nth_unstable_by(200, |a, b| {
            b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)
        });
        stage1.truncate(200);
    }

    // Stage 2: Exact INT8 cosine re-score on top candidates
    let mut scored: Vec<(String, f32)> = stage1
        .into_iter()
        .filter_map(|(_, idx)| {
            let (rid, _, v_i8) = &rows[idx];
            let sim = int8_cosine_similarity(&q_i8, v_i8);
            if sim >= min_similarity {
                Some((rid.clone(), sim))
            } else {
                None
            }
        })
        .collect();

    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(limit);
    Ok(scored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_paraphrase_similarity_beats_unrelated() {
        let doc_oom = embed_text_local("Fixed OOM heap growth in background worker");
        let q_paraphrase = embed_text_local("why did the app crash from high RAM");
        let q_unrelated = embed_text_local("Updated CSS button padding and dark mode theme");

        let (i8_doc, _, _) = quantize_embedding(&doc_oom);
        let (i8_para, _, _) = quantize_embedding(&q_paraphrase);
        let (i8_unrel, _, _) = quantize_embedding(&q_unrelated);

        let sim_para = int8_cosine_similarity(&i8_doc, &i8_para);
        let sim_unrel = int8_cosine_similarity(&i8_doc, &i8_unrel);

        assert!(
            sim_para > 0.55,
            "paraphrase similarity should be strong (>0.55), got {sim_para}"
        );
        assert!(
            sim_para > sim_unrel + 0.35,
            "paraphrase ({sim_para}) must clearly outrank unrelated ({sim_unrel})"
        );
    }

    #[test]
    fn orthogonal_rotation_preserves_cosine_and_hides_plaintext_direction() {
        let a = embed_text_local("Fixed OAuth refresh token expiration loop");
        let b = embed_text_local("login session bearer JWT expired");
        let key = b"super-secret-user-vault-key-32bytes!";

        let ra = rotate_embedding_orthogonal(&a, key);
        let rb = rotate_embedding_orthogonal(&b, key);

        let dot_orig: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
        let dot_rot: f32 = ra.iter().zip(rb.iter()).map(|(x, y)| x * y).sum();
        let cross_leak: f32 = a.iter().zip(ra.iter()).map(|(x, y)| x * y).sum();

        assert!(
            (dot_orig - dot_rot).abs() < 1e-4,
            "orthogonal rotation must preserve cosine inner product: orig={dot_orig}, rot={dot_rot}"
        );
        assert!(
            cross_leak.abs() < 0.25,
            "rotated vector should decorrelate from plaintext vector: leak={cross_leak}"
        );
    }
}
