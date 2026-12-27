#!/bin/sh
# Run on the Proxmox VE host (read-only). Usage: ./preflight-pve.sh [VMID or CTID]
fail=0
ok() { echo "  ok    $*"; }
bad() { echo "  FAIL  $*"; fail=1; }
info() { echo "  info  $*"; }
param() { cat "/sys/module/kvm_intel/parameters/$1" 2>/dev/null; }
ct=/etc/pve/lxc/${1:-none}.conf

echo "== CPU"
grep -m1 'model name' /proc/cpuinfo
grep -m1 microcode /proc/cpuinfo
for p in nested ept unrestricted_guest; do
  # In a container the microVMs are first-level guests of this host.
  [ "$p" = nested ] && [ -f "$ct" ] && continue
  case $(param $p) in
    Y | 1) ok "kvm_intel $p" ;;
    *) bad "kvm_intel $p is off (echo 'options kvm-intel nested=Y' > /etc/modprobe.d/kvm-intel.conf, then reboot)" ;;
  esac
done
for p in enable_apicv enable_shadow_vmcs eptad vmentry_l1d_flush; do info "kvm_intel $p = $(param $p)"; done
grep -r . /sys/devices/system/cpu/vulnerabilities/ 2>/dev/null | sed 's|.*/|  info  |'
info "$(pveversion 2>/dev/null) kernel $(uname -r)"

if [ -f "$ct" ]; then
  echo "== container $1"
  conf=$(sed '/^\[/,$d' "$ct") # without its snapshots
  has() { echo "$conf" | grep -qE "$1"; }
  has '^unprivileged: *1' && bad "it is unprivileged, which cannot be changed later: create it again with --unprivileged 0" || ok "privileged"
  has '^features:.*nesting=1' && ok "nesting" || bad "set it: pct set $1 --features nesting=1"
  for d in kvm net/tun; do
    has "^dev[0-9]+: *(path=)?/dev/$d(,|\$)" && ok "/dev/$d" || bad "pass it in: pct set $1 --dev<N> /dev/$d (N: 0, 1, ...)"
  done
  has '^lxc\.cap\.drop: *$' && ok "capabilities reset" || bad "add the two lxc.cap.drop lines of README.md to $ct"
  [ -c /dev/kvm ] && [ -c /dev/net/tun ] || bad "/dev/kvm or /dev/net/tun is missing on this host"
  case $(param nested) in
    Y | 1) info "kvm_intel nested is on, so jobs may start VMs on this host's kernel; turn it off if no VM needs it" ;;
  esac
elif [ -n "${1:-}" ]; then
  echo "== VM $1"
  conf=$(qm config "$1") || { bad "qm config $1 failed"; exit 1; }
  echo "$conf" | grep -q '^cpu: *host' && ok "cpu: host" || bad "set it: qm set $1 --cpu host"
  echo "$conf" | grep -q '^balloon: *0' && ok "ballooning off" || info "consider: qm set $1 --balloon 0"
fi
[ $fail = 0 ] && echo "PVE host looks ready" || echo "fix the FAIL lines first"
exit $fail
