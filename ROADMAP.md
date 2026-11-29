# Iron Stack roadmap

Where Iron Stack is going next, in rough priority order. Each item names the metric that will say whether it worked; most are measured with `iron evolve cost` and judged with `iron evolve trial`.

## Shipped
- **Memory** (SQLite FTS5 over MCP) with recall → verdict reinforcement.
- **System graph**: cross-repo endpoint/caller map with breaking-change and payload alerts.
- **`iron evolve cost`**: token cost from transcripts, daily trend, 7-day estimate, tokens per verified change.
- **`iron evolve clean`**: unused skills and MCP servers proposed for removal, owner-approved.
- **`iron evolve trial`**: up to three working rules A/B-tested by session hash, harmful ones stop themselves.
- **`iron evolve upstream`**: opt-in, scrubbed, fingerprinted reports to this repo.

## Next
1. **Brief builder for subagents.** A hook on the Agent tool appends the system-graph facts and top memories for the files and endpoints a brief mentions, so subagents stop exploring. Subagents are about half of all cost. *Metric:* subagent cost per run, tested as a trial.
2. **Model-choice adviser.** Flag subagent types whose runs only read and search but use the strongest model, with the exact estimated saving, as `clean` proposals. *Metric:* subagent share of cost.
3. **Context-size guard.** Warn when a session or subagent context passes a threshold and suggest a checkpoint or compaction, since every turn re-reads the whole context. *Metric:* tokens per verified change.
4. **Weekly digest.** `iron evolve weekly`: trial status, pending cleanups, cost trend, and regenerated metric cards for READMEs. *Metric:* proposals decided per week.
5. **`iron init`.** One command for new users: detect Claude Code or Codex, install hooks, write a starter graph config, run a health check. *Metric:* time from install to first useful recall.

## Known gaps
- The pushback counter reads 0 on every day; its prompt parsing needs checking against real transcripts.
- Upstream detectors only see iron errors from shell tool calls, not from commands run inside REPL-style tools.
- The escaped-defect guard (G1) for trials is not computed: escaped rows carry no session.
- Tokens per verified change only counts sessions that record verdicts with `ledger.sh`; use a window that starts after you began recording them.
