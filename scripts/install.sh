#!/usr/bin/env bash
# Install a Linux nightly or prepare a local package from a GitHub release.
set -euo pipefail

fail() { echo "install.sh: $*" >&2; exit 1; }
usage="bash scripts/install.sh vX.Y.Z-nightly.YYYYMMDD.COMMIT [--npm-pack | --brew-formula | --brew-cask]"
nightly='^[0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[0-9a-f]{7,40}$'
[[ $# -ge 1 && $# -le 2 && $1 == v* && ${1#v} =~ $nightly ]] || fail "$usage"
version=${1#v}
case ${2-} in
  --brew-cask) asset=Clast-Browser-$version-macos-arm64.zip ;;
  ''|--npm-pack|--brew-formula)
    [[ $(uname -sm) == 'Linux x86_64' ]] || fail "requires x86_64 Linux"
    libc=$(getconf GNU_LIBC_VERSION) || fail "requires glibc 2.39 or newer"
    [[ $(printf '%s\n' 'glibc 2.39' "$libc" | sort -V | head -1) == 'glibc 2.39' ]] || fail "requires glibc 2.39 or newer"
    asset=clast-browser-$version-linux-x86_64.tar.gz
    ;;
  *) fail "$usage" ;;
esac
url=https://github.com/clast-dev/browser/releases/download/$1
out=$PWD
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
fetch() { curl -q --proto '=https' --fail --silent --show-error --location --remote-name "$url/$1"; }
fetch SHA256SUMS
hash=$(awk -v file="$asset" '$2 == file { print $1 }' SHA256SUMS)
[[ $hash =~ ^[0-9a-f]{64}$ ]] || fail "expected one checksum for $asset"

if [[ ${2-} == --brew-cask ]]; then
  cat <<EOF
cask "clast-browser" do
  version "$version"
  sha256 "$hash"

  url "$url/$asset"
  name "Clast Browser"
  desc "Browser for working with coding agents"
  homepage "https://github.com/clast-dev/browser"

  auto_updates true
  depends_on arch: :arm64
  depends_on macos: ">= :ventura"

  app "Clast Browser.app"
  binary "#{appdir}/Clast Browser.app/Contents/MacOS/clast-browser"
end
EOF
  exit
fi

if [[ ${2-} == --brew-formula ]]; then
  cat <<EOF
class ClastBrowser < Formula
  desc "Browser service, CLI and MCP server for coding agents"
  homepage "https://github.com/clast-dev/browser"
  url "$url/$asset"
  version "$version"
  sha256 "$hash"
  license "Apache-2.0"

  depends_on :linux
  depends_on arch: :x86_64

  def install
    bin.install "clast-browser"
    doc.install "LICENSE", "NOTICE", "THIRD-PARTY-NOTICES.md"
  end

  test do
    assert_equal version.to_s, shell_output("#{bin}/clast-browser --version").strip
  end
end
EOF
  exit
fi

fetch "$asset"
printf '%s  %s\n' "$hash" "$asset" | sha256sum --check - >&2
tar -xzf "$asset" --no-same-owner
cd "${asset%.tar.gz}"
files=(clast-browser LICENSE NOTICE THIRD-PARTY-NOTICES.md)
for file in "${files[@]}"; do
  [[ -f $file && -s $file && ! -L $file ]] || fail "invalid or missing $file"
done
[[ $(./clast-browser --version) == "$version" ]] || fail "unexpected build"

if [[ ${2-} == --npm-pack ]]; then
  # A numeric commit starting with zero isn't a valid SemVer identifier.
  npm_version=${version%.*}.g${version##*.}
  # npm resets mtimes on extraction. Restore the release time before the
  # service compares builds, including when install scripts are disabled.
  cat > run.sh <<EOF
#!/bin/sh
set -eu
launcher=\$(readlink -f "\$0")
binary=\${launcher%/*}/clast-browser
built=$(stat -c %Y clast-browser)
if [ "\$(stat -c %Y "\$binary")" != "\$built" ]; then
  touch -cm -d "@\$built" "\$binary"
fi
exec "\$binary" "\$@"
EOF
  chmod +x run.sh
  cat > package.json <<EOF
{
  "name": "clast-browser",
  "private": true,
  "version": "$npm_version",
  "license": "Apache-2.0",
  "os": ["linux"],
  "cpu": ["x64"],
  "bin": {"clast-browser": "run.sh"},
  "files": ["run.sh", "clast-browser", "LICENSE", "NOTICE", "THIRD-PARTY-NOTICES.md"]
}
EOF
  npm pack --ignore-scripts --pack-destination "$out"
  exit
fi

[[ $HOME == /* ]] || fail "HOME must be an absolute path"
root="$HOME/.local/lib/clast-browser"
link="$HOME/.local/bin/clast-browser"
mkdir -p "$root" "$(dirname "$link")"
if [[ -L $link ]]; then
  target=$(readlink "$link")
  old=${target#"$root"/}
  old=${old%/clast-browser}
  [[ $old =~ $nightly && $target == "$root/$old/clast-browser" ]] || fail "unmanaged link at $link"
elif [[ -e $link ]]; then
  fail "file exists at $link"
fi

# Stage on the destination filesystem so the link changes in one rename.
stage=$(mktemp -d "$root/.install.XXXXXXXX")
trap 'rm -rf "$tmp" "$stage"' EXIT
dest=$root/$version
if [[ -e $dest || -L $dest ]]; then
  [[ -d $dest && ! -L $dest ]] || fail "unexpected file at $dest"
  for file in "${files[@]}"; do
    [[ -f $dest/$file && ! -L $dest/$file ]] && cmp -s "$file" "$dest/$file" || fail "unexpected file at $dest/$file"
  done
  [[ -x $dest/clast-browser ]] || fail "not executable at $dest"
else
  mkdir "$stage/build"
  # The service uses the executable's timestamp to order builds.
  cp --preserve=timestamps "${files[@]}" "$stage/build/"
  mv -T "$stage/build" "$dest"
fi
ln -s "$dest/clast-browser" "$stage/link"
mv -Tf "$stage/link" "$link"
echo "Installed $version at $link"
