#!/usr/bin/env bash
# Copy a built `Clast Browser.app` into /Applications.
#
#   scripts/mac-app-install.sh [--yes] <app> [dir]
#
# Asks before installing, and before replacing an existing copy, unless --yes
# is given. Refuses while the installed app is open. `dir` defaults to
# /Applications.
#
# Then links `clast-browser` in $CLAST_BROWSER_LINK_DIR (default
# ~/.local/bin) to the installed app's copy, replacing an older link. A
# regular file at that path is never replaced.
set -euo pipefail

yes=0
if [ "${1:-}" = --yes ]; then
  yes=1
  shift
fi
app=${1:?usage: mac-app-install.sh [--yes] <app> [dir]}
dir=${2:-/Applications}
[ -d "$dir" ] || { echo "mac-app-install.sh: no directory $dir" >&2; exit 1; }
# Absolute, so the link resolves from anywhere.
dir=$(cd "$dir" && pwd)
dest="$dir/Clast Browser.app"
link_dir=${CLAST_BROWSER_LINK_DIR:-$HOME/.local/bin}
link="$link_dir/clast-browser"
[ -d "$app" ] || { echo "mac-app-install.sh: no app at $app" >&2; exit 1; }

if [ "$yes" = 0 ]; then
  if [ -e "$dest" ]; then
    prompt="Replace $dest with this build? [y/N] "
  else
    prompt="Install to $dest? [y/N] "
  fi
  read -r -p "$prompt" answer || answer=
  case "$answer" in
    [yY] | [yY][eE][sS]) ;;
    *)
      echo "Not installed. Copy $app wherever you like."
      exit 0
      ;;
  esac
fi

if pgrep -f "$dest/Contents/MacOS/clast-browser-shell" >/dev/null; then
  echo "mac-app-install.sh: quit Clast Browser first, then run scripts/mac-app.sh --install" >&2
  exit 1
fi
[ -w "$dir" ] || { echo "mac-app-install.sh: cannot write to $dir" >&2; exit 1; }

if [ -e "$link" ] && [ ! -L "$link" ]; then
  echo "mac-app-install.sh: $link is not a link; move it away, then run again" >&2
  exit 1
fi

# Copy beside the old app first, so a failed copy leaves it in place.
staging="$dir/.Clast Browser.app.installing"
rm -rf "$staging"
ditto "$app" "$staging"
rm -rf "$dest"
mv "$staging" "$dest"
echo "installed $dest"
mkdir -p "$link_dir"
ln -sfn "$dest/Contents/MacOS/clast-browser" "$link"
echo "linked $link"

# Quitting the app leaves its service running, now on the replaced binary.
# Builds before #928 ran it as clast-browserd.
service="$dest/Contents/MacOS/clast-browser(d| serve)"
if pgrep -f "$service" >/dev/null; then
  echo "The previous build's service is still running. To use this build's, stop it"
  echo "(its tabs close) and open the app again: pkill -f '$service'"
fi
