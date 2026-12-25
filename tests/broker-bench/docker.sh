#!/usr/bin/env bash
# Runs the benchmark on Linux (musl) in a container, for one or more
# platforms, and writes results/<arch>/results.md.
#
#   tests/broker-bench/docker.sh [-- brokerbench flags]
#   PLATFORMS="linux/arm64 linux/amd64" tests/broker-bench/docker.sh
#   CPUS=2 MEMORY=512m tests/broker-bench/docker.sh      # a device-sized box
#
# tedge is cross-compiled with `cargo zigbuild --release` for each platform
# (the release profile, as packaged), unless TEDGE_AMD64 / TEDGE_ARM64 name
# a binary to use. A platform other than the host's runs under QEMU
# (docker run --privileged --rm tonistiigi/binfmt --install all), which
# makes its throughput figures meaningless; compare memory only, or run the
# script on a machine of that architecture.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
host_arch=$(uname -m | sed 's/x86_64/amd64/;s/aarch64/arm64/')
platforms=${PLATFORMS:-linux/$host_arch}
[ "${1:-}" = -- ] && shift

mkdir -p "$here/bin"
for platform in $platforms; do
    arch=${platform#linux/}
    case "$arch" in
        amd64) target=x86_64-unknown-linux-musl; given=${TEDGE_AMD64:-} ;;
        arm64) target=aarch64-unknown-linux-musl; given=${TEDGE_ARM64:-} ;;
        *) echo "unsupported platform $platform" >&2; exit 2 ;;
    esac
    if [ -n "$given" ]; then
        cp "$given" "$here/bin/tedge-$arch"
    else
        # With the musl of rust, as packaged: the malloc of zig keeps more memory
        musl=$(cd "$root" && rustc --print target-libdir --target "$target")/self-contained/libc.a
        target_env=$(echo "$target" | tr '[:lower:]-' '[:upper:]_')
        (cd "$root" && env "CARGO_TARGET_${target_env}_RUSTFLAGS=-Clink-arg=$musl" \
            cargo zigbuild --release --target "$target" -p tedge)
        cp "${CARGO_TARGET_DIR:-$root/target}/$target/release/tedge" "$here/bin/tedge-$arch"
    fi
    image=tedge-broker-bench:$arch
    docker buildx build --platform "$platform" --load -t "$image" \
        -f "$root/containers/broker-bench/Dockerfile" "$here"
    out=$here/results/$arch
    mkdir -p "$out"
    limits=()
    [ -z "${CPUS:-}" ] || limits+=(--cpus "$CPUS")
    [ -z "${MEMORY:-}" ] || limits+=(--memory "$MEMORY")
    docker run --rm --platform "$platform" ${limits[@]+"${limits[@]}"} --ulimit nofile=8192:8192 \
        -e LABEL="Linux $arch (musl)${CPUS:+, $CPUS CPUs}" -v "$out:/results" "$image" -- "$@"
    echo "wrote $out/results.md"
done
