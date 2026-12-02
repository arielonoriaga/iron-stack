---
name: iron-pr-review
description: Review a GitHub pull request the CodeRabbit way with the iron reviewers — deterministic tool pass, review learnings, one GitHub review with inline comments on diff lines, and a harvest step that turns replies and external bot comments into learnings. Use when asked to review a PR (our own included), post review comments, or learn from a PR's review threads.
---

# Iron PR review

Pipeline over the existing iron reviewers: tools find the mechanical issues, learnings steer and filter, reviewers judge, one GitHub review carries the result, replies feed back. `irondev-review` still defines what a finding is and when it blocks; this skill adds the PR surface around it.

Script: `bun ~/.claude/skills/iron-pr-review/scripts/pr-review.ts <cmd> <pr> [--out dir]`, run from a checkout of the PR's repo. Default `--out` is `$TMPDIR/iron-pr-review/<pr>`; use the session scratchpad.

## Process

1st. **Pin.** `context <pr>` writes `context.json` (head/base SHA, files, valid diff lines per file) and `diff.patch`. Check out the head SHA in a worktree; every later step works on that SHA. A head that moves invalidates the findings.
2nd. **Tool pass.** `scan <pr>` at the head SHA runs semgrep, gitleaks over base..head, osv-scanner on changed lockfiles, shellcheck and `entropy check`, and records each tool as ok, skipped, unavailable or failed. An unavailable or failed tool is reported as such in the summary, never as clean. Add the project's own typecheck/test command when the PR touches code they cover.
3rd. **Learnings.** Read, for the files this PR touches: the matching sections of `../irondev-review/references/defect-classes.md`, the project's `review-learnings.md` (see [learnings](references/learnings.md)) and the project memory index. Learnings go into the reviewer briefs as context; false-positive and preference learnings are applied again at step 5.
4th. **Review.** Dispatch one iron reviewer per distinct risk the diff carries (backend, frontend, security), never a second one for the same risk. Each brief: the user's request for the PR, the PR description, head SHA, the diff path, `scan.json` findings, the learnings from step 3, and the finding schema below. Reviewers return findings, not prose: the JSON array is their final message (review agents may not be able to write files), and you save it to `findings-<role>.json` yourself.
5th. **Aggregate.** Merge reviewer and tool findings into one `findings.json`:
   - Drop tool findings that are not in the diff unless the change makes them reachable.
   - Same root cause at several places → one finding at the first place, the others named in its body.
   - A finding matching a `false_positive` learning in scope is dropped and listed in the summary as "suppressed by <learning>"; a `preference` match becomes a `nit`.
   - Blocking (critical/major) findings need evidence `reproduced` or `observed`; otherwise downgrade them to `minor` with an open question.
6th. **Summary.** Write `summary.md`: what the PR changes and its impact (2–4 sentences), risks it carries, the tool pass status line per tool, and suppressed findings. Not a list of the inline comments.
7th. **Post.** `post <pr> --findings f.json --summary s.md` is a dry run that writes `review-payload.json`; read it, then repeat with `--go`. It posts one COMMENT review pinned to the head SHA, merges findings on the same line worst first, keeps findings outside the diff in the summary, and refuses when the head moved. Posting to a repo the user did not name needs their go-ahead.
8th. **Fix loop (own PRs).** Fix confirmed findings with a failing test first, on a branch from the PR head or, for a merged PR, from main. Reply on each thread with the fixing commit, the reason it is deferred, or why it is not a defect (itself a learning): `reply <pr> --replies r.json` takes `{findingId: text}`, dry run first, then `--go`.
9th. **Harvest.** `harvest <pr>` lists our threads that got replies or reactions plus every external reviewer's thread (CodeRabbit and others). Classify each per [learnings](references/learnings.md), write the confirmed ones, and add external findings to `~/.claude/docs/review-miss-ledger.md` with whether our review caught them first.

## Finding schema

`{ id, file, line, severity: critical|major|minor|nit, category, class, title, body, evidence: reproduced|observed|read|inferred, fix?, suggestion? }`. `line` is on the new side of the diff. `class` is a defect-classes name or `new: <principle>`. `suggestion` is replacement code for exactly that line and becomes a GitHub suggestion block; omit it when the fix spans more.

Example: `{"id":"pitch-unclaim-race","file":"src/send.ts","line":96,"severity":"major","category":"concurrency","class":"Lock, then read","title":"Release clears a claim taken by a newer attempt","body":"…consequence…evidence…","evidence":"reproduced","fix":"Release only the claim this attempt wrote (match on last_contact_at)."}` — shows a blocking finding with a reproduced failure and a class from the catalogue.
