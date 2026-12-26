#!/bin/sh
# Run on the Proxmox VE host (read-only). Usage: ./preflight-pve.sh [VMID]
fail=0
ok() { echo "  ok    $*"; }
bad() { echo "  FAIL  $*"; fail=1; }
info() { echo "  info  $*"; }
param() { cat "/sys/module/kvm_intel/parameters/$1" 2>/dev/null; }

echo "== CPU"
grep -m1 'model name' /proc/cpuinfo
grep -m1 microcode /proc/cpuinfo
for p in nested ept unrestricted_guest; do
  case $(param $p) in
    Y | 1) ok "kvm_intel $p" ;;
    *) bad "kvm_intel $p is off (echo 'options kvm-intel nested=Y' > /etc/modprobe.d/kvm-intel.conf, then reboot)" ;;
  esac
done
for p in enable_apicv enable_shadow_vmcs eptad vmentry_l1d_flush; do info "kvm_intel $p = $(param $p)"; done
grep -r . /sys/devices/system/cpu/vulnerabilities/ 2>/dev/null | sed 's|.*/|  info  |'
info "$(pveversion 2>/dev/null) kernel $(uname -r)"

if [ -n "${1:-}" ]; then
  echo "== VM $1"
  conf=$(qm config "$1") || { bad "qm config $1 failed"; exit 1; }
  echo "$conf" | grep -q '^cpu: *host' && ok "cpu: host" || bad "set it: qm set $1 --cpu host"
  echo "$conf" | grep -q '^balloon: *0' && ok "ballooning off" || info "consider: qm set $1 --balloon 0"
fi
[ $fail = 0 ] && echo "PVE host looks ready" || echo "fix the FAIL lines first"
exit $fail
