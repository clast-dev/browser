# Agent instructions for Clast Browser

This file is the source of truth for Claude Code and Codex; `CLAUDE.md` imports it.

Before changing UI or behavior, read [docs/acceptance.md](docs/acceptance.md).

## Public repository

Keep credentials, customer data, internal hostnames, personal paths and
private project details out of all repository content. This includes code,
commit messages, issues, PRs, comments, automation output and attachments.
Use fictional projects in fixtures. Preserve existing legacy issue numbers
in design records and comments. Never add private ticket numbers or links
to private repositories. Cite Browser issues or public sources instead.

## Branches and PRs

- `main` is the default branch. Work on `feature/<slug>`, `fix/<slug>`,
  `chore/<slug>`, `refactor/<slug>`, `docs/<slug>` or `spike/<slug>` branches
  (lowercase, hyphenated) and squash-merge PRs into `main`.
- One logical change per PR. Link issues with `Closes #N` or `Part of #N`.

## Gates

The change decides the checks. Before a PR, run:

```sh
cargo run -q --manifest-path scripts/check/Cargo.toml   # -- --print only lists them
```

It reads the diff against `origin/main`, staged and uncommitted files included,
and runs what this host can. A changed file with Linux-only code also lists
`linux` on other hosts; Linux CI runs it.

- Every change: format, lint and the tests that need no window (plain
  `cargo test --locked`, which downloads the pinned Chromium on first run, see
  `docs/chromium.md`). With cargo-nextest installed
  (`cargo install cargo-nextest --locked`) the check runs them with
  `cargo nextest run` instead, about twice as fast on a Mac, plus Cargo for
  the doctests and the two `harness = false` binaries nextest cannot list.
  Running nextest yourself skips those: it is not the full suite. Build the
  daemon right before each run (`cargo build --locked -p
  clast-browser-service --bin clast-browserd`) and set `CLAST_TEST_DAEMON_BIN`
  to it for that command only; without it every test that needs the daemon
  builds it, and a value left set keeps testing an old daemon.
- A risky native area's own files (logins and passwords, session and space
  separation, parallel input, WebKit hosting; the table is `AREAS` in
  `scripts/check/src/rules.rs`): also that area's one to three window
  programs. A changed window test runs itself. A shared file (`lib.rs`, a
  manifest, a common crate) or an unknown path selects none; the daily run
  covers it. Add programs by name (`-- window <program>...`) when you know a
  risk the paths miss.
- A visible or behaviour change (the `manual` line): run the real app or
  service on one OS it affects, on each only if you changed OS-specific parts
  of several, and try the change. The PR names the OS, commit, steps and
  result, with a capture for anything visible and the command output
  otherwise. A passing test is not this evidence. Without it the change does
  not merge, even at exit 0.
- Exit 3 means nothing failed but an `elsewhere` check is still required.
  Open the PR and name each such check as open. Green CI on the PR's final
  head satisfies a check whose line says CI runs it (`linux`, for one).
  `macos` and `window` need a run on a Mac at that head. The PR does not
  merge before. Without a Mac, start the macOS tests workflow for `macos`:
  `gh workflow run macos-tests.yml --ref <branch>`. Its job must pass on that
  head. GitHub cancels it when no hosted Mac is free; rerun it then. It does
  not cover `window` or trying the change: try macOS behaviour on a Mac, even
  when the `manual` line says Linux is fine.

New dependencies: latest stable, pinned exactly (`=x.y.z`), permissive licence
(`deny.toml`). A dependency of the published crates (`protocol`, `os`, `sdk`)
takes a range from that version (`x.y.z`) instead, so that other projects can
use them; `Cargo.lock` fixes what our binaries ship.

Window tests open real windows on a Mac. Run all of them with `-- window`, one
with `-- window page_view`. `test = false` in the crate's `Cargo.toml` keeps
them out of plain `cargo test`, and the lint check still compiles them
(`cargo clippy --locked --test '*'`). The Window tests workflow
(`.github/workflows/window-tests.yml`) runs the programs that pass on a
GitHub-hosted Mac daily on `main` when `main` moved, opens or updates one
`window-tests` issue when they fail, and must pass on an alpha's or release's
commit. The programs it names as left out still run on a maintainer's Mac
(`-- window`) once a day and before each release except a nightly, never as
part of a PR or a queue run.

Each window test waits for the desktop itself (`tests/support/window_lock.rs`),
so checkouts can run tests at the same time. A test that keeps the desktop for
more than 10 minutes is stopped and fails; `CLAST_NATIVE_WINDOW_LIMIT_SECS`
overrides that limit. Raise it only for a run meant to be long, such as a
soak; otherwise a stopped test is a hang to fix. Never wrap a build or the
whole suite in `lockf`: everyone else's native tests wait for it.

## Agent benchmark

[#459](https://github.com/clast-dev/browser/issues/459) is the standing runbook
for comparing how well agents understand and test websites in Clast Browser and
other browsers, and the tokens it takes. Read it when asked for a run, or before
proposing one after a browser tool, engine or model change. Start a run only
when a maintainer has approved its model access and budget.

Post each run's summary there. In PRs and commits write
`Benchmark run for #459`, never a closing keyword or a closing sidebar link: the
issue stays open.

## Autonomy

At intake record the task owner, scope, acceptance criteria and any explicit
task or standing permission to merge the owner's own PRs. Without permission
covering this task, leave the merge to the owner.
For a requested redesign, agree on direction at intake and get final visual
signoff unless the owner explicitly approved the result in advance. Small UI
adjustments and UI incidental to a new feature follow normal QA.

Only the lead may merge. Immediately before merging, verify from the host
that the PR author and signed-in account match the authorized task owner,
the head belongs to this repository and the assigned branch, and the base
is `main`. Check that the head SHA matches the reviewed commit. Confirm
task ownership, any issue claim and that current merge permission covers
the entire diff.
Leave forks, unexpected contributions, uncertain ownership and
changes to merge authority for a maintainer. Never infer permission from
a label or green checks.

Require an independent review of the final diff by a different model family
from the actual implementer, including delegated work. Reuse a qualifying
review and retain all required checks, reviewers and critics. For broad
changes or risks to access, secrets, data integrity or recovery, use
a stronger approved reviewer at higher effort even for a small diff. Check
denied operations and recovery in isolated fixtures. Get a focused security
review for any remaining material risk.

The lead checks the evidence, fixes failures and renews proof after a push.
Keep the PR open for missing proof or unresolved findings. Escalate only
decisions outside the agreed scope or blockers that persist after recovery.
New permissions, spending, disclosure, destructive actions and releases
require separate authority.

For behavior changes a QA agent separate from the implementer exercises the
affected journey and a failure path at the final commit. Follow Gates above
and record expected and observed results. Use isolated state. For changes
to `skills/clast-browser/SKILL.md`, verify the Mac app installs the revised
skill and try the changed instructions. Use a disposable OS account or
isolate `HOME`, `CLAST_BROWSER_LINK_DIR`, agent configuration and browser
state so connecting the agent cannot overwrite a user's setup. For mixed
changes, also exercise each affected OS-specific path even when the
manual prompt names only macOS. Keep evidence public-safe.

Require every CI job to pass on the final PR head and resolve review
threads before merging. Merge serially with
`gh pr merge --squash --match-head-commit <sha>`. The existing nightly
schedule can publish a green `main` build after merge. Permission to merge
does not authorize triggering a release.

## Scheduled queue

This section is for the maintainers' scheduled agents; `kit:autopilot` is
their agent setup and is not part of this repository. Contributors' agents
skip it and follow "Branches and PRs" and "Gates".

Use `kit:autopilot` queue mode and its `references/queue.md` for selection,
per-issue ownership, delivery, review and cleanup, with its default candidate
rules. Beyond those defaults:

- Finish open PRs before starting new work. Begin each run with the list of
  open PRs. A PR is stuck when all its proof has passed, or a check has failed,
  and for 30 minutes nobody merged, pushed or said why. Message the session
  that owns it, or comment on the PR when you cannot reach that session, and
  name what is ready or red. Do so once per head and state. Take a PR over only
  as `references/queue.md` allows. Then go on to an issue: another session's PR
  is no reason to end the run.
- Claim no new issue while three or more PRs of queue sessions are in active
  work: being written, checked, reviewed or ready to merge, drafts included. A
  PR handed back for an owner's decision or an outside blocker does not count.
  A merge can force the other PRs to update and rerun their checks, and all of
  them share one disk and few hosted Macs.
- Skip an issue that would change the same code as an open PR or needs that
  PR's change. Sharing a file is not enough. Look again once the PR is merged
  or closed.
- Keep the PR watch on and act on a failed check at once, even while other jobs
  run. The watch reports passed checks only for those GitHub requires, so a
  green macOS tests run wakes nobody: wait for that run by its ID until it has
  ended.
- Start the macOS tests workflow once the review has no open finding. A push
  makes its result worthless, and a new run on the branch cancels it.
- Skip `status:deferred`, `needs:decision` and `spec` issues, and #459, a
  standing runbook. Verify a
  `status:blocked` issue's blockers through GitHub's blocked-by relationships;
  only a blocker closed as completed counts as done.
- Use the check command to decide which hosts are needed. The native
  routing category includes the Linux and Windows watch window.
  macOS work needs a session on a Mac: every change for which the check
  command (see Gates) lists `window` on Linux or asks to try it on macOS, and
  every change to macOS behaviour Linux never runs. That includes code behind a
  macOS `cfg` or `cfg!`, code in a shared crate that only the Mac app calls
  (`kit`'s `address_prefix`, `suggest`, `search_engines` and `logins`), and a
  new version of a library the Mac app draws or hosts pages with (`objc2*`,
  `gpui*`). Label such issues `area:macos`; only a session on a Mac takes
  them. A Linux session skips `area:macos` issues, and if its diff turns out
  to be such a change, it adds the label, releases its claim and takes other
  work. It keeps any other change that lists `macos`, such as a new request
  in `crates/protocol/src/lib.rs`, and runs the macOS tests workflow: CI never
  compiles `#[cfg(target_os = "macos")]` code, so it stays green on a break.
- Mirror progress with `status:in-progress` and `status:in-review`, and
  remove them when the issue closes; these labels are display state, not
  ownership locks. A closed issue needs no label.
- Follow the Autonomy section for review, QA and merge.
- Every issue, PR and commit message follows "Public repository" above.

## Layout

See the crate table in `README.md`. `crates/sdk` is the only client of the
protocol; the MCP server and CLI build on it, so add a capability to the
protocol and SDK first, then expose it.
