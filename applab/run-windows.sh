#!/usr/bin/env bash
# The app lab on Windows, for CI (.github/workflows/applab-windows.yml): the
# same specs as run.sh, driving the real app in WebView2. lab.mjs starts the
# app with DevTools open and msedgedriver attaches to it. No Xvfb or /proc
# here, so it's its own script; it runs in Git Bash.
#
#   applab/run-windows.sh <msedgedriver.exe> [spec ...]
#
# Each spec gets a fresh app profile and fixture. The work folder, with each
# spec's trace.log and driver log, is $LAB_WORK (kept for CI's artifacts).
set -uo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/.." && pwd)"
native="${1:?usage: run-windows.sh <msedgedriver.exe> [spec ...]}"
shift
specs=("$@")
if [ ${#specs[@]} -eq 0 ]; then
  for f in "$here"/specs/*.mjs; do specs+=("$(basename "$f" .mjs)"); done
fi

binary="$root/src-tauri/target/debug/gitgud.exe"
[ -f "$binary" ] || { echo "no debug binary at $binary" >&2; exit 1; }
work="${LAB_WORK:-$(mktemp -d)}"
mkdir -p "$work"

# The app, git and node all take Windows paths.
win() { cygpath -w "$1"; }
export LAB_APP_BINARY="$(win "$binary")"
export LAB_DRIVER_PORT=4444
export LAB_CDP_PORT=9222
export LAB_WORK="$(win "$work")"
profile="$LOCALAPPDATA/dev.gitgud.app"

stop() {
  [ -n "${driver_pid:-}" ] && kill "$driver_pid" 2>/dev/null
  taskkill //F //IM gitgud.exe >/dev/null 2>&1
  # WebView2's own processes hold the profile for a moment after.
  taskkill //F //IM msedgewebview2.exe >/dev/null 2>&1
  for _ in $(seq 1 30); do
    tasklist //FI "IMAGENAME eq msedgewebview2.exe" 2>/dev/null | grep -qi msedgewebview2 || break
    sleep 0.5
  done
  taskkill //F //IM msedgedriver.exe >/dev/null 2>&1
  driver_pid=""
}
trap stop EXIT

failed=()
for name in "${specs[@]}"; do
  printf '\n\033[1mspec: %s\033[0m\n' "$name"
  dir="$work/$name"
  mkdir -p "$dir"
  # Recents and window state from the last spec would open its repository.
  rm -rf "$(cygpath -u "$profile")" "$(cygpath -u "$APPDATA")/dev.gitgud.app"
  export LAB_REPO="$(win "$dir/fixture")"
  export GITGUD_TRACE="$(win "$dir/trace.log")"
  bash "$here/fixtures/make-repo.sh" "$dir/fixture" >/dev/null

  "$native" --port="$LAB_DRIVER_PORT" >"$dir/driver.log" 2>&1 &
  driver_pid=$!
  ready=0
  for _ in $(seq 1 100); do
    if curl -sf "http://127.0.0.1:$LAB_DRIVER_PORT/status" 2>/dev/null | grep -q '"ready":true'; then
      ready=1
      break
    fi
    sleep 0.2
  done
  if [ "$ready" != 1 ]; then
    echo "the WebDriver endpoint never became ready:" >&2
    tail -20 "$dir/driver.log" >&2
    failed+=("$name")
    stop
    continue
  fi

  if ! (cd "$root" && timeout -k 5 300 node "$here/specs/$name.mjs"); then
    failed+=("$name")
  fi
  stop
done

echo
if [ ${#failed[@]} -gt 0 ]; then
  echo "failed on Windows: ${failed[*]}"
  exit 1
fi
echo "${#specs[@]} specs passed against the real app on Windows"
