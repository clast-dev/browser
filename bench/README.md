# Memory bench

Does one shared browser use less memory than one browser per agent? This
bench answers it for the real service (#613,
replacing the pre-build baseline in ADR 0034).
ADR 0034's other measurement, tokens per completed task, is in [tokens/](tokens/README.md).

```sh
cd browser
cargo build --release --locked
target/release/clast-browser-memory-bench --out bench/results/<os>-<arch>-<date>.json
```

Flags: `--sizes 1,4,8`, `--pages FILE` (default `bench/pages.txt`),
`--unload-after SECS` (default 30, longer than the task at N = 8), `--idle-wait SECS` (default 45;
at least the unload delay plus one unload sweep, a quarter of the delay, plus 2 s),
`--daemon PATH` (default: `clast-browser` next to the bench binary, run as
`clast-browser serve`).
A run at the default sizes takes about fifteen minutes and needs the network for
the public pages.

## What it runs

At each N, four setups:

| Setup      | Browsers | Workspaces       | Unloading                            |
| ---------- | -------- | ---------------- | ------------------------------------ |
| `shared`   | 1        | N in one daemon  | off, then on (`--unload-idle-after`) |
| `separate` | N        | 1 in each daemon | off, then on                         |

Every workspace runs the same task at the same time: open each page of
`pages.txt` in its own tab, snapshot it, press `Add one` and type into `Name`
where the page has them. The bench samples the daemons' whole process trees
(daemon, Chromium and every Chromium child) three times:

- `started`: daemons and workspaces up, no tabs.
- `active`: two seconds after the task finished, a post-task peak; `idle`
  with unloading off is the steady state.
- `idle`: after `--idle-wait` seconds without a call. With unloading on,
  every tab has been unloaded by the end of the wait; `tabs_after_idle` in the
  JSON shows it. The table marks a sample `(invalid)` when tabs had begun to
  unload before `active`, or had not all unloaded before `idle`.

Memory is the whole tree's PSS on Linux (`/proc/PID/smaps_rollup`, which
splits shared pages between the processes mapping them) and its total
physical footprint on macOS (`footprint`, which counts shared memory once).
CPU is user plus system time of the processes alive at each sample; the
table's task CPU is `active` minus `started`, so browser startups are not
counted. On Linux it includes processes that exited (unloaded tabs' renderers,
through their parent's reaped-children time); on macOS it does not, so read
the macOS `idle` CPU with unloading on as live processes only.

### Why separate daemons stand in for separate Playwright browsers

The issue names N separate Playwright browsers. The bench runs N single-
workspace `clast-browserd` daemons instead: the same pinned
`chrome-headless-shell`, launch flags, driver and actions as the shared
setup, so the only variable is sharing. Playwright would also change the
Chromium build, flags and driver, and it has no idle-tab unloading to turn
on. Each daemon adds its own small Rust process to the separate setup's
total; the tables include it.

## Pages

`pages.txt` has two fixture pages and five public pages from the owner's
everyday stack: a GitHub pull request, and the Svelte, Go, Tokio and MDN
docs. Signed-in pages (the clast app, private GitHub) are left out so the
bench needs no credentials. Pass `--pages` to measure others.

## Results

`results/` holds one JSON file per run, with the machine, OS, Chromium
version and date. One run per row, so read small differences as indicative.
Every run had zero failed calls, every `active` sample came before the first
unload, and with unloading on every tab was unloaded by the end of the idle
wait.

Memory in MiB, shared against separate (saving in brackets):

| Machine                     | N   | Active, tabs loaded | Idle, unloading off | Idle, unloading on |
| --------------------------- | --- | ------------------- | ------------------- | ------------------ |
| macOS, M4, 16 GiB           | 4   | 2723 / 3010 (−10%)  | 2384 / 2646 (−10%)  | 266 / 552 (−52%)   |
| macOS, M4, 16 GiB           | 8   | 5223 / 5827 (−10%)  | 4509 / 4977 (−9%)   | 298 / 703 (−58%)   |
| Linux, Ryzen 5 3600, 31 GiB | 4   | 2558 / 2713 (−6%)   | 2023 / 2225 (−9%)   | 653 / 854 (−24%)   |
| Linux, Ryzen 5 3600, 31 GiB | 8   | 4804 / 5170 (−7%)   | 3808 / 4271 (−11%)  | 1109 / 1558 (−29%) |

- Sharing saves memory at N = 4 and N = 8 on both machines, but only the
  per-browser overhead: each workspace's pages still run in their own
  renderer processes. An empty browser costs about 45 MiB on macOS and
  50 MiB on Linux (`started`, 8 separate against 1 shared), and a loaded one
  more (86 MiB per extra browser on macOS at N = 8), probably browser-process
  caches; the bench records only tree totals, not a per-process breakdown.
- Unloading saves far more memory than sharing while tabs are idle; the cost
  of reloading an unloaded tab is not measured. At N = 8 it cuts idle memory by 93%
  (shared) and 86% (separate) on macOS, 71% and 64% on Linux. With every tab
  unloaded, sharing then halves what is left on macOS and saves about a
  quarter on Linux, where the shared tree keeps more memory after its tabs
  close (1109 MiB at N = 8 against 303 MiB at N = 1).
- Task CPU is the same within noise for both setups.
