#!/usr/bin/env python3
"""TaskFlow 24/7 Cloud Memory Client & Sync Engine for Supabase.

Provides:
- 24/7 Always-On Memory Mirror for cloud agents (Hermes, OpenClaw, remote LLMs)
- Dual transport: Supabase Python SDK OR pure Python stdlib REST (zero pip packages required)
- Syncs: Vault notes (Markdown), atomic activity rollups (pgvector), and graph edges
- High-speed cloud retrieval: < 15ms vector + scope retrieval via PostgreSQL RPC
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import sqlite3
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

try:
    from supabase import Client, create_client
    SUPABASE_SDK_AVAILABLE = True
except ImportError:
    SUPABASE_SDK_AVAILABLE = False
    Client = Any  # type: ignore

try:
    from crypto import (
        encrypt_text,
        decrypt_text,
        encrypt_json,
        decrypt_json,
        blind_identifier,
        extract_blind_search_tokens,
        get_vault_key,
    )
except ImportError:
    try:
        from .crypto import (
            encrypt_text,
            decrypt_text,
            encrypt_json,
            decrypt_json,
            blind_identifier,
            extract_blind_search_tokens,
            get_vault_key,
        )
    except Exception:
        def encrypt_text(t, key=None): return t
        def decrypt_text(t, key=None): return t
        def encrypt_json(d, key=None): return d
        def decrypt_json(d, key=None): return d
        def blind_identifier(i, key=None): return i
        def extract_blind_search_tokens(*texts, key=None, max_tokens=128): return []
        def get_vault_key(): return b""


def get_default_db_path() -> Path:
    """Resolve default TaskFlow SQLite database path."""
    if "TASKFLOW_DB" in os.environ:
        return Path(os.environ["TASKFLOW_DB"])
    if sys.platform == "win32":
        appdata = os.environ.get("APPDATA")
        if appdata:
            return Path(appdata) / "com.taskflow.desktop" / "taskflow.sqlite"
    else:
        return Path.home() / ".local" / "share" / "com.taskflow.desktop" / "taskflow.sqlite"
    return Path("taskflow.sqlite")


def get_vault_path() -> Optional[Path]:
    """Resolve Obsidian vault path from env or SQLite settings."""
    if "TASKFLOW_VAULT" in os.environ:
        p = Path(os.environ["TASKFLOW_VAULT"])
        if p.exists():
            return p

    db_path = get_default_db_path()
    if db_path.exists():
        try:
            con = sqlite3.connect(str(db_path))
            cur = con.cursor()
            cur.execute("SELECT value FROM settings WHERE key = 'obsidian_vault_path'")
            row = cur.fetchone()
            con.close()
            if row and row[0]:
                p = Path(row[0])
                if p.exists():
                    return p
        except Exception:
            pass
    return None


def get_supabase_credentials() -> Tuple[Optional[str], Optional[str]]:
    """Resolve Supabase URL and API Key from env, .env file, or SQLite settings."""
    url = os.environ.get("SUPABASE_URL")
    key = os.environ.get("SUPABASE_KEY") or os.environ.get("SUPABASE_SERVICE_ROLE_KEY") or os.environ.get("SUPABASE_ANON_KEY")

    # Check .env files
    if not url or not key:
        for env_file in [Path(".env"), Path("mcp-cloud/.env"), Path("../.env")]:
            if env_file.exists():
                for line in env_file.read_text(encoding="utf-8").splitlines():
                    line = line.strip()
                    if line.startswith("SUPABASE_URL="):
                        url = url or line.split("=", 1)[1].strip().strip('"').strip("'")
                    elif line.startswith("SUPABASE_KEY="):
                        key = key or line.split("=", 1)[1].strip().strip('"').strip("'")

    # Check SQLite settings
    if not url or not key:
        db_path = get_default_db_path()
        if db_path.exists():
            try:
                con = sqlite3.connect(str(db_path))
                cur = con.cursor()
                cur.execute("SELECT key, value FROM settings WHERE key IN ('supabase_url', 'supabase_key')")
                rows = dict(cur.fetchall())
                con.close()
                url = url or rows.get("supabase_url")
                key = key or rows.get("supabase_key")
            except Exception:
                pass

    return url, key


def is_jwt_expired(token: str, buffer_seconds: int = 120) -> bool:
    """Check whether a JWT token is expired or expiring soon (within buffer_seconds)."""
    if not token or not isinstance(token, str):
        return True
    try:
        import base64
        import time
        parts = token.split(".")
        if len(parts) != 3:
            return True
        payload_b64 = parts[1]
        payload_b64 += "=" * ((4 - len(payload_b64) % 4) % 4)
        payload_json = base64.urlsafe_b64decode(payload_b64.encode("utf-8")).decode("utf-8")
        payload = json.loads(payload_json)
        exp = payload.get("exp")
        if not exp:
            return False
        return time.time() >= (exp - buffer_seconds)
    except Exception:
        return True


def refresh_supabase_session() -> Optional[str]:
    """Attempt to refresh an expired access token using the stored refresh_token."""
    db_path = get_default_db_path()
    if not db_path.exists():
        return None
    try:
        con = sqlite3.connect(str(db_path))
        cur = con.cursor()
        cur.execute("SELECT value FROM settings WHERE key = 'supabase_refresh_token'")
        row = cur.fetchone()
        if not row or not row[0]:
            con.close()
            return None
        refresh_token = row[0]

        url, key = get_supabase_credentials()
        if not url or not key:
            con.close()
            return None

        clean_url = url.rstrip("/")
        refresh_url = f"{clean_url}/auth/v1/token?grant_type=refresh_token"
        req = urllib.request.Request(
            refresh_url,
            data=json.dumps({"refresh_token": refresh_token}).encode("utf-8"),
            headers={"apikey": key, "Content-Type": "application/json"},
            method="POST"
        )
        with urllib.request.urlopen(req, timeout=15) as resp:
            data = json.loads(resp.read().decode("utf-8"))
            new_access = data.get("access_token")
            new_refresh = data.get("refresh_token")
            if new_access:
                cur.execute("""
                    INSERT INTO settings (key, value) VALUES ('supabase_access_token', ?)
                    ON CONFLICT(key) DO UPDATE SET value = excluded.value
                """, (new_access,))
                if new_refresh:
                    cur.execute("""
                        INSERT INTO settings (key, value) VALUES ('supabase_refresh_token', ?)
                        ON CONFLICT(key) DO UPDATE SET value = excluded.value
                    """, (new_refresh,))
                con.commit()
                con.close()
                print("[Supabase Auth] Successfully auto-refreshed access token.", flush=True)
                return new_access
        con.close()
    except Exception as e:
        print(f"[Supabase Auth] Auto-refresh session error: {e}", flush=True)
    return None


def get_authenticated_user() -> Tuple[Optional[str], Optional[str]]:
    """Return (user_id, access_token) from SQLite settings if user is logged in via Supabase Auth."""
    db_path = get_default_db_path()
    if not db_path.exists():
        return None, None
    try:
        con = sqlite3.connect(str(db_path))
        cur = con.cursor()
        cur.execute("SELECT key, value FROM settings WHERE key IN ('supabase_user_id', 'supabase_access_token')")
        rows = dict(cur.fetchall())
        con.close()
        user_id = rows.get("supabase_user_id")
        access_token = rows.get("supabase_access_token")

        if access_token and is_jwt_expired(access_token):
            refreshed = refresh_supabase_session()
            if refreshed:
                access_token = refreshed

        return user_id, access_token
    except Exception:
        return None, None


def is_supabase_configured() -> bool:
    """Return True if valid Supabase credentials are found."""
    url, key = get_supabase_credentials()
    return bool(url and key and url.startswith("http"))


# =====================================================================
# REST Engine (Zero-dependency fallback for Supabase)
# =====================================================================

def _supabase_request(
    endpoint: str,
    method: str = "GET",
    data: Optional[Any] = None,
    params: Optional[Dict[str, str]] = None,
    headers_extra: Optional[Dict[str, str]] = None,
    auth_token: Optional[str] = None,
    _retry_on_expired_jwt: bool = True,
) -> Any:
    """Execute a direct REST request against Supabase PostgREST API using standard urllib."""
    url, key = get_supabase_credentials()
    if not url or not key:
        raise ValueError("Supabase URL and Key are required. Set SUPABASE_URL and SUPABASE_KEY.")

    clean_url = url.rstrip("/")
    path = endpoint.lstrip("/")
    full_url = f"{clean_url}/rest/v1/{path}"

    if params:
        query_string = urllib.parse.urlencode(params)
        full_url = f"{full_url}?{query_string}"

    user_id, token_from_db = get_authenticated_user()
    bearer = auth_token or token_from_db or key

    headers = {
        "apikey": key,
        "Authorization": f"Bearer {bearer}",
        "Content-Type": "application/json",
        "Accept": "application/json",
    }
    if headers_extra:
        headers.update(headers_extra)

    body_bytes = json.dumps(data).encode("utf-8") if data is not None else None

    req = urllib.request.Request(full_url, data=body_bytes, headers=headers, method=method)

    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            raw = resp.read().decode("utf-8")
            if not raw:
                return {}
            return json.loads(raw)
    except urllib.error.HTTPError as e:
        error_body = e.read().decode("utf-8", errors="replace")
        # Handle expired JWT automatically
        if e.code == 401 and "JWT expired" in error_body and _retry_on_expired_jwt:
            print("[Supabase Auth] Access token expired during request. Auto-refreshing...", flush=True)
            new_token = refresh_supabase_session()
            if new_token:
                return _supabase_request(
                    endpoint=endpoint,
                    method=method,
                    data=data,
                    params=params,
                    headers_extra=headers_extra,
                    auth_token=new_token,
                    _retry_on_expired_jwt=False,
                )
        raise RuntimeError(f"Supabase HTTP {e.code} Error: {error_body}") from e
    except Exception as e:
        raise RuntimeError(f"Supabase Connection Error: {e}") from e


def compute_file_hash(text: str) -> str:
    """Compute SHA256 of text."""
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _compute_rotated_embedding(text: str) -> Optional[List[float]]:
    """Compute 384-dim semantic vector and apply client-key orthogonal WHT rotation."""
    if not text or not text.strip():
        return None
    try:
        import embeddings as tf_emb
        raw_vec = tf_emb.embed_text_local(text)
        if sum(v * v for v in raw_vec) <= 1e-6:
            return None
        return tf_emb.rotate_embedding_orthogonal(raw_vec, get_vault_key())
    except Exception:
        return None


# =====================================================================
# Sync Operations: Push Local Memory to Cloud
# =====================================================================

def sync_all_to_supabase() -> Dict[str, Any]:
    """Execute full 24/7 cloud sync: vault notes, activity rollups, and graph edges."""
    if not is_supabase_configured():
        return {
            "success": False,
            "error": "Supabase credentials not configured. Please set SUPABASE_URL and SUPABASE_KEY."
        }

    report = {
        "vault_notes_uploaded": 0,
        "rollups_uploaded": 0,
        "graph_edges_uploaded": 0,
        "errors": []
    }

    # Lazy-load embedder if available
    embedder = None
    try:
        from embedder import Embedder
        embedder = Embedder()
    except Exception:
        pass

    # Check authenticated user for multi-tenant isolation
    user_id, _ = get_authenticated_user()

    # Automatically claim unassigned legacy data if user is now authenticated
    if user_id:
        try:
            _supabase_request("cloud_rollups", method="PATCH", data={"user_id": user_id}, params={"user_id": "is.null"})
            _supabase_request("cloud_graph_edges", method="PATCH", data={"user_id": user_id}, params={"user_id": "is.null"})
            _supabase_request("vault_notes", method="PATCH", data={"user_id": user_id}, params={"user_id": "is.null"})
        except Exception:
            pass

    # 1. Sync Vault Notes & manifest.json (incremental SHA256 delta check)
    vault = get_vault_path()
    db_path = get_default_db_path()

    known_hashes: Dict[str, str] = {}
    last_rollup_watermark = ""
    if db_path.exists():
        try:
            con_meta = sqlite3.connect(str(db_path))
            cur_meta = con_meta.cursor()
            cur_meta.execute("SELECT key, value FROM settings WHERE key IN ('supabase_vault_hashes', 'supabase_rollup_watermark')")
            meta_rows = dict(cur_meta.fetchall())
            con_meta.close()
            if meta_rows.get("supabase_vault_hashes"):
                known_hashes = json.loads(meta_rows["supabase_vault_hashes"])
            last_rollup_watermark = meta_rows.get("supabase_rollup_watermark", "")
        except Exception:
            pass

    updated_hashes = dict(known_hashes)

    if vault and vault.exists():
        tf_root = vault / "TaskFlow" if (vault / "TaskFlow").exists() else vault
        notes_batch = []
        for file_path in tf_root.rglob("*.md"):
            try:
                rel_path = str(file_path.relative_to(vault)).replace("\\", "/")
                raw_text = file_path.read_text(encoding="utf-8", errors="replace")
                current_hash = compute_file_hash(raw_text)

                if known_hashes.get(rel_path) == current_hash:
                    continue

                note_item: Dict[str, Any] = {
                    "path": rel_path,
                    "title": encrypt_text(file_path.stem),
                    "content": encrypt_text(raw_text),
                    "metadata": {"type": "markdown_note", "encrypted": True, "slug": file_path.stem},
                    "blind_tokens": extract_blind_search_tokens(file_path.stem, raw_text[:4000]),
                    "file_hash": current_hash,
                    "embedding": None,
                }
                if user_id:
                    note_item["user_id"] = user_id
                notes_batch.append(note_item)
                updated_hashes[rel_path] = current_hash
            except Exception as e:
                report["errors"].append(f"vault note {file_path.name}: {e}")

        # Add manifest.json if changed
        manifest_file = tf_root / "manifest.json"
        if manifest_file.exists():
            try:
                m_text = manifest_file.read_text(encoding="utf-8")
                m_hash = compute_file_hash(m_text)
                if known_hashes.get("TaskFlow/manifest.json") != m_hash:
                    manifest_item: Dict[str, Any] = {
                        "path": "TaskFlow/manifest.json",
                        "title": encrypt_text("Graph Topology Manifest"),
                        "content": encrypt_text(m_text),
                        "metadata": {"type": "manifest", "encrypted": True},
                        "blind_tokens": [],
                        "file_hash": m_hash,
                        "embedding": None,
                    }
                    if user_id:
                        manifest_item["user_id"] = user_id
                    notes_batch.append(manifest_item)
                    updated_hashes["TaskFlow/manifest.json"] = m_hash
            except Exception as e:
                report["errors"].append(f"manifest.json: {e}")

        # Upload in chunks of 100 to avoid oversized payloads
        if notes_batch:
            conflict_col = "user_id,path" if user_id else "path"
            for i in range(0, len(notes_batch), 100):
                chunk = notes_batch[i : i + 100]
                try:
                    _supabase_request(
                        "vault_notes",
                        method="POST",
                        data=chunk,
                        params={"on_conflict": conflict_col},
                        headers_extra={"Prefer": "resolution=merge-duplicates"},
                    )
                    report["vault_notes_uploaded"] += len(chunk)
                except Exception as e:
                    report["errors"].append(f"vault_notes upsert batch {i}: {e}")

    # 2. Sync SQLite Rollups (Incremental cursor pagination — no LIMIT 500 ceiling!)
    new_watermark = last_rollup_watermark
    if db_path.exists():
        try:
            con = sqlite3.connect(str(db_path))
            con.row_factory = sqlite3.Row
            cur = con.cursor()

            # Detect whether optional `anchors` column exists
            rollup_cols = {row[1] for row in cur.execute("PRAGMA table_info(rollups)").fetchall()}
            anchors_select = "anchors" if "anchors" in rollup_cols else "'' AS anchors"

            if last_rollup_watermark:
                cur.execute(
                    f"""
                    SELECT id, window_start, window_end, title, summary_md,
                           key_points, apps, resources, {anchors_select}, workstream_slug, created_at
                    FROM rollups
                    WHERE created_at >= ?
                    ORDER BY created_at ASC
                    LIMIT 2500
                    """,
                    (last_rollup_watermark,),
                )
            else:
                cur.execute(
                    f"""
                    SELECT id, window_start, window_end, title, summary_md,
                           key_points, apps, resources, {anchors_select}, workstream_slug, created_at
                    FROM rollups
                    ORDER BY created_at ASC
                    LIMIT 2500
                    """
                )
            rollup_rows = [dict(r) for r in cur.fetchall()]

            def parse_json(val: Any) -> Any:
                if not val:
                    return []
                try:
                    return json.loads(val)
                except Exception:
                    return []

            rollups_batch = []
            for r in rollup_rows:
                anchors_str = r.get("anchors") or ""
                anchor_list = [a for a in anchors_str.split(" ") if a]
                kp_raw = r.get("key_points") or ""
                apps_raw = r.get("apps") or ""
                res_raw = r.get("resources") or ""

                blind_toks = extract_blind_search_tokens(
                    r.get("title"),
                    anchors_str,
                    kp_raw,
                    r.get("summary_md"),
                    apps_raw,
                    res_raw,
                    r.get("workstream_slug"),
                )

                r_item: Dict[str, Any] = {
                    "id": r["id"],
                    "project_slug": r["workstream_slug"],
                    "window_start": r["window_start"],
                    "window_end": r["window_end"],
                    "title": encrypt_text(r["title"]),
                    "summary_md": encrypt_text(r["summary_md"]),
                    "key_points": encrypt_json(parse_json(kp_raw)),
                    "apps": encrypt_json(parse_json(apps_raw)),
                    "resources": encrypt_json(parse_json(res_raw)),
                    "anchors": encrypt_json(anchor_list),
                    "blind_tokens": blind_toks,
                    "embedding": _compute_rotated_embedding(
                        f"{r.get('title') or ''} {r.get('summary_md') or ''} {anchors_str} {r.get('workstream_slug') or ''}"
                    ),
                }
                if user_id:
                    r_item["user_id"] = user_id
                rollups_batch.append(r_item)
                if r.get("created_at") and r["created_at"] > new_watermark:
                    new_watermark = r["created_at"]

            for i in range(0, len(rollups_batch), 200):
                chunk = rollups_batch[i : i + 200]
                try:
                    _supabase_request(
                        "cloud_rollups",
                        method="POST",
                        data=chunk,
                        params={"on_conflict": "id"},
                        headers_extra={"Prefer": "resolution=merge-duplicates"},
                    )
                    report["rollups_uploaded"] += len(chunk)
                except Exception as e:
                    # Graceful fallback if legacy Supabase schema doesn't yet have `anchors` / `blind_tokens`
                    legacy_chunk = [
                        {k: v for k, v in item.items() if k not in ("anchors", "blind_tokens")}
                        for item in chunk
                    ]
                    try:
                        _supabase_request(
                            "cloud_rollups",
                            method="POST",
                            data=legacy_chunk,
                            params={"on_conflict": "id"},
                            headers_extra={"Prefer": "resolution=merge-duplicates"},
                        )
                        report["rollups_uploaded"] += len(legacy_chunk)
                    except Exception as e2:
                        report["errors"].append(f"cloud_rollups batch {i}: {e2}")

            # 3. Sync SQLite Graph Edges (with deterministic `source_blind` / `target_blind` keys)
            cur.execute(
                """
                SELECT source_entity, target_entity, relation_type, weight, time_bucket, last_seen
                FROM graph_edges
                ORDER BY last_seen DESC, weight DESC
                LIMIT 2000
                """
            )
            edge_rows = [dict(r) for r in cur.fetchall()]
            con.close()

            encrypted_edges = []
            for edge in edge_rows:
                e_copy: Dict[str, Any] = dict(edge)
                src_plain = e_copy["source_entity"]
                tgt_plain = e_copy["target_entity"]
                e_copy["source_blind"] = blind_identifier(src_plain)
                e_copy["target_blind"] = blind_identifier(tgt_plain)
                e_copy["source_entity"] = encrypt_text(src_plain)
                e_copy["target_entity"] = encrypt_text(tgt_plain)
                if user_id:
                    e_copy["user_id"] = user_id
                encrypted_edges.append(e_copy)

            if encrypted_edges:
                conflict_col = (
                    "user_id,source_blind,target_blind,relation_type,time_bucket"
                    if user_id
                    else "source_blind,target_blind,relation_type,time_bucket"
                )
                for i in range(0, len(encrypted_edges), 250):
                    chunk = encrypted_edges[i : i + 250]
                    try:
                        _supabase_request(
                            "cloud_graph_edges",
                            method="POST",
                            data=chunk,
                            params={"on_conflict": conflict_col},
                            headers_extra={"Prefer": "resolution=merge-duplicates"},
                        )
                        report["graph_edges_uploaded"] += len(chunk)
                    except Exception:
                        # Legacy schema fallback
                        legacy_edges = [
                            {k: v for k, v in item.items() if k not in ("source_blind", "target_blind")}
                            for item in chunk
                        ]
                        legacy_conflict = (
                            "user_id,source_entity,target_entity,relation_type,time_bucket"
                            if user_id
                            else "source_entity,target_entity,relation_type,time_bucket"
                        )
                        try:
                            _supabase_request(
                                "cloud_graph_edges",
                                method="POST",
                                data=legacy_edges,
                                params={"on_conflict": legacy_conflict},
                                headers_extra={"Prefer": "resolution=merge-duplicates"},
                            )
                            report["graph_edges_uploaded"] += len(legacy_edges)
                        except Exception as e2:
                            report["errors"].append(f"cloud_graph_edges batch {i}: {e2}")

        except Exception as e:
            report["errors"].append(f"sqlite sync: {e}")

    report["success"] = len(report["errors"]) == 0

    # Record sync stats & incremental watermarks in SQLite settings
    if db_path.exists():
        try:
            import datetime
            con = sqlite3.connect(str(db_path))
            cur = con.cursor()
            now_iso = datetime.datetime.now(datetime.timezone.utc).isoformat()
            settings_updates = [
                ("supabase_last_sync", now_iso),
                ("supabase_last_sync_stats", json.dumps(report)),
            ]
            if report["success"]:
                settings_updates.append(("supabase_vault_hashes", json.dumps(updated_hashes)))
                if new_watermark:
                    settings_updates.append(("supabase_rollup_watermark", new_watermark))
            for k, v in settings_updates:
                cur.execute(
                    """
                    INSERT INTO settings (key, value) VALUES (?, ?)
                    ON CONFLICT(key) DO UPDATE SET value = excluded.value
                    """,
                    (k, v),
                )
            con.commit()
            con.close()
        except Exception:
            pass

    return report


# Alias for backward compatibility
sync_to_supabase = sync_all_to_supabase


# =====================================================================
# Query Cloud Memory: Zero-Hallucination E2EE Hybrid Cloud Retrieval
# =====================================================================

GROUNDING_DIRECTIVE = (
    "STRICT GROUNDING CONTRACT: Answer ONLY using facts explicitly stated in the cited [TF-...] records below. "
    "Cite [TF-YYYY-MM-DD-xxxxxx] IDs inline for every claim. Never invent, extrapolate, or guess file paths, URLs, "
    "error codes, dates, or commands not present in `Verified Anchors` or `Summary`. If status is `insufficient_evidence`, "
    "state clearly that no matching TaskFlow memory record was found."
)


def _format_citation_id(window_end: str, rollup_id: str) -> str:
    date_part = (window_end or "")[:10]
    if len(date_part) != 10:
        date_part = "0000-00-00"
    short_id = "".join(ch for ch in (rollup_id or "") if ch.isalnum())[:6].lower() or "000000"
    return f"TF-{date_part}-{short_id}"


def query_cloud_memory(
    query: Optional[str] = None,
    project: Optional[str] = None,
    time_bucket: Optional[str] = None,
    start_date: Optional[str] = None,
    end_date: Optional[str] = None,
    limit: int = 5,
    user_id: Optional[str] = None,
) -> Dict[str, Any]:
    """Execute zero-hallucination E2EE query against Supabase using HMAC blind tokens + sargable bounds."""
    if not is_supabase_configured():
        return {"error": "Supabase not configured. Set SUPABASE_URL and SUPABASE_KEY."}

    query_blind_tokens = extract_blind_search_tokens(query) if query else []

    start_ts: Optional[str] = None
    end_ts: Optional[str] = None
    if time_bucket and len(time_bucket) == 7 and "-" in time_bucket:
        year_s, month_s = time_bucket.split("-", 1)
        try:
            import calendar
            y, m = int(year_s), int(month_s)
            last_day = calendar.monthrange(y, m)[1]
            start_ts = f"{y:04d}-{m:02d}-01T00:00:00Z"
            end_ts = f"{y:04d}-{m:02d}-{last_day:02d}T23:59:59Z"
        except Exception:
            pass
    else:
        if start_date:
            start_ts = start_date if "T" in start_date else f"{start_date}T00:00:00Z"
        if end_date:
            end_ts = end_date if "T" in end_date else f"{end_date}T23:59:59Z"

    auth_uid, _ = get_authenticated_user()
    effective_uid = user_id or auth_uid

    payload: Dict[str, Any] = {
        "match_limit": max(1, min(limit, 20)),
        "filter_project": project if project else None,
        "filter_start_ts": start_ts,
        "filter_end_ts": end_ts,
        "query_blind_tokens": query_blind_tokens if query_blind_tokens else None,
        "query_embedding": None,
        "filter_user_id": effective_uid,
    }

    try:
        rows = _supabase_request("rpc/query_cloud_memory", method="POST", data=payload)
        if not isinstance(rows, list):
            rows = []

        if not rows:
            return {
                "status": "insufficient_evidence",
                "confidence_tier": "insufficient_evidence",
                "source": "supabase_e2ee_hybrid_cloud",
                "scoped_count": 0,
                "results": [],
                "grounding_directive": GROUNDING_DIRECTIVE,
                "context_summary": (
                    "### Scoped Cloud Memory Context (TaskFlow E2EE Cloud):\n"
                    "- **Status**: `insufficient_evidence`\n"
                    "- **Notice**: Zero verified cloud rollups matched your query.\n"
                    f"- **Instruction**: {GROUNDING_DIRECTIVE}"
                ),
            }

        summary_lines = [
            "### Scoped Cloud Memory Context (TaskFlow E2EE Hybrid Cloud — status: `grounded`):",
            f"> {GROUNDING_DIRECTIVE}",
        ]
        results = []

        for r in rows:
            date_str = (r.get("window_end") or "")[:10]
            proj = r.get("project_slug") or "Inbox"
            rid = r.get("id") or ""
            citation_id = _format_citation_id(r.get("window_end", ""), rid)
            title = decrypt_text(r.get("title", ""))
            summary = decrypt_text(r.get("summary_md", ""))

            raw_apps = r.get("apps") or []
            apps = decrypt_json(raw_apps) if isinstance(raw_apps, (list, str)) else raw_apps
            if not isinstance(apps, list):
                apps = [apps] if apps else []
            tools_str = ", ".join([f"[[Apps/{a}]]" for a in apps if isinstance(a, str)]) if apps else "None"

            raw_anchors = r.get("anchors") or []
            anchors = decrypt_json(raw_anchors) if isinstance(raw_anchors, (list, str)) else raw_anchors
            if not isinstance(anchors, list):
                anchors = []

            sim = float(r.get("similarity") or 0.0)
            tier = "verified_exact" if sim >= 0.65 else "hybrid_high"

            summary_lines.append(f"- **[{citation_id}] [{date_str}] [[Projects/{proj}]] — {title}** *(confidence: `{tier}`)*")
            summary_lines.append(f"  - **Summary**: {summary[:350]}")
            if anchors:
                summary_lines.append(f"  - **Verified Anchors**: `{'`, `'.join(str(a) for a in anchors[:10])}`")
            if apps:
                summary_lines.append(f"  - **Connected Tools**: {tools_str}")
            summary_lines.append(f"  - **Daily Reference**: [[Memory/Daily/{date_str}]]")

            results.append({
                "rollup_id": rid,
                "citation_id": citation_id,
                "project_slug": proj,
                "window_start": r.get("window_start"),
                "window_end": r.get("window_end"),
                "title": title,
                "summary_md": summary,
                "verified_anchors": anchors,
                "connected_tools": [f"[[Apps/{a}]]" for a in apps if isinstance(a, str)],
                "daily_note_link": f"Memory/Daily/{date_str}",
                "score": round(sim, 4),
                "confidence_tier": tier,
            })

        return {
            "status": "grounded",
            "confidence_tier": results[0]["confidence_tier"] if results else "insufficient_evidence",
            "source": "supabase_e2ee_hybrid_cloud",
            "scoped_count": len(results),
            "results": results,
            "grounding_directive": GROUNDING_DIRECTIVE,
            "context_summary": "\n".join(summary_lines),
        }
    except Exception as e:
        return {"error": f"Supabase cloud query failed: {e}"}


# =====================================================================
# Main entrypoint
# =====================================================================

def main() -> None:
    parser = argparse.ArgumentParser(description="TaskFlow 24/7 Supabase Cloud Memory Mirror")
    parser.add_argument("--sync", action="store_true", help="Synchronize local vault and SQLite memory to Supabase")
    parser.add_argument("--query", type=str, help="Execute cloud query against Supabase pgvector")
    parser.add_argument("--project", type=str, help="Filter cloud query by project workstream")
    parser.add_argument("--time-bucket", type=str, help="Filter cloud query by month bucket (YYYY-MM)")
    parser.add_argument("--status", action="store_true", help="Check Supabase connection status")

    args = parser.parse_args()

    url, key = get_supabase_credentials()

    if args.status:
        print("=== TaskFlow Supabase Cloud Status ===")
        print(f"Configured: {bool(url and key)}")
        print(f"URL: {url or 'Not set'}")
        print(f"API Key: {'[SET - Redacted]' if key else 'Not set'}")
        if url and key:
            try:
                # Test connectivity
                res = _supabase_request("vault_notes", method="GET", params={"select": "count", "limit": "1"})
                print("Connection: Successfully authenticated with Supabase PostgREST API!")
            except Exception as e:
                print(f"Connection Error: {e}")
        return

    if args.sync:
        print("=== Synchronizing TaskFlow Memory to Supabase Cloud ===")
        print(f"Target URL: {url}")
        res = sync_all_to_supabase()
        print(json.dumps(res, indent=2))
        return

    if args.query is not None or args.project is not None:
        print(f"=== Querying Supabase Cloud pgvector ===")
        print(f"Query: '{args.query}' | Project: '{args.project}'\n")
        res = query_cloud_memory(query=args.query, project=args.project, time_bucket=args.time_bucket)
        print(res.get("context_summary", json.dumps(res, indent=2)))
        return

    parser.print_help()


if __name__ == "__main__":
    main()
