#!/bin/sh
# Downloads the pinned CEF minimal distribution for macOS arm64 into the user
# cache, checks it against the SHA-1 that cef-builds.spotifycdn.com/index.json
# lists for it, and prints the extracted directory (pass it as CEF_ROOT).
set -eu
VERSION='cef_binary_156.0.30+g6028375+chromium-156.0.8078.96_macosarm64_minimal'
SHA1='6393d8a838d3b29f6b6939b970b5931dde2082aa'
DIR="${CLAST_EMBEDDED_CACHE:-$HOME/Library/Caches/clast-embedded-proto}"
mkdir -p "$DIR"
if [ ! -d "$DIR/$VERSION" ]; then
  curl -fL "https://cef-builds.spotifycdn.com/$(printf %s "$VERSION" | sed 's/+/%2B/g').tar.bz2" -o "$DIR/cef.tar.bz2"
  echo "$SHA1  $DIR/cef.tar.bz2" | shasum -c - >&2
  # Extract beside the target and move it into place, so an interrupted
  # extract never looks like a finished one.
  rm -rf "$DIR/extract"
  mkdir "$DIR/extract"
  tar -xjf "$DIR/cef.tar.bz2" -C "$DIR/extract"
  mv "$DIR/extract/$VERSION" "$DIR/$VERSION"
  rm -rf "$DIR/extract" "$DIR/cef.tar.bz2"
fi
echo "$DIR/$VERSION"
