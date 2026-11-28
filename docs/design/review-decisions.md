# iron evolve — review decisions (2026-11-28)

Decider pass over `review-egm-design.md` (D-*) and `review-egm-codebase-details.md` (C-*). The revised design is `iron-evolve.md` (rev 2).

Counts: FIX 38, CONTEST 0 whole findings (3 sub-points contested inside D-B4, D-M6, C-M4), ESCALATE 0.

Checked against the harness while deciding: `ledger.sh` row schema and `repo_key`; `capture-correction.sh` counter and journal write; `queue.sh` accept/apply/`cmd_count`; `reflect.py` `FIELDS` and `append_proposals`; `sync.sh` `KNOWLEDGE`; the five SessionStart hooks; `src/sleep.rs::run`. Journal, last 30 days on this device: 205 sessions with a journal row, 20 with a correction.

| ID | Finding | Decision | Change in the design |
|---|---|---|---|
| D-B1 | Verdicts/corrections not traceable to a variant | FIX | Data model: exposure row per SessionStart `(session, trial_id, arm, repo, host, ts)`; `session` added to `ledger.sh record`; corrections come from a new per-event row keyed by session; window-based memory fitness removed. |
| D-B2 | Concurrent challengers collinear, no control | FIX | MVP scope: one active trial globally; Assignment: 50/50 per session by `sha256(trial_id:session_id)`; concurrency moved to Later with independent coins. |
| D-B3 | Before/after bias (regression to the mean) | FIX | Out of scope lists before/after scoring incl. the 72 applied changes; decisions only from concurrent arms; evolve never proposes champion rollback. |
| D-B4 | Agent writes its own fitness (Goodhart) | FIX (one sub-point reduced) | Guards G1–G3 block promotion; NEEDS-FIXES never a failure; lint bans measurement terms. Reduced: the UserPromptSubmit hook records turns and a regex `pushback` flag as a cross-check (G2), not as the primary metric — a regex is too crude to be the decision metric, and an LLM detector breaks zero-LLM and the cost limit. The doc states that the primary metric is agent-captured. |
| D-B5 | Injected text has no trust boundary | FIX (settled per owner decision 1) | Owner approves the exact text once with `queue.sh trial <id>` (sha256-bound, re-checked at each injection); after that evolve starts and ends trials alone. Guardrail denies trial verbs and active-file writes from agent tool calls; lint; auto class removed. |
| D-M1 | Most bridge input not injectable; modified rules conflict | FIX | Gene class `instruction` only, additive, ≤1024 bytes; `queue.sh trial` refuses other `gene_class`; modify/remove trials out of scope. |
| D-M2 | No sample size, power or stopping rule | FIX | Decision rule table: ≥80 eligible sessions per arm and ≥21 days, one decision look, 45-day expiry, one-sided Fisher exact p ≤ 0.10, MDE printed; power section with measured baseline. |
| D-M3 | Gene-to-correction matching undefined | FIX | Primary metric is the all-corrections session rate; categories pass an alias map and are diagnostic only. |
| D-M4 | Ledger data quality breaks scoping | FIX | `ledger.sh record` validates kind/result enums and absolute git root; reader whitelists and prints rejected-row count; global scope with repo recorded as a stratum. |
| D-M5 | Memory fitness circular | FIX | Memory terms dropped; reuse table says why. |
| D-M6 | Rollback/promotion state under-specified | FIX (two sub-points changed) | Two rollback kinds defined; kill switch; 45-day expiry; arm persists because it is a function of the session id. Changed: promotion completes at `queue.sh apply` (stamped), not on hash detection, because the owner may reword and injection already stopped at the decision. Contested sub-point: a "removal trial" of a champion is impossible with additive injection, so champion revert stays with relearn/reflector via the queue. |
| D-M7 | Counterfactual replay pattern not reused | FIX | Later: second domain = deterministic replay for hook/guardrail proposals, modeled on `src/graph/suggest.rs`; never live. |
| D-M8 | Reflector loop/race | FIX | All queue writes go through `queue.sh` / `append_proposals` under `.queue.lock`; trial entries stay in pending then move to applied.json so existing dedup covers them; reflector brief carries the active trial and tags challenger-arm evidence. |
| D-m1 | "Zero-LLM measurement" overstated | FIX | Signals section states the primary metric is agent-captured; deterministic turn/pushback hook added. |
| D-m2 | Scoring inside sleep extends the lock | FIX | Separate `iron-evolve-score` unit at 04:45; `src/sleep.rs` untouched. |
| D-m3 | SessionStart hook must fail open, be fast, enforce cap | FIX | Hook spec: fail open, <300 ms, no ssh, 1024-byte cap enforced in the hook. |
| D-m4 | Safety rule 4 vague | FIX | Replaced: evolve.db is hub-only, not synced or exported; the synced files hold no prompt text. |
| D-m5 | Lineage must allow offline reproduction | FIX | evolve.db tables store text hash, approver host/time, per-session facts, rejected-row count and test inputs. |
| C-B1 | Ledger has no FAIL; fitness matches nothing | FIX | Reuse table states the real vocabulary; one normalization shared with `iron_outcome_for` (adds `NEEDS_FIXES`); PARTIALLY_VERIFIED and outcome:* neutral; unknown kinds rejected on write and skipped on read. |
| C-B2 | corrections.json is a counter | FIX | Source is the new `correction` event row in `evolve-events.jsonl` (session, repo, category, host); alias map; no per-gene matching (see D-M3), so no `target` argument is added. |
| C-M1 | Memory outcomes have no history, duplicate events | FIX | Dropped from fitness. |
| C-M2 | Escaped row ts is discovery time | FIX | G1 attributes an escape to the session of the verify row for the culprit sha; unattributable rows counted. |
| C-M3 | accept/apply changes no file; apply time unrecorded | FIX | Reuse table corrected; `queue.sh apply` stamps `appliedAt` and `commit`; promotion is a pending proposal the owner implements; dismissed entries are never scored (nothing historical is). |
| C-M4 | No stable gene key or target class | FIX (reduced) | `gene_class` added to `FIELDS` and prompt.md; status `trial` added to queue.sh and the TUI; `cmd_count` stays pending-only. Reduced: no separate `gene_key` field in the MVP — the proposal id is the key while each gene has one variant; `parent_trial_id` covers lineage. |
| C-M5 | Pending-queue write contract missing | FIX | `queue.sh propose` → `reflect.py append` (same lock and schema); title `evolve <outcome> <proposal_id> <trial_id>` is unique; numbers go in `evidence`. |
| C-M6 | Sleep wiring and cross-device data | FIX | Hub scores from a separate unit with `--claude-root`; own lock on evolve.db; `evolve-events.jsonl` and `evolve-active.json` added to sync `KNOWLEDGE`, so off-hub corrections and exposures reach the hub. |
| C-M7 | Scope key mismatch; no control | FIX | Exposure `repo` uses the ledger `repo_key`; control is the randomized 50 % arm; N and the test are defined. |
| C-M8 | Existing post-apply measurement not listed | FIX | Reuse table adds relearn and the reflector escaped weighting; "nobody measures" reworded to "applied blind". |
| C-M9 | Review rounds counted against good work | FIX | NEEDS-FIXES is never a failure; last verdict per (repo, branch, kind) and rounds-to-PASS shown as diagnostics. |
| C-M10 | Rollback rules contradict | FIX | Trial stop vs champion revert defined separately. |
| C-m1 | "77 entries" drifts | FIX | "72 applied, 5 dismissed on 2026-11-28". |
| C-m2 | Hook output format and source handling | FIX | Plain stdout; runs on startup, resume and compact; exposure row per event. |
| C-m3 | Graph safe-learning described wrongly | FIX | Reuse table: file sits next to memory.db, auto-applies, logs accepted only; graph rules stay outside evolve. |
| C-m4 | evolve.db location/sync/privacy | FIX | `~/.local/share/iron/evolve.db`, hub only, not synced, rebuildable. |
| C-m5 | escaped result position inconsistent | FIX | G1 keys on `kind=escaped` only. |
| C-m6 | recall / record_stats naming | FIX | The memory row no longer claims a recall-based fitness; it names `record_outcome` and says it is unused. |
| C-m7 | "Normalized by activity" undefined | FIX | Denominator is eligible sessions (exposure row plus ≥1 turn row). |
| C-m8 | No Create/Modify file list | FIX | Files section. |

## Not verified by the decider
- Whether a resumed session keeps its `session_id`. If it does not, a resume is a new unit; the design tolerates that.
- The `relearn` skill and harness-tui were taken from the reviewer's citations, not opened.
- The gap between `corrections.json` (360) and local journal correction rows (49) is unexplained; the design no longer depends on either.
