#!/bin/sh
# Install onto a fresh Alpine 3.24 or 3.25 VM, or a privileged Alpine LXC
# container, from an unpacked deploy bundle.
#   ADMIN_CIDR=192.168.1.0/24 ./l1/install.sh
# ADMIN_CIDR is who may still reach SSH once the firewall is on.
# NESTED=1 (VM only) lets pools with nested_virtualization run VMs in their jobs;
# NESTED=0 turns it off again. An upgrade keeps the setting.
set -eu
# The shell of `pct enter` leaves out /usr/local.
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
bundle=$(cd "$(dirname "$0")/.." && pwd)
[ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
[ -f /etc/alpine-release ] || { echo "this installer is for Alpine Linux" >&2; exit 1; }
: "${ADMIN_CIDR:?set ADMIN_CIDR, e.g. ADMIN_CIDR=192.168.1.0/24 (SSH is limited to it)}"
WAN=${WAN:-$(ip -4 route show default | awk '{print $5; exit}')}
[ -n "$WAN" ] || { echo "no default route; set WAN=<interface>" >&2; exit 1; }
(cd "$bundle" && sha256sum -c SHA256SUMS >/dev/null) || { echo "bundle is damaged" >&2; exit 1; }

case ${NESTED:-0} in 0 | 1) ;; *) echo "NESTED must be 0 or 1" >&2; exit 1 ;; esac
kvm=
if tr '\0' '\n' < /proc/1/environ | grep -q '^container=lxc'; then
  [ -z "${NESTED:-}" ] || { echo "NESTED does nothing in a container: set it in the KVM module of the host" >&2; exit 1; }
  # The kernel, its modules and most of what can be wrong belong to the host.
  "$bundle"/preflight-l1.sh || exit 1
else
  kvm=kvm_intel
  grep -qw svm /proc/cpuinfo && kvm=kvm_amd
  # Off unless asked for: it lets guests reach more of this kernel.
  nested=${NESTED:-$(sed -n 's/^options .* nested=//p' /etc/modprobe.d/mvos.conf 2>/dev/null || true)}
  nested=${nested:-0}
  printf 'options %s nested=%s\n' "$kvm" "$nested" > /etc/modprobe.d/mvos.conf
  for m in "$kvm" tun dummy; do
    grep -qx "$m" /etc/modules || echo "$m" >> /etc/modules
    modprobe "$m" || echo "warning: cannot load $m" >&2
  done

  # Stop before changing anything else if the VM cannot run microVMs.
  for d in /dev/kvm /dev/net/tun; do
    [ -c "$d" ] || { echo "$d is missing: run ./preflight-l1.sh to see why" >&2; exit 1; }
  done
fi

apk add -q nftables iproute2 e2fsprogs coreutils conntrack-tools util-linux curl jq openssl logrotate

# Upgrading: running VMs use the files about to be replaced.
running=
if rc-service -e mvos-controller 2>/dev/null && rc-service -q mvos-controller status >/dev/null 2>&1; then
  running=1
  rc-service mvos-controller stop
fi

# The module takes its options when it loads, and preflight-l1.sh or an earlier
# version may have loaded it with others.
if [ -n "$kvm" ]; then
  case $nested$(cat "/sys/module/$kvm/parameters/nested") in
    0N | 00 | 1Y | 11) ;;
    *) { modprobe -r "$kvm" && modprobe "$kvm"; } || echo "warning: reboot to apply nested=$nested" >&2 ;;
  esac
fi

install -m 0755 "$bundle"/bin/* /usr/local/bin/
install -m 0755 "$bundle"/l1/mvos-update /usr/local/bin/
install -d /usr/local/share/mvos /var/lib/mvos /var/log/mvos /etc/mvos/nft.d
install -m 0644 "$bundle"/images/vmlinux "$bundle"/images/rootfs.ext4 /usr/local/share/mvos/

cat > /etc/sysctl.d/mvos.conf <<'EOF'
net.ipv4.ip_forward = 1
net.ipv4.conf.all.rp_filter = 1
net.ipv4.conf.all.send_redirects = 0
net.ipv4.conf.all.accept_redirects = 0
EOF
sysctl -q -p /etc/sysctl.d/mvos.conf

# Stable service address for object storage, independent of the LAN address.
if ! grep -q '^iface mvos0' /etc/network/interfaces; then
  cat >> /etc/network/interfaces <<'EOF'

auto mvos0
iface mvos0 inet static
	pre-up ip link add mvos0 type dummy || true
	address 10.255.0.1
	netmask 255.255.255.255
EOF
fi
ip link show mvos0 >/dev/null 2>&1 || ifup mvos0

cat > /etc/mvos/nft-vars.nft <<EOF
define WAN = "$WAN"
define SVC = 10.255.0.1
define ADMIN4 = $ADMIN_CIDR
EOF
cp "$bundle"/l1/nft.d-README /etc/mvos/nft.d/README
[ -f /etc/nftables.nft.mvos-orig ] || cp /etc/nftables.nft /etc/nftables.nft.mvos-orig 2>/dev/null || true
install -m 0755 "$bundle"/l1/nftables.nft /etc/nftables.nft
nft -c -f /etc/nftables.nft

addgroup -S rustfs 2>/dev/null || true
adduser -S -D -H -G rustfs -s /sbin/nologin rustfs 2>/dev/null || true
install -d -o rustfs -g rustfs -m 0700 /var/lib/rustfs
chmod 0700 /etc/mvos
if [ ! -s /etc/mvos/rustfs.env ]; then
  (umask 077; cat > /etc/mvos/rustfs.env <<EOF
RUSTFS_ACCESS_KEY=mvosroot
RUSTFS_SECRET_KEY=$(openssl rand -hex 24)
RUSTFS_ADDRESS=10.255.0.1:9000
RUSTFS_CONSOLE_ENABLE=false
EOF
  )
fi

# Image cache; guests use it only with registry_mirror = "local".
addgroup -S mvos-registry 2>/dev/null || true
adduser -S -D -H -G mvos-registry -s /sbin/nologin mvos-registry 2>/dev/null || true
install -d -o mvos-registry -g mvos-registry -m 0750 /var/lib/mvos-registry
install -d /etc/mvos-registry
[ -f /etc/mvos-registry/config.yml ] || install -m 0640 -g mvos-registry "$bundle"/l1/registry.yml /etc/mvos-registry/config.yml

install -m 0644 "$bundle"/l1/logrotate /etc/logrotate.d/mvos
install -m 0755 "$bundle"/l1/openrc/rustfs "$bundle"/l1/openrc/mvos-controller "$bundle"/l1/openrc/mvos-registry /etc/init.d/
rc-update -q add sysctl boot       # container templates leave it out
rc-update -q add cgroups boot
rc-update -q add nftables boot
rc-update -q add rustfs default
rc-update -q add mvos-registry default
rc-update -q add crond default     # runs logrotate
# In a container OpenRC cannot hand out controllers and says so once for each;
# mvos-controller sees to that itself.
rc-service -q cgroups start 2>&1 | grep -v 'Resource busy' || true
rc-service -q nftables restart
rc-service -q rustfs restart
rc-service -q mvos-registry restart
rc-service -q crond start
(set -a; . /etc/mvos/rustfs.env; set +a; "$bundle"/l1/setup-storage.sh)

[ -f /etc/mvos/mvos.toml ] || install -m 0600 "$bundle"/l1/mvos.toml.example /etc/mvos/mvos.toml

if [ -n "$running" ]; then
  rc-service mvos-controller start
  echo "Upgraded; the controller is running again."
  exit 0
fi

cat <<'EOF'

Installed. Next:
  1. Edit /etc/mvos/mvos.toml and put each token or GitHub App key in its file (chmod 600).
  2. mvos-controller selftest        # proves snapshot restore works on this CPU
  3. rc-update add mvos-controller default && rc-service mvos-controller start
  4. mvos-controller status          # details: /var/log/mvos/controller.log
If the shell does not find mvos-controller, run `. /etc/profile` first.
EOF
