#!/bin/bash
# Boots the Alpine VM and drives it over SSH like an operator would. With a
# container template it starts an Alpine container the way Proxmox VE does, and
# `vm` runs commands in that.
set -euo pipefail
FAILED=0
pass() { echo "  PASS  $*"; }
fail() { echo "  FAIL  $*"; FAILED=1; }
check() { local what=$1; shift; if "$@" >/dev/null 2>&1; then pass "$what"; else fail "$what"; fi; }
api() { curl -sS --fail-with-body -H "Authorization: token $GITEA_TOKEN" -H 'content-type: application/json' "$GITEA_URL/api/v1$1" "${@:2}"; }

mkdir /tmp/vm && cd /tmp/vm
if [ -f /template.tar.xz ]; then
  lxc=1
  name=container
  admin=10.0.3.0/24
  vm() { lxc-attach -n mvos --clear-env -- /bin/sh -lc "$1"; }
  alive() { lxc-info -n mvos >/dev/null 2>&1; }
  console() { lxc-info -n mvos; }
else
  lxc=
  name=VM
  admin=10.0.2.0/24
  ssh-keygen -q -t ed25519 -N '' -f key
  cat > user-data <<EOF
#cloud-config
disable_root: false
users:
  - name: root
    ssh_authorized_keys: ["$(cat key.pub)"]
runcmd:
  - sed -i 's/^root:!/root:*/' /etc/shadow
EOF
  printf 'instance-id: mvos\nlocal-hostname: mvos-l1\n' > meta-data
  genisoimage -quiet -output seed.iso -volid cidata -joliet -rock user-data meta-data
  qemu-img create -q -f qcow2 -b /base.qcow2 -F qcow2 disk.qcow2 30G
  qemu-system-x86_64 -enable-kvm -cpu host -smp 8 -m 7168 -display none -serial file:serial.log \
    -drive file=disk.qcow2,if=virtio,discard=unmap -drive file=seed.iso,if=virtio,format=raw,readonly=on \
    -netdev user,id=n0,hostfwd=tcp:127.0.0.1:2222-:22 -device virtio-net-pci,netdev=n0 &
  QEMU=$!
  vm() {
    ssh -i key -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=5 \
      -p 2222 root@127.0.0.1 "$1"
  }
  alive() { kill -0 $QEMU 2>/dev/null; }
  console() { tail -30 serial.log; }
fi
wait_up() {
  for _ in $(seq 120); do
    alive || break
    vm true 2>/dev/null && return 0
    sleep 2
  done
  echo "the $name did not come up"; console; exit 1
}
wait_for() { # seconds, description, command...
  local limit=$1 what=$2; shift 2
  local end=$(($(date +%s) + limit))
  until "$@" >/dev/null 2>&1; do
    [ "$(date +%s)" -lt $end ] || { fail "timed out waiting for $what"; diag; exit 1; }
    sleep 2
  done
}
diag() {
  echo "---- controller log"; vm 'tail -40 /var/log/mvos/controller.log; tail -60 /var/log/mvos/update.log 2>/dev/null; rc-status -a; ls /var/lib/mvos/logs; for f in /var/lib/mvos/logs/*; do echo "-- $f"; tail -8 $f; done' || console
  job_logs
}
job_logs() {
  for id in $(api '/repos/ci/app/actions/jobs?limit=5' 2>/dev/null | jq -r '.jobs[]?.id'); do
    echo "---- log of job $id"; api "/repos/ci/app/actions/jobs/$id/logs" 2>/dev/null | tail -40
  done
}

echo "== fresh Alpine $name"
if [ -n "$lxc" ]; then
  # The settings come from the instructions, so those are tested too.
  grep '^lxc\.' /operations.md | bash /gate/lxc-host.sh /template.tar.xz 6656
  wait_up
  wait_for 60 "the container's network" vm 'ip route | grep -q ^default'
  check "AppArmor confines the container" grep -q enforce "/proc/$(lxc-info -n mvos -pH)/attr/current"
else
  wait_up
  vm 'cloud-init status --wait >/dev/null 2>&1 || true'
fi
vm 'cat /etc/alpine-release; uname -r'
vm 'cat > /root/bundle.tar.gz' < /bundle.tar.gz

echo "== install, following docs/operations.md"
vm 'cd /root && tar -xzf bundle.tar.gz'
if [ -z "$lxc" ]; then
  # Three levels of virtualisation here, two on a real host: guests boot the test
  # kernel instead of the shipped one. Verify the bundle as shipped, then swap.
  vm 'cat > /root/test-vmlinux' < /test-vmlinux
  vm 'cd /root/mvos-*/ && sha256sum -c -s SHA256SUMS && test -s images/vmlinux &&
    cp /root/test-vmlinux images/vmlinux && grep -v "images/vmlinux$" SHA256SUMS > sums &&
    sha256sum ./images/vmlinux >> sums && mv sums SHA256SUMS'
  echo "  note  guests boot the 6.18 test kernel, not the shipped Ubuntu kernel"
fi
check "preflight passes" vm 'cd /root/mvos-* && ./preflight-l1.sh'
vm 'cd /root/mvos-* && ./preflight-l1.sh' || true
# With the PATH of `pct enter`, which leaves out /usr/local.
if vm 'cd /root/mvos-* && PATH=/sbin:/bin:/usr/sbin:/usr/bin ADMIN_CIDR='$admin' ./l1/install.sh'; then pass "install.sh"; else fail "install.sh"; exit 1; fi
# preflight had already loaded the module, with nested KVM on.
[ -n "$lxc" ] || check "nested KVM is off by default" vm 'grep -q "[N0]" /sys/module/kvm_*/parameters/nested'
if vm 'mvos-controller selftest'; then
  pass "selftest with the installed example config"
else
  fail "selftest"; vm 'for f in /var/lib/mvos/logs/*; do echo "-- $f"; grep -a warm-up $f; tail -40 $f; done'; exit 1
fi

echo "== configure a repository"
api /user/repos -d '{"name":"app","auto_init":true,"private":true}' >/dev/null
printf '%s' "$GITEA_TOKEN" | vm 'umask 077; cat > /etc/mvos/gitea-token'
vm "cat > /etc/mvos/mvos.toml" <<EOF
[global]
max_runners = 2
memory_budget_mib = 4096
start_timeout_seconds = 600
registry_mirror = "local"
[storage]
endpoint = "http://10.255.0.1:9000"
sts_access_key_file = "/etc/mvos/sts-access-key"
sts_secret_key_file = "/etc/mvos/sts-secret-key"
[builder]
vcpus = 2
memory_mib = 2048
cache_disk_gib = 8
[[repo]]
name = "ci/app"
provider = "gitea"
api_url = "$GITEA_URL"
token_file = "/etc/mvos/gitea-token"
  [[repo.pool]]
  label = "mvos"
  vcpus = 2
  memory_mib = 2048
  disk_gib = 8
  min_idle = 1
  max = 1
EOF
vm "echo 'add element inet mvos allow4 { $GITEA_IP . 3000 }' > /etc/mvos/nft.d/gitea.nft && rc-service nftables restart"
check "check-config" vm 'mvos-controller check-config'
if vm 'rc-update add mvos-controller default && rc-service mvos-controller start'; then pass "service starts"; else fail "service starts"; diag; exit 1; fi

idle() { api /repos/ci/app/actions/runners | jq -e '[.runners[]? | select(.status != "offline" and .busy == false)] | length == 1'; }
verdicts() { vm 'cat /var/lib/mvos/results.jsonl 2>/dev/null' | jq -s 'map(select(.passed and .artifacts_promoted)) | length'; }
workflow() { # number
  cat > wf.yml <<EOF
on:
  push:
    paths: [.gitea/workflows/w$1.yml] # or each push would run the ones before again
jobs:
  j$1:
    runs-on: mvos
    steps:
      - run: |
          mkdir c && printf 'FROM alpine:3.22\nRUN echo built\n' > c/Dockerfile
          buildctl build --frontend dockerfile.v0 --local context=c --local dockerfile=c \$(mvos-cache-opts app)
          echo ok > "\$MVOS_ARTIFACTS_DIR/out.txt"
EOF
  api "/repos/ci/app/contents/.gitea/workflows/w$1.yml" -d "{\"message\":\"w$1\",\"content\":\"$(base64 -w0 wf.yml)\"}" >/dev/null
}
passed_jobs() { [ "$(verdicts)" = "$1" ]; }

# Generous: some GitHub machines are many times slower at this depth.
wait_for 700 "a warm runner" idle
pass "warm runner registered"
workflow 1
wait_for 900 "the first job to pass the gate" passed_jobs 1
pass "job built an image, passed the gate, artifact promoted"
vm 'ls /sys/fs/cgroup/mvos/ | grep -c "^s[0-9]"; cat /sys/fs/cgroup/mvos/s*/memory.max | head -2'
check "VMs are confined by cgroups" vm 'grep -qv max /sys/fs/cgroup/mvos/s*/memory.max'
check "status shows the controller and the job" vm 'mvos-controller status | grep -q "ci/app mvos  passed"'
vm 'mvos-controller status' || true
check "the image cache service is running" vm 'rc-service mvos-registry status'
check "the build pulled through the image cache" vm 'curl -sf http://10.255.0.1:5000/v2/_catalog | grep -q library/alpine'

echo "== reboot"
baked() { vm 'grep -c "baking snapshot" /var/log/mvos/controller.log'; }
before=$(baked)
vm reboot || true
sleep 10
wait_up
wait_for 90 "services after reboot" vm 'rc-service rustfs status && rc-service mvos-controller status'
pass "services came back on boot"
check "firewall and service address came back" vm 'nft list set inet mvos allow4 | grep -q 3000 && ip addr show mvos0 | grep -q 10.255.0.1'
wait_for 700 "a warm runner after reboot" idle
workflow 2
wait_for 900 "the second job to pass the gate" passed_jobs 2
pass "job passes after a reboot"
# Same machine, same software: what was baked before the reboot is still good.
check "snapshots were reused after the reboot" test "$(baked)" = "$before"

echo "== upgrade: run the installer again over the running system"
[ -n "$lxc" ] && nested= || nested=NESTED=1
if vm 'cd /root/mvos-* && ADMIN_CIDR='$admin' '$nested' ./l1/install.sh'; then pass "install.sh again"; else fail "install.sh again"; fi
check "the controller is running again" vm 'rc-service mvos-controller status'
[ -n "$lxc" ] || check "NESTED=1 turned nested KVM on" vm 'grep -q "[Y1]" /sys/module/kvm_*/parameters/nested'
check "the configuration was kept" vm 'grep -q ci/app /etc/mvos/mvos.toml'
check "the image cache is running after the upgrade" vm 'rc-service mvos-registry status'
wait_for 700 "a warm runner after the upgrade" idle
workflow 3
wait_for 900 "the third job to pass the gate" passed_jobs 3
pass "job passes after an upgrade"
check "a reload finds nothing to do" vm 'mvos-controller reload | grep -qx "nothing has changed"'
before=$(vm 'jq .started /var/lib/mvos/status.json')
check "a restart is accepted" vm 'mvos-controller restart'
wait_for 300 "the controller to start over" vm "[ \$(jq .started /var/lib/mvos/status.json) -gt $before ] && mvos-controller status"
check "the service is still supervised" vm 'rc-service mvos-controller status'
wait_for 300 "a warm runner after the restart" idle
if [ -n "$lxc" ]; then
  echo "== automatic updates: a release that works, then one that does not"
  # Copies of this bundle with other version numbers. Only GitHub and the
  # signature are stand-ins; ci.yml checks a real one in its sign job.
  vm 'cat > /root/releases.sh' <<'EOF'
set -eu
old=$(mvos-controller --version | cut -d' ' -f2)
mkdir -p /srv/www
cat > /usr/local/bin/curl <<'EOS'
#!/bin/sh
for u in "$@"; do :; done
case $u in
  https://api.github.com/repos/conashin/*/releases/latest) exec cat /srv/www/latest ;;
  https://github.com/conashin/*/releases/download/*) ;;
  *) exec /usr/bin/curl "$@" ;;
esac
while [ "$1" != -o ]; do shift; done
exec cp "/srv/www/${u##*/}" "$2"
EOS
printf '#!/bin/sh\n[ "$1" = verify-blob ]\n' > /usr/local/bin/cosign
chmod +x /usr/local/bin/curl /usr/local/bin/cosign
mv /root/bundle.tar.gz "/srv/www/mvos-$old.tar.gz"
touch "/srv/www/mvos-$old.tar.gz.sigstore.json"
cd /root
mv "mvos-$old" bundle
for patch in 8 9; do
  v=${old%.*}.$patch
  [ ${#v} = ${#old} ] || { echo "$v has to be as long as $old" >&2; exit 1; }
  sed "s/$old/$v/g" bundle/bin/mvos-controller > controller
  cp -al bundle "mvos-$v"
  rm "mvos-$v/bin/mvos-controller"
  install controller "mvos-$v/bin/mvos-controller"
  # Without a kernel nothing boots, so its selftest fails.
  [ $patch = 8 ] || { rm "mvos-$v/images/vmlinux"; echo broken > "mvos-$v/images/vmlinux"; }
  (cd "mvos-$v" && awk '{print $2}' SHA256SUMS | xargs sha256sum > sums && mv sums SHA256SUMS)
  tar -cf - "mvos-$v" | gzip -1 > "/srv/www/mvos-$v.tar.gz"
  touch "/srv/www/mvos-$v.tar.gz.sigstore.json"
  rm -rf "mvos-$v"
done
EOF
  vm 'sh /root/releases.sh'
  release() { vm "echo '{\"tag_name\": \"v$1\"}' > /srv/www/latest; rc-service mvos-controller restart"; }
  running() { vm "mvos-controller status | grep -q '^mvos-controller $1: running'"; }
  base=$(vm 'mvos-controller --version' | cut -d' ' -f2)
  good=${base%.*}.8
  bad=${base%.*}.9
  vm 'printf "[update]\ninstall = true\nidle_minutes = 0\n" >> /etc/mvos/mvos.toml'
  release "$good"
  wait_for 900 "the update to $good" running "$good"
  pass "updated to $good by itself"
  wait_for 700 "a warm runner after the update" idle
  workflow 4
  wait_for 900 "the fourth job to pass the gate" passed_jobs 4
  pass "job passes after the update"
  release "$bad"
  wait_for 900 "the failure of $bad" vm "grep '^$bad its selftest failed' /var/lib/mvos/update/failed"
  wait_for 900 "the return to $good" running "$good"
  pass "went back from $bad, which does not work, to $good"
  wait_for 700 "a warm runner after going back" idle
  workflow 5
  wait_for 900 "the fifth job to pass the gate" passed_jobs 5
  pass "job passes after going back"
  wait_for 60 "status to tell about it" vm "mvos-controller status | grep '^update: $bad was tried'"
  vm 'mvos-controller status; ls /var/lib/mvos/update /var/lib/mvos/snapshots; grep Z /var/log/mvos/update.log' || true
fi

# Last: this empties the file that the jobs are counted in.
check "logs are rotated and the services keep running" vm 'logrotate -f /etc/logrotate.conf &&
  ls /var/log/mvos/controller.log-* /var/lib/mvos/results.jsonl-* && rc-service crond status && mvos-controller status'

[ $FAILED = 0 ] && echo "VM INSTALL PASSED" || { diag; echo "VM INSTALL FAILED"; exit 1; }
