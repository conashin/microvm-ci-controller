#!/bin/sh
# Assemble the files an L1 host needs into a directory.
# Usage: deploy/stage.sh [--bin-only] DIR
# --bin-only leaves out the guest images, which tier 1 has not built.
set -eu
cd "$(dirname "$0")/.."
bin_only=
if [ "${1:-}" = --bin-only ]; then bin_only=1; shift; fi
out=${1:?usage: deploy/stage.sh [--bin-only] DIR}
release=.cache/target/x86_64-unknown-linux-musl/release/mvos-controller
[ -x "$release" ] || { echo "build first: deploy/cargo.sh build --release --target x86_64-unknown-linux-musl" >&2; exit 1; }
if [ -n "$bin_only" ]; then
  ./deploy/fetch.sh firecracker rustfs rc registry gitea-runner
else
  ./deploy/fetch.sh
fi
rm -rf "$out"
mkdir -p "$out/bin" "$out/images" "$out/l1"

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tar -xzf .cache/dl/firecracker-v*-x86_64.tgz -C "$tmp"
cp "$tmp"/release-*/firecracker-v*-x86_64 "$out/bin/firecracker"
cp "$tmp"/release-*/jailer-v*-x86_64 "$out/bin/jailer"
unzip -q -o .cache/dl/rustfs-linux-x86_64-musl-*.zip rustfs -d "$out/bin"
tar -xzf .cache/dl/rustfs-cli-linux-amd64-*.tar.gz -C "$out/bin" rc
tar -xzf .cache/dl/registry_*_linux_amd64.tar.gz -C "$out/bin" registry
xz -dc .cache/dl/gitea-runner-*-linux-amd64.xz > "$out/bin/gitea-runner"
cp "$release" "$out/bin/mvos-controller"
chmod 0755 "$out"/bin/*
[ -z "$bin_only" ] || exit 0
# Hard link when possible: these are large and only read.
cp -l dist/rootfs.ext4 "$out/images/rootfs.ext4" 2>/dev/null || cp --sparse=always dist/rootfs.ext4 "$out/images/rootfs.ext4"
cp dist/vmlinux "$out/images/vmlinux"
cp -R l1/. "$out/l1/"
