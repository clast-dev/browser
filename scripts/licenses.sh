#!/usr/bin/env bash
# Licence and advisory gate for the browser workspace (#731).
#
#   scripts/licenses.sh check     cargo deny check licenses advisories (deny.toml)
#   scripts/licenses.sh notices   render target/THIRD-PARTY-NOTICES.md (about.toml)
#
# Both resolve the Linux, macOS and Windows dependency graphs, so a Linux runner also
# checks the macOS-only shell crates. Tools are pinned release binaries,
# verified by SHA-256 and cached in target/tools.
set -euo pipefail
cd "$(dirname "$0")/.."

deny_version=0.22.0
about_version=0.9.3

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)
    triple=x86_64-unknown-linux-musl
    deny_sha=98c56e6a408bfa5c3c60744b6015aaa6aa08f743fdeb88386d06fca035bb1786
    about_sha=3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4
    ;;
  Linux-aarch64)
    triple=aarch64-unknown-linux-musl
    deny_sha=4818d44cdcac285776336504fca722493ab634d3377b94a462e98aad3f41484a
    about_sha=eb4d9ff6ebd2518152a8308729431a04b3836e71d2bd5ead7aea69f91a71162e
    ;;
  Darwin-arm64)
    triple=aarch64-apple-darwin
    deny_sha=aa23e2f32eaf0b92efb36de3fc925f3e1b841fdafcc555ddab43d4d146cec251
    about_sha=45520df8680978a6e7c4023ace0e3f311c73efc208cd68e5a7f4ed4822fa0349
    ;;
  *)
    echo "licenses.sh: no pinned cargo-deny/cargo-about build for $(uname -s)-$(uname -m)" >&2
    exit 2
    ;;
esac

tools=target/tools

# tool NAME VERSION SHA256 -> prints the path of the verified binary
tool() {
  local name=$1 version=$2 sha=$3
  local dir="$tools/$name-$version-$triple"
  if [ ! -x "$dir/$name" ]; then
    local archive="$tools/$name-$version-$triple.tar.gz"
    mkdir -p "$tools"
    curl --proto '=https' --tlsv1.2 -fsSL -o "$archive" \
      "https://github.com/EmbarkStudios/$name/releases/download/$version/$name-$version-$triple.tar.gz"
    local actual
    if command -v sha256sum >/dev/null; then
      actual=$(sha256sum "$archive")
    else
      actual=$(shasum -a 256 "$archive")
    fi
    if [ "${actual%% *}" != "$sha" ]; then
      rm -f "$archive"
      echo "licenses.sh: checksum mismatch for $name $version ($triple)" >&2
      exit 1
    fi
    # Extract beside the cache and move into place, so an interrupted run
    # never leaves a partial binary that passes the -x test above.
    local staging
    staging=$(mktemp -d "$tools/.extract.XXXXXX")
    tar -xzf "$archive" -C "$staging"
    rm -rf "$dir"
    mv "$staging/$(basename "$dir")" "$dir"
    rm -rf "$staging" "$archive"
  fi
  echo "$dir/$name"
}

case "${1:-}" in
  check)
    deny=$(tool cargo-deny "$deny_version" "$deny_sha")
    "$deny" --locked check licenses advisories
    ;;
  notices)
    about=$(tool cargo-about "$about_version" "$about_sha")
    "$about" generate --locked --fail about.hbs -o target/THIRD-PARTY-NOTICES.md
    echo "wrote target/THIRD-PARTY-NOTICES.md"
    ;;
  *)
    echo "usage: scripts/licenses.sh check|notices" >&2
    exit 2
    ;;
esac
