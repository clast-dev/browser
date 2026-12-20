#!/usr/bin/env bash
# Offline installer checks with a release-shaped archive and a fake curl.
set -euo pipefail
installer=$(cd "$(dirname "$0")" && pwd)/install.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
export HOME="$tmp/home" PATH="$tmp:$PATH" assets="$tmp/assets"
mkdir -p "$assets" "$HOME/.local/bin"
cat > curl <<'EOF'
#!/bin/bash
url=${!#}
[[ $url != https://api.github.com/* ]] || exec cat "$assets/releases.json"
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

# Piped without a tag: an alpha before any nightly, a release before any alpha.
list() { printf '[{"tag_name": "%s"}]\n' "$@" > "$assets/releases.json"; }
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
echo "Installer checks passed"
