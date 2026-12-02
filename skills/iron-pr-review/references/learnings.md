# Review learnings

Feedback on review comments becomes a learning so the next review neither repeats a rejected comment nor misses a confirmed class. Adapted from open-rabbit's feedback agent; stored as Markdown, not a vector store.

## Where

- Per project: `review-learnings.md` in the project's memory directory, one line per learning, indexed from that project's `MEMORY.md`.
- Cross-project defect classes: `../irondev-review/references/defect-classes.md` (principle → example → why), only after a failing test reproduced the defect.
- External findings vs ours: `~/.claude/docs/review-miss-ledger.md`.

## Types

1st. `false_positive` — we flagged something that was not a defect. Records why, so the same reasoning is not repeated.
2nd. `correction` — our comment was wrong about how the code works. Records the fact.
3rd. `preference` — a project convention our comment went against. Downgrades matching findings to nits.
4th. `confirmed` — a finding was real (fixed, or the author agreed). A new class with a reproduced defect goes to defect-classes; otherwise bump `seen` on the existing class.

A bare thumbs-down or "no" with no reason creates no learning: the reason is unknown. Ask on the thread instead.

## Line format

`- [type] scope=<path glob or *> class=<class or -> conf=<0.3–0.9> seen=<n> — <learning as one actionable sentence> (source: <repo>#<pr> <comment id>)`

Confidence: 0.8–0.9 when the reply explains the reason, 0.5 when inferred from a reaction plus context, 0.3 for appreciation only. Apply a learning at step 5 only when conf ≥ 0.7 and the scope glob matches the finding's file.

Example: `- [false_positive] scope=services/core/src/**/__tests__/* class=- conf=0.8 seen=1 — Test fakes mirror the repository port; do not flag their complexity or comments as production defects. (source: huggian-management#44 r1)` — shows a scoped suppression with its reason.

## Maintenance

Same learning seen again → bump `seen`, never add a duplicate line. A learning contradicted by a later reproduced defect is deleted, and the defect recorded as a miss.
