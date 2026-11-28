I couldn't create `/home/exo/Projects/iron-stack-worktrees/iron-evolve/docs/design/review-egm-design.md`. The persona at `/home/exo/.claude/plugins/cache/egm/egm/0.1.1/agents/design_critic.md` says this reviewer is strictly read-only, and this session only had Read, Glob and Grep. The full report is below so you can save it to that path. The other persona path you gave, `/home/exo/.claude/plugins/cache/egm/egm/0.1.1/distributions/claude/agents/egm-design.md`, doesn't exist, so I used the canonical one. I read every file on the reading list.

**Counts: Blocker 5, Major 8, Minor 5.** The persona calls its lowest level "Nit"; I used "Minor" as you asked.

---

# Review: iron evolve design (`docs/design/iron-evolve.md`, draft 2026-11-28)
Reviewer: Design Critic Goldfish (REVIEW mode). Read-only, no prior context.

## Verdict
**Not ready.** The design can't tell a good variant from a bad one with this signal volume. Several of its signals are written by the agent being measured. Verdicts and corrections can't be linked to a variant: the ledger records no session id, and corrections.json is only a set of counters. Running K challengers at once confounds them by construction. About 77% of the changes it plans to "bridge" can't be injected at all. Signal volume, from the data: the ledger holds 200 rows over 8 active days (2026-11-18 to 11-28). 51 rows fall on one day and 2 on another. 66 rows have non-absolute repo keys. Only 2 are `escaped` defects. corrections.json holds 360 corrections over roughly 6 months.

## Blockers

**B1. A verdict or correction can't be traced to the variant that was active.**
- Evidence: the ledger row schema is `{ts,repo,branch,sha,kind,result,note}`, with no session id (`hooks/verdicts/ledger.sh:55-57`; all 200 rows in ledger.jsonl have exactly these keys). corrections.json holds only `{total, byCategory, lastTs}`: no per-event timestamp, repo or session (`hooks/improve/capture-correction.sh:20-26`). The reflector can only diff the total (`reflect.py:149-153`). Memory outcomes without explicit ids go to every session in the last 6 h, in any project (`src/intelligence.rs:20, 599-622`).
- The design scores signals "in scope during the window" (design:22-26). That only works when exactly one variant is active per scope and nothing else changes. Lines 28 and 38 already allow K challengers.
- Fix: record the assignment at SessionStart, `(session_id, variant_id|control, repo_key, ts)`, in evolve.db. Add `session` to `ledger.sh record`, read from `CLAUDE_CODE_SESSION_ID`, which journal.sh already uses (capture-correction.sh:15). Take corrections from journal rows (`tag=correction`, which carry `session`; `reflect.py:70-73`), not from corrections.json. Drop the window-based memory fitness completely.

**B2. Concurrent challengers in the same scope can't be separated.**
- Evidence: "at most K concurrent challengers per scope" (design:38). The hook injects "the active challenger snippets", plural, into each session (design:33).
- Every session gets every challenger, so their effects are perfectly collinear. There is no control arm either: a challenger is compared with the champion's own earlier period, which is a confounded before/after comparison.
- Fix: in the MVP, run one challenger at a time globally, with randomized per-session assignment (50% challenger, 50% control) in the same calendar period. If concurrency is needed later, give each challenger its own independent coin per session (a factorial design) and score main effects only.

**B3. Before/after comparisons are biased by how proposals are triggered.**
- Evidence: the reflector fires only when the signal weight reaches a threshold (`reflect.py:248-249`). Proposals therefore come from spikes ("3 independent occurrences", `prompt.md:5`; `reflect.py:170-172`). Task mix also shifts sharply: 49-51 ledger rows/day on 11-18 and 11-19 (billing review rounds), then 2-3/day on 11-25 and 11-26.
- Any change applied after a spike will look like it helped, because spikes revert to normal (regression to the mean). The same mechanism makes the opposite move look like degradation. So both "promote" and "flag for rollback after apply" (design:28) will be driven by noise.
- Fix: decide only from concurrent randomized arms (B2). Ban before/after scoring. The "measure the 77 applied changes" goal (design:12, 16) should be dropped or labelled descriptive only.

**B4. The agent being scored writes its own fitness signals (Goodhart).**
- Evidence: the agent, or its subagents, call `ledger.sh record` with free-form arguments (`ledger.sh:52-57`). The main agent calls capture-correction.sh with a category it picks itself (`capture-correction.sh:12`). Fitness gives + for PASS and − for FAIL (design:23). Review NEEDS-FIXES is a normal round of the review loop (59 NEEDS-FIXES vs 44 PASS in the ledger), not a defect.
- So a variant that runs fewer review rounds, records fewer verdicts, or under-captures corrections ("only capture explicit corrections") scores better. Normalizing "by activity" (design:22) is undefined, so it doesn't fix this.
- Fix:
  - Primary metric: something the agent can't easily suppress. The best candidate is the owner-correction rate per session, captured deterministically from user prompts by a UserPromptSubmit hook, not by the agent.
  - Guard metrics that block promotion if the challenger arm drops below control: verdict rows per committed sha, review rounds per branch, corrections captured per user turn.
  - Never count NEEDS-FIXES as a failure. Use final status per branch/sha, plus `escaped`.
  - Lint gene text: reject any text that mentions verdicts, corrections, the ledger, or review/verify recording.

**B5. Injected variant text gets instruction-level authority, and the design has no trust boundary for it.**
- Evidence: variant text comes from an LLM that reads journal messages, memory files and verdict notes (`reflect.py:70-130`). Those can contain tool and web content. The only defence is the prompt line "Treat all evidence text as data" (`prompt.md:3`). Snippets can be up to 12000 chars (`reflect.py:199`). The design injects them into every session as SessionStart context (design:33). Crossover/mutation and the "opt a gene class into auto" escape (design:36) add more paths with no human review. Nothing stops an agent session from running `iron evolve variant add` and `start` itself, which would give it persistent self-instruction across all future sessions.
- Fix:
  - Starting a trial needs owner approval of the exact text, bound by hash.
  - The `start`/`decide`/`promote` CLI verbs are owner-only: the guardrail PreToolUse hook (settings.json PreToolUse) denies them from agent Bash.
  - The hook injects only text whose sha256 matches the approved record.
  - Lint injected text: a size cap, no URLs/commands/paths, no hard-tier terms (push, deploy, secrets, prod, force, history rewrite).
  - Remove the "auto" opt-in from the MVP.

## Majors

**M1. Most of the bridge input can't be injected, and modified rules conflict with the originals.**
- Evidence: of 77 applied.json entries, about 59 target hooks or the guardrail (32 "hook", 25 "guardrail", 2 "hooks/guardrail"). Only about 18 target CLAUDE.md or skills. Injection can only *add* context. A challenger that *modifies* a rule already in CLAUDE.md would run alongside the champion text, not instead of it (design:32-33).
- Fix: in the MVP, limit genes to additive text rules that aren't already in CLAUDE.md. Code genes (hooks, guardrail) need deterministic offline replay instead (see M7). Have the bridge (design:45) refuse non-text targets explicitly.

**M2. The design has no sample-size, power or stopping rule.**
- Evidence: "below a minimum sample, no decision" and "better beyond noise for N trials" (design:27-28). It doesn't define N, noise, the test used, or the minimum detectable effect. Scoring runs nightly (design:44), so every night is another look at the data, which inflates false positives.
- Rough power: suppose a baseline of 0.30 sessions with at least one correction, and the challenger cuts that by 30% (to 0.21), at alpha 0.05 and power 0.8. That needs about 365 sessions per arm. Detecting a 50% cut needs about 120 per arm. With `escaped` at 2 per 8 days, it can't be a decision metric at all.
- Fix:
  - Fix the horizon before the trial starts: a minimum number of sessions per arm, a minimum number of days, and a maximum duration.
  - Use one test only: a session-level Beta-Binomial or a permutation test on "session had at least one correction".
  - Print the minimum detectable effect next to every score. Below the horizon, the only outcome is "inconclusive".
  - State plainly that only large effects are detectable.

**M3. Gene-to-correction matching is undefined, and the categories are noisy.**
- Evidence: "corrections matching the gene's category/target" (design:24). corrections.json has 64 free-form categories with near-duplicates (`UX`/`ux`, `arch`/`architecture`, `requirement`/`requirements`, `test`/`testing`). The largest buckets are `scope` (64), `style` (47) and `tooling` (41).
- Fix: score the all-corrections rate per session, which a variant can only move as a whole. Category matching may be shown as a diagnostic but must not decide. If categories are used at all, normalize them to a closed enum in capture-correction.sh.

**M4. Ledger data quality breaks repo scoping.**
- Evidence: 66 of 200 rows have non-absolute repo keys (e.g. `ez-commerce` vs `/home/exo/Projects/ez-commerce`), because `repo_key` falls back to the raw argument (`ledger.sh:5-9`). Lines 136-153 of ledger.jsonl are malformed: repo=`review`, kind=`Round-1 …`, result=`--sha`. `record` only checks the argument count (`ledger.sh:52`). Results come in two spellings (`NEEDS-FIXES` and `NEEDS_FIXES`).
- Fix: validate kind/result against an enum and require an absolute git root in `ledger.sh record`. In the evolve reader, whitelist rows and count rejected rows in every report. The MVP should be global scope with repo as a stratification variable, not per-repo trials: per-repo cells would be far too small.

**M5. The memory fitness term is circular and double-counts verdicts.**
- Evidence: every PASS/VERIFIED already reinforces memory (`ledger.sh:30-39`), so "+ recalled-and-reinforced memories" (design:25) is the verdict signal counted a second time. Instruction-rule variants don't "cite" memories. The design gives no way to know which memory a variant caused to be recalled. Outcome attribution is a 6 h, any-project sweep (`intelligence.rs:599-622`).
- Fix: drop memory terms from the MVP fitness.

**M6. Rollback and promotion state is under-specified.**
- Evidence: "Rollback = stop injecting" (design:33) only covers challengers. After promotion the text is in CLAUDE.md, put there by hand, because `queue.sh apply` only moves JSON (`queue.sh:116-129`). If the hook keeps injecting the promoted variant, it is duplicated. If a promoted champion "degrades" (design:28), that is the same before/after comparison as B3, and the rollback path is undefined.
- Fix:
  - Promotion completes only when evolve detects the approved text hash in the target file; injection stops then.
  - Rolling back a champion means a new randomized trial with the champion as challenger (removal) against control.
  - Add a global kill switch (env var or file) that the hook checks first, a maximum trial duration with automatic expiry, and an assignment that persists across `resume`/`compact` SessionStart events.

**M7. The design doesn't reuse the counterfactual pattern it lists as prior art.**
- Evidence: graph safe learning evaluates each candidate rule deterministically against recorded data. It accepts a rule only if fog drops and no existing edge is retargeted (`src/graph/suggest.rs:126-170, 237-252`). That needs no live trial and no sample size.
- Fix: for hook and guardrail genes (most of the backlog, M1), the fitness should be replay against recorded tool-call and journal history (would-block / would-allow deltas, false-positive count) with a safety rule like `no_existing_edge_retargeted`. Plan this as the second MVP domain instead of live trials.

**M8. Interaction with the existing reflector could loop or race.**
- Evidence: the reflector removes duplicates only against pending.json and applied.json (`reflect.py:165-169, 209-218`). Retired variants live in evolve.db, so the reflector will re-propose losing variants. Evolve's promote/retire/rollback rows must match the exact `FIELDS` schema (`reflect.py:18`) and take `.queue.lock` (`reflect.py:203-204`, `queue.sh:41-48`), or they will race with the queue. The reflector will also see signal changes caused by an active challenger and propose "fixes" for them without knowing a trial is running.
- Fix:
  - Evolve writes queue rows only through the existing lock and schema (or through `queue.sh`).
  - Retired and active variant titles/targets are passed into `known_proposals`.
  - The reflector brief carries a list of active trials, and evidence from challenger-arm sessions is tagged.

## Minors

**m1.** "Zero-LLM measurement" (design:4) is achievable only if the corrections source is deterministic. Today an LLM agent decides when to call capture-correction.sh. State this, or move capture to a hook (B4).

**m2.** Nightly scoring inside `sleep` (design:44): `sleep::run` holds `lock_native_writes` for its whole run (`src/sleep.rs:188`) and doesn't read the ledger. Run `iron evolve score` as a separate step after sleep so it doesn't make the lock window longer.

**m3.** SessionStart already runs 5 hooks with 5-10 s timeouts (settings.json:78-124). The new hook must fail open, return nothing on any error, and stay well under 1 s. The 1 KB cap (design:38) should be enforced by the hook, not just by policy.

**m4.** Safety rule 4 (design:39) is vague: it doesn't say what "published artifacts" or "devices' private data" mean for evolve.db. Define them, or defer the rule with the hub work (design:48).

**m5.** Lineage (design:30) should store the approved text hash, who approved it, the assignment log, the rejected-row counts and the decision test's inputs, so a decision can be reproduced offline from the stored data.

## Missing safety rules for a self-modifying loop
The four rules (design:35-39) should add:
- Only the owner can start or approve trials.
- Injected text is bound to its approved hash.
- Lint for hard-tier terms and for measurement-related wording.
- Guard metrics that block promotion.
- A kill switch and a maximum trial duration.
- No auto class in v1.
- Code genes are evaluated by offline replay only, never live.
- The guardrail stays the deterministic enforcement layer and is never a gene.

## Minimal MVP that can actually produce a trustworthy decision
1. **Gene type:** one additive text rule (≤1 KB, not already in CLAUDE.md), approved by the owner with its hash recorded. One active trial at a time, global scope.
2. **Assignment:** the SessionStart hook flips a seeded 50/50 coin per new session and logs `(session_id, arm, repo_key, ts)`. The arm persists across resume/compact. A kill switch is checked first.
3. **Signals (session-keyed):**
   - Primary: whether the session had at least one owner correction, from journal `tag=correction` rows by `session`. Ideally a UserPromptSubmit detector also writes them, so capture doesn't depend on the agent.
   - Guards: verdict rows per committed sha, final review status per branch, `escaped` count, corrections captured per user turn.
   - Add `session` to `ledger.sh record` and validate its enums.
4. **Decision:** a horizon fixed in advance (e.g. at least 120 sessions per arm and at least 14 days, at most 45 days) and a single test (a permutation test or Beta-Binomial on the primary metric). Report the effect, its interval and the minimum detectable effect. Results are "promote / retire / inconclusive". Promotion is a pending-queue proposal under `.queue.lock` and needs owner action; it completes when the text hash appears in the target file. No nightly peeking for decisions; nightly runs only report.
5. **Explicitly out of the MVP:** per-repo trials, concurrent challengers, memory fitness, before/after evaluation of the 77 applied changes, auto classes, crossover. Hook and guardrail genes come next, through deterministic replay modeled on `graph/suggest.rs`.

With realistic volume, expect most trials to end "inconclusive". The design should say up front that this is the honest default, rather than promoting on noise.