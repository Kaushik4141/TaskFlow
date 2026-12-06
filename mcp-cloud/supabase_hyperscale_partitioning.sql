-- =====================================================================
-- TaskFlow Phase 5: Hyperscale Partitioned Cloud Schema (1M Users x 1M Rollups)
--
-- Designed for Postgres 16+ with pgvector 0.8+:
-- 1. `PARTITION BY HASH (user_id)` (64 partitions; scale to 256+ or Citus shards)
--    so every tenant query, GIN blind-token scan, and HNSW traversal touches only
--    1/64th of the table (or 1 shard) instead of a global monolithic heap.
-- 2. `halfvec(384)` FP16 HNSW (50% RAM/disk vs FP32) with `hnsw.iterative_scan = relaxed_order`
--    so filtered per-tenant ANN queries never starve on `WHERE user_id = auth.uid()`.
-- 3. Age-Tiered Binary Quantization (`embedding_bin bit(384)` = 48 bytes/row, 32x smaller)
--    for cold rollups (>12 months old) using native `<~>` Hamming distance index.
-- =====================================================================

CREATE EXTENSION IF NOT EXISTS vector;

-- 1. Hash-Partitioned Parent Table for `cloud_rollups_v3`
CREATE TABLE IF NOT EXISTS cloud_rollups_v3 (
    id TEXT NOT NULL,
    user_id UUID NOT NULL,
    project_slug TEXT,
    window_start TIMESTAMPTZ NOT NULL,
    window_end TIMESTAMPTZ NOT NULL,
    title TEXT NOT NULL,                 -- Fernet E2EE ciphertext
    summary_md TEXT NOT NULL,            -- Fernet E2EE ciphertext
    key_points JSONB DEFAULT '[]'::jsonb,
    apps JSONB DEFAULT '[]'::jsonb,
    resources JSONB DEFAULT '[]'::jsonb,
    anchors JSONB DEFAULT '[]'::jsonb,
    blind_tokens TEXT[] DEFAULT '{}',    -- HMAC-SHA256 blinded tokens
    embedding halfvec(384),              -- Hot/Warm (<12m): key-rotated FP16 vector
    embedding_bin bit(384),              -- Cold (>12m): key-rotated 1-bit binary vector (48B)
    tier TEXT NOT NULL DEFAULT 'hot',    -- 'hot' | 'warm' | 'cold'
    created_at TIMESTAMPTZ DEFAULT NOW(),
    PRIMARY KEY (user_id, id)
) PARTITION BY HASH (user_id);

-- Automatically provision 64 hash partitions with local tenant-first B-tree, GIN, and HNSW indexes
DO $$
DECLARE
    p INT;
BEGIN
    FOR p IN 0..63 LOOP
        EXECUTE format(
            'CREATE TABLE IF NOT EXISTS cloud_rollups_v3_p%s PARTITION OF cloud_rollups_v3 FOR VALUES WITH (MODULUS 64, REMAINDER %s);',
            p, p
        );
        EXECUTE format(
            'CREATE INDEX IF NOT EXISTS idx_cr_v3_p%s_user_window ON cloud_rollups_v3_p%s (user_id, window_start DESC, window_end DESC);',
            p, p
        );
        EXECUTE format(
            'CREATE INDEX IF NOT EXISTS idx_cr_v3_p%s_user_proj ON cloud_rollups_v3_p%s (user_id, lower(project_slug), window_start DESC);',
            p, p
        );
        EXECUTE format(
            'CREATE INDEX IF NOT EXISTS idx_cr_v3_p%s_blind_gin ON cloud_rollups_v3_p%s USING GIN (blind_tokens);',
            p, p
        );
        EXECUTE format(
            'CREATE INDEX IF NOT EXISTS idx_cr_v3_p%s_hnsw_fp16 ON cloud_rollups_v3_p%s USING hnsw (embedding halfvec_cosine_ops) WITH (m = 16, ef_construction = 64) WHERE embedding IS NOT NULL;',
            p, p
        );
        EXECUTE format(
            'CREATE INDEX IF NOT EXISTS idx_cr_v3_p%s_hnsw_bin ON cloud_rollups_v3_p%s USING hnsw (embedding_bin bit_hamming_ops) WITH (m = 16, ef_construction = 64) WHERE embedding_bin IS NOT NULL;',
            p, p
        );
    END LOOP;
END $$;

ALTER TABLE cloud_rollups_v3 ENABLE ROW LEVEL SECURITY;
ALTER TABLE cloud_rollups_v3 FORCE ROW LEVEL SECURITY;

DROP POLICY IF EXISTS "Tenant strict isolation on cloud_rollups_v3" ON cloud_rollups_v3;
CREATE POLICY "Tenant strict isolation on cloud_rollups_v3"
ON cloud_rollups_v3 FOR ALL TO authenticated
USING (auth.uid() = user_id) WITH CHECK (auth.uid() = user_id);

DROP POLICY IF EXISTS "Service role full access on cloud_rollups_v3" ON cloud_rollups_v3;
CREATE POLICY "Service role full access on cloud_rollups_v3"
ON cloud_rollups_v3 FOR ALL TO service_role
USING (true) WITH CHECK (true);

-- 2. Age-Tiering Lifecycle Job (run monthly via pg_cron)
-- Demotes vectors older than 365 days from FP16 `halfvec(384)` (768B) to 1-bit `bit(384)` (48B)
-- cutting long-term vector memory footprint by 16x while preserving Hamming semantic recall.
CREATE OR REPLACE FUNCTION compact_cold_rollup_vectors(cutoff_days INT DEFAULT 365)
RETURNS BIGINT
LANGUAGE plpgsql
SECURITY DEFINER
AS $$
DECLARE
    compacted_count BIGINT;
BEGIN
    UPDATE cloud_rollups_v3
    SET
        embedding_bin = binary_quantize(embedding)::bit(384),
        embedding = NULL,
        tier = 'cold'
    WHERE tier <> 'cold'
      AND embedding IS NOT NULL
      AND window_end < NOW() - make_interval(days => cutoff_days);

    GET DIAGNOSTICS compacted_count = ROW_COUNT;
    RETURN compacted_count;
END;
$$;

-- 3. Partition-Pruned, Iterative-HNSW Zero-Hallucination RPC
CREATE OR REPLACE FUNCTION query_cloud_memory_v3(
    query_embedding halfvec(384) DEFAULT NULL,
    query_blind_tokens text[] DEFAULT NULL,
    filter_project text DEFAULT NULL,
    filter_start_ts timestamptz DEFAULT NULL,
    filter_end_ts timestamptz DEFAULT NULL,
    match_limit int DEFAULT 5,
    filter_user_id UUID DEFAULT NULL
)
RETURNS TABLE (
    id TEXT,
    project_slug TEXT,
    window_start TIMESTAMPTZ,
    window_end TIMESTAMPTZ,
    title TEXT,
    summary_md TEXT,
    anchors JSONB,
    apps JSONB,
    matched_token_count int,
    similarity float
)
LANGUAGE plpgsql
SECURITY INVOKER
AS $$
DECLARE
    effective_uid UUID := COALESCE(auth.uid(), filter_user_id);
    has_tokens BOOLEAN := (query_blind_tokens IS NOT NULL AND array_length(query_blind_tokens, 1) > 0);
    has_vec BOOLEAN := (query_embedding IS NOT NULL);
BEGIN
    IF effective_uid IS NULL THEN
        RAISE EXCEPTION 'Tenant user_id is required for partitioned retrieval';
    END IF;

    -- Enable pgvector 0.8+ iterative HNSW scan so tenant-filtered ANN never returns empty prematurely
    PERFORM set_config('hnsw.iterative_scan', 'relaxed_order', true);

    RETURN QUERY
    SELECT
        cr.id,
        cr.project_slug,
        cr.window_start,
        cr.window_end,
        cr.title,
        cr.summary_md,
        cr.anchors,
        cr.apps,
        CASE
            WHEN has_tokens THEN (
                SELECT COUNT(*)::int FROM unnest(cr.blind_tokens) bt WHERE bt = ANY(query_blind_tokens)
            )
            ELSE 0
        END AS matched_token_count,
        (
            CASE
                WHEN has_vec AND cr.embedding IS NOT NULL THEN 1.0 - (cr.embedding <=> query_embedding)
                WHEN has_vec AND cr.embedding_bin IS NOT NULL THEN 1.0 - ((cr.embedding_bin <~> binary_quantize(query_embedding)::bit(384))::float / 384.0)
                ELSE 0.0
            END
        )::float AS similarity
    FROM cloud_rollups_v3 cr
    WHERE cr.user_id = effective_uid
      AND (filter_project IS NULL OR lower(cr.project_slug) = lower(filter_project))
      AND (filter_start_ts IS NULL OR cr.window_end >= filter_start_ts)
      AND (filter_end_ts IS NULL OR cr.window_start <= filter_end_ts)
      AND (
          (NOT has_tokens AND NOT has_vec)
          OR (has_tokens AND cr.blind_tokens && query_blind_tokens)
          OR (has_vec AND cr.embedding IS NOT NULL AND (1.0 - (cr.embedding <=> query_embedding)) >= 0.58)
          OR (has_vec AND cr.embedding_bin IS NOT NULL AND (1.0 - ((cr.embedding_bin <~> binary_quantize(query_embedding)::bit(384))::float / 384.0)) >= 0.68)
      )
    ORDER BY matched_token_count DESC, similarity DESC, cr.window_start DESC
    LIMIT LEAST(GREATEST(match_limit, 1), 50);
END;
$$;
