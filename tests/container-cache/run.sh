#!/bin/sh
# Copyright (c) 2026 Sakura Industries LLC.
#
# SPDX-License-Identifier: AGPL-3.0-only

# Container cache test: does a kizz cache survive from one container to the next?
#
# 1. Empty the ignored cache directory .kizz-container-cache/ at the repository root.
# 2. Container 1 builds tests/container-cache/project twice with `kizz build hello`.
#    The first build must run commands; the second must run none.
# 3. Container 2 mounts the same cache at the same place and builds once.
#    It must run no command. If it does, the cache did not survive the new container.
#
# Each container copies the kizz binary under test (KIZZ_BIN, default target/release/kizz) into /usr/local/bin.
# Settings: CONTAINER_RUNTIME (podman or docker; default: podman, else docker),
# KIZZ_CONTAINER_BASE (the Debian image to build on; default in the Containerfile).
#
# Run it on a host with a container runtime, not inside a container.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
project="$here/project"
cache="$root/.kizz-container-cache"
image=kizz-container-cache-test
kizz_bin=${KIZZ_BIN:-${CARGO_TARGET_DIR:-$root/target}/release/kizz}

fail() {
    echo "container cache test: FAIL: $*" >&2
    exit 1
}

runtime=${CONTAINER_RUNTIME:-}
if [ -z "$runtime" ]; then
    if command -v podman >/dev/null 2>&1; then
        runtime=podman
    elif command -v docker >/dev/null 2>&1; then
        runtime=docker
    else
        fail "no container runtime: install podman or docker, or set CONTAINER_RUNTIME"
    fi
fi
[ -x "$kizz_bin" ] || fail "no kizz binary at $kizz_bin: build it with cargo build --release, or set KIZZ_BIN"

echo "container cache test: runtime $runtime, kizz $kizz_bin"

base_arg=""
if [ -n "${KIZZ_CONTAINER_BASE:-}" ]; then
    base_arg="--build-arg=BASE=$KIZZ_CONTAINER_BASE"
fi
# shellcheck disable=SC2086
"$runtime" build --quiet $base_arg --tag "$image" --file "$here/Containerfile" "$here" >/dev/null

# Step 1: start from an empty cache.
rm -rf "$cache"
mkdir -p "$cache"
rm -f "$project/hello"

# Run the container once, with the given number of builds, and print each build's output.
# The container runs as root in its own user namespace; ptrace needs no seccomp filter in the way.
run_container() {
    builds=$1
    "$runtime" run --rm \
        --hostname kizz-container-cache-test \
        --security-opt seccomp=unconfined \
        --cap-add SYS_PTRACE \
        --volume "$kizz_bin:/opt/kizz-under-test/kizz:ro" \
        --volume "$cache:/kizz-cache" \
        --volume "$project:/work" \
        --workdir /work \
        --env KIZZ_CACHE_DIR=/kizz-cache \
        "$image" \
        sh -c '
            set -eu
            install -m 0755 /opt/kizz-under-test/kizz /usr/local/bin/kizz
            i=1
            while [ "$i" -le "$1" ]; do
                echo "=== build $i"
                kizz --no-banner --verbose build hello 2>&1 || echo "=== kizz exited with status $?"
                i=$((i + 1))
            done
            echo "=== kizz why"
            kizz --no-banner why 2>&1 || true
        ' sh "$builds"
}

# The number of commands that ran in build N of the output, from the summary line.
commands_ran() {
    awk -v n="$2" '
        /^=== build / { current = $3 }
        current == n && match($0, /[0-9]+ commands? ran/) {
            count = substr($0, RSTART, RLENGTH); sub(/ .*/, "", count); print count; exit
        }
    ' "$1"
}

log1="$cache.container1.log"
log2="$cache.container2.log"

# Step 2: container 1 builds twice.
echo "--- container 1: two builds"
run_container 2 | tee "$log1"
first=$(commands_ran "$log1" 1)
second=$(commands_ran "$log1" 2)
[ -n "$first" ] || fail "container 1, build 1 printed no summary (see $log1)"
[ "$first" -gt 0 ] || fail "container 1, build 1 ran no command on an empty cache"
[ -n "$second" ] || fail "container 1, build 2 printed no summary (see $log1)"
[ "$second" -eq 0 ] || fail "container 1, build 2 ran $second commands; it should be fully cached"

# Step 3 and 4: a new container, the same cache, one build.
echo "--- container 2: one build with the same cache"
run_container 1 | tee "$log2"
third=$(commands_ran "$log2" 1)
[ -n "$third" ] || fail "container 2 printed no summary (see $log2)"
[ "$third" -eq 0 ] || fail "container 2 ran $third commands; the cache did not survive the new container (see $log2)"

echo "container cache test: PASS"
