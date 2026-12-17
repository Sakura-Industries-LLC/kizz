#!/bin/sh
# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

# Record the terminal demo of the README and the documentation site.
# Usage: sh build/demo.sh <output directory>, from the checkout's root; `kizz run demo` runs it.
# Writes <output directory>/kizz-demo.cast with asciinema and kizz-demo.svg from it with svg-term.
# `sh build/demo.sh --session` is the recorded session itself: it types and runs the kizz commands and shows both reports.
set -eu

COLS=100
ROWS=28

# Print a prompt, type the command `$1` one character at a time, then run it.
# The typed text shows the temporary directory `$DEMO_WORK` by the short name that the recording gives it.
type_and_run() {
    printf '\033[1;32m$\033[0m '
    sleep 0.3
    rest=$(printf '%s\n' "$1" | sed 's|\$DEMO_WORK|/tmp/kizz-demo|g')
    while [ -n "$rest" ]; do
        next=${rest#?}
        printf '%s' "${rest%"$next"}"
        rest=$next
        sleep 0.04
    done
    sleep 0.3
    printf '\n'
    sh -c "$1" || : >"$DEMO_WORK/failed"
    sleep 0.3
}

if [ "${1:-}" = --session ]; then
    type_and_run "kizz --banner build ci"
    type_and_run "kizz --no-banner build ci"
    type_and_run "kizz --no-banner why clippy"
    type_and_run "kizz --no-banner execute --output=\$DEMO_WORK/report.txt -- sh -c 'wc -l README.md'"
    type_and_run "cat \$DEMO_WORK/report.txt"
    type_and_run "kizz --no-banner execute --json --output=\$DEMO_WORK/report.json -- sh -c 'wc -l README.md'"
    type_and_run "cat \$DEMO_WORK/report.json"
    printf '\033[1;32m$\033[0m '
    sleep 1
    exit 0
fi

output=${1:?usage: sh build/demo.sh <output directory>}
for tool in asciinema svg-term; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "demo: $tool is not on PATH; install it to record the demo" >&2
        exit 1
    fi
done

# Record the kizz that runs this script, when kizz runs it, so the session shows the same build of kizz.
kizz=$(readlink -f "/proc/$PPID/exe" 2>/dev/null || true)
if [ "${kizz##*/}" = kizz ]; then
    PATH=${kizz%/*}:$PATH
elif ! command -v kizz >/dev/null 2>&1; then
    echo "demo: kizz is not on PATH" >&2
    exit 1
fi

checkout=$(pwd -P)
work=$(mktemp -d "${TMPDIR:-/tmp}/kizz-demo.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/cache"

# A fresh kizz cache makes the first build run everything; Cargo keeps its warm target directory and home.
KIZZ_CACHE_DIR=$work/cache TERM=xterm-256color PATH=$PATH DEMO_WORK=$work \
    asciinema rec --quiet --overwrite --cols "$COLS" --rows "$ROWS" --idle-time-limit 0.3 \
    --title kizz --command "sh build/demo.sh --session" "$work/raw.cast"
if [ -e "$work/failed" ]; then
    echo "demo: a recorded command failed; see the recording in $work/raw.cast" >&2
    trap - EXIT
    exit 1
fi

# Cap every gap between two events at 0.3 seconds in the file itself, so every player shows the same timing.
awk 'NR == 1 { print; next }
{
    comma = index($0, ",")
    time = int(substr($0, 2, comma - 2) * 1000000 + 0.5)
    gap = time - last
    if (gap > 300000) gap = 300000
    now += gap
    last = time
    printf "[%d.%06d%s\n", int(now / 1000000), now % 1000000, substr($0, comma)
}' "$work/raw.cast" >"$work/capped.cast"

# Give machine-specific paths fixed, short names: the checkout, the temporary cache, then the home directory.
replace() {
    if [ -n "$1" ] && [ "$1" != / ]; then
        escaped=$(printf '%s\n' "$1" | sed 's/[][\\.*^$|]/\\&/g')
        sed "s|$escaped|$2|g" "$work/short.cast" >"$work/next.cast"
        mv "$work/next.cast" "$work/short.cast"
    fi
}
cp "$work/capped.cast" "$work/short.cast"
replace "$checkout" "~/kizz"
replace "$work" "/tmp/kizz-demo"
replace "$(realpath -m "$work")" "/tmp/kizz-demo"
replace "${HOME:-}" "~"
# Check the text of the whole recording, since one path can span several events.
python3 -I -c '
import json, sys
with open(sys.argv[1], encoding="utf-8") as cast:
    text = cast.readline() + "".join(json.loads(line)[2] for line in cast)
left = [path for path in sys.argv[2:] if path not in ("", "/") and path in text]
for path in left:
    print("demo: the recording still holds the path " + path, file=sys.stderr)
sys.exit(1 if left else 0)
' "$work/short.cast" "$checkout" "$work" "$(realpath -m "$work")" "${HOME:-}"

mkdir -p "$output"
cp "$work/short.cast" "$output/kizz-demo.cast"
svg-term --in "$output/kizz-demo.cast" --out "$output/kizz-demo.svg" --width "$COLS" --height "$ROWS" --window
