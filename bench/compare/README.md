# Headless browser comparison

The [matrix](matrix.json) fixes the workload, versions, timing boundaries,
sample counts and budgets for #457. The browser-only driver sends the same
QA intent to Clast MCP, agent-browser, Playwright MCP and direct Playwright.
The [QA fixture](qa.html) uses the loopback HTTP convention from the
[token bench](../tokens/README.md). It adds a versioned form with server-side
receipts for submission, session isolation and viewport. The token bench
answers model and workflow cost questions. The
[Rust memory bench](../README.md) compares Clast configurations and supplies
the Linux PSS accounting convention used here.

## Run on a dedicated Linux VM

Use an otherwise idle x86-64 Linux desktop VM with at least 16 GiB RAM,
working unprivileged user namespaces, Python 3.11+, Node 22+ and the pinned
Rust toolchain. Install Chromium's shared libraries and the Firefox
GTK/ALSA libraries as shown in [Linux CI](../../.github/workflows/ci.yml).
Use the checkout and its release binaries for one revision. Keep output
and tools outside the checkout.

```sh
cargo build --release --locked -p clast-browser-cli
bench_dir=$(mktemp -d)
npm install --prefix "$bench_dir/tools" --ignore-scripts --save-exact \
  agent-browser@0.43.0 @playwright/mcp@0.0.88 playwright@1.66.1
export CLAST_BROWSER_CACHE="$bench_dir/cache"
chrome=$(target/release/clast-browser serve --install)

# Prime the pinned Linux x86-64 Firefox cache outside timed trials.
curl -fL https://archive.mozilla.org/pub/firefox/releases/161.0/linux-x86_64/en-US/firefox-161.0.tar.xz \
  -o "$bench_dir/firefox.tar.xz"
printf '%s  %s\n' 3e9b1e5132d7b53b1ad968c7300281e90e6a0ef57d0656b1516202d686d25733 \
  "$bench_dir/firefox.tar.xz" | sha256sum --check &&
mkdir -p "$CLAST_BROWSER_CACHE/firefox-161.0-linux-x86_64" &&
tar -xJf "$bench_dir/firefox.tar.xz" -C "$CLAST_BROWSER_CACHE/firefox-161.0-linux-x86_64"

python3 bench/compare/run.py --tools "$bench_dir/tools" --chrome "$chrome" \
  --smoke --out "$bench_dir/smoke.json"
python3 bench/compare/run.py --tools "$bench_dir/tools" --chrome "$chrome" \
  --dedicated --vm-image 'replace with the exact VM image ID' \
  --out "$bench_dir/headless.json"
python3 bench/compare/run.py --report "$bench_dir/headless.json"
```

In the shared agent environment, prefix the runner with `browser-gate run --`.
Smoke runs one repetition each at 1 and 5 sessions and stops all further
trials at the first whole-stack PSS sample at or above 5 GiB. Lower the VM's
other load before a dedicated run. The report withholds relative differences
from smoke runs, busy baselines, incomplete matrices and dirty checkouts.
Both launch commands write a fresh results file and return nonzero when a
trial failed or stopped. Keep the npm lockfile beside the raw results so
another runner can use the same transitive versions with `npm ci`.

## What is timed

- Readiness ends after opening one blank control tab in each session. The
  idle counts refer to fixture tabs in addition to that blank tab. The
  after-close cell opens five fixture tabs, then closes and releases those
  five before settling. The active cell does three consecutive QA flows
  in one session and leaves the final completed tab open.
- Each repetition starts fresh processes and profiles. The OS page cache is
  warm or uncontrolled. One contender runs at a time, and its position
  rotates between repetitions and scenarios. Throughput includes tool
  response time, evidence writes and receipt confirmation, with zero
  inference. Tool step latency runs from dispatch through the response
  and parsing. After a navigation, Clast can ask to retry a snapshot if the
  document changed before the tree was read. The driver records the reply
  and includes the retry in the snapshot's latency. The polling window is
  two seconds, with a separate per-call timeout.
- Linux sums process PSS from `smaps_rollup` and user/system ticks, including
  reaped child ticks, from `stat`. The process tree includes the Python trial
  driver, service, CLI or Node controllers and browser descendants. The
  fixture server and sampler are outside the tree for every contender.
  Peaks are sampled. Brief spikes between samples and CPU from descendants
  that exit before they can be sampled or reaped may be missed. The stop
  limit is a sampled guard, so use a VM allocation with headroom.
- Chromium uses the same executable for all four Chromium stacks. Launch
  flags, sandbox defaults, tool response shape, action settling and process
  sharing still differ. Clast Chromium uses one service for the workspaces.
  agent-browser runs one daemon and browser per session, Playwright MCP
  runs an isolated server and browser per session, and direct Playwright
  uses a browser and context per session. These are measurements of the
  tested stack configurations. Firefox has its own engine group. Firefox
  161.0 exposes a 634 px content area with a 720 px headless window on the
  smoke host. The matrix requests an 806 px outer window through
  `MOZ_HEADLESS_HEIGHT` and checks the actual 720 px content viewport on
  every fixture load. Clast's MCP footer can label this engine `visible`
  on Linux. The measured Firefox process identifies itself with `--headless`.
- The fixture requires a matching viewport and DPR, one correct submission
  per workflow, a session-specific storage marker, a confirmation snapshot
  and a PNG at the expected dimensions. Screenshots are evidence for visual
  review. The harness does not score individual pixels.

## Raw results schema v1

The JSON object includes the exact `matrix` and its SHA-256, fixture version
and digest, UTC timestamp, checkout revision, `mode`, `model`, machine and VM
image, tool versions and binary identities, cache state, effective budgets
and sampling intervals, memory and CPU methods, and `publishable` with
`publishable_reasons`. The self-contained report reads this embedded matrix.
Each attempted trial has a zero-based repetition, execution order (array
position), scenario object, contender ID, status and optional reason,
baseline index, timestamped resource samples, browser executable/build
and launch arguments as exposed by the OS, startup and batch wall time,
workflow/error/timeout counts and budget violations. Resource units are bytes and CPU seconds. Latency
uses milliseconds. The baseline records system CPU and available memory.
Nested sessions contain steps, fixture observations including the graphics
renderer, workflow receipts and paths relative to each trial directory.
Artifacts and logs sit in the sibling `.artifacts` directory. Review raw logs
and replace local paths before sharing them publicly.

For #460, set the OS and `memory_method` to the platform's accounting method
and use the same byte-valued sample fields. Report one platform and mode at a
time. For #459, use a distinct `mode` and a populated `model` object with the
exact client, provider, model, reasoning settings and budget. Add usage and
trace fields to each workflow and reuse the fixture receipts. Deterministic
records have `model: null`. A reader can ignore additive fields; a change in
the meaning of an existing field requires a new schema version.

```sh
python3 -m unittest discover -s bench/compare
python3 -m py_compile bench/compare/*.py
```
