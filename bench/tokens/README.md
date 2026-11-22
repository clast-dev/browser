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
uv run bench/tokens/run.py --repeats 3 --out bench/tokens/results/<os>-<arch>-<date>.jsonl
python3 bench/tokens/run.py --report bench/tokens/results/<file>.jsonl
```

For the measurement, the Anthropic SDK reads `ANTHROPIC_API_KEY` (and
`ANTHROPIC_BASE_URL` for a proxy). `--models`, `--modes` and `--tasks` take
comma-separated values. Use `--cache proxy` when the proxy sets its own cache
breakpoints.

`--repeats N` runs each model, mode and task combination `N` times (default 1).
Rows record a zero-based `repetition`. Resuming with the same `--out` skips
every recorded repetition, including finished failures. Increasing `N` adds
repetitions to the same file. Resume with the same model and cache settings,
and keep the `.spend` sidecar next to the JSONL file.

`--budget USD` caps spend across the whole results file (default $30). Each
request reserves its worst-case cost in the sidecar before it starts. An
interrupted or budget-stopped run keeps its spend, and a later invocation can
retry its repetition. The November 19 rows have no `repetition` field and used
earlier completion and error checks. Copy that JSONL to a new output path once
to charge its $2.653819 against the same $30 cap while scheduling all 360 new
runs with `--repeats 3`. The report shows the legacy rows separately.

`--report` splits results by model and mode. Tokens and cost per completed
task divide totals for all recorded attempts by the number that succeeded.
Successful runs also get a mean and min/median/max. Each paired comparison
matches successful runs by task and repetition, then reports the mean and
range of their token and cost differences for each task. Negative differences
favor the first mode. Each task with at least one pair contributes one mean
difference and one vote. The exact two-sided sign test excludes ties.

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
