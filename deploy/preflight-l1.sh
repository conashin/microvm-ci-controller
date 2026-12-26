#!/bin/sh
# Run inside the Alpine VM before installing (read-only apart from modprobe).
fail=0
ok() { echo "  ok    $*"; }
bad() { echo "  FAIL  $*"; fail=1; }
info() { echo "  info  $*"; }

# modprobe needs root; as anyone else the results below would mislead.
[ "$(id -u)" = 0 ] || { echo "run as root (su -, or: doas $0)" >&2; exit 1; }
kver=$(uname -r)

grep -qwE 'vmx|svm' /proc/cpuinfo && ok "CPU exposes hardware virtualisation" || bad "no vmx flag: the VM needs cpu type host and nesting on PVE"
grep -qw xsave /proc/cpuinfo && ok "xsave" || bad "no xsave"
modprobe kvm_intel 2>/dev/null || modprobe kvm_amd 2>/dev/null
tun_error=$(modprobe tun 2>&1) || tun_error="failed: ${tun_error:-no message}"
[ -c /dev/kvm ] && ok /dev/kvm || bad "/dev/kvm is missing"
if [ -c /dev/net/tun ]; then ok /dev/net/tun
else
  bad "/dev/net/tun is missing"
  if [ -d "/lib/modules/$kver" ]; then info "modprobe tun: ${tun_error:-reported no error, but made no device node}"
  else info "no modules for the running kernel $kver: reboot (the kernel package changed), then run this again"; fi
fi
if grep -qw memory /sys/fs/cgroup/cgroup.controllers 2>/dev/null; then ok "cgroup v2"
elif grep -qw cgroup2 /proc/filesystems; then info "cgroup v2 not mounted yet (install.sh enables it)"
else bad "the kernel has no cgroup v2"; fi
case $(uname -r) in
  6.18.*) ok "kernel $(uname -r)" ;;
  *) info "kernel $(uname -r): Firecracker is tested on 5.10, 6.1 and 6.18 hosts (Alpine 3.24 ships 6.18)" ;;
esac
info "Alpine $(cat /etc/alpine-release 2>/dev/null || echo unknown)"
info "clocksource $(cat /sys/devices/system/clocksource/clocksource0/current_clocksource)"
info "memory $(awk '/MemTotal/{print int($2/1024)}' /proc/meminfo) MiB, $(nproc) CPUs"
df -h /var/lib 2>/dev/null | tail -1 | awk '{print "  info  free space under /var/lib: "$4}'
[ $fail = 0 ] && echo "this VM looks ready" || echo "fix the FAIL lines first"
exit $fail
