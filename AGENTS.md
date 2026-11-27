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
Mac before a PR that changes them.

## Layout

See the crate table in `README.md`. `crates/sdk` is the only client of the
protocol; the MCP server and CLI build on it, so add a capability to the
protocol and SDK first, then expose it.
