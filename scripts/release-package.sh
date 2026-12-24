#!/usr/bin/env bash
# Build one release asset into an output directory, then check it.
#
#   scripts/release-package.sh macos LABEL OUT   Clast-Browser-LABEL-macos-arm64.zip
#   scripts/release-package.sh linux LABEL OUT   clast-browser-LABEL-linux-x86_64.tar.gz
#
# LABEL is the release's version without the leading v, such as 0.1.0 or
# 0.1.0-alpha.1. The Release workflow (.github/workflows/release.yml)
# runs this; it runs the same on a Mac or Linux machine for a local check.
#
# macOS: scripts/mac-app.sh builds the app, ad-hoc signed unless
# CLAST_BROWSER_SIGN_IDENTITY names a Developer ID identity. With an identity,
# CLAST_BROWSER_NOTARY_PROFILE must name a `notarytool store-credentials`
# keychain profile (in CLAST_BROWSER_NOTARY_KEYCHAIN when set, else the default
# keychain): the zip is notarized, the ticket stapled to the app, and the
# stapled app zipped again.
#
# Linux: `clast-browser` and its window, `clast-browser-shell`, with LICENSE,
# NOTICE and the third-party notices. The service downloads its pinned
# Chromium on first start. The window builds against the libraries that
# CONTRIBUTING.md names. Both must run on glibc 2.34, so this fails where the
# build links a newer one. The workflow builds in an almalinux:9 container.
#
# Both builds stamp `clast-browser --version` with the version and commit,
# and the check runs the packaged binary to confirm it.
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
  echo "usage: scripts/release-package.sh macos|linux LABEL OUT" >&2
  exit 2
}
[ $# -eq 3 ] || usage
platform=$1 label=$2 out=$3
[[ $label =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || {
  echo "release-package.sh: LABEL must be a version such as 0.1.0 or 0.1.0-alpha.1" >&2
  exit 2
}
# A release names a commit: a dirty tree would stamp `-dirty` into the build.
[ -z "$(git status --porcelain)" ] || {
  echo "release-package.sh: the tree has changes; release builds come from a clean commit" >&2
  exit 1
}
mkdir -p "$out"
out=$(cd "$out" && pwd)
commit=$(git rev-parse --short HEAD)
# What `clast-browser --version` prints: the version and the commit, such as
# 0.1.0-alpha.1+1a4e7b2. A nightly label already ends with the commit.
case "$label" in
  *".$commit") build=$label ;;
  *) build="$label+$commit" ;;
esac
export CLAST_BROWSER_BUILD=$build
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

# The packaged binary must report this build.
check_version() {
  local got
  got=$("$1" --version)
  [ "$got" = "$build" ] || {
    echo "release-package.sh: $1 --version printed '$got', expected build $build" >&2
    exit 1
  }
}

# The Linux window has no --version and holds no build ID; one cargo command
# builds it with clast-browser. Without a Wayland session it says so and exits,
# which shows that the libraries it links load.
check_window() {
  local got
  got=$(env -u WAYLAND_DISPLAY "$1" 2>&1) || true
  [[ $got == *"requires a native Wayland session"* ]] || {
    echo "release-package.sh: $1 did not start: $got" >&2
    exit 1
  }
}

# The newest glibc symbol version the binary needs is at most 2.34, the
# oldest glibc that scripts/install.sh accepts.
check_glibc() {
  local needs
  needs=$(objdump -T "$1" | grep -oE 'GLIBC_[0-9.]+' | sort -Vu | tail -n1)
  [ "$(printf '%s\n' GLIBC_2.34 "$needs" | sort -V | tail -n1)" = GLIBC_2.34 ] || {
    echo "release-package.sh: $1 needs $needs, newer than GLIBC_2.34; build it where glibc is 2.34" >&2
    exit 1
  }
}

check_notices() {
  cmp LICENSE "$1/LICENSE"
  cmp NOTICE "$1/NOTICE"
  cmp target/THIRD-PARTY-NOTICES.md "$1/THIRD-PARTY-NOTICES.md"
}

case "$platform" in
  macos)
    [ "$(uname -s)-$(uname -m)" = Darwin-arm64 ] || {
      echo "release-package.sh: the macOS asset builds on Apple silicon Macs only" >&2
      exit 2
    }
    identity=${CLAST_BROWSER_SIGN_IDENTITY:--}
    if [ "$identity" != - ] && [ -z "${CLAST_BROWSER_NOTARY_PROFILE:-}" ]; then
      echo "release-package.sh: a Developer ID build needs CLAST_BROWSER_NOTARY_PROFILE" >&2
      exit 2
    fi
    scripts/mac-app.sh --no-install
    app="target/release/Clast Browser.app"
    zip="$out/Clast-Browser-$label-macos-arm64.zip"
    rm -f "$zip"
    # ditto keeps the bundle's symlinks, modes and signature; notarytool takes
    # it. --sequesterRsrc stores extended attributes (the shell script's
    # signature among them) under __MACOSX/, which Archive Utility merges
    # back, instead of as ._ files beside each file, which `unzip` would
    # leave inside the sealed bundle.
    zip_app() { ditto -c -k --sequesterRsrc --keepParent "$app" "$zip"; }
    zip_app
    if [ "$identity" != - ]; then
      notary=(--keychain-profile "$CLAST_BROWSER_NOTARY_PROFILE")
      # A profile stored in a keychain other than the default one.
      [ -z "${CLAST_BROWSER_NOTARY_KEYCHAIN:-}" ] || notary+=(--keychain "$CLAST_BROWSER_NOTARY_KEYCHAIN")
      xcrun notarytool submit "$zip" "${notary[@]}" --wait
      xcrun stapler staple "$app"
      rm -f "$zip"
      zip_app
    fi
    # Check the copy a download would give, not the build tree.
    ditto -x -k "$zip" "$scratch"
    unpacked="$scratch/Clast Browser.app"
    codesign --verify --strict --deep "$unpacked"
    check_notices "$unpacked/Contents/Resources"
    check_version "$unpacked/Contents/MacOS/clast-browser"
    if [ "$identity" != - ]; then
      xcrun stapler validate "$unpacked"
      spctl --assess --type execute "$unpacked"
    fi
    echo "wrote $zip"
    ;;
  linux)
    [ "$(uname -s)-$(uname -m)" = Linux-x86_64 ] || {
      echo "release-package.sh: the Linux asset builds on x86_64 Linux only" >&2
      exit 2
    }
    export CARGO_TARGET_DIR="$PWD/target"
    CLAST_BROWSER_BUILD=$build cargo build --locked --release \
      -p clast-browser-cli -p clast-browser-shell --bin clast-browser --bin clast-browser-shell
    scripts/licenses.sh notices
    name="clast-browser-$label-linux-x86_64"
    mkdir "$scratch/$name"
    cp target/release/clast-browser target/release/clast-browser-shell LICENSE NOTICE target/THIRD-PARTY-NOTICES.md "$scratch/$name/"
    tarball="$out/$name.tar.gz"
    tar -C "$scratch" -czf "$tarball" "$name"
    mkdir "$scratch/check"
    tar -C "$scratch/check" -xzf "$tarball"
    check_notices "$scratch/check/$name"
    check_glibc "$scratch/check/$name/clast-browser"
    check_glibc "$scratch/check/$name/clast-browser-shell"
    check_version "$scratch/check/$name/clast-browser"
    check_window "$scratch/check/$name/clast-browser-shell"
    echo "wrote $tarball"
    ;;
  *) usage ;;
esac
