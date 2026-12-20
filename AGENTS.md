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
  `docs/chromium.md`).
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
  merge before.

New dependencies: latest stable, pinned exactly (`=x.y.z`), permissive licence
(`deny.toml`).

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

## Scheduled queue

This section is for the maintainers' scheduled agents; `kit:autopilot` is
their agent setup and is not part of this repository. Contributors' agents
skip it and follow "Branches and PRs" and "Gates".

Use `kit:autopilot` queue mode and its `references/queue.md` for selection,
per-issue ownership, delivery, review and cleanup, with its default candidate
rules. Beyond those defaults:

- Skip `status:deferred`, `needs:decision` and `spec` issues, and #459, a
  standing runbook. Verify a
  `status:blocked` issue's blockers through GitHub's blocked-by relationships;
  only a blocker closed as completed counts as done.
- macOS work needs a Mac: Linux CI never compiles
  `#[cfg(target_os = "macos")]` code, so it stays green on code nobody built.
  That is every change for which the check command (see Gates) lists `macos`
  or `window` on Linux. Label such issues `area:macos`; only a session on a
  Mac takes them. A Linux session skips `area:macos` issues, and if its diff
  turns out to list either, it adds the label, releases its claim and takes
  other work.
- Mirror progress with `status:in-progress` and `status:in-review`, and
  remove them when the issue closes; these labels are display state, not
  ownership locks. A closed issue needs no label.
- Merge only after every CI job passed on the PR's final head and, for a
  visible or behaviour change, the PR has the evidence from running it
  (Gates). Use `gh pr merge --squash --match-head-commit <sha>`. Merges stay
  serial.
- Every issue, PR and commit message follows "Public repository" above.

## Layout

See the crate table in `README.md`. `crates/sdk` is the only client of the
protocol; the MCP server and CLI build on it, so add a capability to the
protocol and SDK first, then expose it.
