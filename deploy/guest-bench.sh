#!/bin/sh
# Compare guest kernels on this host: how much CPU time interruptions take
# inside a microVM, and how long a few everyday operations need.
#
#   sh guest-bench.sh KERNEL [KERNEL...]
#   DEBUG=1 sh guest-bench.sh KERNEL    show every boot message as it happens
#
# Run as root on an installed L1 host, ideally with the controller stopped.
# It only reads the root filesystem and uses no network.
set -eu
FC=${FC:-/usr/local/bin/firecracker}
ROOTFS=${ROOTFS:-/usr/local/share/mvos/rootfs.ext4}
# Kernel messages are off by default: printing them distorts the timings.
log="quiet loglevel=1"
limit=600
if [ "${DEBUG:-0}" = 1 ]; then
  log="ignore_loglevel printk.time=1"
  limit=180
fi
[ $# -gt 0 ] || { echo "usage: sh guest-bench.sh KERNEL [KERNEL...]" >&2; exit 2; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Runs as PID 1 in the guest, read from a raw disk so nothing has to be built.
cat > "$tmp/script" <<'GUEST'
export PATH=/usr/sbin:/usr/bin:/sbin:/bin
mount -t proc proc /proc
echo "BENCH boot_seconds $(cut -d' ' -f1 /proc/uptime)"
mount -t tmpfs -o size=400m tmp /tmp
python3 -B - <<'PY'
import os, subprocess, time

now = time.monotonic_ns

def timer_interrupts():
    for line in open('/proc/interrupts'):
        if line.lstrip().startswith('LOC:'):
            return int(line.split()[1])
    return 0

def show(name, value):
    print('BENCH', name, value, flush=True)

# A busy loop that notices every time it was not running. On a quiet host the
# gaps are interrupts, so lost time divided by their number is the cost of one.
irq = timer_interrupts()
start = last = now()
lost = gaps = 0
while last - start < 5_000_000_000:
    t = now()
    if t - last > 3000:
        lost += t - last
        gaps += 1
    last = t
irq = timer_interrupts() - irq
seconds = (last - start) / 1e9
show('timer_interrupts_per_second', round(irq / seconds))
show('cpu_time_lost_percent', round(100 * lost / (last - start), 1))
show('interruptions_over_3us', gaps)
show('microseconds_per_interruption', round(lost / gaps / 1000, 1) if gaps else 0)

def timed(name, work):
    t = now()
    work()
    show(name + '_seconds', round((now() - t) / 1e9, 2))

def compute():
    sum(i * i for i in range(30_000_000))

def spawn():
    for _ in range(300):
        subprocess.run(['/bin/true'])

def memory():
    block = bytearray(200 << 20)
    block[::4096] = b'x' * len(block[::4096])

def disk():
    fd = os.open('/dev/vda', os.O_RDONLY)
    for _ in range(200):
        os.read(fd, 1 << 20)
    os.close(fd)

timed('compute', compute)
timed('spawn_300_processes', spawn)
timed('touch_200MB_memory', memory)
timed('read_200MB_disk', disk)
PY
mount -t devtmpfs dev /dev 2>/dev/null
echo b > /proc/sysrq-trigger
sleep 60
GUEST
# A disk is a multiple of 512 bytes; pad with newlines, which the shell skips.
{ cat "$tmp/script"; head -c 65536 /dev/zero | tr '\0' '\n'; } | head -c 65536 > "$tmp/disk"

for kernel in "$@"; do
  [ -r "$kernel" ] || { echo "cannot read $kernel" >&2; exit 1; }
  cat > "$tmp/vm.json" <<EOF
{"boot-source":{"kernel_image_path":"$(realpath "$kernel")",
  "boot_args":"console=ttyS0 reboot=k panic=1 pci=off $log root=/dev/vda ro apparmor=0 init=/bin/sh -- /dev/vdb"},
 "drives":[{"drive_id":"rootfs","path_on_host":"$ROOTFS","is_root_device":true,"is_read_only":true},
           {"drive_id":"script","path_on_host":"$tmp/disk","is_root_device":false,"is_read_only":true}],
 "machine-config":{"vcpu_count":1,"mem_size_mib":1024}}
EOF
  echo "== $kernel"
  # Results appear as they are measured. No keyboard for the VM: it would take
  # over the terminal and Ctrl+C with it.
  start=$(date +%s)
  timeout $limit "$FC" --no-api --config-file "$tmp/vm.json" < /dev/null 2>&1 | tee "$tmp/out" |
    if [ "${DEBUG:-0}" = 1 ]; then cat; else sed -n 's/\r$//; s/^BENCH \([^ ]*\) \(.*\)/  \1 \2/p'; fi
  echo "  (took $(($(date +%s) - start))s)"
  # The last measurement is the disk read: without it, something went wrong.
  grep -q '^BENCH read_200MB_disk' "$tmp/out" || { echo "no full result; last output:" >&2; tail -n 15 "$tmp/out" >&2; exit 1; }
done
