#!/bin/sh
# Produce dist/mvos-<version>.tar.gz. Called by ci-gate/gate.sh after all tiers pass.
set -eu
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' controller/Cargo.toml | head -1)
name=mvos-$version
rm -rf "dist/$name"
./deploy/stage.sh "dist/$name"
cp deploy/preflight-pve.sh deploy/preflight-l1.sh versions.lock "dist/$name/"
cp docs/operations.md "dist/$name/README.md"
(cd "dist/$name" && find . -type f ! -name SHA256SUMS -print0 | sort -z | xargs -0 sha256sum > SHA256SUMS)
tar -C dist -cf - "$name" | gzip -6 > "dist/$name.tar.gz"
rm -rf "dist/$name"
(cd dist && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
# It must unpack with the tools a fresh Alpine has.
docker run --rm --network none -v "$PWD/dist":/d:ro alpine:3.24 sh -ec "
  cd /tmp && tar -xzf /d/$name.tar.gz && cd $name && sha256sum -c -s SHA256SUMS"
ls -lh "dist/$name.tar.gz"
