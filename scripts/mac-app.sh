#!/usr/bin/env bash
# Build `Clast Browser.app` from this checkout (#751).
#
#   scripts/mac-app.sh               writes target/release/Clast Browser.app,
#                                    then asks whether to install it
#   scripts/mac-app.sh --install     installs or replaces it without asking
#   scripts/mac-app.sh --no-install  only builds
#
# The bundle's executable is the shell, which comes forward when opened as
# the app (Finder, the Dock, `open`). The shell finds
# clast-browser beside itself in Contents/MacOS and starts `clast-browser
# serve` for auto-start. The license and notices go to Contents/Resources.
# The app is ad-hoc signed for local use only, unless
# CLAST_BROWSER_SIGN_IDENTITY names a Developer ID
# Application identity in the keychain: then every executable is signed with
# it, the hardened runtime and a secure timestamp, ready for notarization
# (scripts/release-package.sh).
# Installing also links ~/.local/bin/clast-browser to the installed
# `clast-browser`, the path Settings > Agents registers with Claude Code and
# Codex, so updating the app updates what agents run.
set -euo pipefail
cd "$(dirname "$0")/.."

install=ask
case "${1:-}" in
  '') ;;
  --install) install=yes ;;
  --no-install) install=no ;;
  *) echo "usage: scripts/mac-app.sh [--install|--no-install]" >&2; exit 2 ;;
esac

# licenses.sh pins cargo-about for Apple silicon only.
if [ "$(uname -s)-$(uname -m)" != Darwin-arm64 ]; then
  echo "mac-app.sh: the app bundle builds on Apple silicon Macs only" >&2
  exit 2
fi

# The daemon's pinned Chromium (157; 151 and later) needs macOS 13. That is
# above engine-webkit's floor (WKContentWorld, macOS 11).
min_macos=13.0
export MACOSX_DEPLOYMENT_TARGET=$min_macos
# Name the output directory and target, so no environment or Cargo config
# can send the build somewhere other than where the copies below read.
export CARGO_TARGET_DIR="$PWD/target"
# The build id `clast-browser --version` prints: CLAST_BROWSER_BUILD when set
# (scripts/release-package.sh sets the release version and commit), else the
# commit, `-dirty` when the tree has changes (untracked files included).
if [ -z "${CLAST_BROWSER_BUILD:-}" ]; then
  build=$(git rev-parse --short HEAD)
  [ -z "$(git status --porcelain)" ] || build="$build-dirty"
  export CLAST_BROWSER_BUILD=$build
fi
triple=aarch64-apple-darwin
bin="target/$triple/release"

cargo build --locked --release --target "$triple" \
  -p clast-browser-shell -p clast-browser-cli -p clast-browser-service --bins
scripts/licenses.sh notices

pkgid=$(cargo pkgid -p clast-browser-shell)
version=${pkgid##*@}
app="target/release/Clast Browser.app"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
# clast-browserd stays for one release (#928) for anything that names its
# path, such as CLAST_BROWSERD.
cp "$bin/clast-browser-shell" "$bin/clast-browser" "$bin/clast-browserd" "$app/Contents/MacOS/"
# Start at login (Settings → Service) registers one of these agents with
# SMAppService; at login launchd runs login-clast-browser with the agent's
# choice, which starts the service or the shell and exits. Neither is the
# agent's process, so changing the setting (unregister ends a running agent)
# never quits them. The plist names are AtLogin::agent in
# crates/shell/src/login.rs.
cat >"$app/Contents/MacOS/login-clast-browser" <<'EOF'
#!/bin/sh
dir=${0%/*}
case "$1" in
  # Any command that needs the service starts it and leaves it running.
  service) exec "$dir/clast-browser" stats </dev/null >/dev/null 2>&1 ;;
  window) set -- ;;
  *) set -- --background ;;
esac
"$dir/clast-browser-shell" "$@" </dev/null >/dev/null 2>&1 &
EOF
chmod +x "$app/Contents/MacOS/login-clast-browser"
mkdir -p "$app/Contents/Library/LaunchAgents"
# login_agent LABEL CHOICE
login_agent() {
  local agent="$app/Contents/Library/LaunchAgents/$1.plist"
  cat >"$agent" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>$1</string>
  <key>BundleProgram</key>
  <string>Contents/MacOS/login-clast-browser</string>
  <key>ProgramArguments</key>
  <array>
    <string>login-clast-browser</string>
    <string>$2</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <!-- The shell outlives the launcher's exit. -->
  <key>AbandonProcessGroup</key>
  <true/>
  <key>LimitLoadToSessionType</key>
  <string>Aqua</string>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>AssociatedBundleIdentifiers</key>
  <array>
    <string>dev.clast.browser</string>
  </array>
</dict>
</plist>
EOF
  plutil -lint "$agent" >/dev/null
}
login_agent dev.clast.browser.login-service service
login_agent dev.clast.browser.login menu-bar
login_agent dev.clast.browser.login-window window
cp LICENSE NOTICE target/THIRD-PARTY-NOTICES.md "$app/Contents/Resources/"
cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleDisplayName</key>
  <string>Clast Browser</string>
  <!-- The shell itself, never a launcher script: macOS refuses
       notifications to a process that is not the bundle's executable. -->
  <key>CFBundleExecutable</key>
  <string>clast-browser-shell</string>
  <key>CFBundleIdentifier</key>
  <string>dev.clast.browser</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>Clast Browser</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>$version</string>
  <key>CFBundleVersion</key>
  <string>$version</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.developer-tools</string>
  <key>LSMinimumSystemVersion</key>
  <string>$min_macos</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <!-- A browser loads plain-HTTP pages; native networking keeps ATS. -->
  <key>NSAppTransportSecurity</key>
  <dict>
    <key>NSAllowsArbitraryLoadsInWebContent</key>
    <true/>
  </dict>
</dict>
</plist>
EOF
plutil -lint "$app/Contents/Info.plist" >/dev/null

identity=${CLAST_BROWSER_SIGN_IDENTITY:--}
sign=(codesign --force --sign "$identity")
# Notarization requires the hardened runtime and a timestamp on every
# executable; ad-hoc signatures can carry neither.
[ "$identity" = - ] || sign+=(--options runtime --timestamp)
# Sign the nested executables before the bundle that seals them.
"${sign[@]}" "$app/Contents/MacOS/clast-browser"
"${sign[@]}" "$app/Contents/MacOS/clast-browserd"
"${sign[@]}" "$app/Contents/MacOS/login-clast-browser"
# The main executable, clast-browser-shell, is signed with the bundle.
"${sign[@]}" "$app"
codesign --verify --strict "$app"
echo "wrote $PWD/$app"

case "$install" in
  yes) scripts/mac-app-install.sh --yes "$PWD/$app" ;;
  ask)
    if [ -t 0 ]; then
      scripts/mac-app-install.sh "$PWD/$app"
    else
      echo "Not installed: no terminal to ask in. Pass --install to install it."
    fi
    ;;
esac
