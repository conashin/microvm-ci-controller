#!/bin/bash
# Runs as root on the Ubuntu VM that stands in for a Proxmox VE host: creates and
# starts an Alpine container the way PVE does for the settings in
# docs/operations.md. The configuration follows PVE::LXC::update_lxc_config.
#   lxc-host.sh TEMPLATE.tar.xz MEMORY_MIB < the lxc.* lines of the PVE configuration
set -euo pipefail
template=$1
memory=$2
name=mvos
dir=/var/lib/lxc/$name
export DEBIAN_FRONTEND=noninteractive

# Keep standard input for the settings read below.
apt-get -qq update </dev/null >/dev/null
apt-get -qq install -y --no-install-recommends lxc lxc-templates dnsmasq-base apparmor xz-utils </dev/null >/dev/null
[ "$(cat /sys/module/apparmor/parameters/enabled)" = Y ] || { echo "AppArmor is off; this would prove little" >&2; exit 1; }
mkdir -p "$dir/rootfs"
tar -xJpf "$template" --numeric-owner -C "$dir/rootfs"
# What PVE changes in it: no DHCPv6 unless asked for, and only the consoles there are.
sed -i '/^iface eth0 inet6 dhcp/d' "$dir/rootfs/etc/network/interfaces"
sed -i '/^tty[3-9]:/d' "$dir/rootfs/etc/inittab"

{
  # What PVE always writes for a privileged Alpine container.
  cat <<CONF
lxc.cgroup.relative = 0
lxc.cgroup.dir.monitor = lxc.monitor/$name
lxc.cgroup.dir.container = lxc/$name
lxc.cgroup.dir.container.inner = ns
lxc.arch = amd64
lxc.include = /usr/share/lxc/config/alpine.common.conf
lxc.apparmor.profile = generated
lxc.monitor.unshare = 1
lxc.tty.max = 2
lxc.environment = TERM=linux
lxc.uts.name = $name
lxc.cgroup2.memory.max = $((memory * 1024 * 1024))
lxc.cgroup2.memory.swap.max = 0
lxc.rootfs.path = $dir/rootfs
lxc.net.0.type = veth
lxc.net.0.link = lxcbr0
lxc.net.0.name = eth0
lxc.net.0.flags = up
CONF
  # --features nesting=1
  echo "lxc.apparmor.allow_nesting = 1"
  # --dev0 /dev/kvm --dev1 /dev/net/tun: read and write only, and the node itself.
  for d in kvm net/tun; do
    [ -c "/dev/$d" ] || continue
    echo "lxc.cgroup2.devices.allow = c $((0x$(stat -c %t "/dev/$d"))):$((0x$(stat -c %T "/dev/$d"))) rw"
    echo "lxc.mount.entry = /dev/$d dev/$d none bind,create=file 0 0"
  done
  # The lines the operator appends.
  sed 's/^\(lxc[a-z0-9._]*\):/\1 =/'
} > "$dir/config"
lxc-start -n "$name"
lxc-wait -n "$name" -s RUNNING -t 60
