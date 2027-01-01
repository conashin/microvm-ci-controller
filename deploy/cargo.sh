#!/bin/sh
# Run cargo in the pinned musl toolchain container. Usage: deploy/cargo.sh build --release
set -eu
cd "$(dirname "$0")/.."
image=rust:1.100.1-alpine@sha256:1906bb6dd3d6de828a5b0707f06fb35c1f1de4e79c3bceb0193df54e7caa6d32
mkdir -p .cache/cargo .cache/target
exec docker run --rm \
  -v "$PWD":/src -w /src/controller \
  -v "$PWD/.cache/cargo":/usr/local/cargo/registry \
  -v "$PWD/.cache/target":/target -e CARGO_TARGET_DIR=/target \
  -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
  "$image" sh -c '
    apk add -q musl-dev gcc make openssl >/dev/null
    rustup component list --installed | grep -q clippy || rustup component add clippy rustfmt >/dev/null 2>&1
    cargo "$@"; status=$?
    chown -R "$HOST_UID:$HOST_GID" /src/controller /target /usr/local/cargo/registry
    exit $status' cargo "$@"
