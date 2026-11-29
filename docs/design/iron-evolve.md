# iron evolve — design (rev 2, 2026-11-28, after EGM review)

Decisions on every review finding: `docs/design/review-decisions.md`.

## Goal
Let the Iron Stack try its own improvement proposals on real work before they become permanent, measure them against a concurrent control, and remember what was tried. Measurement and selection use no LLM. LLMs (the existing reflector) only propose text.

Owner decisions this design implements:
1. Autonomy is "try alone, owner approves". Evolve starts, scores and ends trials by itself, and a trial is only ever session-injected text. Making text permanent, or removing permanent text, goes through the owner in the existing pending queue. There are no auto classes.
2. The owner approves the exact trial text once (`queue.sh trial <id>`). That approval is the only human step before a trial; it settles design-review B5 without asking twice.
3. Low cost: no subagents and no LLM calls in the evolve path. Claude implements it.
4. One owner, two or more devices, one hub (desktop). Every device assigns and logs locally; only the hub scores.

## What already exists (reuse)
| Piece | State today | Role in evolve |
|---|---|---|
| Verdict ledger `~/.claude/verdicts/ledger.jsonl` (`hooks/verdicts/ledger.sh`) | rows `{ts,repo,branch,sha,kind,result,note}`; no session id, no validation; results are `PASS`, `NEEDS-FIXES`/`NEEDS_FIXES`, `VERIFIED`, `NOT-VERIFIED`, `PARTIALLY_VERIFIED`, `CONFIRMED`; there is no `FAIL` row | guard metrics only, after adding `session` and validation |
| Corrections (`hooks/improve/capture-correction.sh`) | `corrections.json` is a counter `{total,byCategory,lastTs}`; per-event data is the journal row (`tag=correction`, has `session`); the journal is not synced between devices | primary metric, from a new synced per-event file |
| Reflector (`hooks/improve/reflect.py`, `prompt.md`) → `pending.json` | `queue.sh accept` only sets `status=accepted`; the owner edits files by hand; `apply`/`deny` move the entry to `applied.json` (72 applied, 5 dismissed on 2026-11-28; apply time is not recorded) | variation source and owner gate |
| `relearn` skill, reflector escaped-verdict weighting (`reflect.py:76-81`) | already review applied lessons against later evidence | stay as they are; they are the path to revert permanent text |
| Memory outcomes (`src/intelligence.rs` `record_outcome`) | in-place counters fed by the ledger and by corrections | not used: no event history, and it would count the same events twice |
| Graph safe learning (`src/graph/suggest.rs`, `graph-learning.jsonl` next to memory.db) | deterministic replay; applies rules without an owner gate; logs accepted rules only | pattern for the later code-gene domain; not a gene in evolve |

Missing piece: a proposal is applied blind. Evolve adds a randomized trial between "proposed" and "permanent".

## MVP scope
In scope: one gene class, `instruction`: an additive text rule of at most 1024 bytes that the owner confirms is not already in CLAUDE.md or a skill. One active trial at a time, across all devices and repos.

Out of scope, by decision:
- Before/after scoring of anything, including the 72 already-applied changes. The reflector fires on signal spikes, so any later period looks better (regression to the mean).
- Concurrent challengers, per-repo trials, memory fitness, category-matched fitness, crossover, auto classes.
- Trials that modify or remove existing permanent text. Injection can only add.
- Hook, guardrail, skill and code proposals. The bridge refuses them; they keep the current accept → build → apply path.

## Data model
**Proposal (pending.json / applied.json).** One new required field, `gene_class ∈ instruction|skill|hook|code|decision`, added to `FIELDS` in `reflect.py` and to `prompt.md`. In the MVP the gene key is the proposal `id`. New status `trial`, with stamps `trialId`, `trialSha` (sha256 of `snippet`), `trialApprovedAt`, `trialApprovedHost`. Entries in `trial` wait in FIFO order. When a trial ends the entry moves to `applied.json` with status `trial-ended` and `reason=<outcome>`, so the reflector's existing dedup never re-proposes it.

**Active trial, `~/.claude/improvements/evolve-active.json`** (synced; written only by `queue.sh`):
`{trial_id, proposal_id, sha256, text, started_at, min_per_arm:80, min_days:21, max_days:45}`. No file means no trial.

**Events, `~/.claude/verdicts/evolve-events.jsonl`** (synced, append-only, never holds prompt text):
- `{ts,host,session,kind:"exposure",trial_id,arm,repo,source}`: one per SessionStart while a trial is active. `repo` is the ledger's `repo_key` (git common dir), so worktrees share a key.
- `{ts,host,session,kind:"turn",pushback:bool}`: one per user prompt while a trial is active.
- `{ts,host,session,kind:"correction",category,repo}`: written by `capture-correction.sh` always, so a baseline accumulates between trials.

**Ledger.** `ledger.sh record` adds `session` (from `CLAUDE_CODE_SESSION_ID`), and rejects with exit 2 any row whose `kind` is not in `{verify,review,escaped,outcome}`, whose `result` is not in that kind's enum, or whose repo does not resolve to an absolute git root. `NEEDS_FIXES` is normalized to `NEEDS-FIXES` on write.

**Lineage, `~/.local/share/iron/evolve.db`** (hub only, not synced, not exported, rebuildable from the files above):
- `trial(id, proposal_id, parent_trial_id, text, text_sha, approved_at, approved_host, started_at, ended_at, outcome)`
- `session_fact(trial_id, session, arm, host, repo, turns, pushbacks, corrections, verdict_rows, eligible)`
- `decision(trial_id, ts, n_c, x_c, n_k, x_k, p_benefit, p_harm, diff, ci_lo, ci_hi, mde, guards_json, rejected_rows, outcome, queue_id)`

A decision can be recomputed offline from `session_fact`. This replaces the old safety rule 4: the only shared artifacts are the two synced files and the queue, and none of them holds prompt or transcript text.

## Assignment and injection
`hooks/evolve/session-start.sh`, registered as a sixth SessionStart hook (plain stdout, like the other five):
1. Exit silently if `~/.claude/improvements/evolve.off` exists, `IRON_EVOLVE=0`, `HARNESS_MAINTENANCE=1`, or there is no active file.
2. Read `session_id` and `source` from stdin. Run on every source (startup, resume, compact) so the rule survives compaction.
3. `arm = challenger` if the first hex digit of `sha256(trial_id + ":" + session_id)` is below 8, else `control`. The arm is a pure function of the two ids: it needs no network, is the same on every device, persists across resume, and can be recomputed.
4. Challenger only: print `text` if `sha256(text)` equals `sha256` in the active file and `trialSha` of the matching `status=trial` proposal, and `text` is at most 1024 bytes. Otherwise print nothing and journal a blocker.
5. Append the exposure row. Any error means no output and exit 0. Budget: under 300 ms, no ssh, no `iron` call.

`hooks/evolve/turn.sh` (UserPromptSubmit): while a trial is active, append a `turn` row. `pushback` is a fixed regex over the prompt (for example a leading `no`, `te dije`, `no era`, `that's not`, `wrong`, `I said`). It is crude on purpose. It is never the primary metric; it exists as a cross-check the agent cannot write.

## Signals
The unit is an **eligible session**: it has an exposure row for the trial and at least one `turn` row.

Primary metric: the share of eligible sessions with at least one `correction` event. All categories count, because a rule can only move the total credibly. Categories pass through a small alias map (lowercase; `architecture→arch`, `testing→test`, `requirements→requirement`) and are shown as a diagnostic only.

Limit, stated plainly: corrections are captured by the agent that is being measured, so the primary metric is not agent-independent. The guards below and the text lint are the defence.

Guards. Any breach blocks a promote outcome:
- **G1 escaped defects.** An `escaped` row is attributed to the session that recorded the `verify` row for its culprit `sha`, never to the session that found the bug. Key on `kind=escaped` only. Breach: challenger arm has more than control. Rows that cannot be attributed are counted in the report.
- **G2 capture suppression.** `corrections / pushback turns` per arm. Breach: challenger ratio below 0.5 × control, with at least 10 pushback turns in each arm.
- **G3 verification effort.** Share of eligible sessions with at least one `verify` or `review` row. Breach: challenger below 0.7 × control, with at least 10 such sessions in control.

Review rounds are never a failure. `NEEDS-FIXES` is a normal round; the report shows the last verdict per `(repo, branch, kind)` and rounds-to-PASS as diagnostics. `PARTIALLY_VERIFIED` and `outcome:*` are neutral. Ledger rows that fail the whitelist are skipped and their count is printed in every report.

## Decision rule
`iron evolve score` runs nightly on the hub. Between looks it only reports.

| Check | When | Rule | Outcome |
|---|---|---|---|
| Harm | every night | one-sided Fisher exact p ≤ 0.10 that the challenger rate is higher than control, or G1 breach | `retire`, trial ends now |
| Decision look | once: the first night both arms have ≥ 80 eligible sessions and the trial is ≥ 21 days old | one-sided Fisher exact p ≤ 0.10 that the challenger rate is lower, and G1–G3 pass | `promote` |
| | | anything else | `inconclusive` |
| Expiry | day 45 without a decision look | none | `inconclusive` |

Stopping early is allowed for harm only; that can only end trials sooner, never promote one. Every report prints both arms' counts, the difference with an 80 % Newcombe interval, both p-values, the guard values and the minimum detectable effect at the current sample.

On any outcome, evolve calls `queue.sh trial-end`, which removes the active file (injection stops on each device at its next sync), moves the trial entry to `applied.json`, and appends one pending proposal titled `evolve <outcome> <proposal_id> <trial_id>` with `gene_class=decision` and the numbers in `evidence`. Then `queue.sh trial-next` activates the oldest waiting `trial` entry.

What the owner does with the decision row:
- `promote`: accept → the text is written to its target file by the normal `/work` path → `queue.sh apply`, which now stamps `appliedAt` and the harness `commit`. Promotion is complete at `apply`. Injection already stopped at the decision, so the rule is never present twice.
- `retire` / `inconclusive`: deny, or accept on judgment. The owner may still adopt an inconclusive rule; the row says the data did not support it.

Two kinds of rollback, kept separate:
- **Trial stop**: remove the active file (automatic at an outcome, or the kill switch). No owner step, because nothing permanent changed.
- **Champion revert**: removing permanent text. Evolve never proposes it, because it has no randomized evidence about permanent text. It stays with `relearn` and the reflector, through the pending queue.

## Expected statistical power (honest note)
Measured on this device's journal for the last 30 days: 205 sessions wrote a journal row and 20 of them had a correction, so the baseline is about 10 % and is probably lower over all sessions. That gives at most about 100 sessions per arm per month.

With a 10 % baseline, one-sided α = 0.10 and 80 % power:
- 80 sessions per arm detects a drop to about 2 % (an 80 % relative cut).
- 150 sessions per arm (the 45-day ceiling) detects a drop to about 3–4 %.

So the test only sees rules that nearly eliminate corrections. Expect most trials to end `inconclusive`, about 8–12 trials a year, and roughly 1 in 10 useless rules to reach `promote` by chance. That false-promote rate is accepted because promotion is still an owner decision and one line of text is cheap to remove. What the MVP reliably delivers is narrower than "finds what works": approved text is tried without touching files, clearly harmful rules stop themselves, every trial leaves a reproducible record, and signals become session-keyed so later analysis is possible. Unknown: `corrections.json` counts 360 corrections while the local journal holds 49 correction rows; the new events file replaces both as the source.

## Safety rules
1. Evolve never edits code, CLAUDE.md, skills or settings. Permanent changes go through the owner in the pending queue. No auto classes.
2. A trial runs only on text the owner approved with `queue.sh trial <id>`, bound by sha256 and re-checked at every injection.
3. `queue.sh trial <id>` lints the snippet and refuses on failure: over 1024 bytes; any URL, path (`/`, `~`), backtick or `$(`; hard-tier terms (push, deploy, secret, prod, force, rebase, reset, bypass, guardrail, hook, permission, settings); measurement terms (verdict, ledger, correction, review, verify, journal, evolve, trial). It also refuses any `gene_class` other than `instruction`.
4. The guardrail PreToolUse hook denies, from agent tool calls: `queue.sh trial`, `trial-end`, `trial-next`, and any write to `evolve-active.json` or `evolve.off`. The owner runs them from the TUI or a terminal; the hub timer runs the last two. This is a tripwire inside one uid, not a cryptographic boundary.
5. One active trial, at most 1024 injected bytes per session, at most 45 days.
6. Kill switch: `touch ~/.claude/improvements/evolve.off` or `IRON_EVOLVE=0`. The hook checks it first.
7. The hook fails open: any error means no injection.
8. Hard rules and the guardrail are never genes. Code genes are never tried live.
9. The reflector brief carries the active trial's title, and its evidence rows from challenger-arm sessions are tagged, so it does not "fix" a trial it cannot see.

## Files
Create, in the iron repo:
- `src/evolve.rs`: ingest of events, ledger and queue; Fisher exact test, Newcombe interval, MDE; guards; evolve.db schema; calls to `queue.sh`.
- `integration/claude-hooks/evolve-session-start.sh`, `integration/claude-hooks/evolve-turn.sh` (installed to `~/.claude/hooks/evolve/`).
- `integration/iron-evolve-score.service` and `.timer` (hub, 04:45, after sleep at 04:15): `iron evolve score --claude-root %h/.claude`. It is a separate unit with its own lock on evolve.db; `src/sleep.rs` is not touched, so sleep's write lock is not held longer and an evolve error cannot fail sleep.

Modify, in the iron repo:
- `src/main.rs`: `Command::Evolve { score | status | lineage <proposal_id> }`, all read-only towards the harness except through `queue.sh`.
- `src/lib.rs`: export the module.

Modify, in the harness (`~/.claude`; each is an owner-reviewed change):
- `hooks/verdicts/ledger.sh`: `session` field, enum and repo validation, one shared normalization (`iron_outcome_for` gains `NEEDS_FIXES`).
- `hooks/improve/capture-correction.sh`: append the `correction` event row.
- `hooks/improve/queue.sh`: status `trial`; verbs `trial <id>` (lint, stamp, activate if none active), `trial-end <trial_id> <outcome>`, `trial-next`, `propose <file>`; `apply` stamps `appliedAt` and `commit`. `cmd_count` stays pending-only.
- `hooks/improve/reflect.py`: `gene_class` in `FIELDS`; an `append` entry point around `append_proposals` that `queue.sh propose` uses, so every writer shares `.queue.lock` and the schema; active-trial line in the brief.
- `hooks/improve/prompt.md`: `gene_class`, and the rule that an `instruction` snippet must be self-contained text that passes the lint.
- `hooks/sync/sync.sh`: add `improvements/evolve-active.json` and `verdicts/evolve-events.jsonl` to `KNOWLEDGE`.
- `settings.json`: register the two hooks (timeout 2 s).
- Guardrail: the deny rules in safety rule 4.
- harness-tui: show `trial` and offer the `trial` action.

Build order: (1) ledger and correction events, which are useful alone; (2) queue verbs and lint with tests; (3) hooks; (4) `iron evolve score` with tests on fixture files; (5) timer and sync.

## Workflow, end to end
1. The reflector proposes as today, now with `gene_class`.
2. The owner sees the proposal in the queue. For an `instruction` proposal there is a third choice next to accept and deny: `trial`.
3. Evolve does the rest: activation, 50/50 assignment, nightly report, harm stop, one decision look, the decision row, the next trial.
4. The owner accepts or denies the decision row. Lineage: `iron evolve lineage <proposal_id>`.

## Later
- Second domain: hook and guardrail proposals scored by deterministic replay against recorded tool calls and journal history (would-block / would-allow deltas, false positives, a "no existing decision changes" safety rule), modeled on `src/graph/suggest.rs`. No live trial and no sample size. Graph rules stay outside evolve, because they apply without an owner gate.
- A pooled view over finished trials (does the reflector's average proposal help?), which has more power than any single trial.
- Variants with `parent_trial_id` (the reflector refines a retired rule), independent per-trial coins for concurrency, skill-paragraph genes.

## Owner goals (2026-11-28, supersede "Goal" where they differ)
Iron should **self-learn, self-clean, reduce its own token usage and become more efficient over time, for any user** — not just this installation. Consequences:
- Efficiency is a first-class fitness, measured deterministically from data every session already writes (below), with quality as a guard, not the other way round.
- Nothing may assume this owner's devices, repos, categories or volumes: every baseline and threshold is computed per installation; single-device and no-hub setups must work.
- Improvements that are generic should flow back to the project (upstream channel, below).

## Cost signal (transcripts)
Claude Code writes every session to `~/.claude/projects/<slug>/<session>.jsonl`; assistant messages carry `message.usage` (`input_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens`, `output_tokens`) and every line carries `sessionId`. Verified on this machine: 2,082 transcripts; one sample session had a first-turn load of 39,349 cache-creation tokens and 754 usage-bearing messages.
- **Startup load** = input + cache-creation tokens of the first assistant message: the fixed cost of instructions, skills listing, tools and memory index. Deterministic per configuration — a cleanup is measured exactly, no A/B needed for the cost side.
- **Session cost** = price-weighted tokens (weights configurable, default input 1, cache-write 1.25, cache-read 0.1, output 5) per user turn. High volume, continuous: far more statistical power than the correction rate (≈10% of sessions), so efficiency genes can be decided with tens of sessions per arm instead of hundreds.
- Quality guards for any cost decision (non-inferiority, same test window): correction rate, final review/verify status per branch, escaped defects. A variant that is cheaper but worse is never promoted.
- The transcript reader is read-only, keyed by `sessionId`, joins the assignment table, and never copies message text into evolve.db (token counts only).

## Self-clean domain (deterministic detectors → removal genes)
Nightly detectors propose *removal* or *compression* variants; each carries its measured startup-load saving:
- skills never invoked in the last N sessions → `skillOverrides: user-invocable-only`;
- MCP servers/plugins with zero tool calls in N sessions → disable;
- memory files never recalled in D days and not referenced by any index → archive (iron-maintain rules);
- memory index / instruction files over budget → iron-maintain compression proposal.
Removal changes configuration, which cannot vary per session, so removal genes use **time-sliced trials** (alternate days with/without, guards compared) or direct owner approval when the cost saving is exact and the guard history shows the item unused. All go through the pending queue; nothing is removed silently.

## Upstream improvement channel (`iron evolve upstream`)
Each installation can report **generic** findings back to the iron-stack project as issues (PRs later):
- **Detectors**: iron CLI/hook errors and panics; graph fog patterns that indicate an unsupported framework or idiom; guardrail/hook false positives; promoted genes whose text is not installation-specific; repeated self-clean findings that suggest a better default.
- **Packaging**: version, OS/arch, error class or pattern, a minimal *synthetic* reproduction, and a stable fingerprint (hash of class + normalized pattern). Never repository names, paths, usernames, hostnames, memory content or transcript text; the existing privacy scrubber runs plus path/user/host stripping.
- **Consent**: off by default (`upstream.enabled=false`). When on, the exact issue text is shown and must be confirmed by the user before anything is posted (outward-facing action). Rate limit 1/day. No auto-posting in any mode.
- **Dedupe & population fitness**: before posting, search the repo for the fingerprint label; if found, add a 👍 reaction instead of a new issue. Maintainers sort by fingerprint counts — how many installations hit the same problem is the cross-user fitness signal.
- **Transport**: `gh issue create --repo arielonoriaga/iron-stack --label evolve-report` when `gh` is authenticated; otherwise print a prefilled issue URL. PRs (generic gene text into skills/docs via fork) are a later step, also user-confirmed.

## Step 3 as built (2026-11-29, supersedes the queue.sh trial flow above where they differ)
- Trials live in iron, not in queue.sh, so any user gets them: `iron evolve trial propose|start|stop|list|inject|score`, state in `~/.claude/evolve/` (`trials.json`, per-host `exposures-<host>.jsonl` and `facts-<host>.jsonl`, so devices never write the same file).
- Approval binds the text: `start <id> --sha <first 8 of sha256(text)>`; inject re-checks the hash and the lint every session.
- Up to 3 trials run at once (factorial): each has its own hash split, so each is compared marginally. Total injected text stays under 1024 bytes.
- Signals come from the transcripts themselves: weighted cost per user turn (primary for cost genes), sessions with a capture-correction call, pushback prompts, sessions that recorded a verify/review row. Facts are computed on the device that owns the transcripts and merged across devices.
- Decision: harm at ≥20 per arm (corrections Fisher p ≤ 0.10, or cost higher MW p ≤ 0.05) → retire; at ≥40 per arm and ≥7 days, cheaper (MW p ≤ 0.10) with no correction harm and checking ≥ 0.7× control → promote, else inconclusive; 30 days → inconclusive. Only the hub (no IRON_REMOTE_HOST) applies outcomes.
- G1 (escaped defects) is not computed yet: escaped rows carry no session.

## MVP order (revised)
1. Cost reader (transcripts → per-session cost/startup load) + `iron evolve cost` report — immediately useful, zero risk.
2. Self-clean detectors with exact startup-load savings → pending-queue proposals (owner approves).
3. Instruction-rule trials as specified above, with cost as a second metric next to corrections.
4. Upstream channel: detectors + packaging + consent + dedupe (issues only).
