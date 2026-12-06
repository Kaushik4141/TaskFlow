#!/usr/bin/env python3
"""Test harness for TaskFlow MCP Server & GraphRAG Engine.

Validates that:
1. Direct Python tool dispatch (query_graph_memory, read_manifest, read_project, etc.) works.
2. The JSON-RPC 2.0 stdio MCP protocol engine operates cleanly without external pip packages.
"""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

mcp_dir = Path(__file__).parent.resolve()
if str(mcp_dir) not in sys.path:
    sys.path.insert(0, str(mcp_dir))

import mcp_server


def test_mcp_tools():
    print("=== Testing TaskFlow MCP Server Tools ===")

    # 1. Setup temporary test vault
    temp_dir = Path(tempfile.mkdtemp(prefix="taskflow_mcp_test_"))
    vault_dir = temp_dir / "TestVault"
    tf_root = vault_dir / "TaskFlow"
    projects_dir = tf_root / "Projects"
    memory_dir = tf_root / "Memory" / "Daily"
    monthly_dir = tf_root / "Memory" / "2026"

    projects_dir.mkdir(parents=True, exist_ok=True)
    memory_dir.mkdir(parents=True, exist_ok=True)
    monthly_dir.mkdir(parents=True, exist_ok=True)

    # Populate test project
    (projects_dir / "TaskFlow.md").write_text("""# Projects/TaskFlow

> [!abstract] Current Status
> **Latest Activity**: [2026-09-18] MCP Server & GraphRAG Engine
> **Active Tools**: [[Apps/cursor]], [[Apps/ghostty]]

## Activity Timeline
- 10:00 AM: Scope-first retrieval engine
- 11:30 AM: Graph edges table indexing
""", encoding="utf-8")

    # Populate test manifest
    (tf_root / "manifest.json").write_text(json.dumps({
        "version": 1,
        "lastUpdated": "2026-09-18",
        "routing": {
            "projects": ["TaskFlow", "AuthService"],
            "apps": ["cursor", "ghostty"],
            "monthlyArchives": ["2026/09"]
        }
    }), encoding="utf-8")

    # Populate test monthly digest
    (monthly_dir / "09.md").write_text("""---
type: monthly_digest
year: 2026
month: "09"
---
# September 2026 Memory Digest
- [[Projects/TaskFlow]] — 12 rollups
""", encoding="utf-8")

    # Populate test daily note
    import datetime
    today_str = datetime.date.today().isoformat()
    (memory_dir / f"{today_str}.md").write_text(f"""# Daily Notes for {today_str}

## Highlights
- Tested MCP GraphRAG integration
""", encoding="utf-8")

    os.environ["TASKFLOW_VAULT"] = str(vault_dir)

    try:
        # Test 1: list_projects
        print("\n[Test 1] Testing list_projects()...")
        projects = mcp_server.tool_list_projects()
        slugs = [p["slug"] for p in projects]
        assert "TaskFlow" in slugs, f"Expected 'TaskFlow' in {slugs}"
        print(f"  Passed! Projects found: {slugs}")

        # Test 2: read_manifest
        print("\n[Test 2] Testing read_manifest()...")
        manifest = mcp_server.tool_read_manifest()
        assert manifest.get("version") == 1
        assert "TaskFlow" in manifest["routing"]["projects"]
        print(f"  Passed! Manifest topology verified.")

        # Test 3: read_monthly_digest
        print("\n[Test 3] Testing read_monthly_digest('2026-09')...")
        digest = mcp_server.tool_read_monthly_digest("2026-09")
        assert digest.get("exists") is True
        assert "September 2026 Memory Digest" in digest["content"]
        print(f"  Passed! Monthly digest read successfully.")

        # Test 4: read_project (with line capping)
        print("\n[Test 4] Testing read_project('TaskFlow', max_lines=5)...")
        proj = mcp_server.tool_read_project("TaskFlow", max_lines=5)
        assert proj["slug"] == "TaskFlow"
        assert len(proj["content"].splitlines()) <= 5
        print(f"  Passed! Executive abstract read with line capping.")

        # Test 5: read_daily_note
        print("\n[Test 5] Testing read_daily_note('today')...")
        daily = mcp_server.tool_read_daily_note("today")
        assert daily["exists"] is True
        assert "Tested MCP GraphRAG integration" in daily["content"]
        print(f"  Passed! Daily note read successfully.")

        # Test 6: create_inbox_note
        print("\n[Test 6] Testing create_inbox_note()...")
        inbox = mcp_server.tool_create_inbox_note("Judge Finding", "Excellent latency and accuracy.")
        assert inbox["success"] is True
        assert Path(inbox["path"]).exists()
        print(f"  Passed! Inbox note safely written to {inbox['path']}.")

        # Test 7: query_graph_memory against live or test SQLite
        print("\n[Test 7] Testing query_graph_memory()...")
        res = mcp_server.tool_query_graph_memory(query="test", limit=3)
        assert "context_summary" in res
        print(f"  Passed! Scoped retrieval output synthesized successfully.")

    finally:
        shutil.rmtree(temp_dir, ignore_errors=True)


def test_mcp_stdio_protocol():
    print("\n=== Testing MCP JSON-RPC 2.0 Stdio Protocol ===")
    server_script = str(mcp_dir / "mcp_server.py")

    proc = subprocess.Popen(
        [sys.executable, server_script],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )

    try:
        # Step 1: Send 'initialize'
        init_req = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"clientInfo": {"name": "test-agent", "version": "1.0"}}
        }
        proc.stdin.write(json.dumps(init_req) + "\n")
        proc.stdin.flush()

        init_res = json.loads(proc.stdout.readline())
        assert init_res["id"] == 1
        assert init_res["result"]["serverInfo"]["name"] == "taskflow-brain"
        print("  [Pass] 'initialize' handshake completed.")

        # Step 2: Send 'tools/list'
        tools_req = {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}
        proc.stdin.write(json.dumps(tools_req) + "\n")
        proc.stdin.flush()

        tools_res = json.loads(proc.stdout.readline())
        assert tools_res["id"] == 2
        tool_names = [t["name"] for t in tools_res["result"]["tools"]]
        assert "query_graph_memory" in tool_names
        assert "read_manifest" in tool_names
        assert "read_monthly_digest" in tool_names
        print(f"  [Pass] 'tools/list' returned {len(tool_names)} tools: {tool_names[:4]}...")

        # Step 3: Send 'tools/call' for 'read_manifest'
        call_req = {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "read_manifest", "arguments": {}}
        }
        proc.stdin.write(json.dumps(call_req) + "\n")
        proc.stdin.flush()

        call_res = json.loads(proc.stdout.readline())
        assert call_res["id"] == 3
        assert "content" in call_res["result"]
        print("  [Pass] 'tools/call' executed and returned valid content block.")

    finally:
        proc.stdin.close()
        proc.terminate()
        proc.wait(timeout=2)


def test_hybrid_fts_scale_and_abstention():
    print("\n=== Testing Hybrid GraphRAG (FTS5 + Verbatim Anchors + Scale >100 + Abstention) ===")
    import sqlite3
    import crypto

    temp_dir = Path(tempfile.mkdtemp(prefix="taskflow_hybrid_db_"))
    db_file = temp_dir / "taskflow.sqlite"
    prev_db = os.environ.get("TASKFLOW_DB")
    os.environ["TASKFLOW_DB"] = str(db_file)

    try:
        con = sqlite3.connect(str(db_file))
        cur = con.cursor()
        cur.executescript(
            """
            CREATE TABLE rollups (
                id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL,
                window_start TEXT NOT NULL,
                window_end TEXT NOT NULL,
                title TEXT NOT NULL,
                summary_md TEXT NOT NULL,
                key_points TEXT,
                apps TEXT,
                resources TEXT,
                anchors TEXT DEFAULT '',
                workstream_slug TEXT,
                created_at TEXT NOT NULL
            );
            CREATE TABLE rollup_anchors (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                rollup_id TEXT NOT NULL,
                anchor_type TEXT NOT NULL,
                verbatim_value TEXT NOT NULL,
                normalized_value TEXT NOT NULL,
                event_timestamp TEXT NOT NULL
            );
            CREATE INDEX idx_rollup_anchors_norm ON rollup_anchors(normalized_value);
            CREATE TABLE rollup_entities (
                entity_id TEXT NOT NULL,
                rollup_id TEXT NOT NULL,
                entity_kind TEXT NOT NULL,
                window_start TEXT NOT NULL,
                PRIMARY KEY (entity_id, rollup_id)
            );
            CREATE TABLE graph_edges (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                source_entity TEXT NOT NULL,
                target_entity TEXT NOT NULL,
                relation_type TEXT NOT NULL,
                weight REAL NOT NULL DEFAULT 1.0,
                time_bucket TEXT NOT NULL,
                last_seen TEXT NOT NULL
            );
            CREATE VIRTUAL TABLE rollups_fts USING fts5(
                title, anchors, key_points, summary_md, apps, resources,
                content='rollups', content_rowid='rowid',
                tokenize="unicode61 tokenchars '_-./:#'"
            );
            CREATE TRIGGER rollups_fts_ai AFTER INSERT ON rollups BEGIN
                INSERT INTO rollups_fts(rowid, title, anchors, key_points, summary_md, apps, resources)
                VALUES (new.rowid, new.title, coalesce(new.anchors, ''), coalesce(new.key_points, ''), new.summary_md, coalesce(new.apps, ''), coalesce(new.resources, ''));
            END;
            """
        )

        # Insert old needle (#0) buried beneath 140 newer rollups
        cur.execute(
            """
            INSERT INTO rollups (id, task_id, window_start, window_end, title, summary_md, key_points, apps, resources, anchors, workstream_slug, created_at)
            VALUES ('needle-99a1', 't1', '2025-02-14T08:00:00Z', '2025-02-14T08:10:00Z',
                    'Resolved Windows PDB linker overflow',
                    'Switched verification pipeline to cargo check --lib',
                    '["pdb limit"]', '["Alacritty"]', '[]', 'LNK1318 src-tauri/Cargo.toml', 'TaskFlow', '2025-02-14T08:10:00Z')
            """
        )
        cur.execute(
            """
            INSERT INTO rollup_anchors (rollup_id, anchor_type, verbatim_value, normalized_value, event_timestamp)
            VALUES ('needle-99a1', 'error_code', 'LNK1318', 'lnk1318', '2025-02-14T08:05:00Z')
            """
        )
        cur.execute(
            """
            INSERT INTO graph_edges (source_entity, target_entity, relation_type, weight, time_bucket, last_seen)
            VALUES ('Projects/TaskFlow', 'Sites/github.com', 'visited_site', 4.0, '2025-02', '2025-02-14T08:10:00Z')
            """
        )

        for i in range(140):
            cur.execute(
                """
                INSERT INTO rollups (id, task_id, window_start, window_end, title, summary_md, key_points, apps, resources, anchors, workstream_slug, created_at)
                VALUES (?, 't1', '2026-10-15T12:00:00Z', '2026-10-15T12:10:00Z',
                        ?, 'Updated UI button spacing and layout', '[]', '["Cursor"]', '[]', '', 'TaskFlow', '2026-10-15T12:10:00Z')
                """,
                (f"noise-{i}", f"Routine UI polish {i}"),
            )
        con.commit()
        con.close()

        # 1. Must recall needle past 140 newer rollups with `verified_exact` confidence + citation ID
        hit = mcp_server.tool_query_graph_memory(query="How did we handle LNK1318?", project="TaskFlow", limit=5)
        assert hit["status"] == "grounded", f"Expected grounded, got {hit}"
        assert hit["confidence_tier"] == "verified_exact"
        assert len(hit["results"]) == 1
        assert hit["results"][0]["rollup_id"] == "needle-99a1"
        assert hit["results"][0]["citation_id"] == "TF-2025-02-14-needle"
        assert "LNK1318" in hit["results"][0]["verified_anchors"]
        print("  [Pass] Recalled exact technical anchor past >100 newer rollups with citation [TF-2025-02-14-needle].")

        # 2. Must abstain cleanly on unanswerable query (zero hallucination seed)
        miss = mcp_server.tool_query_graph_memory(query="Terraform EKS cluster autoscaler", project="TaskFlow", limit=5)
        assert miss["status"] == "insufficient_evidence"
        assert miss["results"] == []
        print("  [Pass] Abstention gate returned `insufficient_evidence` with 0 noise rows on unanswerable query.")

        # 3. Bidirectional graph lookup (`Sites/github.com` -> `Projects/TaskFlow`)
        rev_edges = mcp_server.tool_get_connected_graph("Sites/github.com")
        assert any(e["target_entity"] == "Projects/TaskFlow" for e in rev_edges), f"Expected reverse edge in {rev_edges}"
        print("  [Pass] Bidirectional graph traversal resolved `Sites/github.com` -> `Projects/TaskFlow`.")

        # 4. Zero-knowledge HMAC blind search tokens determinism check
        t1 = crypto.extract_blind_search_tokens("Fixed LNK1318 in src-tauri/src/retrieval.rs")
        t2 = crypto.extract_blind_search_tokens("LNK1318")
        assert set(t2).issubset(set(t1)), f"Expected {t2} subset of {t1}"
        assert all(tok.startswith("bt_") for tok in t1)
        print("  [Pass] Deterministic E2EE HMAC blind-token extraction verified.")

    finally:
        if prev_db is None:
            os.environ.pop("TASKFLOW_DB", None)
        else:
            os.environ["TASKFLOW_DB"] = prev_db
        shutil.rmtree(temp_dir, ignore_errors=True)


if __name__ == "__main__":
    test_mcp_tools()
    test_hybrid_fts_scale_and_abstention()
    test_mcp_stdio_protocol()
    print("\n🎉 ALL TaskFlow MCP tests passed successfully!")
