#!/usr/bin/env bash
# Package the published crates as for crates.io and unpack them into
# target/sdk/, where the projects in examples/ build them (#530).
#
#   scripts/package-sdk.sh [--allow-dirty]   # with uncommitted changes
#
# It leaves the test build to those projects: cargo's own keeps an unpacked
# copy of each crate version in ~/.cargo/registry, which CI caches, and would
# build the SDK against the protocol of an earlier commit.
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR=$PWD/target

crates=(clast-browser-protocol clast-browser-os clast-browser-sdk)
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version = "\(.*\)"$/\1/p' Cargo.toml)
cargo package --locked --no-verify "${crates[@]/#/--package=}" "$@"
rm -rf target/sdk
mkdir -p target/sdk
for crate in "${crates[@]}"; do
  # With the current time: cargo dates every packaged file 2006, and would not
  # see a change since the last build.
  tar -xzmf "target/package/$crate-$version.crate" -C target/sdk
  mv "target/sdk/$crate-$version" "target/sdk/$crate"
  # Symlinks in the repository, which Windows can check out as plain text.
  cmp LICENSE "target/sdk/$crate/LICENSE"
  cmp NOTICE "target/sdk/$crate/NOTICE"
done
