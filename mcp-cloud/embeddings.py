#!/usr/bin/env python3
"""Pure-Python 384-dim Semantic Embedding & Privacy-Preserving Orthogonal Rotation Engine.

Bit-compatible with `src-tauri/src/database/vectors.rs` (`tf-rust-v1`):
- Zero pip dependencies (pure stdlib: hashlib, math, struct, re)
- Deterministic 384-dim L2-normalized vectors combining word projection,
  char 3/4-grams, and developer-domain semantic concept clusters
- INT8 scalar quantization (384 bytes) + 1-bit binary sign quantization (48 bytes)
- Client-key Orthogonal Walsh-Hadamard Rotation: preserves cosine inner product
  <R_u x, R_u y> == <x, y> to <1e-5 while preventing plaintext embedding inversion
  in Supabase pgvector HNSW!
"""
from __future__ import annotations

import hashlib
import math
import re
import struct
from typing import List, Optional, Sequence, Tuple

EMBEDDING_DIMS = 384
MODEL_ID_RUST_V1 = "tf-rust-v1"

SEMANTIC_CLUSTERS: List[Tuple[str, Tuple[str, ...]]] = [
    (
        "concept_memory_oom",
        (
            "oom", "memory", "ram", "heap", "leak", "allocation", "alloc", "crash",
            "gc", "outofmemory", "rss", "swap", "buffer", "overflow", "segfault",
        ),
    ),
    (
        "concept_auth_jwt",
        (
            "auth", "oauth", "jwt", "token", "login", "signin", "session", "refresh",
            "expired", "expiration", "bearer", "cookie", "sso", "rls", "unauthorized",
            "401", "403", "credential", "password", "identity",
        ),
    ),
    (
        "concept_database_sql",
        (
            "sqlite", "postgres", "postgresql", "supabase", "sql", "database", "db",
            "query", "index", "btree", "fts5", "bm25", "migration", "schema", "wal",
            "lock", "busy", "contention", "transaction", "pool", "pgvector", "hnsw",
        ),
    ),
    (
        "concept_network_tls",
        (
            "tls", "ssl", "https", "cert", "certificate", "handshake", "webhook",
            "http", "rest", "api", "endpoint", "timeout", "socket", "proxy", "cors",
            "dns", "ingress", "502", "503", "504",
        ),
    ),
    (
        "concept_build_linker",
        (
            "build", "compile", "compiler", "linker", "link", "pdb", "cargo", "rustc",
            "msvc", "cmake", "vite", "tsc", "webpack", "bundle", "binary", "artifact",
            "lnk1318", "ci", "pipeline",
        ),
    ),
    (
        "concept_ui_frontend",
        (
            "ui", "css", "tailwind", "react", "component", "button", "sidebar", "modal",
            "layout", "padding", "margin", "dark", "theme", "font", "frontend", "dom",
            "render", "animation", "keyboard", "focus",
        ),
    ),
    (
        "concept_capture_ocr",
        (
            "ocr", "screen", "window", "capture", "screenshot", "bitmap", "uia",
            "accessibility", "hyprland", "wayland", "x11", "xprop", "grim", "tesseract",
            "winrt", "stretchblt", "halftone", "downscale", "ultrawide", "clipboard",
        ),
    ),
    (
        "concept_cache_queue",
        (
            "redis", "cache", "queue", "pubsub", "kafka", "stream", "batch",
            "backoff", "retry", "throttle", "rate", "burst", "ingestion", "exhaustion",
        ),
    ),
    (
        "concept_billing_payment",
        (
            "stripe", "billing", "payment", "invoice", "subscription", "renewal",
            "checkout", "plan", "price", "charge", "hmac", "signature", "webhook",
        ),
    ),
    (
        "concept_crypto_e2ee",
        (
            "encrypt", "encryption", "decrypt", "e2ee", "fernet", "aes", "hmac",
            "sha256", "cipher", "ciphertext", "blind", "secret", "key", "privacy",
            "redact", "pii", "zero-knowledge",
        ),
    ),
    (
        "concept_search_rag",
        (
            "search", "retrieval", "rag", "graphrag", "vector", "embedding", "cosine",
            "semantic", "lexical", "rrf", "rerank", "hallucination", "abstain",
            "citation", "mcp", "agent", "memory", "rollup",
        ),
    ),
    (
        "concept_deploy_infra",
        (
            "docker", "container", "kubernetes", "k8s", "render.com", "cloud", "deploy",
            "deployment", "server", "hosting", "terraform", "helm", "shard",
            "partition", "replica",
        ),
    ),
]

VEC_STOPWORDS = {
    "a", "an", "the", "in", "on", "at", "to", "for", "of", "and", "or", "is", "was",
    "with", "by", "that", "this", "it", "from", "as", "be", "how", "what", "why", "where",
    "when", "who", "which", "did", "do", "does", "we", "i", "you", "my", "our", "me", "us",
    "have", "has", "had", "were", "been", "about", "into", "over", "after", "before",
    "are", "can", "could", "would", "should", "will", "just", "very", "also",
}

_MASK64 = (1 << 64) - 1


def fnv1a_64(data: bytes) -> int:
    h = 0xCBF29CE484222325
    for b in data:
        h ^= b
        h = (h * 0x100000001B3) & _MASK64
    return h


def _project_feature(vec: List[float], feature: str, weight: float) -> None:
    h1 = fnv1a_64(feature.encode("utf-8"))
    h2 = fnv1a_64(struct.pack("<Q", h1))

    idx1 = h1 % EMBEDDING_DIMS
    sign1 = 1.0 if (h1 >> 63) == 0 else -1.0
    vec[idx1] += sign1 * weight

    idx2 = h2 % EMBEDDING_DIMS
    sign2 = 1.0 if (h2 >> 63) == 0 else -1.0
    vec[idx2] += sign2 * (weight * 0.7)


def embed_text_local(text: str) -> List[float]:
    """Produce a deterministic 384-dim L2-normalized semantic vector matching Rust `tf-rust-v1`."""
    vec = [0.0] * EMBEDDING_DIMS
    lower = (text or "").lower()

    unique_words: set[str] = set()
    active_concepts: set[str] = set()

    for raw_word in re.split(r"[^a-z0-9_\-./]+", lower):
        word = re.sub(r"^[^a-z0-9]+|[^a-z0-9]+$", "", raw_word)
        if len(word) <= 1 or word in VEC_STOPWORDS:
            continue

        sub_tokens = [word]
        for sub in re.split(r"[_\-./]+", word):
            if len(sub) >= 2 and sub not in VEC_STOPWORDS and sub != word:
                sub_tokens.append(sub)

        for tok in sub_tokens:
            if tok not in unique_words:
                unique_words.add(tok)
                _project_feature(vec, f"w:{tok}", 1.8)

                if len(tok) >= 4:
                    for i in range(len(tok) - 2):
                        _project_feature(vec, f"g3:{tok[i:i+3]}", 0.35)
                if len(tok) >= 5:
                    for i in range(len(tok) - 3):
                        _project_feature(vec, f"g4:{tok[i:i+4]}", 0.45)

                for concept_name, members in SEMANTIC_CLUSTERS:
                    for m in members:
                        if m == tok or (len(tok) >= 5 and len(m) >= 5 and (tok.startswith(m) or m.startswith(tok))):
                            active_concepts.add(concept_name)
                            break

    for concept in sorted(active_concepts):
        for slot in range(8):
            _project_feature(vec, f"c{slot}:{concept}", 3.6)

    norm_sq = sum(v * v for v in vec)
    if norm_sq > 1e-12:
        inv = 1.0 / math.sqrt(norm_sq)
        vec = [v * inv for v in vec]
    return vec


def quantize_embedding(vec: Sequence[float]) -> Tuple[bytes, bytes, float]:
    max_abs = max((abs(v) for v in vec), default=0.0)
    if max_abs < 1e-6:
        max_abs = 1e-6
    scale = max_abs / 127.0

    i8_vals = bytearray(len(vec))
    bin_vals = bytearray((len(vec) + 7) // 8)
    for idx, v in enumerate(vec):
        q = max(-127, min(127, int(round(v / scale))))
        i8_vals[idx] = q & 0xFF
        if v >= 0.0:
            bin_vals[idx // 8] |= 1 << (idx % 8)

    return bytes(i8_vals), bytes(bin_vals), scale


def binary_hamming_similarity(a: bytes, b: bytes) -> float:
    if len(a) != len(b) or not a:
        return 0.0
    total_bits = len(a) * 8
    diff = sum((x ^ y).bit_count() for x, y in zip(a, b))
    return 1.0 - (diff / total_bits)


def int8_cosine_similarity(a: bytes, b: bytes) -> float:
    if len(a) != len(b) or not a:
        return 0.0
    dot = 0
    na = 0
    nb = 0
    for x, y in zip(a, b):
        xi = x - 256 if x >= 128 else x
        yi = y - 256 if y >= 128 else y
        dot += xi * yi
        na += xi * xi
        nb += yi * yi
    if na == 0 or nb == 0:
        return 0.0
    return dot / (math.sqrt(na) * math.sqrt(nb))


def rotate_embedding_orthogonal(vec: Sequence[float], vault_key: bytes) -> List[float]:
    """Client-Key Orthogonal Rotation (bit-compatible with Rust `vectors::rotate_embedding_orthogonal`).

    Preserves cosine inner product `<R_u x, R_u y> == <x, y>` while hiding plaintext direction
    from cloud database operators without `vault_key`.
    """
    if len(vec) != EMBEDDING_DIMS:
        return list(vec)

    signs = [1.0] * EMBEDDING_DIMS
    for block in range(12):
        digest = hashlib.sha256(b"tf-ortho-sign:" + vault_key + struct.pack("<I", block)).digest()
        for bit_i in range(32):
            byte = digest[bit_i // 8]
            bit = (byte >> (bit_i % 8)) & 1
            signs[block * 32 + bit_i] = 1.0 if bit == 1 else -1.0

    perm = list(range(EMBEDDING_DIMS))
    seed_bytes = hashlib.sha256(b"tf-ortho-perm:" + vault_key).digest()
    rng_state = struct.unpack("<Q", seed_bytes[:8])[0]
    for i in range(EMBEDDING_DIMS - 1, 0, -1):
        rng_state ^= (rng_state >> 12) & _MASK64
        rng_state ^= (rng_state << 25) & _MASK64
        rng_state ^= (rng_state >> 27) & _MASK64
        r = (rng_state * 0x2545F4914F6CDD1D) & _MASK64
        j = r % (i + 1)
        perm[i], perm[j] = perm[j], perm[i]

    out = [vec[perm[i]] * signs[i] for i in range(EMBEDDING_DIMS)]

    # Blockwise normalized Walsh-Hadamard Transform (6 blocks of 64)
    inv_sqrt_64 = 1.0 / 8.0
    for block in range(6):
        base = block * 64
        h = 1
        while h < 64:
            for i in range(0, 64, h * 2):
                for j in range(i, i + h):
                    x = out[base + j]
                    y = out[base + j + h]
                    out[base + j] = x + y
                    out[base + j + h] = x - y
            h *= 2
        for k in range(base, base + 64):
            out[k] *= inv_sqrt_64

    return out
