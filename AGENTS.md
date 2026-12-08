# Agent instructions for Clast Browser

This file is the source of truth for Claude Code and Codex; `CLAUDE.md` imports it.

## Public repository

Everything here is public. Never commit or write in an issue, PR or commit
message anything from the private Clast product: internal issue numbers, links
to private `clast-dev` repositories, hostnames, credentials or customer data.
Issue numbers from #600 to #999 that already appear in code comments and
`docs/` refer to the earlier private tracker; leave them, and never add new ones.

## Branches and PRs

- `main` is the default branch. Work on `feature/<slug>`, `fix/<slug>`,
  `chore/<slug>`, `refactor/<slug>`, `docs/<slug>` or `spike/<slug>` branches
  (lowercase, hyphenated) and squash-merge PRs into `main`.
- One logical change per PR. Link issues with `Closes #N` or `Part of #N`.

## Gates

Run before a PR; CI (`.github/workflows/ci.yml`) runs the same:

- `cargo fmt --all --check`
- `cargo clippy --all-targets --locked -- -D warnings`
- `cargo test --locked` (downloads the pinned Chromium on first run, see
  `docs/chromium.md`)
- `scripts/licenses.sh check` for any dependency change. New dependencies:
  latest stable, pinned exactly (`=x.y.z`), permissive licence (`deny.toml`).

`crates/shell`, `crates/engine-webkit` and `crates/view` are macOS code behind
`cfg(target_os = "macos")`. CI runs on Linux, so run their native tests on a
Mac before a PR that changes them. Each native test waits for the desktop
itself (`tests/support/window_lock.rs`), so checkouts can run plain
`cargo test` at the same time. Never wrap a build or the whole suite in
`lockf`: everyone else's native tests wait for it.

## Scheduled queue

This section is for the maintainers' scheduled agents; `kit:autopilot` is
their agent setup and is not part of this repository. Contributors' agents
skip it and follow "Branches and PRs" and "Gates".

Use `kit:autopilot` queue mode and its `references/queue.md` for selection,
per-issue ownership, delivery, review and cleanup, with its default candidate
rules. Beyond those defaults:

- Skip `status:deferred`, `needs:decision` and `spec` issues. Verify a
  `status:blocked` issue's blockers through GitHub's blocked-by relationships;
  only a blocker closed as completed counts as done.
- macOS work needs native tests on a Mac (see Gates): Linux CI never compiles
  `#[cfg(target_os = "macos")]` code, so it stays green on code nobody built.
  That covers `crates/shell`, `crates/engine-webkit`, `crates/view`, the
  launchd paths (`crates/service/src/activation.rs`, `crates/sdk/src/start.rs`,
  `crates/sdk/src/unit.rs`) and any other macOS-gated item. Label such issues
  `area:macos`; only a session on a Mac takes them. A Linux session skips
  `area:macos` issues, and if a fix turns out to need macOS-gated code, it
  adds the label, releases its claim and takes other work.
- Mirror progress with `status:in-progress` and `status:in-review`, and
  remove them when the issue closes; these labels are display state, not
  ownership locks. A closed issue needs no label.
- Merge only after every CI job passed on the PR's final head, using
  `gh pr merge --squash --match-head-commit <sha>`. Merges stay serial.
- Every issue, PR and commit message follows "Public repository" above.

## Layout

See the crate table in `README.md`. `crates/sdk` is the only client of the
protocol; the MCP server and CLI build on it, so add a capability to the
protocol and SDK first, then expose it.
