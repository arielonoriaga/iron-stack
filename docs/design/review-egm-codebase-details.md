I couldn't create `/home/exo/Projects/iron-stack-worktrees/iron-evolve/docs/design/review-egm-codebase-details.md`. This session only has read tools (Read, Grep, Glob), the persona is read-only, and the shell isn't available. The full report is below; to save it, paste it into that path.

**Counts: Blocker 2, Major 10, Minor 8.** Every file on the reading list was read except the alternate persona path `/home/exo/.claude/plugins/cache/egm/egm/0.1.1/distributions/claude/agents/egm-codebase-details.md`, which does not exist. I followed the canonical persona at `/home/exo/.claude/plugins/cache/egm/egm/0.1.1/agents/codebase_details.md` instead.

---

# Review: iron-evolve.md (codebase-details, REVIEW mode)

Target: `/home/exo/Projects/iron-stack-worktrees/iron-evolve/docs/design/iron-evolve.md` (49 lines). Design references are written `doc:N`.

## Blocker

**B1. The ledger has no "PASS/FAIL" outcomes, so the fitness rule matches no failures.** (doc:9, doc:23)
- Actual counts in `~/.claude/verdicts/ledger.jsonl` (200 rows):
  - `review:PASS` 44, `review:NEEDS-FIXES` 59, `review:NEEDS_FIXES` 2
  - `verify:VERIFIED` 59, `verify:NOT-VERIFIED` 3, `verify:PARTIALLY_VERIFIED` 1
  - `outcome:{accepted 10, pending 1, unresolved 1}`
  - `escaped:CONFIRMED` 2
  - 18 malformed rows where `kind` holds free text and `result` is `"--sha"` (wrong argument order for `ledger.sh record`)
- There are zero rows with `FAIL`.
- `ledger.sh` checks neither kind nor result (`/home/exo/.claude/hooks/verdicts/ledger.sh:52-57`). Its own mapping, `iron_outcome_for` (`ledger.sh:15-20`), already misses `NEEDS_FIXES` and `PARTIALLY_VERIFIED`.
- Effect: "+PASS −FAIL" scores every variant positive.
- Fix:
  - State the real vocabulary.
  - Define one normalization table that both `iron_outcome_for` and evolve use (`VERIFIED|PASS` → +; `NOT-VERIFIED|FAILED|NEEDS-FIXES|NEEDS_FIXES|FAIL` → −; `PARTIALLY_VERIFIED` and `outcome:*` → neutral).
  - Drop rows whose kind is not in `{verify, review, escaped, outcome}`.

**B2. `corrections.json` is a counter and cannot provide per-repo, per-window, per-target correction signals.** (doc:10, doc:24, doc:43)
- The schema is `{total, byCategory, lastTs}` (`/home/exo/.claude/hooks/improve/capture-correction.sh:20-26`). It has no repo, no per-event timestamp and no target.
- The live file has 64 free-form categories with near-duplicates (`arch`/`architecture`, `UX`/`ux`, `test`/`testing`, `requirement`/`requirements`), totalling 360.
- The per-event data lives elsewhere:
  - the journal row (`journal.sh write main correction "$cat: $note"`, `capture-correction.sh:16`, which carries ts and session)
  - the iron-memory `kind=correction` record with `--project` (`capture-correction.sh:30-46`)
- `reflect.py` also uses only the total's delta (`reflect.py:149-153`).
- Fix:
  - Name the journal (`agent-journal/*.jsonl`, tag `correction`) or iron-memory correction records as the source.
  - Define a category alias map.
  - Say how a correction is matched to a gene (category plus repo plus session window), or add a structured `target` argument to `capture-correction.sh`.

## Major

**M1. Memory outcomes have no history and repeat ledger and correction events.** (doc:11, doc:25)
- `record_outcome` (`/home/exo/Projects/iron-stack-worktrees/iron-evolve/src/intelligence.rs:569-673`):
  - `pass` updates the `record_stats` counters in place.
  - `fail`/`correction` overwrite a `needs_review` map entry (`intelligence.rs:648`).
  - The targets come from a session ledger capped at 6 hours and 50 sessions (`intelligence.rs:17,20,600-621`).
- So there is no per-window event series to score.
- These outcomes are fired by `ledger.sh` (`ledger.sh:30-39`) and `capture-correction.sh` (`capture-correction.sh:37`). Using them next to the ledger and corrections counts one event two or three times.
- "Memories cited by the variant" (doc:25) has no mechanism behind it.
- Fix: drop memory outcomes from MVP fitness, or have evolve keep its own outcome event log. Define "cited" as record IDs stored on the variant.

**M2. An escaped row's ts is when the bug was found; its sha is the commit that caused it.** (doc:23)
- Both `escaped` rows have a ts of 2026-11-20 and the sha of the previously verified culprit commit.
- `iron-debug` defines that sha as the root-cause commit (`/home/exo/.claude/skills/iron-debug/SKILL.md:73`).
- Attributing by ts penalizes whichever variant was active when the bug was found.
- Fix: attribute escapes to the trial that was active at the culprit sha's verify/commit time, found through `ledger.sh find-sha` / `verified`.

**M3. The accept/apply path does not change any file, and apply times are not recorded.** (doc:12, doc:28, doc:33)
- `accept` only sets `status=accepted` inside `pending.json` (`/home/exo/.claude/hooks/improve/queue.sh:83-90`). Only `apply`/`deny` move an entry to `applied.json` (`queue.sh:116-136`).
- `apply` is a deployment check (guardrail binary current, `hooks/` committed, `queue.sh:92-129`). The owner edits the files by hand.
- `applied.json` holds 72 applied and 5 dismissed entries. Only 2 of 77 have `appliedAt` or `commit`; `date` is the proposal date.
- So "fitness falls after apply" has no baseline time for 75 historical entries, and "the permanent file changes through the existing accept/apply path" is false.
- Fix:
  - Fix the table row (accept stays in pending; apply/deny move to applied).
  - Make `apply` stamp `appliedAt` and `commit`.
  - Have promotion create a pending proposal that the owner implements.
  - Exclude `status=dismissed` entries.

**M4. The bridge has no stable gene key or target class to work from.** (doc:19, doc:45)
- Proposal `id` is date plus kebab title, and `target` is free text (`reflect.py:18`, `/home/exo/.claude/hooks/improve/prompt.md:7`).
- Live targets include `CLAUDE.md`, `hook`, `guardrail tier (~/.claude/hooks/guardrail/src/commit_targets.rs …)` and agent `.md` sections.
- Code and hook targets cannot be injected as context.
- Moving accepted proposals into a trial status also breaks `queue.sh`:
  - the status enum (`queue.sh:7`)
  - `cmd_count` counts only `pending`, and feeds the statusline (`queue.sh:50-52`)
  - harness-tui drives `queue.sh` (`queue.sh:194-202`)
- Fix:
  - Add structured fields to the reflector schema: `gene_key`, `gene_class ∈ {instruction, skill, hook, code}`, and a snippet type.
  - Bridge only `instruction` genes.
  - Add a `trial` status to `queue.sh` and the TUI.

**M5. The contract for writing to the pending queue is missing.** (doc:44)
- `append_proposals` requires exactly the 10 `FIELDS`, `risk ∈ low|med|high`, `status=pending`, at most 5 per call, and writes under `.queue.lock` with `private_json` (`reflect.py:18-24,193-221`). `queue.sh` uses the same lock (`queue.sh:14,43`).
- Deduplication on `(title.casefold(), target)` against pending plus applied history (`reflect.py:209-215`) silently drops a second "rollback X" decision.
- Evolve proposals also take up the reflector's 16 KB known-proposal budget (`reflect.py:164-169`).
- Fix:
  - Specify that evolve writes through `reflect.py append_proposals` (or the same lock and schema).
  - Use unique titles that include the decision kind, gene and trial ID.
  - Put fitness evidence in `evidence`.

**M6. Wiring scoring into sleep risks breaking sleep, and the data it needs lives on different devices.** (doc:44)
- `sleep::run` holds `lock_native_writes` on memory.db for the whole run and uses `?` throughout (`/home/exo/Projects/iron-stack-worktrees/iron-evolve/src/sleep.rs:182-238`). Only graph maintenance is isolated as an `Option` (`sleep.rs:220`; `/home/exo/Projects/iron-stack-worktrees/iron-evolve/src/graph/mod.rs:213-254`).
- Sleep is also started from the UI (`/home/exo/Projects/iron-stack-worktrees/iron-evolve/src/ui.rs:719`).
- The timer runs `iron memory sleep --repos-root ~/Projects` at 04:15 on the device that holds memory.db (`/home/exo/Projects/iron-stack-worktrees/iron-evolve/integration/iron-memory-sleep.service`, `iron-memory-sleep.timer:5`). Other devices reach that hub over ssh (`ledger.sh:23-27`, `IRON_REMOTE_HOST=desktop` in `/home/exo/.claude/settings.json:8`).
- Sync covers `pending.json`, `applied.json` and `ledger.jsonl`, but not `corrections.json` or the journal (`/home/exo/.claude/hooks/sync/sync.sh:13`).
- Sleep reads no `~/.claude` paths today.
- Fix:
  - Wrap evolve scoring like `nightly_maintenance` (errors go into the summary).
  - Use a separate lock on evolve.db.
  - Add a `--claude-root` input.
  - State which device scores and how off-hub corrections reach it.

**M7. The repo-scope key and the trial design.** (doc:21, doc:33)
- The ledger's `repo` is the git common dir, so all worktrees collapse into one key (`ledger.sh:5-9`). The SessionStart hooks use `show-toplevel` (`/home/exo/.claude/hooks/map/session-start.sh:7`).
- A mismatched `--scope` gives zero events.
- Every session in a scope gets the same challenger, so there is no concurrent control. Champion and challenger are compared before vs after, which mixes in workload changes.
- Fix:
  - Make `--scope` use `ledger.sh repo_key`.
  - Specify controls: alternating sessions, or holding the challenger out of some worktrees.
  - Define N, "noise" and the minimum sample.

**M8. Existing post-apply measurement is not listed.** (doc:6-16)
- `relearn` reviews applied lessons against later evidence and rewrites the ones that are wrong (`/home/exo/.claude/skills/relearn/SKILL.md:19,27,29`).
- The reflector already takes in escaped verdicts with dispatch weight 3 (`reflect.py:76-81`).
- The memory `needs_review` and review queue (`intelligence.rs:420-567`) and the config backup keep-last in graph safe-learning (`/home/exo/Projects/iron-stack-worktrees/iron-evolve/src/graph/suggest.rs:283-316`) could be reused for rollback.
- "Nobody measures" (doc:16) is overstated.
- Fix: add these to the reuse table and say which ones evolve replaces or feeds.

**M9. Review rounds count against good work.** (doc:23)
- `review:NEEDS-FIXES` (61) outnumbers `PASS` (44) because reviews normally run in several rounds on one branch.
- Counting each NEEDS-FIXES as −1 penalizes thorough reviewing.
- Fix: score the last verdict per `(repo, branch, kind)` and rounds-to-PASS, not raw rows.

**M10. The rollback rules contradict each other.** (doc:28, doc:33, doc:36)
- doc:33 says "Rollback = stop injecting". That only works for unpromoted challengers.
- Rolling back a degraded champion means reverting permanent text through the owner (doc:36).
- Fix: define two kinds of rollback (trial stop vs champion revert proposal).

## Minor

- **m1.** "77 entries" (doc:12) changes over time and includes 5 dismissed entries. Fix: say "72 applied plus 5 dismissed as of 2026-11-28", or drop the count.
- **m2.** Claude Code accepts `additionalContext` on SessionStart, but this harness's SessionStart hooks print plain stdout. JSON `hookSpecificOutput.additionalContext` appears only in a PostToolUse hook (`/home/exo/.claude/hooks/iron/iron-graph-touch.sh:15`). Five SessionStart hooks already exist (`settings.json:78-124`). Fix:
  - Choose a format.
  - Specify the `source` handling (startup/resume/compact; compare `/home/exo/.claude/hooks/journal-session-start.sh:11-12`) so injection repeats after compaction.
  - Record exposure per session for attribution.
- **m3.** Graph safe-learning (doc:13):
  - `graph-learning.jsonl` sits next to memory.db, not in `~/.claude` (`/home/exo/Projects/iron-stack-worktrees/iron-evolve/src/graph/mod.rs:47,60`).
  - Rules are applied automatically without an owner gate (`graph/mod.rs:128-146`).
  - Only accepted rules are logged; rejected ones are just counted (`/home/exo/Projects/iron-stack-worktrees/iron-evolve/src/graph/suggest.rs:318-350`).
  - Fix: say this, and that "graph rule" genes in Later would conflict with Safety rule 1 unless exempted.
- **m4.** The location of `evolve.db`, its sync status and its privacy are not stated (doc:30, doc:39).
- **m5.** The `iron-debug` instruction puts the root cause in the `result` position (`iron-debug/SKILL.md:73`), but the live rows use `result=CONFIRMED` plus `note`. Fix: key on `kind=escaped` only.
- **m6.** `iron memory recall` is the Read-hook path recall (`--path --session`, `intelligence.rs:340-368`), not a search. Name the actual `record_stats` columns used (`use_count`, `confirm_count`, `contradict_count`, `last_used_at`; `/home/exo/Projects/iron-stack-worktrees/iron-evolve/src/store.rs:100,392-418`).
- **m7.** "Normalized by activity" (doc:22) is undefined. Name the denominator (sessions, verdict rows or commits) and its source.
- **m8.** The MVP lists no files marked Create/Modify, for example:
  - `src/evolve.rs` and a `Command::Evolve` next to the `Memory/Context/Mcp/Ui` variants (`/home/exo/Projects/iron-stack-worktrees/iron-evolve/src/main.rs:24-44`)
  - `src/sleep.rs`
  - a new SessionStart hook in `settings.json`
  - `queue.sh`, `reflect.py` and `prompt.md`