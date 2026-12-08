# Contributing

Bug reports, ideas and pull requests are welcome. For a larger change, open an
issue first so we can agree on the approach before you write the code.

## Building and testing

The Rust toolchain is pinned in `rust-toolchain.toml`; rustup installs it on
the first `cargo` call. From the repository root, this prints and runs the
checks your change needs:

```sh
cargo run -q --manifest-path scripts/check/Cargo.toml
```

The first test run downloads the pinned Chromium ([docs/chromium.md](docs/chromium.md)).
Run the suite as one `cargo test` from the root; the [Test](README.md#test)
section explains why. New dependencies are pinned exactly (`=x.y.z`) and use a
licence `deny.toml` allows.

Linux CI never compiles the macOS code, and some changes also need the native
window tests on a Mac; the command says so. If you cannot run a check it
lists, say so in the pull request. For a visible or behaviour change, also run
the app or service, try the change and attach captures or output.

## Pull requests

- Branch names: `feature/<slug>`, `fix/<slug>`, `docs/<slug>`, `chore/<slug>`
  or `refactor/<slug>`, lowercase and hyphenated.
- One logical change per pull request. Link its issue with `Closes #N`.
- Commit and PR titles follow [Conventional Commits](https://www.conventionalcommits.org/)
  (`feat(sdk): …`, `fix(service): …`). Pull requests are squash-merged.
- A new capability goes into the protocol and SDK first (`crates/protocol`,
  `crates/sdk`), then into the MCP server and CLI.
- Changed behaviour comes with a test that fails without the change.

## Licence

By contributing you agree that your contribution is licensed under the
[Apache License 2.0](LICENSE), as section 5 of that licence describes.
