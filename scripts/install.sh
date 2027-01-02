#!/usr/bin/env bash
# Install a Linux build or prepare a local package from a GitHub release.
# Without a tag it takes the newest release, else alpha, else nightly;
# `nightly` takes the newest nightly.
#
#   curl -fsSL https://raw.githubusercontent.com/clast-dev/browser/main/scripts/install.sh | bash
set -euo pipefail
# Bash reads to the closing brace first, so a download cut short runs nothing.
{

fail() { echo "install.sh: $*" >&2; exit 1; }
usage="install.sh [nightly | vX.Y.Z | vX.Y.Z-alpha.N | vX.Y.Z-nightly.YYYYMMDD.COMMIT] [--npm-pack | --npm-public-pack | --brew-formula | --brew-cask]"
number='[0-9]+\.[0-9]+\.[0-9]+'
alpha='-alpha\.[0-9]+'
nightly='-nightly\.[0-9]{8}\.[0-9a-f]{7,40}'
tag=
channels=('' "$alpha" "$nightly")
formula=ClastBrowser
if [[ ${1-} == nightly ]]; then
  channels=("$nightly")
  formula=ClastBrowserNightly
  shift
elif [[ ${1-} == v* ]]; then
  tag=$1
  shift
fi
mode=${1-}
[[ $# -le 1 ]] || fail "$usage"
if [[ $mode == --npm-public-pack && -z $tag ]]; then
  fail "a registry package requires an exact release tag"
fi
if [[ -z $tag ]]; then
  # Nightlies are never deleted, so read pages until one holds the first
  # choice or the last page, whose headers link no next one.
  releases=
  for ((page = 1; ; page++)); do
    list=$(curl -q --proto '=https' --fail --silent --show-error --location --include \
      "https://api.github.com/repos/clast-dev/browser/releases?per_page=100&page=$page") || fail "cannot list the releases"
    releases+=$list$'\n'
    grep -qE "\"tag_name\": *\"v$number${channels[0]}\"" <<< "$list" && break
    grep -qiE '^link:.*rel="next"' <<< "$list" || break
  done
  for channel in "${channels[@]}"; do
    # GitHub lists the newest first, though not always: nightlies go by
    # their date, in GitHub's order within a day.
    tags=$(grep -oE "\"tag_name\": *\"v$number$channel\"" <<< "$releases" | cut -d'"' -f4) || true
    [[ $channel != "$nightly" ]] || tags=$(sort -s -t. -k4,4r <<< "$tags")
    tag=$(head -1 <<< "$tags")
    [[ -z $tag ]] || break
  done
  [[ -n $tag ]] || fail "found no release"
fi
[[ ${tag#v} =~ ^$number($alpha|$nightly)?$ ]] || fail "$usage"
version=${tag#v}
case $mode in
  --brew-cask) asset=Clast-Browser-$version-macos-arm64.zip ;;
  ''|--npm-pack|--npm-public-pack|--brew-formula)
    [[ $(uname -sm) == 'Linux x86_64' ]] || fail "requires x86_64 Linux"
    libc=$(getconf GNU_LIBC_VERSION) || fail "requires glibc 2.34 or newer"
    [[ $(printf '%s\n' 'glibc 2.34' "$libc" | sort -V | head -1) == 'glibc 2.34' ]] || fail "requires glibc 2.34 or newer"
    asset=clast-browser-$version-linux-x86_64.tar.gz
    ;;
  *) fail "$usage" ;;
esac
url=https://github.com/clast-dev/browser/releases/download/$tag
out=$PWD
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
fetch() { curl -q --proto '=https' --fail --silent --show-error --location --remote-name "$url/$1"; }
fetch SHA256SUMS
hash=$(awk -v file="$asset" '$2 == file { print $1 }' SHA256SUMS)
[[ $hash =~ ^[0-9a-f]{64}$ ]] || fail "expected one checksum for $asset"

if [[ $mode == --brew-cask ]]; then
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

if [[ $mode == --brew-formula ]]; then
  # Homebrew orders versions part by part and would put a same-day nightly
  # with a lower commit hash first, so the nightly formula's version is
  # the date. The tap adds a revision for a second nightly that day.
  [[ $formula == ClastBrowser ]] || version=${version%.*}
  cat <<EOF
class $formula < Formula
  desc "Browser service, CLI and MCP server for coding agents"
  homepage "https://github.com/clast-dev/browser"
  url "$url/$asset"
  version "$version"
  sha256 "$hash"
  license "Apache-2.0"

  depends_on arch: :x86_64
  depends_on :linux

  def install
    bin.install "clast-browser"
    doc.install "LICENSE", "NOTICE", "THIRD-PARTY-NOTICES.md"
  end

  test do
    assert_match(/\\A#{Regexp.escape(version.to_s)}[.+\\n]/, shell_output("#{bin}/clast-browser --version"))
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
# An alpha or release also names its commit, as in 0.1.0-alpha.1+1a4e7b2.
built=$(./clast-browser --version) || fail "$tag does not run here; older nightlies need glibc 2.35"
[[ ${built%%+*} == "$version" ]] || fail "unexpected build"
# Archives from before the Linux window hold only the command.
window=
if [[ -e clast-browser-shell || -L clast-browser-shell ]]; then
  [[ -f clast-browser-shell && -x clast-browser-shell && ! -L clast-browser-shell ]] || fail "invalid clast-browser-shell"
  window=1
fi

if [[ $mode == --npm-pack || $mode == --npm-public-pack ]]; then
  private=true
  if [[ $mode == --npm-public-pack ]]; then
    private=false
    cat > README.md <<EOF
# Clast Browser

The CLI, MCP server and local browser service for x86-64 Linux with glibc.
This preview includes the native executable from [build $tag](https://github.com/clast-dev/browser/releases/tag/$tag).
It downloads Chromium the first time you open a page.

Use an npm prefix you own. Run \`clast-browser --version\` to check the build
and \`clast-browser mcp --engine chromium\` to start the MCP server.

See the [Linux prerequisites](https://github.com/clast-dev/browser/blob/main/docs/releases.md#linux-prerequisites)
and [agent setup guide](https://github.com/clast-dev/browser#readme).
EOF
  fi
  npm_version=$version
  # A numeric commit starting with zero isn't a valid SemVer identifier.
  [[ $version != *-nightly.* ]] || npm_version=${version%.*}.g${version##*.}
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
  "private": $private,
  "description": "Browser CLI, local service and MCP server for coding agents",
  "repository": {"type": "git", "url": "git+https://github.com/clast-dev/browser.git"},
  "homepage": "https://github.com/clast-dev/browser",
  "version": "$npm_version",
  "license": "Apache-2.0",
  "os": ["linux"],
  "cpu": ["x64"],
  "libc": ["glibc"],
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
window_link="$HOME/.local/bin/clast-browser-shell"
data=${XDG_DATA_HOME-}
[[ $data == /* ]] || data="$HOME/.local/share"
menu_link="$data/applications/clast-browser.desktop"
mkdir -p "$root" "$(dirname "$link")"

# ours LINK FILE: this script linked LINK to a build's FILE.
ours() {
  [[ -L $1 ]] || return 1
  local target old
  target=$(readlink "$1")
  old=${target#"$root"/}
  old=${old%"/$2"}
  [[ $old =~ ^$number($alpha|$nightly)?$ && $target == "$root/$old/$2" ]]
}
check_link() {
  ours "$1" "$2" || [[ ! -e $1 && ! -L $1 ]] || fail "$1 exists and is not from this script"
}
check_link "$link" clast-browser
if [[ $window ]]; then
  check_link "$window_link" clast-browser-shell
  files+=(clast-browser-shell)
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
switch() {
  ln -s "$dest/$2" "$stage/link" && mv -Tf "$stage/link" "$1"
}
# The menu may not have ~/.local/bin on its PATH.
add_to_menu() {
  (check_link "$menu_link" clast-browser.desktop) || return 1
  cat > "$stage/desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=Clast Browser
Comment=Watch your agents' browser tabs and take over
Exec=sh -c "exec \\"\\$HOME/.local/bin/clast-browser-shell\\""
Icon=web-browser
Categories=Network;WebBrowser;
EOF
  mv -Tf "$stage/desktop" "$dest/clast-browser.desktop" &&
    mkdir -p "$(dirname "$menu_link")" && switch "$menu_link" clast-browser.desktop
}
switch "$link" clast-browser
if [[ $window ]]; then
  switch "$window_link" clast-browser-shell
elif ours "$window_link" clast-browser-shell; then
  # A window of another build would not match this service.
  unlink "$window_link"
fi
echo "Installed $version at $link"
# The menu is a convenience: a problem there doesn't fail the install.
if [[ $window ]]; then
  if add_to_menu; then
    echo "Its window is Clast Browser in the desktop menu, or $window_link"
  else
    echo "Its window is $window_link. It is not in the desktop menu."
  fi
  missing=$(ldd "$window_link" | awk '/not found/ { print $1 }') || true
  # Loaded when the window opens, so ldd doesn't list it.
  libraries=$(PATH=$PATH:/sbin ldconfig -p 2>/dev/null) || true
  [[ -z $libraries || $libraries == *libvulkan.so.1* ]] || missing+=" libvulkan.so.1"
  [[ -z $missing ]] || echo "The window needs libraries that are missing here:" $missing \
    "(https://github.com/clast-dev/browser/blob/main/docs/releases.md#linux-prerequisites)"
elif ours "$menu_link" clast-browser.desktop; then
  unlink "$menu_link" || echo "Remove $menu_link: this build has no window."
fi
exit
}
