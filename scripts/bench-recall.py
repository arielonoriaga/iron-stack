#!/usr/bin/env python3
"""Offline Signal-to-Noise Recall & Silence Replay Benchmark for iron-stack.

Measures three real-binary dimensions against an isolated throwaway copy of an
Iron memory database (or a self-contained bilingual EN/ES fixture corpus):
  1. Filler Silence Rate (EN/ES acknowledgements & synthetic harness wrappers)
  2. Topical Recall@3 & MRR (EN + zero-keyword-overlap Spanish cross-lingual)
     via both `iron hook claude user-prompt-submit` and `iron context`
  3. RulesOnly Session Budget Degradation (>6 KB session budget -> <=700 B
     correction/gotcha/decision rules only, plain notes excluded)

Uses Python 3 standard library only (zero third-party dependencies).
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import unicodedata
from pathlib import Path
from typing import Any

RULES_KINDS = frozenset({"correction", "gotcha", "decision"})
RULES_ONLY_CAP_BYTES = 700
DEFAULT_SESSION_BUDGET_BYTES = 6_000

# Matches lines rendered by src/hooks/mod.rs::query_curated_context:
#   - [kind|mem_...] Title: snippet
HOOK_LINE_RE = re.compile(r"^- \[([^|\]]+)\|([^\]]+)\]\s*(.*)$")

DEFAULT_FILLER_PROMPTS: list[dict[str, str]] = [
    {"label": "en-ok", "prompt": "ok"},
    {"label": "es-dale-bang", "prompt": "dale!"},
    {"label": "es-listo-emoji", "prompt": "listo 👍"},
    {"label": "es-gracias", "prompt": "gracias"},
    {"label": "en-continue-now", "prompt": "continue now"},
    {"label": "bilingual-ok-gracias", "prompt": "ok gracias"},
    {"label": "es-dale-perfecto", "prompt": "dale perfecto!"},
    {"label": "es-si-segui", "prompt": "sí, seguí"},
    {"label": "en-lgtm", "prompt": "lgtm"},
    {"label": "en-sounds-good", "prompt": "sounds good"},
    {"label": "es-jaja", "prompt": "jaja"},
    {"label": "en-thanks", "prompt": "thanks!"},
    {"label": "es-barbaro", "prompt": "bárbaro"},
    {"label": "en-wait", "prompt": "wait"},
    {"label": "whitespace-only", "prompt": "    \n\t  "},
    {"label": "emoji-only", "prompt": "👍🎉🔥"},
    {
        "label": "synthetic-system-reminder",
        "prompt": "<system-reminder>Internal harness note about invoice settlement backoff</system-reminder>",
    },
    {
        "label": "synthetic-task-notification",
        "prompt": "<task-notification>Completed postgres advisory lock migration check</task-notification>",
    },
    {
        "label": "synthetic-multi-wrapper",
        "prompt": (
            "<agent-message>Peer mentioned jwks token validation</agent-message>\n"
            "<local-command-stdout>exit 0</local-command-stdout>"
        ),
    },
    {
        "label": "synthetic-plus-filler",
        "prompt": (
            "<system-reminder>Context about cash shift reconciliation</system-reminder>\n"
            "dale gracias!"
        ),
    },
]

# Realistic bilingual-ready fixture corpus seeded via `iron memory remember`.
# Every record has rich content (>= 260 bytes) so 6 full hook turns organically
# exhaust the 6 KB session budget without touching hook-sessions.json directly.
FIXTURE_RECORDS: list[dict[str, str]] = [
    # --- Target records for EN + ES zero-keyword-overlap recall ---
    {
        "key": "billing_retry",
        "project": "billing-api",
        "kind": "correction",
        "title": "Invoice settlement backoff uses jittered idempotency keys",
        "content": (
            "Never replay failed payment settlement jobs on a fixed tight interval. "
            "Always apply exponential backoff with bounded random jitter and attach a "
            "deterministic idempotency key per invoice ledger entry so retries cannot "
            "double-charge the customer when upstream gateways return transient 503 errors."
        ),
    },
    {
        "key": "postgres_lock",
        "project": "billing-api",
        "kind": "gotcha",
        "title": "Postgres advisory lock ordering prevents migration deadlock",
        "content": (
            "Concurrent database migrations and outbox workers must acquire Postgres "
            "advisory locks in ascending tenant ID order. Taking two advisory locks in "
            "opposite order causes silent multi-hour deadlocks during schema rollouts "
            "and stalls every concurrent query worker sharing the connection pool."
        ),
    },
    {
        "key": "offline_cash",
        "project": "pos-sync",
        "kind": "decision",
        "title": "Offline checkout queue reconciles cash shift variance on reconnect",
        "content": (
            "When a terminal operates offline, buffer every sale and cash drawer event "
            "locally and reconcile shift variance immediately upon reconnect. Never "
            "overwrite the terminal ledger with stale server totals before replaying "
            "queued drawer adjustments and verifying closing shift balance."
        ),
    },
    {
        "key": "jwks_tenant",
        "project": "auth-gateway",
        "kind": "correction",
        "title": "JWKS token validation enforces tenant permission isolation",
        "content": (
            "Every OAuth and JWT middleware path must validate signature freshness "
            "against cached JWKS keys and bind the extracted RBAC permission claims "
            "strictly to the authenticated tenant scope. Never trust an unverified "
            "company header or bypass session authorization inside background handlers."
        ),
    },
    {
        "key": "nginx_tls",
        "project": "ops-infra",
        "kind": "gotcha",
        "title": "Nginx TLS certificate renewal requires atomic systemd reload",
        "content": (
            "During VPS deployment and TLS certificate rotation, validate the nginx "
            "configuration syntax first and trigger a graceful systemd reload instead "
            "of hard container restarts. Hard restarts drop active SSE streams and "
            "expose half-written credential files during security rollouts."
        ),
    },
    {
        "key": "game_snapshot",
        "project": "game-engine",
        "kind": "decision",
        "title": "Crash round wager persistence uses atomic snapshot restore",
        "content": (
            "Persist every crash game round wager and bonus multiplier state into an "
            "atomic write-ahead snapshot before acknowledging the bet. On restart, "
            "restore the latest verified backup archive so active rounds resume with "
            "identical RNG seed state and zero lost player stakes."
        ),
    },
    # --- Dedicated RulesOnly probe pair (kept un-injected during budget warmup) ---
    {
        "key": "rules_only_rule",
        "project": "webhook-relay",
        "kind": "correction",
        "title": "Webhook HMAC signature verification must use constant-time compare",
        "content": (
            "Always verify incoming webhook HMAC SHA256 signatures against the raw "
            "request body using constant-time byte comparison before parsing JSON. "
            "Never deserialize untrusted webhook payloads or enqueue delivery retries "
            "until timestamp replay window and cryptographic digest checks succeed."
        ),
    },
    {
        "key": "rules_only_gotcha",
        "project": "webhook-relay",
        "kind": "gotcha",
        "title": "Webhook HMAC signature header casing varies behind reverse proxies",
        "content": (
            "Normalize webhook HMAC signature header names to lowercase when reading "
            "requests behind reverse proxies, because HTTP/2 gateways lowercase "
            "X-Webhook-Signature headers and case-sensitive lookups falsely reject "
            "valid signed webhook deliveries."
        ),
    },
    {
        "key": "rules_only_note",
        "project": "webhook-relay",
        "kind": "note",
        "title": "Webhook HMAC signature verification dashboard overview notes",
        "content": (
            "Background documentation note summarizing webhook HMAC signature "
            "verification metrics, historical delivery latency histograms, and team "
            "onboarding links for the webhook relay observability dashboard."
        ),
    },
    # --- Extra rich notes/decisions across domains for realistic ranking & 6 KB warmup ---
    {
        "key": "warmup_cache_1",
        "project": "billing-api",
        "kind": "note",
        "title": "Redis eviction policy for invoice PDF preview cache",
        "content": (
            "Preview thumbnails and rendered invoice PDF bytes sit in a dedicated "
            "Redis namespace with allkeys-lru eviction and a 15-minute TTL. Stale "
            "entries invalidate automatically whenever line items or tax rates change."
        ),
    },
    {
        "key": "warmup_cache_2",
        "project": "billing-api",
        "kind": "note",
        "title": "Redis connection pool sizing and TTL jitter guidelines",
        "content": (
            "Set Redis cache TTL jitter between 5 and 15 percent so synchronized "
            "expiration waves do not stampede the primary Postgres read replicas "
            "during end-of-month billing report generation."
        ),
    },
    {
        "key": "warmup_cache_3",
        "project": "billing-api",
        "kind": "preference",
        "title": "Redis memoize key prefix convention for billing services",
        "content": (
            "Prefix every Redis cache key with environment, service name, and schema "
            "version so rolling upgrades can safely coexist without deserialization "
            "errors or accidental cross-tenant cache eviction."
        ),
    },
    {
        "key": "warmup_inventory_1",
        "project": "pos-sync",
        "kind": "note",
        "title": "Warehouse stock lot recount workflow for barcode variants",
        "content": (
            "Catalog SKU variants track warehouse inventory counts per lot code and "
            "expiry batch. Periodic barcode stock recounts generate adjustment deltas "
            "rather than mutating historical product receipt rows directly."
        ),
    },
    {
        "key": "warmup_inventory_2",
        "project": "pos-sync",
        "kind": "note",
        "title": "Catalog promo recipe bundle stock reservation notes",
        "content": (
            "Combo promo recipes reserve component warehouse stock quantities when a "
            "POS cart transitions to checkout, releasing unused reservations if the "
            "customer abandons the order before receipt printing."
        ),
    },
    {
        "key": "warmup_inventory_3",
        "project": "pos-sync",
        "kind": "note",
        "title": "Wholesale price margin and bulk discount calculation notes",
        "content": (
            "Wholesale price lists compute net margin against landed SKU cost before "
            "applying tiered promotional discounts, keeping store catalog reprice "
            "batches auditable across branches."
        ),
    },
    {
        "key": "warmup_ui_1",
        "project": "web-client",
        "kind": "note",
        "title": "Mobile viewport modal drawer focus trap and scroll locking",
        "content": (
            "Responsive mobile drawer and dialog components must lock background body "
            "scroll while preserving keyboard focus rings and safe-area bottom padding "
            "on narrow 390px viewports across dark and light themes."
        ),
    },
    {
        "key": "warmup_ui_2",
        "project": "web-client",
        "kind": "note",
        "title": "WebGL canvas shader frame pacing and animation throttling",
        "content": (
            "Throttle WebGL canvas render loops when the browser tab is backgrounded "
            "and batch uniform updates so frame pacing remains steady at 60fps without "
            "GPU memory spikes on low-end POS tablets."
        ),
    },
    {
        "key": "warmup_ui_3",
        "project": "web-client",
        "kind": "note",
        "title": "Amharic and Oromo i18n locale font fallback configuration",
        "content": (
            "Ship Noto Sans Ethiopic font subsets alongside Latin UI typography so "
            "Amharic and Oromo translations render cleanly without glyph tofu or "
            "button label overflow on compact navigation bars."
        ),
    },
    {
        "key": "warmup_delivery_1",
        "project": "pos-sync",
        "kind": "note",
        "title": "Storefront delivery pickup address routing and dispatch notes",
        "content": (
            "Storefront orders distinguish courier shipping from in-store pickup "
            "addresses, attaching delivery zone estimates and WhatsApp status "
            "notifications when a rider accepts dispatch."
        ),
    },
    {
        "key": "warmup_delivery_2",
        "project": "pos-sync",
        "kind": "note",
        "title": "Customer loyalty points and credit balance statement formatting",
        "content": (
            "Customer credit accounts display running debt balance, payment receipts, "
            "and accrued loyalty points on monthly PDF statements exported from the "
            "merchant portal."
        ),
    },
    {
        "key": "warmup_delivery_3",
        "project": "pos-sync",
        "kind": "note",
        "title": "Appointment booking calendar reminder cadence via WhatsApp",
        "content": (
            "Booking calendar reminders send a confirmation WhatsApp message 24 hours "
            "before each scheduled appointment and respect tenant quiet-hour settings "
            "to avoid late-night notifications."
        ),
    },
    {
        "key": "warmup_ci_1",
        "project": "ops-infra",
        "kind": "note",
        "title": "Cargo clippy lint workflow and worktree branch release checklist",
        "content": (
            "Run cargo clippy with warnings denied and execute the full workspace test "
            "suite inside isolated git worktrees before merging feature branches or "
            "tagging release artifacts in CI."
        ),
    },
    {
        "key": "warmup_ci_2",
        "project": "ops-infra",
        "kind": "note",
        "title": "SSH Tailscale hub tunnel configuration for remote laptop builds",
        "content": (
            "Route heavy remote cargo builds through the desktop Tailscale SSH host "
            "with persistent target cache directories so laptop battery and thermal "
            "limits stay comfortable during long test runs."
        ),
    },
    {
        "key": "warmup_ci_3",
        "project": "ops-infra",
        "kind": "note",
        "title": "Telemetry flamegraph CPU profiling for high-latency queue workers",
        "content": (
            "Capture flamegraph CPU profiles and structured trace spans whenever "
            "background worker queue latency exceeds p95 thresholds to pinpoint memory "
            "allocations and lock contention."
        ),
    },
    {
        "key": "warmup_search_1",
        "project": "search-core",
        "kind": "note",
        "title": "SQLite FTS5 tokenizer configuration and snippet truncation limits",
        "content": (
            "Configure SQLite FTS5 unicode61 tokenizers with bounded prefix expansion "
            "and deterministic byte-safe UTF-8 snippet truncation so multi-byte emoji "
            "or accented characters never split mid-codepoint during query rendering."
        ),
    },
    {
        "key": "warmup_search_2",
        "project": "search-core",
        "kind": "note",
        "title": "Reciprocal rank fusion weighting between lexical and semantic hits",
        "content": (
            "Combine FTS5 BM25 lexical ranks with cosine similarity semantic scores "
            "using reciprocal rank fusion with k equals 60 so strong bilingual concept "
            "matches surface reliably without drowning out exact symbol hits."
        ),
    },
    {
        "key": "warmup_search_3",
        "project": "search-core",
        "kind": "note",
        "title": "Graph impact analyzer contract mismatch alert formatting guidelines",
        "content": (
            "Render graph impact alerts in compact single-line bullet format under "
            "three hundred bytes showing affected callers, contract mismatches, and "
            "recommended targeted unit test modules for modified source files."
        ),
    },
    {
        "key": "warmup_compact_tip",
        "project": "search-core",
        "kind": "note",
        "title": "SQLite WAL checkpoint tip",
        "content": "Run wal_checkpoint before archiving.",
    },
]

FIXTURE_RECALL_CASES: list[dict[str, Any]] = [
    # --- English topical queries ---
    {
        "name": "en-billing-backoff",
        "lang": "en",
        "project": "billing-api",
        "query": "how should failed invoice settlement retries handle backoff and idempotency",
        "expected_key": "billing_retry",
        "zero_keyword_overlap": False,
    },
    {
        "name": "en-postgres-deadlock",
        "lang": "en",
        "project": "billing-api",
        "query": "preventing postgres advisory lock deadlock during database migrations",
        "expected_key": "postgres_lock",
        "zero_keyword_overlap": False,
    },
    {
        "name": "en-offline-cash",
        "lang": "en",
        "project": "pos-sync",
        "query": "reconcile cash drawer shift variance after terminal reconnects offline",
        "expected_key": "offline_cash",
        "zero_keyword_overlap": False,
    },
    {
        "name": "en-jwks-tenant",
        "lang": "en",
        "project": "auth-gateway",
        "query": "oauth jwks token validation and tenant rbac permission isolation",
        "expected_key": "jwks_tenant",
        "zero_keyword_overlap": False,
    },
    {
        "name": "en-nginx-tls",
        "lang": "en",
        "project": "ops-infra",
        "query": "safe nginx tls certificate reload on systemd without dropping streams",
        "expected_key": "nginx_tls",
        "zero_keyword_overlap": False,
    },
    {
        "name": "en-game-snapshot",
        "lang": "en",
        "project": "game-engine",
        "query": "crash game round wager atomic snapshot backup restore on restart",
        "expected_key": "game_snapshot",
        "zero_keyword_overlap": False,
    },
    # --- Spanish cross-lingual queries with ZERO keyword overlap ---
    {
        "name": "es-billing-backoff-zero-overlap",
        "lang": "es",
        "project": "billing-api",
        "query": "reintento de comprobante de pago en facturacion",
        "expected_key": "billing_retry",
        "zero_keyword_overlap": True,
    },
    {
        "name": "es-postgres-deadlock-zero-overlap",
        "lang": "es",
        "project": "billing-api",
        "query": "bloqueo de concurrencia al ejecutar consulta en esquema",
        "expected_key": "postgres_lock",
        "zero_keyword_overlap": True,
    },
    {
        "name": "es-offline-cash-zero-overlap",
        "lang": "es",
        "project": "pos-sync",
        "query": "sincronizar faltante de caja al recuperar conexion en turno",
        "expected_key": "offline_cash",
        "zero_keyword_overlap": True,
    },
    {
        "name": "es-jwks-tenant-zero-overlap",
        "lang": "es",
        "project": "auth-gateway",
        "query": "aislamiento de acceso y permiso por sucursal en autenticacion",
        "expected_key": "jwks_tenant",
        "zero_keyword_overlap": True,
    },
    {
        "name": "es-nginx-tls-zero-overlap",
        "lang": "es",
        "project": "ops-infra",
        "query": "seguridad de certificado durante despliegue en produccion",
        "expected_key": "nginx_tls",
        "zero_keyword_overlap": True,
    },
    {
        "name": "es-game-snapshot-zero-overlap",
        "lang": "es",
        "project": "game-engine",
        "query": "guardar partida de apuesta y restaurar respaldo de ronda",
        "expected_key": "game_snapshot",
        "zero_keyword_overlap": True,
    },
]

FIXTURE_RULES_ONLY_WARMUP: list[dict[str, str]] = [
    {"project": "billing-api", "query": "redis cache eviction policy ttl jitter memoize key prefix"},
    {"project": "pos-sync", "query": "warehouse barcode stock lot recount promo recipe wholesale price"},
    {"project": "web-client", "query": "mobile viewport modal drawer webgl canvas shader amharic oromo font"},
    {"project": "pos-sync", "query": "storefront delivery pickup customer loyalty credit booking calendar"},
    {"project": "ops-infra", "query": "cargo clippy worktree ssh tailscale hub telemetry flamegraph profiling"},
    {"project": "search-core", "query": "sqlite fts5 tokenizer reciprocal rank fusion graph impact analyzer"},
    {"project": "search-core", "query": "sqlite wal checkpoint tip archiving"},
]

FIXTURE_RULES_ONLY_PROBE: dict[str, Any] = {
    "project": "webhook-relay",
    "query": "webhook hmac signature verification dashboard overview",
    "expected_rule_keys": ["rules_only_rule", "rules_only_gotcha"],
    "forbidden_note_keys": ["rules_only_note"],
}


def normalize_tokens(text: str) -> set[str]:
    decomposed = unicodedata.normalize("NFD", text.lower())
    stripped = "".join(ch for ch in decomposed if unicodedata.category(ch) != "Mn")
    return {tok for tok in re.findall(r"[a-z0-9]+", stripped) if len(tok) >= 2}


def percentile(values: list[float], pct: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (pct / 100.0) * (len(ordered) - 1)
    lo = math.floor(rank)
    hi = math.ceil(rank)
    if lo == hi:
        return ordered[lo]
    frac = rank - lo
    return ordered[lo] + (ordered[hi] - ordered[lo]) * frac


def detect_iron_binary(explicit: str | None) -> Path:
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if not p.is_file():
            raise FileNotFoundError(f"iron binary not found at {p}")
        return p

    repo_root = Path(__file__).resolve().parent.parent
    candidates: list[Path] = []

    cargo_target = os.environ.get("CARGO_TARGET_DIR")
    if cargo_target:
        base = Path(cargo_target).expanduser()
        candidates.extend([base / "release" / "iron", base / "debug" / "iron"])

    candidates.extend([
        repo_root / "target" / "release" / "iron",
        repo_root / "target" / "debug" / "iron",
    ])

    cache_root = Path.home() / ".cache" / "cargo-targets"
    if cache_root.is_dir():
        for profile in ("release", "debug"):
            for found in sorted(cache_root.glob(f"*/{profile}/iron"), key=lambda p: p.stat().st_mtime, reverse=True):
                candidates.append(found)

    which_iron = shutil.which("iron")
    if which_iron:
        candidates.append(Path(which_iron))

    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand.resolve()

    raise FileNotFoundError(
        "could not locate `iron` binary; build with `cargo build` or pass `--iron /path/to/iron`"
    )


def run_iron(
    iron_bin: Path,
    db_path: Path,
    args: list[str],
    stdin_text: str | None = None,
    timeout_s: float = 30.0,
) -> tuple[int, str, str, float]:
    cmd = [str(iron_bin), "--db", str(db_path), *args]
    t0 = time.perf_counter()
    proc = subprocess.run(
        cmd,
        input=stdin_text,
        text=True,
        capture_output=True,
        timeout=timeout_s,
        check=False,
    )
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    return proc.returncode, proc.stdout, proc.stderr, elapsed_ms


def seed_fixture_db(iron_bin: Path, db_path: Path) -> dict[str, dict[str, str]]:
    """Seeds FIXTURE_RECORDS via real `iron memory remember` and builds semantic index."""
    key_to_record: dict[str, dict[str, str]] = {}
    for rec in FIXTURE_RECORDS:
        rc, out, err, _ = run_iron(
            iron_bin,
            db_path,
            [
                "memory",
                "remember",
                "--title",
                rec["title"],
                "--content",
                rec["content"],
                "--project",
                rec["project"],
                "--kind",
                rec["kind"],
                "--agent",
                "bench-fixture",
            ],
        )
        if rc != 0:
            raise RuntimeError(f"failed seeding fixture record {rec['key']}: {err or out}")
        payload = json.loads(out)
        rec_id = payload["id"]
        key_to_record[rec["key"]] = {**rec, "id": rec_id}

    # Build/normalize semantic index & auto-links cleanly inside the temp dir.
    rc, out, err, _ = run_iron(iron_bin, db_path, ["memory", "sleep"])
    if rc != 0:
        raise RuntimeError(f"failed running `iron memory sleep` on fixture: {err or out}")
    return key_to_record


def copy_source_db(src_db: Path, tmp_dir: Path) -> Path:
    """Copies source DB + sibling sidecars into tmp_dir without mutating source."""
    src_db = src_db.expanduser().resolve()
    if not src_db.is_file():
        raise FileNotFoundError(f"source database not found: {src_db}")

    dst_db = tmp_dir / src_db.name
    shutil.copy2(src_db, dst_db)

    src_dir = src_db.parent
    # Copy SQLite WAL/SHM siblings if present so open transactions are consistent.
    for suffix in ("-wal", "-shm"):
        sib = src_dir / f"{src_db.name}{suffix}"
        if sib.is_file():
            shutil.copy2(sib, tmp_dir / sib.name)

    # Copy read-only sidecars (explicitly NOT hook-sessions.json/lock so replay starts fresh).
    for sidecar in (
        "semantic.idx",
        "intelligence.json",
        "archive.db",
        "archive.db-wal",
        "archive.db-shm",
        "aliases.json",
    ):
        sib = src_dir / sidecar
        if sib.is_file():
            shutil.copy2(sib, tmp_dir / sidecar)

    return dst_db


def parse_hook_context(stdout: str) -> tuple[str, list[dict[str, str]]]:
    """Parses Claude hook JSON output -> (additionalContext, [{kind, id, rest}])."""
    if not stdout.strip():
        return "", []
    data = json.loads(stdout)
    ctx = (
        data.get("hookSpecificOutput", {}).get("additionalContext", "")
        if isinstance(data, dict)
        else ""
    )
    items: list[dict[str, str]] = []
    for line in ctx.splitlines():
        m = HOOK_LINE_RE.match(line.strip())
        if m:
            items.append({"kind": m.group(1), "id": m.group(2), "rest": m.group(3)})
    return ctx, items


def derive_db_probe_cases(db_path: Path, limit: int = 10) -> tuple[list[dict[str, Any]], dict[str, Any] | None]:
    """Derives read-only topical & rules-only probe cases from an existing DB when --cases is omitted."""
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        cur = conn.cursor()
        rows = cur.execute(
            """
            SELECT r.id, r.kind, r.project, r.title
            FROM records r
            LEFT JOIN record_stats s ON s.record_id = r.id
            WHERE r.source_type IN ('markdown', 'iron')
              AND COALESCE(s.status, 'active') != 'superseded'
              AND length(trim(r.title)) >= 12
            ORDER BY r.updated_at DESC
            LIMIT 80
            """
        ).fetchall()
        rule_row = next((r for r in rows if r[1] in RULES_KINDS), None)
        if rule_row is None:
            rule_row = cur.execute(
                """
                SELECT r.id, r.kind, r.project, r.title
                FROM records r
                LEFT JOIN record_stats s ON s.record_id = r.id
                WHERE r.source_type IN ('markdown', 'iron')
                  AND COALESCE(s.status, 'active') != 'superseded'
                  AND r.kind IN ('correction', 'gotcha', 'decision')
                  AND length(trim(r.title)) >= 12
                ORDER BY r.updated_at DESC
                LIMIT 1
                """
            ).fetchone()
    finally:
        conn.close()

    recall_cases: list[dict[str, Any]] = []
    seen_titles: set[str] = set()
    for rec_id, kind, project, title in rows:
        norm = title.strip().lower()
        if norm in seen_titles:
            continue
        seen_titles.add(norm)
        recall_cases.append(
            {
                "name": f"db-{len(recall_cases) + 1}-{kind}",
                "lang": "auto",
                "project": project,
                "query": title,
                "expected_ids": [rec_id],
                "expected_title_substrings": [title[:40]],
                "zero_keyword_overlap": False,
            }
        )
        if len(recall_cases) >= limit:
            break

    # Pick a rule record for RulesOnly probing if one exists in the DB.
    rules_probe: dict[str, Any] | None = None
    if rule_row is not None:
        r_id, _, r_proj, r_title = rule_row
        warmup = [
            {"project": r[2], "query": r[3]}
            for r in rows
            if r[0] != r_id
        ][:8]
        rules_probe = {
            "project": r_proj,
            "query": r_title,
            "expected_ids": [r_id],
            "warmup_prompts": warmup,
        }
    return recall_cases, rules_probe


def run_filler_benchmark(
    iron_bin: Path,
    db_path: Path,
    filler_prompts: list[dict[str, str]],
) -> dict[str, Any]:
    latencies: list[float] = []
    failures: list[dict[str, Any]] = []
    silent_count = 0

    for idx, item in enumerate(filler_prompts):
        label = item.get("label", f"filler-{idx + 1}")
        prompt = item["prompt"]
        payload = json.dumps(
            {
                "session_id": f"bench-filler-{idx}",
                "project": "billing-api",
                "prompt": prompt,
            }
        )
        rc, stdout, stderr, elapsed_ms = run_iron(
            iron_bin,
            db_path,
            ["hook", "claude", "user-prompt-submit"],
            stdin_text=payload,
        )
        latencies.append(elapsed_ms)
        out_bytes = len(stdout.encode("utf-8"))
        if rc == 0 and out_bytes == 0:
            silent_count += 1
        else:
            failures.append(
                {
                    "label": label,
                    "prompt": prompt,
                    "exit_code": rc,
                    "stdout_bytes": out_bytes,
                    "stdout_preview": stdout[:200],
                    "stderr_preview": stderr[:200],
                }
            )

    total = len(filler_prompts)
    rate = (silent_count / total) if total else 1.0
    return {
        "total": total,
        "silent": silent_count,
        "leaked": len(failures),
        "silence_rate": round(rate, 4),
        "p50_ms": round(percentile(latencies, 50), 2),
        "p95_ms": round(percentile(latencies, 95), 2),
        "failures": failures,
    }


def match_rank(
    returned_ids: list[str],
    returned_texts: list[str],
    expected_ids: set[str],
    expected_substrings: list[str],
) -> int | None:
    """Returns 1-based rank of first matching hit, or None."""
    for idx, rid in enumerate(returned_ids, start=1):
        if rid in expected_ids:
            return idx
        if expected_substrings and idx - 1 < len(returned_texts):
            low = returned_texts[idx - 1].lower()
            if any(sub.lower() in low for sub in expected_substrings):
                return idx
    return None


def summarize_recall_slice(results: list[dict[str, Any]], key: str) -> dict[str, Any]:
    if not results:
        return {
            "count": 0,
            "recall_at_3": 0.0,
            "mrr": 0.0,
            "p50_ms": 0.0,
            "p95_ms": 0.0,
            "avg_injected_bytes": 0.0,
        }
    hits_at_3 = sum(1 for r in results if r[key]["rank"] is not None and r[key]["rank"] <= 3)
    mrr = sum((1.0 / r[key]["rank"]) if r[key]["rank"] is not None else 0.0 for r in results) / len(results)
    lats = [r[key]["latency_ms"] for r in results]
    injected = [r[key]["bytes"] for r in results]
    return {
        "count": len(results),
        "hits_at_3": hits_at_3,
        "recall_at_3": round(hits_at_3 / len(results), 4),
        "mrr": round(mrr, 4),
        "p50_ms": round(percentile(lats, 50), 2),
        "p95_ms": round(percentile(lats, 95), 2),
        "avg_injected_bytes": round(sum(injected) / len(injected), 1),
    }


def run_recall_benchmark(
    iron_bin: Path,
    db_path: Path,
    cases: list[dict[str, Any]],
    fixture_records: dict[str, dict[str, str]] | None,
) -> dict[str, Any]:
    case_results: list[dict[str, Any]] = []
    overlap_violations: list[dict[str, Any]] = []

    for idx, case in enumerate(cases):
        name = case.get("name", f"case-{idx + 1}")
        lang = case.get("lang", "en")
        project = case.get("project")
        query = case["query"]

        expected_ids: set[str] = set(case.get("expected_ids", []))
        expected_subs: list[str] = list(case.get("expected_title_substrings", []))
        expected_key = case.get("expected_key")
        if expected_key and fixture_records and expected_key in fixture_records:
            target = fixture_records[expected_key]
            expected_ids.add(target["id"])
            expected_subs.append(target["title"])
            if case.get("zero_keyword_overlap"):
                q_toks = normalize_tokens(query)
                doc_toks = normalize_tokens(target["title"] + " " + target["content"])
                shared = sorted(q_toks & doc_toks)
                if shared:
                    overlap_violations.append(
                        {"case": name, "shared_tokens": shared}
                    )

        # 1) Hook replay (`iron hook claude user-prompt-submit`)
        hook_payload: dict[str, Any] = {
            "session_id": f"bench-recall-{idx}",
            "prompt": query,
        }
        if project:
            hook_payload["project"] = project
        rc_h, out_h, err_h, lat_h = run_iron(
            iron_bin,
            db_path,
            ["hook", "claude", "user-prompt-submit"],
            stdin_text=json.dumps(hook_payload),
        )
        ctx_text, hook_items = ("", [])
        if rc_h == 0 and out_h.strip():
            ctx_text, hook_items = parse_hook_context(out_h)
        hook_ids = [it["id"] for it in hook_items]
        hook_texts = [it["rest"] for it in hook_items]
        hook_rank = match_rank(hook_ids, hook_texts, expected_ids, expected_subs)

        # 2) Context CLI (`iron context <query> --source curated --limit 5`)
        ctx_args = ["context", query, "--source", "curated", "--limit", "5"]
        if project:
            ctx_args.extend(["--project", project])
        rc_c, out_c, err_c, lat_c = run_iron(iron_bin, db_path, ctx_args)
        ctx_ids: list[str] = []
        ctx_titles: list[str] = []
        if rc_c == 0 and out_c.strip():
            parsed_c = json.loads(out_c)
            for item in parsed_c.get("results", []):
                ctx_ids.append(str(item.get("id", "")))
                ctx_titles.append(str(item.get("title", "")))
        ctx_rank = match_rank(ctx_ids, ctx_titles, expected_ids, expected_subs)

        case_results.append(
            {
                "name": name,
                "lang": lang,
                "project": project,
                "zero_keyword_overlap": bool(case.get("zero_keyword_overlap", False)),
                "expected_ids": sorted(expected_ids),
                "hook": {
                    "exit_code": rc_h,
                    "rank": hook_rank,
                    "returned_ids": hook_ids,
                    "bytes": len(ctx_text.encode("utf-8")),
                    "latency_ms": round(lat_h, 2),
                    "error": err_h.strip() if rc_h != 0 else "",
                },
                "context": {
                    "exit_code": rc_c,
                    "rank": ctx_rank,
                    "returned_ids": ctx_ids[:5],
                    "bytes": len(out_c.encode("utf-8")),
                    "latency_ms": round(lat_c, 2),
                    "error": err_c.strip() if rc_c != 0 else "",
                },
            }
        )

    en_cases = [r for r in case_results if r["lang"] == "en"]
    es_cases = [r for r in case_results if r["lang"] == "es"]

    return {
        "hook": {
            "overall": summarize_recall_slice(case_results, "hook"),
            "en": summarize_recall_slice(en_cases, "hook"),
            "es_cross_lingual": summarize_recall_slice(es_cases, "hook"),
        },
        "context": {
            "overall": summarize_recall_slice(case_results, "context"),
            "en": summarize_recall_slice(en_cases, "context"),
            "es_cross_lingual": summarize_recall_slice(es_cases, "context"),
        },
        "zero_overlap_violations": overlap_violations,
        "cases": case_results,
    }


def run_rules_only_benchmark(
    iron_bin: Path,
    db_path: Path,
    probe: dict[str, Any] | None,
    fixture_records: dict[str, dict[str, str]] | None,
) -> dict[str, Any]:
    if probe is None:
        return {
            "ran": False,
            "passed": True,
            "reason": "no rule records available in target DB to verify RulesOnly mode",
        }

    session_id = "bench-rules-only-session"
    warmup_prompts = probe.get("warmup_prompts", [])
    warmup_turns = 0
    accumulated_bytes = 0

    for wp in warmup_prompts:
        payload: dict[str, Any] = {
            "session_id": session_id,
            "prompt": wp["query"],
        }
        if wp.get("project"):
            payload["project"] = wp["project"]
        rc, out, _, _ = run_iron(
            iron_bin,
            db_path,
            ["hook", "claude", "user-prompt-submit"],
            stdin_text=json.dumps(payload),
        )
        if rc == 0 and out.strip():
            ctx, _ = parse_hook_context(out)
            accumulated_bytes += len(ctx.encode("utf-8"))
            warmup_turns += 1
        if accumulated_bytes >= DEFAULT_SESSION_BUDGET_BYTES:
            break

    exhausted_via = "natural_turns"
    sessions_file = db_path.parent / "hook-sessions.json"
    if accumulated_bytes < DEFAULT_SESSION_BUDGET_BYTES:
        # In small custom --db corpora where <6 KB of distinct records exist,
        # advance ONLY the throwaway copy's session counter to 6000 B.
        state: dict[str, Any] = {"version": 1, "sessions": {}}
        if sessions_file.is_file():
            state = json.loads(sessions_file.read_text(encoding="utf-8"))
        entry = state.setdefault("sessions", {}).setdefault(
            session_id,
            {
                "updated_at": int(time.time() * 1000),
                "injected_bytes": 0,
                "rules_only_turns": 0,
                "injected_ids": [],
            },
        )
        entry["updated_at"] = int(time.time() * 1000)
        entry["injected_bytes"] = max(int(entry.get("injected_bytes", 0)), DEFAULT_SESSION_BUDGET_BYTES)
        entry["rules_only_turns"] = 0
        # Ensure warmup on a tiny DB did not already mark the target rule record as injected.
        probe_expected = set(probe.get("expected_ids", []))
        if probe_expected:
            entry["injected_ids"] = [
                rid for rid in entry.get("injected_ids", []) if rid not in probe_expected
            ]
        sessions_file.write_text(json.dumps(state), encoding="utf-8")
        accumulated_bytes = int(entry["injected_bytes"])
        exhausted_via = "seeded_copy_session_state"

    probe_payload: dict[str, Any] = {
        "session_id": session_id,
        "prompt": probe["query"],
    }
    if probe.get("project"):
        probe_payload["project"] = probe["project"]

    rc, out, err, lat_ms = run_iron(
        iron_bin,
        db_path,
        ["hook", "claude", "user-prompt-submit"],
        stdin_text=json.dumps(probe_payload),
    )
    ctx_text, items = ("", [])
    if rc == 0 and out.strip():
        ctx_text, items = parse_hook_context(out)

    ctx_bytes = len(ctx_text.encode("utf-8"))
    kinds = [it["kind"] for it in items]
    ids = [it["id"] for it in items]
    has_rules_header = "RulesOnly budget mode" in ctx_text
    within_cap = 0 < ctx_bytes <= RULES_ONLY_CAP_BYTES
    only_rules = bool(items) and all(k in RULES_KINDS for k in kinds)

    forbidden_ids: set[str] = set(probe.get("forbidden_ids", []))
    if fixture_records:
        for fk in probe.get("forbidden_note_keys", []):
            if fk in fixture_records:
                forbidden_ids.add(fixture_records[fk]["id"])
    no_forbidden_notes = not (set(ids) & forbidden_ids)

    passed = (
        rc == 0
        and has_rules_header
        and within_cap
        and only_rules
        and no_forbidden_notes
    )

    return {
        "ran": True,
        "passed": passed,
        "exhausted_via": exhausted_via,
        "warmup_turns": warmup_turns,
        "pre_probe_injected_bytes": accumulated_bytes,
        "probe_exit_code": rc,
        "probe_latency_ms": round(lat_ms, 2),
        "injected_bytes": ctx_bytes,
        "cap_bytes": RULES_ONLY_CAP_BYTES,
        "has_rules_only_header": has_rules_header,
        "injected_kinds": kinds,
        "injected_ids": ids,
        "only_rule_kinds": only_rules,
        "excluded_plain_notes": no_forbidden_notes,
        "error": err.strip() if rc != 0 else "",
    }


def load_custom_cases(path: Path) -> dict[str, Any]:
    raw = json.loads(path.expanduser().read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("--cases JSON root must be an object")
    return raw


def render_summary_table(report: dict[str, Any]) -> str:
    lines: list[str] = []
    meta = report["meta"]
    filler = report["filler_silence"]
    recall_hook = report["recall"]["hook"]
    recall_ctx = report["recall"]["context"]
    rules = report["rules_only"]
    gates = report["gates"]

    lines.append("Iron Stack Offline Recall & Silence Benchmark")
    lines.append("=" * 78)
    lines.append(f"Mode      : {meta['mode']} (source_mutated=False)")
    lines.append(f"Binary    : {meta['iron_binary']}")
    if meta.get("source_db"):
        lines.append(f"Source DB : {meta['source_db']} (replayed on isolated temp copy)")
    lines.append("-" * 78)
    lines.append(
        f"{'Dimension':<30} {'Score / Result':<24} {'Latency p50/p95':<16} {'Status'}"
    )
    lines.append("-" * 78)

    filler_pct = f"{filler['silence_rate'] * 100:.1f}% ({filler['silent']}/{filler['total']})"
    filler_lat = f"{filler['p50_ms']:.1f}/{filler['p95_ms']:.1f} ms"
    filler_ok = "PASS" if gates["filler_silence_ok"] else "FAIL"
    lines.append(f"{'1. Filler Silence Rate':<30} {filler_pct:<24} {filler_lat:<16} {filler_ok}")

    ov = recall_hook["overall"]
    ov_score = f"R@3={ov['recall_at_3']:.2f} MRR={ov['mrr']:.2f}"
    ov_lat = f"{ov['p50_ms']:.1f}/{ov['p95_ms']:.1f} ms"
    ov_ok = "PASS" if gates["recall_ok"] else "FAIL"
    lines.append(f"{'2a. Hook Recall (All)':<30} {ov_score:<24} {ov_lat:<16} {ov_ok}")

    en = recall_hook["en"]
    if en["count"]:
        en_score = f"R@3={en['recall_at_3']:.2f} MRR={en['mrr']:.2f}"
        en_lat = f"{en['p50_ms']:.1f}/{en['p95_ms']:.1f} ms"
        lines.append(f"{'    Hook Recall (EN)':<30} {en_score:<24} {en_lat:<16} n={en['count']}")

    es = recall_hook["es_cross_lingual"]
    if es["count"]:
        es_score = f"R@3={es['recall_at_3']:.2f} MRR={es['mrr']:.2f}"
        es_lat = f"{es['p50_ms']:.1f}/{es['p95_ms']:.1f} ms"
        lines.append(f"{'    Hook Recall (ES 0-overlap)':<30} {es_score:<24} {es_lat:<16} n={es['count']}")

    cv = recall_ctx["overall"]
    if cv["count"]:
        cv_score = f"R@3={cv['recall_at_3']:.2f} MRR={cv['mrr']:.2f}"
        cv_lat = f"{cv['p50_ms']:.1f}/{cv['p95_ms']:.1f} ms"
        lines.append(f"{'2b. Context CLI Recall (All)':<30} {cv_score:<24} {cv_lat:<16} n={cv['count']}")

    if rules.get("ran"):
        n_rules = len(rules["injected_ids"])
        rule_word = "rule" if n_rules == 1 else "rules"
        r_score = f"{rules['injected_bytes']}B <= {rules['cap_bytes']}B ({n_rules} {rule_word})"
        r_lat = f"{rules['probe_latency_ms']:.1f} ms"
        r_ok = "PASS" if gates["rules_only_ok"] else "FAIL"
        lines.append(f"{'3. RulesOnly Budget (>6KB)':<30} {r_score:<24} {r_lat:<16} {r_ok}")
    else:
        lines.append(f"{'3. RulesOnly Budget (>6KB)':<30} {'skipped':<24} {'-':<16} SKIP")

    lines.append("-" * 78)
    lines.append(
        f"Avg hook injected bytes: {ov['avg_injected_bytes']:.1f} B | "
        f"RulesOnly warmup: {rules.get('exhausted_via', 'n/a')} "
        f"({rules.get('warmup_turns', 0)} turns, {rules.get('pre_probe_injected_bytes', 0)} B)"
    )

    if filler["failures"]:
        lines.append("\nFiller silence leaks:")
        for fail in filler["failures"]:
            lines.append(
                f"  - [{fail['label']}] prompt={fail['prompt']!r} "
                f"rc={fail['exit_code']} bytes={fail['stdout_bytes']}"
            )

    misses = [
        c for c in report["recall"]["cases"]
        if c["hook"]["rank"] is None or c["hook"]["rank"] > 3
    ]
    if misses:
        lines.append("\nHook recall@3 misses:")
        for m in misses:
            lines.append(
                f"  - [{m['name']}] ({m['lang']}) expected={m['expected_ids']} "
                f"got={m['hook']['returned_ids']}"
            )

    if report["recall"]["zero_overlap_violations"]:
        lines.append("\nZero-overlap fixture violations:")
        for v in report["recall"]["zero_overlap_violations"]:
            lines.append(f"  - [{v['case']}] shared={v['shared_tokens']}")

    verdict = "PASS" if gates["overall_pass"] else "FAIL"
    lines.append(f"\nOverall Verdict: {verdict}")
    return "\n".join(lines)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Offline signal-to-noise recall & silence replay benchmark for iron-stack."
    )
    mode_grp = parser.add_mutually_exclusive_group()
    mode_grp.add_argument(
        "--fixture",
        action="store_true",
        help="Run against a fresh seeded bilingual EN/ES fixture DB (default when --db is omitted).",
    )
    mode_grp.add_argument(
        "--db",
        type=Path,
        help="Path to an existing Iron SQLite DB (copied to a temp dir; source is never mutated).",
    )
    parser.add_argument(
        "--iron",
        type=str,
        default=None,
        help="Path to the `iron` binary (auto-detected from local cargo targets or PATH if omitted).",
    )
    parser.add_argument(
        "--cases",
        type=Path,
        default=None,
        help="Optional JSON file defining custom filler_prompts, recall_cases, and/or rules_only_probe.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON report to stdout.",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Optional file path to also write the JSON report while printing the summary table.",
    )
    parser.add_argument(
        "--min-silence-rate",
        type=float,
        default=1.0,
        help="Minimum required filler silence rate in [0, 1] (default: 1.0).",
    )
    parser.add_argument(
        "--min-recall",
        type=float,
        default=0.85,
        help="Minimum required hook Recall@3 in fixture mode (default: 0.85).",
    )
    parser.add_argument(
        "--min-mrr",
        type=float,
        default=0.70,
        help="Minimum required hook MRR in fixture mode (default: 0.70).",
    )
    parser.add_argument(
        "--no-fail",
        action="store_true",
        help="Always exit 0 even when benchmark quality gates fail.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv if argv is not None else sys.argv[1:])
    iron_bin = detect_iron_binary(args.iron)
    use_fixture = args.db is None

    custom: dict[str, Any] = {}
    if args.cases is not None:
        custom = load_custom_cases(args.cases)

    with tempfile.TemporaryDirectory(prefix="iron-bench-recall-") as tmp:
        tmp_dir = Path(tmp)
        fixture_records: dict[str, dict[str, str]] | None = None

        if use_fixture:
            work_db = tmp_dir / "memory.db"
            fixture_records = seed_fixture_db(iron_bin, work_db)
            recall_cases = custom.get("recall_cases", FIXTURE_RECALL_CASES)
            rules_probe: dict[str, Any] | None = custom.get(
                "rules_only_probe",
                {
                    **FIXTURE_RULES_ONLY_PROBE,
                    "warmup_prompts": FIXTURE_RULES_ONLY_WARMUP,
                },
            )
        else:
            work_db = copy_source_db(args.db, tmp_dir)
            if "recall_cases" in custom or "rules_only_probe" in custom:
                derived_recall, derived_rules = derive_db_probe_cases(work_db)
                recall_cases = custom.get("recall_cases", derived_recall)
                rules_probe = custom.get("rules_only_probe", derived_rules)
            else:
                recall_cases, rules_probe = derive_db_probe_cases(work_db)

        raw_fillers = custom.get("filler_prompts", DEFAULT_FILLER_PROMPTS)
        filler_prompts: list[dict[str, str]] = [
            {"label": f"custom-{i + 1}", "prompt": item}
            if isinstance(item, str)
            else item
            for i, item in enumerate(raw_fillers)
        ]

        filler_report = run_filler_benchmark(iron_bin, work_db, filler_prompts)
        recall_report = run_recall_benchmark(iron_bin, work_db, recall_cases, fixture_records)
        rules_report = run_rules_only_benchmark(iron_bin, work_db, rules_probe, fixture_records)

    filler_ok = filler_report["silence_rate"] >= args.min_silence_rate
    hook_overall = recall_report["hook"]["overall"]
    hook_es = recall_report["hook"]["es_cross_lingual"]
    overlap_ok = len(recall_report["zero_overlap_violations"]) == 0

    if use_fixture:
        recall_ok = (
            hook_overall["count"] > 0
            and hook_overall["recall_at_3"] >= args.min_recall
            and hook_overall["mrr"] >= args.min_mrr
            and (hook_es["count"] == 0 or hook_es["recall_at_3"] >= args.min_recall)
            and overlap_ok
        )
        rules_ok = (
            bool(rules_report.get("ran"))
            and bool(rules_report.get("passed"))
            and (args.cases is not None or rules_report.get("exhausted_via") == "natural_turns")
        )
    else:
        recall_ok = (
            overlap_ok
            and (
                hook_overall["count"] == 0
                or args.cases is None
                or (
                    hook_overall["recall_at_3"] >= args.min_recall
                    and hook_overall["mrr"] >= args.min_mrr
                )
            )
        )
        rules_ok = (not rules_report.get("ran")) or bool(rules_report.get("passed"))

    overall_pass = filler_ok and recall_ok and rules_ok

    report: dict[str, Any] = {
        "meta": {
            "mode": "fixture" if use_fixture else "db_copy",
            "iron_binary": str(iron_bin),
            "source_db": str(args.db.expanduser().resolve()) if args.db else None,
            "source_mutated": False,
        },
        "filler_silence": filler_report,
        "recall": recall_report,
        "rules_only": rules_report,
        "gates": {
            "min_silence_rate": args.min_silence_rate,
            "min_recall_at_3": args.min_recall,
            "min_mrr": args.min_mrr,
            "filler_silence_ok": filler_ok,
            "zero_overlap_ok": overlap_ok,
            "recall_ok": recall_ok,
            "rules_only_ok": rules_ok,
            "overall_pass": overall_pass,
        },
    }

    if args.json_out is not None:
        args.json_out.expanduser().write_text(
            json.dumps(report, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )

    if args.json:
        print(json.dumps(report, indent=2, ensure_ascii=False))
    else:
        print(render_summary_table(report))

    if overall_pass or args.no_fail:
        return 0
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
