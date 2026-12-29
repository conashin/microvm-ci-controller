#!/bin/bash
set -euo pipefail
export PATH=/stage/bin:$PATH
mkdir -p /etc/mvos/nft.d
cat > /etc/mvos/nft-vars.nft <<'EOF'
define WAN = "eth0"
define SVC = 10.255.0.1
define ADMIN4 = 192.0.2.1
EOF
ip addr add 10.255.0.1/32 dev lo
sysctl -qw net.ipv4.ip_forward=1
nft -f /stage/l1/nftables.nft
cat > /etc/mvos/mvos.toml <<'EOF'
[global]
kernel = "/stage/images/vmlinux"
rootfs = "/stage/images/rootfs.ext4"
firecracker = "/stage/bin/firecracker"
jailer = "/stage/bin/jailer"
[[repo]]
name = "selftest/selftest"
provider = "github"
token_file = "/dev/null"
  [[repo.pool]]
  label = "mvos"
  vcpus = 1
  memory_mib = 1024
  disk_gib = 2
  max = 1
  [[repo.pool]]
  label = "mvos-kvm"
  vcpus = 1
  memory_mib = 1024
  disk_gib = 2
  max = 1
  nested_virtualization = true
EOF
mvos-controller --config /etc/mvos/mvos.toml selftest || {
  for f in /var/lib/mvos/logs/*; do echo "--- $f"; tail -n 30 "$f"; done; exit 1; }
