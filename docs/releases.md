# Releases

The nightly publishes itself on a schedule. Alphas and releases are manual: a
maintainer runs **Actions → Release → Run workflow** on `main`
(`.github/workflows/release.yml`). Nothing publishes on a push or a tag.

## Install a nightly

Choose a nightly from [Releases](https://github.com/clast-dev/browser/releases)
and copy its full tag, including the leading `v`. For commands that take
`"$tag"`, set it in Bash.

```sh
read -rp 'Nightly tag: ' tag
```

**If you ran `clast-browser install-service`**, the OS records the path to
that build. Before upgrading, rolling back or removing it, finish your
sessions and run `clast-browser uninstall-service` with the original state
directory and socket settings. If it reports `service_busy`, finish any
work in the listed sessions, end each with `clast-browser sessions end ID`
and retry. After switching builds, run `clast-browser install-service`
from the new installation with the same environment, including any
`CLAST_BROWSER_*` and `XDG_CACHE_HOME` settings. Restart your MCP client.
Skip these steps if you use the default on-demand startup.

### Homebrew on Apple silicon

**Expect Gatekeeper to block first launch.** The app has an ad-hoc
signature and no Apple notarization. Homebrew trust applies only to the
cask. See the [local build instructions](../README.md#try-it-on-a-mac).

On macOS 13 or later, quit the app and move any existing copy out of
Applications. The [public tap](https://github.com/clast-dev/homebrew-tap)
installs the nightly and links its CLI.

```sh
brew trust --cask clast-dev/tap/clast-browser-app@nightly
brew install --cask clast-dev/tap/clast-browser-app@nightly
```

To remove it, quit the app and run `brew uninstall --cask clast-browser-app@nightly`.

For a specific tag, generate a local cask from a checkout instead. Skip the first command
if you already created the tap. Start with no other copy in Applications.

```sh
brew tap-new --no-git local/clast && brew trust --tap local/clast
tap=$(brew --repository local/clast) &&
  mkdir -p "$tap/Casks" &&
  recipe=$(mktemp "$tap/Casks/.clast-browser.XXXXXX") &&
  bash scripts/install.sh "$tag" --brew-cask > "$recipe" &&
  mv "$recipe" "$tap/Casks/clast-browser.rb" &&
  brew install --cask local/clast/clast-browser
```

To remove the local cask, quit the app and run `brew uninstall --cask local/clast/clast-browser`.

### Windows x64 setup

Download `Clast-Browser-<label>-windows-x64-setup.exe` and `SHA256SUMS` from the
same release. Enter the downloaded installer's path when prompted in PowerShell,
then compare the hash with the setup file's line in `SHA256SUMS`.

```powershell
$setup = Read-Host "Path to the downloaded installer"
Get-FileHash -Algorithm SHA256 -LiteralPath "$setup"
```

The installer is unsigned, so Windows SmartScreen may show a warning.

Run setup, then open **Clast Browser** from Start. Setup installs the window,
command and notices under `%LOCALAPPDATA%\Programs\Clast Browser` for your
account. To run the command in PowerShell, use its full path.

```powershell
& "$env:LOCALAPPDATA\Programs\Clast Browser\clast-browser.exe" --version
```

To upgrade or roll back, finish your sessions, quit Clast Browser from the
tray icon and stop any remaining `clast-browser.exe` from this installation
in Task Manager. Run the other version's setup. To remove Clast Browser,
quit it the same way, then choose **Clast Browser** under **Settings →
Apps → Installed apps** and select **Uninstall**. Your browser state and
downloaded engines stay in their own directories.

### Linux prerequisites

All three Linux methods require x86_64 and glibc 2.34 or newer. Older
nightlies need glibc 2.35, and the Bash installer says so. It and the npm
packer use GNU coreutils and tar.

The service downloads its own Chromium but uses the system's libraries. A
desktop usually has them. On a server, install them first. For Ubuntu 24.04
(on Ubuntu 22.04 and Debian 12, leave out each `t64`):

```sh
sudo apt-get update
sudo apt-get install --no-install-recommends libasound2t64 libatk1.0-0t64 \
  libatk-bridge2.0-0t64 libatspi2.0-0t64 libgbm1 libnss3 libxcomposite1 \
  libxdamage1 libxfixes3 libxkbcommon0 libxrandr2
```

For RHEL 9 and its rebuilds:

```sh
sudo dnf install alsa-lib atk at-spi2-atk at-spi2-core libXcomposite \
  libXdamage libXfixes libXrandr libxkbcommon mesa-libgbm nss
```

Ubuntu 24.04 also blocks the user namespaces that Chromium's sandbox needs.
Allow them for this Chromium with an AppArmor profile. Change the path if you
set `CLAST_BROWSER_CACHE` or `XDG_CACHE_HOME`.

```sh
sudo tee /etc/apparmor.d/clast-browser-chromium <<'EOF'
abi <abi/4.0>,
include <tunables/global>
profile clast-browser-chromium @{HOME}/.cache/clast-browser/**/chrome-headless-shell flags=(unconfined) {
  userns,
}
EOF
sudo apparmor_parser -r /etc/apparmor.d/clast-browser-chromium
```

The window needs a Wayland session, a Vulkan driver, and the libraries below.
A desktop usually has them. The Bash installer names libxkbcommon or the
Vulkan loader if it is missing. The `clast-browser` command needs none of
them. For Ubuntu 24.04:

```sh
sudo apt-get install --no-install-recommends libwayland-client0 libxkbcommon0 \
  mesa-vulkan-drivers
```

Without root access, you can set `CLAST_BROWSER_NO_SANDBOX=1` for your MCP
client before the service starts. A malicious page that exploits Chromium can
then act as your user, so use it only for pages you trust.

### Bash on Linux

This needs no checkout. It installs the newest release, or the newest alpha
while there is no release, or else the newest nightly.

```sh
curl -fsSL https://raw.githubusercontent.com/clast-dev/browser/main/scripts/install.sh | bash
"$HOME/.local/bin/clast-browser" --version
```

To choose a build, end the first line with `| bash -s -- "$tag"`, or with
`| bash -s -- nightly` for the newest nightly even when a release exists. From
a checkout, run `bash scripts/install.sh "$tag"`.

Add `$HOME/.local/bin` to your `PATH` if needed. The script checks the Linux
archive against that release's `SHA256SUMS`, checks the build ID and keeps the
executables and notices together under `~/.local/lib/clast-browser/`. It
switches the link in `~/.local/bin` only after those checks pass. Run it again
without a tag, or with a newer one, to upgrade or a retained older tag to roll
back. Restart your MCP client after switching. To uninstall, remove the link
and only the version directories you installed. Browser data lives separately.

The script also installs the window from an archive that has it: a
`clast-browser-shell` link beside the command, and **Clast Browser** in the
desktop menu (`clast-browser.desktop` in `~/.local/share/applications`, or
under `XDG_DATA_HOME`). The window lists the agents' sessions and lets you
watch a tab and take over. If the menu entry can't be written, or a file the
script did not make is in its place, the script says so and installs the rest.
Going back to an archive without the window removes both. To uninstall, remove
both as well.

### npm and npx on Linux

Use Bash to pack the latest nightly directly from GitHub without a checkout.
The package contains the verified command and notices, not the window. No
npm registry account or install hook is needed. Use a fresh directory for
each build and an npm prefix you own. npm resets file times on extraction, so the
launcher restores the binary's build time on first use. This lets the
service tell which build is newer.

```sh
package_dir=$(mktemp -d)
(cd "$package_dir" && curl -fsSL https://raw.githubusercontent.com/clast-dev/browser/main/scripts/install.sh | bash -s -- nightly --npm-pack)
package=("$package_dir"/clast-browser-*.tgz)
npx --offline --yes --package="${package[0]}" clast-browser --version
npm install --global --offline "${package[0]}"
```

Skip the last line for a one-off run. For a specific tag, replace `nightly`
with `"$tag"`. Use a persistent install for MCP or
an OS service, since npx can discard cached packages. To remove the global
package, run `npm uninstall --global clast-browser`.

### Homebrew on Linux

The public [clast-dev tap](https://github.com/clast-dev/homebrew-tap) has the
newest nightly as `clast-browser@nightly`, an alias of `clast-browser-nightly`.
Homebrew cannot name a formula `@nightly` itself, so upgrade and uninstall
commands use the formula's own name. The tap checks for a new nightly every
two hours.

```sh
brew trust --formula clast-dev/tap/clast-browser-nightly
brew install clast-dev/tap/clast-browser@nightly
```

Upgrade with `brew update && brew upgrade clast-browser-nightly`, and remove
it with `brew uninstall clast-browser-nightly`. `install.sh nightly
--brew-formula` writes the tap's formula.

For a chosen tag, create a local tap once. The generated formula pins the tag
and checksum. Homebrew downloads and verifies the archive at install time.

```sh
brew tap-new --no-git local/clast && brew trust --tap local/clast
tap=$(brew --repository local/clast) &&
  recipe=$(mktemp "$tap/Formula/.clast-browser.XXXXXX") &&
  bash scripts/install.sh "$tag" --brew-formula > "$recipe" &&
  mv "$recipe" "$tap/Formula/clast-browser.rb" &&
  brew install local/clast/clast-browser &&
  brew test local/clast/clast-browser
```

To switch builds, set the new tag and repeat the block from `tap=` with
`brew reinstall` in place of `brew install`. This also works for a rollback
or two nightlies from the same day. Remove the formula's installation with
`brew uninstall local/clast/clast-browser`. The formula installs the command, not the
window.

Maintainers can run `bash scripts/test-install.sh` on x86_64 Linux with npm
to check the installer and package generation offline. The test uses a
temporary home and fixture archives. See [packaging for npm](npm.md) for
the separate registry release process.

## What a release contains

| Asset                                    | Contents                                                                                       |
| ---------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `Clast-Browser-<label>-macos-arm64.zip`  | `Clast Browser.app` for Apple silicon, macOS 13 or later, built by `scripts/mac-app.sh`.        |
| `clast-browser-<label>-linux-x86_64.tar.gz` | The `clast-browser` command (service, MCP server, CLI), its window `clast-browser-shell`, `LICENSE`, `NOTICE`, third-party notices. |
| `Clast-Browser-<label>-windows-x64-setup.exe` | Per-user Windows x64 installer with the command, desktop shell, Start menu shortcut and notices. |
| `SHA256SUMS`                             | SHA-256 of each download.                                                                      |

New builds include `LICENSE`, `NOTICE` and `THIRD-PARTY-NOTICES.md` in
every package. On macOS, look in `Clast Browser.app/Contents/Resources`.
On Linux and Windows, look beside the executable. Older Mac bundles may contain only
the third-party notices.

Unpack the Mac zip with Finder or `ditto -x -k`. Plain `unzip` drops
extended attributes, and with them the signature of the shell script
`Contents/MacOS/login-clast-browser`, so the bundle then fails
`codesign --verify`. A Mach-O login launcher would remove that limit.

The service downloads its pinned browser engine on first start; no engine ships in
an asset. The Linux binaries are built in an AlmaLinux 9 container, so they run
on glibc 2.34 and newer; `scripts/release-package.sh` checks that. Linux arm64
and a standalone macOS CLI are not built yet: neither has a native test run
behind it.

## Channels

- **nightly**: runs every day at 03:17 UTC, and on demand (the default
  choice). It builds the newest `main` commit whose CI push run passed and
  publishes it as a GitHub prerelease tagged
  `v<version>-nightly.<yyyymmdd>.<short sha>`: the build date (UTC) and the
  commit. Every published nightly and its tag stay, so install commands,
  rollbacks and links keep working. When that commit already has a complete
  nightly, the run publishes nothing.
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
It reads further pages of the release list until one holds a build of its
channel. A local build names no channel and does not check. Set
`CLAST_BROWSER_UPDATE_FEED` to a URL serving the same JSON to test it.

If GitHub returns 404 to the unauthenticated release check, the app retries
with `GH_TOKEN`, `GITHUB_TOKEN`, or the GitHub CLI login (`gh auth token`),
in that order. It sends the token only to `api.github.com` and uses the API
to download assets from that check. Without a token, the check reports the
original error. An update the app downloads itself carries no quarantine flag.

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
turns under a lock beside it), restarts the menu bar agent if Start at login uses it,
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
way. To retry an alpha or release after a failed run, delete the tag and draft
it left behind. A complete nightly draft for the commit stays available for
review and publication across UTC dates. A retry stops if an incomplete draft
uses the planned tag. Inspect it in Releases and remove the incomplete draft
before retrying with that tag. If a published nightly is missing assets, run
the workflow on the next UTC date to get a new tag.

## What a run checks

1. It runs from `main` only, one release at a time, on ephemeral Blacksmith
   and GitHub-hosted runners.
2. An alpha or release needs an unused tag. The API creates the tag at the
   checked commit and stops if another process creates the tag first. A
   nightly can reuse an existing tag at the checked commit when the tag has
   no release. A published nightly with the planned tag and missing assets
   stops the run before the builds. The publish job also checks drafts using
   its write token.
3. CI's latest push run on `main` for the commit passed. The run does not
   repeat it.
4. It runs no native window test; some depend on the desktop session's window
   occlusion. PRs run only a risky area's window tests (`AGENTS.md`). An
   alpha or release needs a passing `window` job of the Window tests workflow
   on `main` at its commit: the daily run gives one when `main` has not moved
   since, otherwise run **Actions → Window tests** on `main` first. The
   programs that workflow leaves out still need a maintainer's Mac. A nightly
   needs no window run.
5. `scripts/release-package.sh` builds the Mac and Linux assets from a clean tree, unpacks
   it again and checks that the packaged `clast-browser --version` names the
   commit. On Linux it also starts the packaged window far enough to load the
   libraries it links; it opens no window. It verifies the app's signature,
   and for the release channel the stapled ticket and a Gatekeeper assessment.
6. The macOS job opens the unpacked app and waits for its shell process.
7. The Windows job runs `scripts/windows-package.ps1` using Inno Setup 6 and
   the third-party notices from the Linux job. It installs the setup,
   verifies the command's build ID, binaries, notices and Start menu shortcut,
   and checks that uninstall preserves files that setup did not install.
   Windows CI installs to the default per-user folder, opens the app from
   its Start menu shortcut, and tests upgrade and rollback between two
   debug package versions.
8. Assets go to a draft first. It publishes only when the three platform
   packages and `SHA256SUMS` are uploaded.

Run the packaging locally the same way:

```sh
scripts/release-package.sh macos 0.1.0-local dist   # on an Apple silicon Mac
scripts/release-package.sh linux 0.1.0-local dist   # on x86_64 Linux
```

On x64 Windows, install Inno Setup 6 and use PowerShell 7. Copy
`THIRD-PARTY-NOTICES.md` from the same commit's Linux build or CI notices artifact.

```powershell
./scripts/windows-package.ps1 -Label 0.1.0-local -OutputDirectory target/windows-local -Notices target/THIRD-PARTY-NOTICES.md
```

On a Linux with a newer glibc than 2.34 the script builds and then fails its
glibc check. Run it in the container that the `linux` job in
`.github/workflows/release.yml` names, after that job's `dnf install`.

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

## Publish the SDK crates

`clast-browser-protocol`, `clast-browser-os` and `clast-browser-sdk` go to
crates.io together, by hand, from a maintainer's account that owns them. The
release workflow does not publish them. CI packages them on every pull request
and builds two outside projects from the packages.

1. Set the version in `Cargo.toml`: `[workspace.package]`, and the two exact
   `clast-browser-*` versions under `[workspace.dependencies]`. Set it for
   `clast-browser-sdk` in the manifests of both `examples/` too. A published
   version cannot be replaced. Raise each range under
   `[workspace.dependencies]` to the version in `Cargo.lock`: CI tests no
   older one. Then update the lock files:

   ```sh
   cargo update --workspace
   scripts/package-sdk.sh --allow-dirty
   cargo update --workspace --manifest-path examples/sdk-outside/Cargo.toml
   cargo update --workspace --manifest-path examples/bug-reporter/Cargo.toml
   ```

2. From a clean checkout of a `main` commit whose CI passed, check the
   packages and look at what would go out:

   ```sh
   scripts/package-sdk.sh
   cargo publish --dry-run -p clast-browser-protocol -p clast-browser-os -p clast-browser-sdk
   ```

3. Run `cargo login`, then the same command without `--dry-run`. Cargo
   publishes them in the right order. If it stops halfway, the ones already
   there stay: run it again with only the missing `-p` options.
4. In a new project on another machine, run `cargo add clast-browser-sdk` and
   build it. After the first publish, remove the git dependency note from
   [the guide](embedding.md#rust).
