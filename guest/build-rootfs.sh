#!/bin/sh
# Build dist/rootfs.ext4 and the matching dist/vmlinux from guest/Dockerfile.
# Needs Docker, not root.
set -eu
cd "$(dirname "$0")/.."
./deploy/fetch.sh
ctx=.cache/rootfs-context
rm -rf "$ctx" && mkdir -p "$ctx" dist
cp guest/Dockerfile guest/init guest/agent guest/job-started.sh guest/kvm-check guest/buildctl guest/mvos-s3 \
   guest/mvos-cache-opts guest/buildkitd.toml "$ctx"/
cp .cache/dl/actions-runner-linux-x64-*.tar.gz "$ctx"/actions-runner.tar.gz
cp .cache/dl/gitea-runner-*-linux-amd64.xz "$ctx"/gitea-runner.xz
cp .cache/dl/buildkit-*.linux-amd64.tar.gz "$ctx"/buildkit.tar.gz
cp .cache/dl/rustfs-cli-linux-amd64-*.tar.gz "$ctx"/rc.tar.gz
# By the pinned name: an older kernel may still sit in the download cache.
for p in kernel-image kernel-modules kernel-modules-extra; do
  url=$(awk -v n="$p" '$1 == n {print $4}' versions.lock)
  cp ".cache/dl/${url##*/}" "$ctx/$p.deb"
done

docker build -t mvos-rootfs "$ctx"
cid=$(docker create mvos-rootfs /bin/true)
trap 'docker rm -f "$cid" >/dev/null' EXIT
# Unpack and format inside a container so ownership and setuid bits survive.
docker export "$cid" | docker run --rm -i -v "$PWD/dist":/dist -e OWNER="$(id -u):$(id -g)" mvos-rootfs sh -eu -c '
  mkdir /tmp/fs && tar -x -p --numeric-owner -C /tmp/fs
  rm -f /tmp/fs/.dockerenv
  : > /tmp/fs/etc/resolv.conf
  mv /tmp/fs/boot/vmlinux /dist/vmlinux
  used=$(du -sk /tmp/fs | cut -f1)
  rm -f /dist/rootfs.ext4
  mke2fs -q -t ext4 -d /tmp/fs -m 0 /dist/rootfs.ext4 $((used + used / 4 + 65536))k
  chown "$OWNER" /dist/rootfs.ext4 /dist/vmlinux'
ls -ls dist/rootfs.ext4 dist/vmlinux
