#!/bin/sh
# Fill .cache/stage with what the KVM tests run: the build made here or, on a
# machine that has built nothing, the bundle in dist/.
set -eu
cd "$(dirname "$0")/.."
if [ -f dist/rootfs.ext4 ]; then
  exec ./deploy/stage.sh .cache/stage
fi
version=$(sed -n 's/^version = "\(.*\)"/\1/p' controller/Cargo.toml | head -1)
bundle=dist/mvos-$version.tar.gz
[ -f "$bundle" ] || { echo "neither a build nor $bundle here (see ci-gate/gate.sh)" >&2; exit 1; }
echo "testing $bundle"
rm -rf .cache/stage && mkdir -p .cache/stage
tar -xzf "$bundle" -C .cache/stage --strip-components=1
cd .cache/stage && sha256sum -c --quiet SHA256SUMS
