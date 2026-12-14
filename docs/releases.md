# Releases

The nightly publishes itself on a schedule. Alphas and releases are manual: a
maintainer runs **Actions → Release → Run workflow** on `main`
(`.github/workflows/release.yml`). Nothing publishes on a push or a tag.

## What a release contains

| Asset                                    | Contents                                                                                       |
| ---------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `Clast-Browser-<label>-macos-arm64.zip`  | `Clast Browser.app` for Apple silicon, macOS 13 or later, built by `scripts/mac-app.sh`.        |
| `clast-browser-<label>-linux-x86_64.tar.gz` | The `clast-browser` command (service, MCP server, CLI), `LICENSE`, `NOTICE`, third-party notices. |
| `SHA256SUMS`                             | SHA-256 of both.                                                                               |

New builds include `LICENSE`, `NOTICE` and `THIRD-PARTY-NOTICES.md` in
both archives. On macOS, look in `Clast Browser.app/Contents/Resources`.
On Linux, look beside the executable. Older Mac bundles may contain only
the third-party notices.

Unpack the Mac zip with Finder or `ditto -x -k`. Plain `unzip` drops
extended attributes, and with them the signature of the shell script
`Contents/MacOS/login-clast-browser`, so the bundle then fails
`codesign --verify`. A Mach-O login launcher would remove that limit.

Both download their pinned browser engine on first start; no engine ships in
an asset. The Linux binary links the glibc of the Ubuntu 24.04 runner (2.39),
which the run's summary names. Linux arm64 and a standalone macOS CLI are not built
yet: neither has a native test run behind it.

## Channels

- **nightly**: runs every day at 03:17 UTC, and on demand (the default
  choice). It builds the newest `main` commit whose CI push run passed and
  publishes it as a GitHub prerelease tagged
  `v<version>-nightly.<yyyymmdd>.<short sha>`: the build date (UTC) and the
  commit. After publishing, the run keeps the 14 newest published nightlies
  and deletes older nightly releases and their tags. When that commit already
  has a nightly, the run publishes nothing.
- **alpha**: tag `v<version>-alpha.<n>`, a GitHub prerelease, with `n` one
  past the highest existing alpha of that version. Cut one when there is
  something worth announcing, after adding its notes to `CHANGELOG.md`.
- **beta** does not exist yet. Add it once the protocol and SDK promise not
  to break between releases.
- **release**: tag `v<version>`. The app is signed with a Developer ID
  Application certificate and the hardened runtime, notarized and stapled.
  The run fails before building when any Apple secret below is missing.

Nightly and alpha apps are ad-hoc signed, so Gatekeeper blocks them on first
open; the release notes give the `xattr` step to run them anyway. Older
`v0.1.0-preview.<sha>` prereleases came from a channel the alphas replaced.

To roll back on macOS, download the Mac zip from an older nightly's release
page. Quit Clast Browser, unpack the zip in Finder or with `ditto -x -k`,
and replace `Clast Browser.app` in `/Applications`. Run
`xattr -dr com.apple.quarantine "/Applications/Clast Browser.app"` before
opening it.

The Mac app checks this repository's releases when it opens, every 6 hours
and on request (`crates/shell/src/update.rs`). The state is the app's, not a
window's: a download continues, and an update waits for Restart, across
closing and reopening the window. It offers only a newer
build of its own channel: a nightly the newest nightly by date, an alpha the
newest alpha, a release the newest release that is not a prerelease or draft.
A local build names no channel and does not check. Set
`CLAST_BROWSER_UPDATE_FEED` to a URL serving the same JSON to test it.

While the repository is private, its release list answers 404 to the
signed-out check. The app then asks again with a GitHub token, `GH_TOKEN` or
`GITHUB_TOKEN`, else the GitHub CLI's login (`gh auth token`), and downloads
the assets through the API with it. It sends the token only to
`api.github.com`. Without one, the check fails as before. An update the app
downloads itself is not quarantined, so Gatekeeper does not ask again.

**Update** installs it when the app runs from `Clast Browser.app` and the
release has the Mac zip and `SHA256SUMS` (`crates/shell/src/install.rs`): it
downloads the zip to its own folder, `<label>-<pid>` in
`~/Library/Caches/dev.clast.browser/updates`, checks its SHA-256, unpacks it
with `ditto -x -k`, and requires `codesign --verify --deep --strict` to pass
and the new `clast-browser --version` to name the release. A new download
removes only the folders of shells that ended, so another running shell keeps
the update it waits to restart into. **Restart to update** then quits the
app; a detached helper, whose pid the download folder records so no cleanup
removes it meanwhile, waits for the app to exit, swaps the bundle through its own staging copy
(restoring the old one if the swap fails; helpers replacing the same app take
turns under a lock beside it), restarts the Start at login agent if it is on,
and opens the app. It logs to `swap.log` beside the unpacked app. The next
connection restarts an idle service of the old build. Otherwise **Update**
opens the release page.

`<version>` is `[workspace.package] version` in `Cargo.toml`, the only version
source. Bump it, and add its `CHANGELOG.md` section, by PR before a release
run; the release notes include the section whose heading starts with
`## <version>`.

`clast-browser --version` names the release and its commit:
`0.1.0-nightly.20261206.633078a`, `0.1.0-alpha.1+633078a` or `0.1.0+633078a`.
A local build prints just the commit.

Tick **draft** to keep the GitHub Release as a draft for review; publish it
from the Releases page. The run creates the tag at the checked commit either
way. To retry after a failed run, delete the tag and draft it left behind.

## What a run checks

1. It runs from `main` only, one release at a time, and only on fresh
   ephemeral Blacksmith runners: never on the self-hosted runners that run
   pull requests.
2. The tag and any release (draft included) with that name must not exist;
   the tag is created through the API, so one created meanwhile fails the run
   instead of moving the release to another commit. A nightly replaces a
   tag or draft of its own name that a failed run left behind.
3. CI's latest push run on `main` for the commit (its `test` and `licenses`
   jobs) passed. The run does not repeat it.
4. It runs no native window test; some depend on the desktop session's window
   occlusion. PRs run only a risky area's window tests (`AGENTS.md`). An
   alpha or release needs a passing `window` job of the Window tests workflow
   on `main` at its commit: the daily run gives one when `main` has not moved
   since, otherwise run **Actions → Window tests** on `main` first. The
   programs that workflow leaves out still need a maintainer's Mac. A nightly
   needs no window run.
5. `scripts/release-package.sh` builds each asset from a clean tree, unpacks
   it again and checks that the packaged `clast-browser --version` names the
   commit. It verifies the app's signature, and for the release channel the
   stapled ticket and a Gatekeeper assessment.
6. The macOS job opens the unpacked app and waits for its shell process.
7. Assets go to a draft first; it is published only when all three are there.

Run the packaging locally the same way:

```sh
scripts/release-package.sh macos 0.1.0-local dist   # on an Apple silicon Mac
scripts/release-package.sh linux 0.1.0-local dist   # on x86_64 Linux
```

## Signing secrets (release channel)

Repository secrets, under **Settings → Secrets and variables → Actions**.
They need an Apple Developer Program membership.

| Secret                            | Value                                                                                   |
| --------------------------------- | --------------------------------------------------------------------------------------- |
| `APPLE_DEVELOPER_ID_P12_BASE64`   | The Developer ID Application certificate and its private key, exported as `.p12`, base64. |
| `APPLE_DEVELOPER_ID_P12_PASSWORD` | The `.p12` export password.                                                              |
| `APPLE_NOTARY_KEY_P8`             | An App Store Connect API key (`.p8` contents) with the Developer role.                  |
| `APPLE_NOTARY_KEY_ID`             | That key's ID.                                                                          |
| `APPLE_NOTARY_ISSUER_ID`          | The team's issuer ID from App Store Connect → Users and Access → Integrations.         |

The macOS job imports them into a temporary keychain and deletes it at the end.
Locally, set `CLAST_BROWSER_SIGN_IDENTITY` to the identity's name and
`CLAST_BROWSER_NOTARY_PROFILE` to a `xcrun notarytool store-credentials`
profile (and `CLAST_BROWSER_NOTARY_KEYCHAIN` when it is not in the default
keychain) before running `scripts/release-package.sh macos`.

Before the first release-channel run, check on a Mac that a hardened-runtime
build's service still starts its downloaded Chromium: the hardened runtime
has never been exercised here.

## Cost

Release jobs run on Blacksmith and use its minutes. The macOS job
uses `blacksmith-6vcpu-macos-15` (Apple M4). The Linux build uses
`blacksmith-4vcpu-ubuntu-2404`. Blacksmith bills per runner type beyond its
monthly free minutes; a macOS build takes roughly 15–25 minutes. The nightly
builds only on days when `main` has a new green commit.
