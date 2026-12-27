#!/bin/sh
# Run inside the Alpine VM or LXC container before installing. Changes nothing
# lasting: it loads modules, and in a container tries out a device node and a mount.
fail=0
ok() { echo "  ok    $*"; }
bad() { echo "  FAIL  $*"; fail=1; }
info() { echo "  info  $*"; }

# modprobe needs root; as anyone else the results below would mislead.
[ "$(id -u)" = 0 ] || { echo "run as root (su -, or: doas $0)" >&2; exit 1; }
kver=$(uname -r)
ct=
tr '\0' '\n' < /proc/1/environ | grep -q '^container=lxc' && ct=1
where=VM
[ -z "$ct" ] || where=container

grep -qwE 'vmx|svm' /proc/cpuinfo && ok "CPU exposes hardware virtualisation" || bad "no vmx flag: the VM needs cpu type host and nesting on PVE"
grep -qw xsave /proc/cpuinfo && ok "xsave" || bad "no xsave"
if [ -z "$ct" ]; then
  modprobe kvm_intel 2>/dev/null || modprobe kvm_amd 2>/dev/null
  tun_error=$(modprobe tun 2>&1) || tun_error="failed: ${tun_error:-no message}"
fi
[ -c /dev/kvm ] && ok /dev/kvm || bad "/dev/kvm is missing${ct:+: on PVE, pct set <CTID> --dev0 /dev/kvm}"
if [ -c /dev/net/tun ]; then ok /dev/net/tun
elif [ -n "$ct" ]; then bad "/dev/net/tun is missing: on PVE, pct set <CTID> --dev1 /dev/net/tun"
else
  bad "/dev/net/tun is missing"
  if [ -d "/lib/modules/$kver" ]; then info "modprobe tun: ${tun_error:-reported no error, but made no device node}"
  else info "no modules for the running kernel $kver: reboot (the kernel package changed), then run this again"; fi
fi
if grep -qw memory /sys/fs/cgroup/cgroup.controllers 2>/dev/null; then ok "cgroup v2"
elif grep -qw cgroup2 /proc/filesystems; then info "cgroup v2 not mounted yet (install.sh enables it)"
else bad "the kernel has no cgroup v2"; fi
if [ -n "$ct" ]; then
  if awk '$1 == 0 && $2 == 0 {ok = 1} END {exit !ok}' /proc/self/uid_map; then ok "privileged container"
  else bad "unprivileged container: create it again with --unprivileged 0"; fi
  # What the jailer does for every VM: device nodes in its chroot, mounts, and
  # looking at processes of other users to clean up after a crash.
  mkdir -p /var/lib
  node=/var/lib/.mvos-preflight
  rm -f $node
  if mknod $node c 1 3 2>/dev/null && : 2>/dev/null > $node; then ok "device nodes can be created and opened"
  else bad "no usable device nodes under /var/lib: on PVE, reset lxc.cap.drop (see README.md) and mount without nodev"; fi
  rm -f $node
  caps=$(awk '/^CapEff/{print $2}' /proc/self/status)
  [ $((0x$caps >> 19 & 1)) = 1 ] && ok "may inspect other processes" || bad "no CAP_SYS_PTRACE: on PVE, reset lxc.cap.drop (see README.md)"
  jail=$(mktemp -d /var/lib/.mvos-preflight.XXXXXX)
  mkdir "$jail/old"
  if (cd "$jail" && unshare -m sh -c 'mount --make-rprivate / && umount -l /sys && mount -t sysfs sysfs /sys &&
      mount --bind . . && cd "$PWD" && pivot_root . old') 2>/dev/null; then ok "mounts and pivot_root allowed"
  else bad "mounts or pivot_root are blocked: on PVE, pct set <CTID> --features nesting=1"; fi
  rmdir "$jail/old" "$jail"
  if grep -qw memory /sys/fs/cgroup/cgroup.controllers 2>/dev/null && grep -qw cpu /sys/fs/cgroup/cgroup.controllers
  then ok "cpu and memory limits can be delegated"
  else bad "no cpu and memory cgroup controllers in this container"; fi
  case $(cat /sys/module/kvm_intel/parameters/nested /sys/module/kvm_amd/parameters/nested 2>/dev/null) in
    Y | 1) info "the host has nested KVM on, so jobs may start VMs on the host's kernel; turn it off there if no VM needs it" ;;
  esac
fi
case $(uname -r) in
  6.18.*) ok "kernel $(uname -r)" ;;
  *) info "kernel $(uname -r): Firecracker is tested on 5.10, 6.1 and 6.18 hosts (Alpine 3.24 ships 6.18)" ;;
esac
info "Alpine $(cat /etc/alpine-release 2>/dev/null || echo unknown)"
info "clocksource $(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)"
info "memory $(awk '/MemTotal/{print int($2/1024)}' /proc/meminfo) MiB, $(nproc) CPUs"
df -h /var/lib 2>/dev/null | tail -1 | awk '{print "  info  free space under /var/lib: "$4}'
[ $fail = 0 ] && echo "this $where looks ready" || echo "fix the FAIL lines first"
exit $fail
