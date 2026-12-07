#!/usr/bin/env python3
"""TaskFlow Cloud Agent Client — Portable Zero-Hallucination Memory Interface for Remote AI Agents.

100% portable (zero required pip packages beyond optional `cryptography` for E2EE):
communicates directly with the TaskFlow Supabase mirror via HTTPS REST using
HMAC-SHA256 blinded search tokens + sargable timestamp bounds + Fernet E2EE decryption.
"""
from __future__ import annotations

import calendar
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional

try:
    from crypto import decrypt_text, decrypt_json, blind_identifier, extract_blind_search_tokens
except ImportError:
    try:
        from .crypto import decrypt_text, decrypt_json, blind_identifier, extract_blind_search_tokens
    except Exception:
        def decrypt_text(t, key=None): return t
        def decrypt_json(d, key=None): return d
        def blind_identifier(i, key=None): return i
        def extract_blind_search_tokens(*texts, key=None, max_tokens=128): return []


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


def find_credentials() -> tuple[Optional[str], Optional[str]]:
    """Resolve Supabase URL and Key from env or .env files."""
    url = os.environ.get("SUPABASE_URL")
    key = os.environ.get("SUPABASE_KEY") or os.environ.get("SUPABASE_SERVICE_ROLE_KEY") or os.environ.get("SUPABASE_ANON_KEY")
    if not url or not key:
        search_paths = [
            Path(".env"),
            Path("mcp-cloud/.env"),
            Path(__file__).parent / ".env",
            Path(__file__).parent.parent / ".env",
        ]
        for env_path in search_paths:
            if env_path.exists():
                for line in env_path.read_text(encoding="utf-8").splitlines():
                    line = line.strip()
                    if line.startswith("SUPABASE_URL="):
                        url = url or line.split("=", 1)[1].strip().strip('"').strip("'")
                    elif line.startswith("SUPABASE_KEY="):
                        key = key or line.split("=", 1)[1].strip().strip('"').strip("'")
    return url, key


class CloudMemory:
    """Client for querying the 24/7 TaskFlow Supabase Cloud Memory Mirror."""

    def __init__(
        self,
        supabase_url: Optional[str] = None,
        supabase_key: Optional[str] = None,
        user_id: Optional[str] = None,
        user_token: Optional[str] = None,
    ) -> None:
        disc_url, disc_key = find_credentials()
        self.url = (supabase_url or disc_url or "").rstrip("/")
        self.key = supabase_key or disc_key or ""
        self.user_id = user_id or os.environ.get("TASKFLOW_USER_ID") or os.environ.get("SUPABASE_USER_ID")
        self.token = user_token or os.environ.get("SUPABASE_ACCESS_TOKEN")

        if not self.url or not self.key:
            raise ValueError(
                "Supabase URL and Key are required. Pass them to CloudMemory(...) "
                "or set SUPABASE_URL and SUPABASE_KEY environment variables."
            )

    def _request(
        self,
        endpoint: str,
        method: str = "GET",
        data: Optional[Any] = None,
        params: Optional[Dict[str, str]] = None,
    ) -> Any:
        path = endpoint.lstrip("/")
        full_url = f"{self.url}/rest/v1/{path}"

        if params:
            query_string = urllib.parse.urlencode(params)
            full_url = f"{full_url}?{query_string}"

        bearer = self.token or self.key
        headers = {
            "apikey": self.key,
            "Authorization": f"Bearer {bearer}",
            "Content-Type": "application/json",
            "Accept": "application/json",
        }

        body_bytes = json.dumps(data).encode("utf-8") if data is not None else None
        req = urllib.request.Request(full_url, data=body_bytes, headers=headers, method=method)

        try:
            with urllib.request.urlopen(req, timeout=15) as resp:
                raw = resp.read().decode("utf-8")
                return json.loads(raw) if raw else {}
        except urllib.error.HTTPError as e:
            err = e.read().decode("utf-8", errors="replace")
            raise RuntimeError(f"Cloud Memory HTTP {e.code}: {err}") from e
        except Exception as e:
            raise RuntimeError(f"Cloud Memory Connection Error: {e}") from e

    def query(
        self,
        query: Optional[str] = None,
        project: Optional[str] = None,
        time_bucket: Optional[str] = None,
        start_date: Optional[str] = None,
        end_date: Optional[str] = None,
        limit: int = 5,
    ) -> Dict[str, Any]:
        """Execute a zero-hallucination E2EE query against cloud rollups in Supabase."""
        query_blind_tokens = extract_blind_search_tokens(query) if query else []

        start_ts: Optional[str] = None
        end_ts: Optional[str] = None
        if time_bucket and len(time_bucket) == 7 and "-" in time_bucket:
            year_s, month_s = time_bucket.split("-", 1)
            try:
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

        query_vec = None
        if query:
            try:
                import embeddings as tf_emb
                from crypto import get_vault_key
                raw_q_vec = tf_emb.embed_text_local(query)
                if sum(v * v for v in raw_q_vec) > 1e-6:
                    query_vec = tf_emb.rotate_embedding_orthogonal(raw_q_vec, get_vault_key())
            except Exception:
                query_vec = None

        payload: Dict[str, Any] = {
            "match_limit": max(1, min(limit, 20)),
            "filter_project": project if project else None,
            "filter_start_ts": start_ts,
            "filter_end_ts": end_ts,
            "query_blind_tokens": query_blind_tokens if query_blind_tokens else None,
            "query_embedding": query_vec,
        }
        if self.user_id:
            payload["filter_user_id"] = self.user_id

        rows = self._request("rpc/query_cloud_memory", method="POST", data=payload)
        if not isinstance(rows, list):
            rows = []

        if not rows:
            return {
                "status": "insufficient_evidence",
                "confidence_tier": "insufficient_evidence",
                "source": "supabase_cloud_mirror",
                "scoped_count": 0,
                "results": [],
                "grounding_directive": GROUNDING_DIRECTIVE,
                "context_summary": (
                    "### Cloud Memory Context (24/7 Supabase Mirror):\n"
                    "- **Status**: `insufficient_evidence`\n"
                    "- **Notice**: Zero verified cloud rollups matched your query.\n"
                    f"- **Instruction**: {GROUNDING_DIRECTIVE}"
                ),
            }

        summary_lines = [
            "### Cloud Memory Context (24/7 Supabase Mirror — status: `grounded`):",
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
            "source": "supabase_cloud_mirror",
            "scoped_count": len(results),
            "results": results,
            "grounding_directive": GROUNDING_DIRECTIVE,
            "context_summary": "\n".join(summary_lines),
        }

    def get_manifest(self) -> Dict[str, Any]:
        """Read and decrypt the Graph Topology Manifest from the cloud mirror."""
        params = {"path": "eq.TaskFlow/manifest.json", "select": "content"}
        if self.user_id:
            params["user_id"] = f"eq.{self.user_id}"
        rows = self._request("vault_notes", method="GET", params=params)
        if rows and isinstance(rows, list):
            raw_cipher = rows[0].get("content", "")
            raw_content = decrypt_text(raw_cipher)
            if isinstance(raw_content, str) and raw_content.startswith("enc:v1:"):
                return {
                    "error": "manifest.json found in cloud mirror but could not be decrypted. Ensure `cryptography` is installed and `TASKFLOW_VAULT_KEY` matches the desktop vault key."
                }
            try:
                return json.loads(raw_content or "{}")
            except Exception as e:
                return {"error": f"manifest.json found in cloud mirror but failed to parse JSON: {e}"}
        return {"error": "manifest.json not found in cloud mirror"}

    def read_project(self, project_slug: str, max_lines: int = 50) -> Dict[str, Any]:
        """Read and decrypt executive abstract of a project workstream note by plaintext path."""
        params = {"path": f"ilike.TaskFlow/Projects/{project_slug}.md", "select": "title,content,path"}
        if self.user_id:
            params["user_id"] = f"eq.{self.user_id}"
        rows = self._request("vault_notes", method="GET", params=params)
        if not rows:
            return {"error": f"Project '{project_slug}' not found in cloud mirror"}
        title = decrypt_text(rows[0].get("title", "")) or project_slug
        content = decrypt_text(rows[0].get("content", ""))
        lines = content.splitlines()
        return {
            "slug": title,
            "title": title,
            "path": rows[0].get("path"),
            "total_lines": len(lines),
            "truncated": len(lines) > max_lines,
            "content": "\n".join(lines[:max_lines]),
        }

    def read_vault_note_by_path(self, rel_path: str) -> Dict[str, Any]:
        """Read and decrypt any mirrored vault Markdown note (e.g. Daily or Monthly digest)."""
        params = {"path": f"eq.{rel_path}", "select": "title,content,path"}
        if self.user_id:
            params["user_id"] = f"eq.{self.user_id}"
        rows = self._request("vault_notes", method="GET", params=params)
        if not rows:
            return {"exists": False, "path": rel_path}
        return {
            "exists": True,
            "path": rows[0].get("path"),
            "title": decrypt_text(rows[0].get("title", "")),
            "content": decrypt_text(rows[0].get("content", "")),
        }

    def get_connected_graph(self, entity: str, time_bucket: Optional[str] = None, limit: int = 10) -> List[Dict[str, Any]]:
        """Query E2EE cloud_graph_edges using deterministic HMAC blind identifiers."""
        b_id = blind_identifier(entity)
        params: Dict[str, str] = {
            "or": f"(source_blind.eq.{b_id},target_blind.eq.{b_id})",
            "select": "source_blind,source_entity,target_entity,relation_type,weight,last_seen",
            "order": "weight.desc",
            "limit": str(min(max(limit, 1), 50)),
        }
        if self.user_id:
            params["user_id"] = f"eq.{self.user_id}"
        if time_bucket:
            params["time_bucket"] = f"eq.{time_bucket}"

        rows = self._request("cloud_graph_edges", method="GET", params=params)
        if not isinstance(rows, list):
            return []

        edges = []
        for r in rows:
            src = decrypt_text(r.get("source_entity", ""))
            tgt = decrypt_text(r.get("target_entity", ""))
            neighbor = tgt if r.get("source_blind") == b_id or src == entity else src
            edges.append({
                "target_entity": neighbor,
                "relation_type": r.get("relation_type"),
                "weight": r.get("weight"),
                "last_seen": r.get("last_seen"),
            })
        return edges


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description="TaskFlow Cloud Agent Memory Client")
    parser.add_argument("--query", type=str, help="Search memory")
    parser.add_argument("--project", type=str, help="Filter project")
    parser.add_argument("--manifest", action="store_true", help="Print topology manifest")
    args = parser.parse_args()

    try:
        brain = CloudMemory()
        if args.manifest:
            print(json.dumps(brain.get_manifest(), indent=2))
        elif args.query or args.project:
            res = brain.query(query=args.query, project=args.project)
            print(res.get("context_summary", json.dumps(res, indent=2)))
        else:
            parser.print_help()
    except Exception as e:
        print(f"Error: {e}", file=sys.stderr)
