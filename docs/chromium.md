# Pinned Chromium

The service runs one pinned `chrome-headless-shell` build per target
(ADR 0034, #619). `crates/engine-chromium/src/download.rs` holds the version and
the hashes. This page records where they come from.

| Field   | Value                                                                                                                |
| ------- | -------------------------------------------------------------------------------------------------------------------- |
| Version | `157.0.8103.78` (Chrome for Testing, Stable channel on 2026-11-16)                                                   |
| Source  | `https://storage.googleapis.com/chrome-for-testing-public/<version>/<platform>/chrome-headless-shell-<platform>.zip` |
| Index   | `https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions-with-downloads.json`                 |

| Target        | Platform      | SHA-256 of the zip                                                 |
| ------------- | ------------- | ------------------------------------------------------------------ |
| Linux x86_64  | `linux64`     | `f90329720fb61e5a76da9b6b509b6ad12a484c9c5df0359403e935177c6d153a` |
| Linux aarch64 | `linux-arm64` | `912fbf877e53de34d7b3cca5104f3b95607d41bd35412ccc6cd2a599ff0c0dbf` |
| macOS arm64   | `mac-arm64`   | `17bf66d53c1b1104dcb641c5b331cd4ac5d200c778f5feed0934a0b92deaf8d6` |
| macOS x86_64  | `mac-x64`     | `f1a6a9561eaf1f409849538de663695d36d72fbf1ebca4d42e47c7b5f2a157f3` |

Chrome for Testing publishes no checksums. The hashes above were computed
from the downloads on 2026-11-16, and the service refuses a zip that does not
match them.

The download lands in `$XDG_CACHE_HOME/clast-browser` (else `~/.cache/clast-browser`) on Linux and
`~/Library/Caches/clast-browser` on macOS. `--cache-dir` or
`CLAST_BROWSER_CACHE` overrides the location. `clast-browserd --install`
downloads the build and prints the executable's path.

## Bumping

1. Pick a Stable version from the index and download the four zips.
2. Run `sha256sum *.zip`, then update `CHROME_VERSION` and the hashes in
   `download.rs` and in this table together.
3. Run `cargo test --locked`. The acceptance tests download the new build.

The signed updater and the update window from ADR 0034 are not built yet.
