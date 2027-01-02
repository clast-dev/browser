#!/usr/bin/env bash
# Offline installer checks with a release-shaped archive and a fake curl.
set -euo pipefail
installer=$(cd "$(dirname "$0")" && pwd)/install.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
export HOME="$tmp/home" PATH="$tmp:$PATH" assets="$tmp/assets"
unset XDG_DATA_HOME
mkdir -p "$assets" "$HOME/.local/bin"
cat > curl <<'EOF'
#!/bin/bash
url=${!#}
if [[ $url == https://api.github.com/* ]]; then
  # The release list, a page per file, with headers as `--include` shows
  # them. Reading past the last page fails, as a rate limit would.
  n=${url##*page=}
  [[ -e $assets/releases-$n.json ]] || { echo "curl: (22) no page $n" >&2; exit 22; }
  echo 'HTTP/2 200'
  if [[ -e $assets/releases-$((n + 1)).json ]]; then
    echo "link: <${url%page=*}page=$((n + 1))>; rel=\"next\""
  fi
  echo
  exec cat "$assets/releases-$n.json"
fi
cp "$assets/${url##*/}" "$PWD/${url##*/}"
EOF
chmod +x curl

make_release() {
  version=$1
  name=clast-browser-$version-linux-x86_64
  mkdir "$name"
  cat > "$name/clast-browser" <<EOF
#!/bin/sh
case \$1 in
  --version) echo "$version${2-}" ;;
  --mtime) stat -Lc %Y "\$0" ;;
  *) exit 1 ;;
esac
EOF
  chmod +x "$name/clast-browser"
  if [[ ${3-} == window ]]; then
    printf '#!/bin/sh\necho "window %s"\n' "$version" > "$name/clast-browser-shell"
    chmod +x "$name/clast-browser-shell"
  fi
  touch -d @1700000000 "$name/clast-browser"
  for file in LICENSE NOTICE THIRD-PARTY-NOTICES.md; do echo "$file" > "$name/$file"; done
  tar czf "$assets/$name.tar.gz" "$name"
  (cd "$assets" && sha256sum "$name.tar.gz" > SHA256SUMS)
}
reject() {
  if bash "$installer" "$@"; then echo "unexpected success: $*" >&2; exit 1; fi
}

make_release 0.1.0-nightly.20261219.abc1234
reject latest
reject v0.1.0-preview.abc1234
reject "v$version" --unknown
link="$HOME/.local/bin/clast-browser"
echo keep > "$link"
reject "v$version"
grep -qx keep "$link"
mv "$link" saved
ln -s "$tmp/saved" "$link"
reject "v$version"
[[ $(readlink "$link") == "$tmp/saved" ]]
unlink "$link"
bash "$installer" "v$version"
first=$version
[[ $("$link" --version) == "$first" ]]
[[ $(stat -Lc %Y "$link") == 1700000000 ]]
test -s "$(dirname "$(readlink "$link")")/NOTICE"

make_release 0.1.0-nightly.20261219.def1234
printf x >> "$assets/$name.tar.gz"
reject "v$version"
[[ $("$link" --version) == "$first" ]]
truncate -s -1 "$assets/$name.tar.gz"
bash "$installer" "v$version"
[[ $("$link" --version) == "$version" ]]
bash "$installer" "v$version"
[[ $("$link" --version) == "$version" ]]
bash "$installer" "v$version" --brew-formula > formula.rb
grep -Fq "$(cut -d' ' -f1 "$assets/SHA256SUMS")" formula.rb
grep -Fqx 'class ClastBrowser < Formula' formula.rb
reject "v$version" --brew-cask
printf '%064d  Clast-Browser-%s-macos-arm64.zip\n' 1 "$version" >> "$assets/SHA256SUMS"
bash "$installer" "v$version" --brew-cask > cask.rb
grep -Fq "Clast-Browser-$version-macos-arm64.zip" cask.rb
grep -Fq "$(printf '%064d' 1)" cask.rb
bash "$installer" "v$version" --npm-pack
npm install --offline --ignore-scripts --no-audit --no-fund --prefix project ./*.tgz
[[ $(project/node_modules/.bin/clast-browser --version) == "$version" ]]
[[ $(project/node_modules/.bin/clast-browser --mtime) == 1700000000 ]]
package=("$PWD"/*.tgz)
[[ $(npx --offline --yes --ignore-scripts --package="${package[0]}" clast-browser --mtime) == 1700000000 ]]
test -s project/node_modules/clast-browser/THIRD-PARTY-NOTICES.md
node -e 'if (require("./project/node_modules/clast-browser/package.json").private !== true) process.exit(1)'

# Public packages must name an exact release. Packing never publishes.
reject --npm-public-pack 2> error
grep -q 'requires an exact release tag' error
reject nightly --npm-public-pack 2> error
grep -q 'requires an exact release tag' error
mkdir registry
(cd registry && bash "$installer" "v$version" --npm-public-pack)
public=("$PWD"/registry/*.tgz)
tar xOf "${public[0]}" package/package.json > manifest.json
tar xOf "${public[0]}" package/README.md | grep -Fq "releases/tag/v$version)"
node -e '
  const assert = require("node:assert/strict")
  const p = require("./manifest.json")
  assert.equal(p.name, "clast-browser")
  assert.equal(p.version, "0.1.0-nightly.20261219.gdef1234")
  assert.ok(!p.private && !p.scripts)
  assert.deepEqual(p.os, ["linux"])
  assert.deepEqual(p.cpu, ["x64"])
  assert.deepEqual(p.libc, ["glibc"])
'
npm install --global --offline --ignore-scripts --no-audit --no-fund --prefix "$tmp/global" "${public[0]}"
[[ $("$tmp/global/bin/clast-browser" --version) == "$version" ]]
[[ $(npx --offline --yes --ignore-scripts --package="${public[0]}" clast-browser --mtime) == 1700000000 ]]

# Piped without a tag: an alpha before any nightly, a release before any alpha.
list() { rm -f "$assets"/releases-*.json; page 1 "$@"; }
page() {
  local n=$1; shift
  printf '{"tag_name": "%s"}\n' "$@" | paste -sd, - | sed 's/.*/[&]/' > "$assets/releases-$n.json"
}
# Behind more than a page of newer nightlies, a release and else an alpha
# are still found.
nightlies() { for i in $(seq "$1" "$2"); do printf 'v0.3.0-nightly.20270101.%07x\n' "$i"; done; }
make_release 0.1.9-alpha.3 +abc1234
mapfile -t newer < <(nightlies 1 100)
list "${newer[@]}"
mapfile -t newer < <(nightlies 101 140)
page 2 "${newer[@]}" v0.1.9-alpha.3 v0.1.0-nightly.20261219.def1234
bash < "$installer"
[[ $("$link" --version) == 0.1.9-alpha.3+abc1234 ]]
make_release 0.1.9 +abc1234
page 2 "${newer[@]}" v0.1.9 v0.1.9-alpha.3
bash < "$installer"
[[ $("$link" --version) == 0.1.9+abc1234 ]]
# A full last page links no next one, so nothing more is read.
make_release 0.1.9-alpha.4 +abc1234
mapfile -t newer < <(nightlies 1 99)
list "${newer[@]}" v0.1.9-alpha.4
bash < "$installer"
[[ $("$link" --version) == 0.1.9-alpha.4+abc1234 ]]
list v0.1.0-preview.abc1234
if bash < "$installer"; then echo "installed a preview" >&2; exit 1; fi
make_release 0.2.0-alpha.2 +abc1234
list v0.1.0-nightly.20261219.def1234 v0.2.0-alpha.2 v0.2.0-alpha.1
bash < "$installer"
[[ $("$link" --version) == 0.2.0-alpha.2+abc1234 ]]
bash "$installer" --brew-formula | grep -Fq 'version "0.2.0-alpha.2"'
bash "$installer" --npm-pack
test -s clast-browser-0.2.0-alpha.2.tgz
make_release 0.2.0 +abc1234
list v0.2.1-alpha.1 v0.2.0 v0.1.0
bash < "$installer"
[[ $("$link" --version) == 0.2.0+abc1234 ]]
# A download cut short changes nothing.
make_release 0.3.0 +abc1234
list v0.3.0
if head -c -2 "$installer" | bash; then echo "ran a partial script" >&2; exit 1; fi
[[ $("$link" --version) == 0.2.0+abc1234 ]]

# The window comes with a menu entry that starts it.
window="$HOME/.local/bin/clast-browser-shell"
menu="$HOME/.local/share/applications/clast-browser.desktop"
[[ ! -e $window && ! -e $menu ]]
make_release 0.4.0 +abc1234 window
mkdir -p "$(dirname "$menu")"
echo keep > "$window"
reject "v$version"
grep -qx keep "$window"
unlink "$window"
[[ $("$link" --version) == 0.2.0+abc1234 ]]
# Someone else's menu entry stays, and the rest installs.
echo keep > "$menu"
bash "$installer" "v$version"
grep -qx keep "$menu"
unlink "$menu"
bash "$installer" "v$version"
echo stale > "$(readlink "$menu")"
bash "$installer" "v$version"
[[ $("$link" --version) == 0.4.0+abc1234 ]]
[[ $("$window") == "window 0.4.0" ]]
# What the entry's Exec runs, without its two levels of escaping.
run=$(sed -n 's/^Exec=sh -c "\(.*\)"$/\1/p' "$menu" | sed 's/\\\\//g')
[[ $(sh -c "$run") == "window 0.4.0" ]]
make_release 0.5.0 +abc1234 window
bash "$installer" "v$version"
[[ $("$window") == "window 0.5.0" ]]
# A menu directory that can't be written fails neither way.
make_release 0.5.1 +abc1234 window
chmod a-w "$(dirname "$menu")"
XDG_DATA_HOME=/dev/null bash "$installer" "v$version"
[[ $("$window") == "window 0.5.1" ]]
make_release 0.3.1 +abc1234
bash "$installer" "v$version"
[[ $("$link" --version) == 0.3.1+abc1234 && ! -L $window ]]
chmod u+w "$(dirname "$menu")"
make_release 0.5.2 +abc1234 window
bash "$installer" "v$version"
# npm carries only the command.
bash "$installer" "v$version" --npm-pack
[[ $(tar tzf clast-browser-0.5.2.tgz) != *clast-browser-shell* ]]
# Back to an archive without the window: our window goes, another one stays.
make_release 0.3.2 +abc1234
bash "$installer" "v$version"
[[ $("$link" --version) == 0.3.2+abc1234 ]]
[[ ! -L $window && ! -L $menu ]]
echo keep > "$window"
echo keep > "$menu"
bash "$installer" "v$version"
grep -qx keep "$window"
grep -qx keep "$menu"
# A data directory of the user's choice.
make_release 0.5.3 +abc1234 window
rm "$window" "$menu"
XDG_DATA_HOME="$tmp/data" bash "$installer" "v$version"
[[ -s $tmp/data/applications/clast-browser.desktop && ! -e $menu ]]

# `nightly` takes the newest nightly even when a release is out, and reads
# past pages without one. Nightlies go by date, in GitHub's order within a day.
make_release 0.6.0-nightly.20270102.abc1234
mapfile -t newer < <(for i in $(seq 1 100); do echo "v0.6.0-alpha.$i"; done)
list "${newer[@]}"
page 2 v0.6.0 v0.6.0-nightly.20270101.fff1234 v0.6.0-nightly.20270102.abc1234 v0.6.0-nightly.20270102.000aaaa
page 3 v0.5.0-nightly.20261231.abc1234
bash -s nightly < "$installer"
[[ $("$link" --version) == 0.6.0-nightly.20270102.abc1234 ]]
# The formula's version is the date, which Homebrew orders correctly.
bash "$installer" nightly --brew-formula > nightly.rb
grep -Fqx 'class ClastBrowserNightly < Formula' nightly.rb
grep -Fqx '  version "0.6.0-nightly.20270102"' nightly.rb
grep -Fq '/v0.6.0-nightly.20270102.abc1234/' nightly.rb
list v0.6.0 v0.6.0-alpha.1
reject nightly
reject nightly v0.6.0
echo "Installer checks passed"
