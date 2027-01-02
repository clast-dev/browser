# Contributing

Bug reports, ideas and pull requests are welcome. For a larger change, open an
issue first so we can agree on the approach before you write the code.
Everyone taking part follows the [code of conduct](CODE_OF_CONDUCT.md).

## Reporting a bug

Include your OS and architecture, the Browser version or commit, the engine,
and whether you used the Mac app, CLI, or MCP. Give the shortest steps you
can reproduce, what you expected, and what happened. A local fixture or a
public test page helps others try the same steps.

Review logs and captures for private URLs, account details, and tokens before
posting them. Report vulnerabilities through the private channel in the
[security policy](SECURITY.md).

## Building and testing

The Rust toolchain is pinned in `rust-toolchain.toml`; rustup installs it on
the first `cargo` call. On Linux, the workspace also needs `pkg-config` and the
development files of fontconfig and xkbcommon, and its tests need
`dbus-daemon`. On Debian or Ubuntu:

```sh
sudo apt-get install pkg-config libfontconfig-dev libxkbcommon-dev dbus-daemon
```

From the repository root, this prints and runs the checks your change needs:

```sh
cargo run -q --manifest-path scripts/check/Cargo.toml
```

The first test run downloads the pinned Chromium ([docs/chromium.md](docs/chromium.md)).
Run the suite as one `cargo test` from the root. The [Test](docs/reference.md#test)
section explains why. For faster local iteration without breaking workspace
feature unification, filter with `cargo test --locked --test <name>` rather
than `cargo test -p`. New dependencies are pinned exactly (`=x.y.z`), or
take a range (`x.y.z`) in the published crates (`protocol`, `os`, `sdk`), and
use a licence `deny.toml` allows.

Linux CI never compiles the macOS code, and some changes also need the native
window tests on a Mac; the command says so. If you cannot run a check it
lists, say so in the pull request. For a visible or behaviour change, also run
the app or service, try the change and attach captures or output.

## Pull requests

- Branch from `main` and open a pull request back into it. Use
  `feature/<slug>`, `fix/<slug>`, `docs/<slug>`, `chore/<slug>`,
  `refactor/<slug>`, or `spike/<slug>` with a lowercase, hyphenated slug.
- Keep each pull request to one logical change. Link its issue with
  `Closes #N` for completed work or `Part of #N` for a partial change.
- Commit and PR titles follow [Conventional Commits](https://www.conventionalcommits.org/)
  (`feat(sdk): …`, `fix(service): …`). Pull requests are squash-merged.
- A new capability goes into the protocol and SDK first (`crates/protocol`,
  `crates/sdk`), then into the MCP server and CLI.
- Changed behaviour comes with a test that fails without the change.
- The GitHub test and licence checks must pass, and review threads must be
  resolved before merge. See [repository gates](AGENTS.md#gates) for local
  checks and evidence for behaviour changes.

## Licence

By contributing you agree that your contribution is licensed under the
[Apache License 2.0](LICENSE), as section 5 of that licence describes.
