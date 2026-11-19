# Token bench

Do workflows lower tokens per completed task? This bench answers it for the
real MCP server (#614,
ADR 0034's
second measurement). Its reversal trigger: if workflows do not lower tokens per
completed task, the workflow design is dropped for the simpler tool set. The
owner's rule for two models: drop only if workflows fail on both; if the models
disagree, the split goes to the owner.

```sh
cd browser
cargo build --release --locked
python3 bench/tokens/run.py --dry-run          # every task, scripted, no model
uv run bench/tokens/run.py --out bench/tokens/results/<os>-<arch>-<date>.jsonl
uv run bench/tokens/run.py --report bench/tokens/results/<file>.jsonl
```

For the measurement, the Anthropic SDK reads `ANTHROPIC_API_KEY` (and
`ANTHROPIC_BASE_URL` for a proxy). Flags: `--models`, `--modes`, `--tasks` (comma-separated),
`--budget USD` (hard cap, default 30: each request needs room for its worst case, and every response's cost goes to `<out>.spend` before the next request, so an interrupted run still counts), `--cache proxy`
for an API proxy that sets its own cache breakpoints. Results append one JSON
line per run; a rerun skips finished runs and counts their cost toward the cap.

## What it runs

20 tasks on five local pages (`pages/`): a shop with 40 products, a settings
form, a three-step sign-up, an inbox with 50 messages and a directory table
with 60 rows that loads late. `tasks.json` holds each prompt, the text the
finished page must show, and a scripted solution that `--dry-run` replays to
prove the task and its check are right.

Each run starts a fresh MCP server process (a new workspace), opens the page
in a tab, and gives the model the tab id, the task and one of three tool sets:

| Mode       | Tools                                   | Snapshot                                                        |
| ---------- | --------------------------------------- | --------------------------------------------------------------- |
| `full`     | `navigate`, `snapshot`, `click`, `type` | the whole tree                                                  |
| `filtered` | the same                                | `interactive_only` and `contains` filters, applied in the bench |
| `workflow` | `snapshot`, `workflow`, `evidence`      | the whole tree; actions go in workflow steps                    |

The server has no snapshot filter, so `filtered` applies one to the server's
output: it keeps the URL and untrusted-content marker lines, plus lines that
carry a ref or contain the given text. That stands in for a server-side filter
of the same rule.

A run ends when the model stops calling tools, after 40 model calls, or at the
budget. It succeeds when the tab's snapshot shows every expected string within
2 s of the end.

Settings, the same for every run: adaptive thinking, effort `medium`,
`max_tokens` 8000, one top-level 1h cache breakpoint (none with
`--cache proxy`). Tokens count uncached input, cache writes, cache reads and
output. Cost uses list prices (`PRICES` in `run.py`), so it is the API price
even when a proxy bills a subscription. Tool errors are tool calls that
answered an error, such as a stale ref, which the model then has to redo.
