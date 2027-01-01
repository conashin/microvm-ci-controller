#!/bin/bash
# Runs inside the stand-in L1 container: configure it like a real host, start
# the services, push workflows to Gitea and assert on what happened.
set -euo pipefail
export PATH=/stage/bin:$PATH
api() { curl -sS --fail-with-body -H "Authorization: token $GITEA_TOKEN" -H 'content-type: application/json' "$GITEA_URL/api/v1$1" "${@:2}"; }
pass() { echo "  PASS  $*"; }
fail() { echo "  FAIL  $*"; FAILED=1; }
check() { local what=$1; shift; if "$@" >/dev/null 2>&1; then pass "$what"; else fail "$what"; fi; }
FAILED=0

# ---- host configuration, as install.sh does on a real L1
mkdir -p /etc/mvos/nft.d /var/log/mvos
ip link add mvos0 type dummy 2>/dev/null && ip link set mvos0 up || true
ip link show mvos0 >/dev/null 2>&1 && dev=mvos0 || dev=lo
ip addr add 10.255.0.1/32 dev $dev
sysctl -qw net.ipv4.ip_forward=1
cat > /etc/mvos/nft-vars.nft <<EOF
define WAN = "eth0"
define SVC = 10.255.0.1
define ADMIN4 = 192.0.2.1
EOF
echo "add element inet mvos allow4 { $GITEA_IP . 3000 }" > /etc/mvos/nft.d/gitea.nft
nft -f /stage/l1/nftables.nft

RUSTFS_SECRET_KEY=$(head -c18 /dev/urandom | od -An -tx1 | tr -d ' \n')
export RUSTFS_ACCESS_KEY=e2eroot RUSTFS_SECRET_KEY
mkdir -p /var/lib/mvos/rustfs
RUSTFS_ADDRESS=10.255.0.1:9000 RUSTFS_CONSOLE_ENABLE=false rustfs /var/lib/mvos/rustfs > /var/log/mvos/rustfs.log 2>&1 &
/stage/l1/setup-storage.sh

# Loading the firewall flushed Docker's resolver rules in this container; a real
# L1 has none. The cache needs DNS to start.
echo 'nameserver 1.1.1.1' > /etc/resolv.conf
# The image cache, with the configuration install.sh ships.
OTEL_TRACES_EXPORTER=none registry serve /stage/l1/registry.yml > /var/log/mvos/registry.log 2>&1 &

# Something on the host that guests must not reach.
(while true; do echo host-secret | nc -l 2222 >/dev/null 2>&1 || sleep 1; done) &

# ---- Gitea repositories
printf '%s' "$GITEA_TOKEN" > /etc/mvos/gitea-token
for r in alpha beta; do
  api /user/repos -d "{\"name\":\"$r\",\"auto_init\":true,\"private\":true}" >/dev/null
done

cat > /etc/mvos/mvos.toml <<EOF
[global]
max_runners = 3
memory_budget_mib = 9216
kernel = "/stage/images/vmlinux"
rootfs = "/stage/images/rootfs.ext4"
firecracker = "/stage/bin/firecracker"
jailer = "/stage/bin/jailer"
gitea_runner = "/stage/bin/gitea-runner"
poll_seconds = 3
scale_down_delay_seconds = 30
registry_mirror = "local"

[storage]
endpoint = "http://10.255.0.1:9000"
sts_access_key_file = "/etc/mvos/sts-access-key"
sts_secret_key_file = "/etc/mvos/sts-secret-key"

[builder]
vcpus = 2
memory_mib = 2048
cache_disk_gib = 8
free_page_reporting = ${FREE_PAGE_REPORTING:-true}

[[repo]]
name = "ci/alpha"
provider = "gitea"
api_url = "$GITEA_URL"
token_file = "/etc/mvos/gitea-token"
env = { REPO_ENV = "alpha-only" }
  [[repo.pool]]
  label = "mvos"
  vcpus = 2
  memory_mib = 2048
  disk_gib = 8
  min_idle = 1
  max = 2
  job_timeout_minutes = 10

[[repo]]
name = "ci/beta"
provider = "gitea"
api_url = "$GITEA_URL"
token_file = "/etc/mvos/gitea-token"
  [[repo.pool]]
  label = "beta-small"
  vcpus = 1
  memory_mib = 1024
  disk_gib = 4
  max = 1
  job_timeout_minutes = 1
  [[repo.pool]]
  label = "beta-kvm"
  vcpus = 1
  memory_mib = 1024
  disk_gib = 4
  max = 1
  nested_virtualization = true
EOF

t0=$(date +%s)
RUST_LOG=info mvos-controller --config /etc/mvos/mvos.toml run > /var/log/mvos/controller.log 2>&1 &
CTL=$!
diag() {
  echo "---- controller log"; tail -n 40 /var/log/mvos/controller.log
  tail -n 40 /var/log/mvos/controller-2.log 2>/dev/null || true
  for f in /var/lib/mvos/logs/*; do echo "---- $f"; tail -15 "$f"; done
}
trap '[ $? = 0 ] && [ $FAILED = 0 ] || diag' EXIT
wait_for() { # seconds, description, command...
  local limit=$1 what=$2; shift 2
  local end=$(($(date +%s) + limit))
  until "$@" >/dev/null 2>&1; do
    kill -0 $CTL 2>/dev/null || { fail "controller died while waiting for $what"; diag; exit 1; }
    [ "$(date +%s)" -lt $end ] || { fail "timed out waiting for $what"; diag; exit 1; }
    sleep 1
  done
}
runners() { api "/repos/ci/$1/actions/runners" | jq -r "[.runners[]? | select(.status != \"offline\")] | length"; }

echo "== warm pool"
wait_for 300 "a warm alpha runner" sh -c "curl -sf -H 'Authorization: token $GITEA_TOKEN' $GITEA_URL/api/v1/repos/ci/alpha/actions/runners | jq -e '[.runners[]? | select(.status != \"offline\")] | length == 1'"
pass "alpha has its warm runner after $(($(date +%s) - t0))s (includes baking snapshots)"
check "beta has no warm runner (min_idle = 0)" test "$(runners beta)" = 0
ls /var/lib/mvos/snapshots

push() { # repo, path, content-file
  api "/repos/ci/$1/contents/$2" -d "{\"message\":\"e2e\",\"content\":\"$(base64 -w0 < "$3")\"}" >/dev/null
}
conclusion() { api "/repos/ci/$1/actions/jobs?limit=50" | jq -r ".jobs[] | select(.name == \"$2\") | .conclusion // empty" | head -1; }
done_job() { [ -n "$(conclusion "$1" "$2")" ]; }
job_log() {
  local id; id=$(api "/repos/ci/$1/actions/jobs?limit=50" | jq -r ".jobs[] | select(.name == \"$2\") | .id" | head -1)
  api "/repos/ci/$1/actions/jobs/$id/logs"
}

# log file, vcpus, memory_mib, disk_gib: the job's VM has the size its pool asks for.
spec_ok() {
  local cpus mem disk
  read -r cpus mem disk < <(grep -oE '@SPEC [0-9]+ [0-9]+ [0-9]+@' "$1" | head -1 | tr -d '@' | cut -d' ' -f2-)
  echo "guest has $cpus vCPU, $mem MiB, $disk MiB disk"
  [ "$cpus" = "$2" ] && [ "$mem" -gt $(($3 * 85 / 100)) ] && [ "$mem" -le "$3" ] &&
    [ "$disk" -gt $(($4 * 1024 * 85 / 100)) ] && [ "$disk" -le $(($4 * 1024)) ]
}

echo "== beta: scale from zero, build an image in its own builder VM"
cat > /tmp/beta.yml <<'EOF'
on: [push]
jobs:
  build:
    runs-on: beta-small
    steps:
      - run: |
          printf '@SPEC %s %s %s@\n' "$(nproc)" "$(awk '/MemTotal/{print int($2/1024)}' /proc/meminfo)" "$(df -BM --output=size / | tail -1 | tr -dc 0-9)"
      - run: |
          mkdir c && printf 'FROM alpine:3.22\nRUN echo built-inside-$((40+2))\n' > c/Dockerfile
          buildctl build --frontend dockerfile.v0 --local context=c --local dockerfile=c --progress=plain $(mvos-cache-opts demo)
      - run: printf '@REPO_ENV=%s@\n' "${REPO_ENV:-unset}"
      - run: |
          ! grep -qwE 'vmx|svm' /proc/cpuinfo && ! sudo modprobe kvm_intel && ! sudo modprobe kvm_amd && test ! -e /dev/kvm && printf '@%s@\n' no-kvm
      - run: |
          mkdir m && printf 'FROM alpine:3.22\nRUN --mount=type=tmpfs,target=/t dd if=/dev/zero of=/t/fill bs=1M count=768\n' > m/Dockerfile
          buildctl build --frontend dockerfile.v0 --local context=m --local dockerfile=m
EOF
push beta .gitea/workflows/ci.yml /tmp/beta.yml
wait_for 300 "beta build" done_job beta build
check "beta build succeeded" test "$(conclusion beta build)" = success
job_log beta build > /tmp/beta.log || true
check "image was built by the builder VM" grep -q 'built-inside-42' /tmp/beta.log
check "beta's VM is 1 vCPU / 1 GiB / 4 GiB" spec_ok /tmp/beta.log 1 1024 4
check "a pool gets no virtualisation it did not ask for" grep -q '@no-kvm@' /tmp/beta.log
check "beta does not see alpha's environment" grep -q '@REPO_ENV=unset@' /tmp/beta.log

echo "== builder hands freed memory back to the host"
# Beta's builder (slot 1) is still up, and its last build filled and freed 768 MiB.
pid=$(ip netns pids mv1 | head -1)
mib() { awk -v k="$1:" '$1 == k {print int($2 / 1024)}' "/proc/$pid/status"; }
# Peak minus what it holds now, in RAM or swap.
returned() { echo $(($(mib VmHWM) - $(mib VmRSS) - $(mib VmSwap))); }
for _ in $(seq 30); do [ "$(returned)" -ge 512 ] && break; sleep 1; done
echo "  builder VMM: peak $(mib VmHWM) MiB, now $(mib VmRSS) MiB, swapped $(mib VmSwap) MiB"
check "at least 512 MiB of the peak was returned (got $(returned) MiB)" test "$(returned)" -ge 512

echo "== alpha: fresh VM per job, isolation, artifacts, cache"
cat > /tmp/alpha.yml <<'EOF'
on: [push]
jobs:
  first:
    runs-on: mvos
    steps:
      - run: |
          printf '@SPEC %s %s %s@\n' "$(nproc)" "$(awk '/MemTotal/{print int($2/1024)}' /proc/meminfo)" "$(df -BM --output=size / | tail -1 | tr -dc 0-9)"
      - run: test ! -e /var/tmp/marker && sudo touch /var/tmp/marker
      - run: |
          for t in git git-lfs node npm gh cmake pkg-config pip3 zstd rsync gpg wget zip unzip jq gcc make docker; do
            command -v $t >/dev/null || { echo "missing $t"; exit 1; }
          done
          node -v | grep -q '^v26' && printf '@%s@\n' tools-ok
      - run: |
          printf 'FROM alpine:3.22\nRUN echo built-by-docker > /stamp\n' | docker build -t local/t -
          docker run --rm local/t cat /stamp | grep -q built-by-docker && printf '@%s@\n' docker-build-ok
          # A refusal is an answer too: GitHub limits requests by address, and hosted machines share theirs.
          out=$(docker run --rm alpine:3.22 wget -qO /dev/null https://api.github.com 2>&1) || grep 'returned error: HTTP/' <<<"$out" && printf '@%s@\n' container-net-ok || echo "$out"
          printf 'services:\n  web:\n    image: alpine:3.22\n    command: sh -c "echo hello-from-web | nc -l -p 80"\n  client:\n    image: alpine:3.22\n    depends_on: [web]\n    command: sh -c "sleep 2; nc web 80 </dev/null"\n' > compose.yaml
          docker compose up --exit-code-from client > up.log 2>&1 || { cat up.log; exit 1; }
          grep -q 'client.*hello-from-web' up.log && printf '@%s@\n' compose-ok
      - run: |
          printf '@REPO_ENV=%s@\n' "$REPO_ENV"
          test "$(( $(date +%s) - $(curl -sI http://1.1.1.1 | sed -n 's/^[Dd]ate: //p' | date -f - +%s) ))" -lt 120 && printf '@%s@\n' clock-ok
          echo artifact-from-alpha > "$MVOS_ARTIFACTS_DIR/out.txt"
      - run: |
          open() { timeout 4 bash -c "exec 3<>/dev/tcp/$1/$2" 2>/dev/null; }
          m() { printf '@%s@\n' "$*"; }
          expect_open()   { open "$1" "$2" && m ok open "$3"    || { m BAD closed "$3"; bad=1; }; }
          expect_closed() { open "$1" "$2" && { m BAD open "$3"; bad=1; } || m ok closed "$3"; }
          bad=0
          buildctl debug workers >/dev/null    # the builder VM starts with the job
          expect_open   10.255.0.1 9000 storage
          expect_open   10.200.0.2 1234 own-builder
          expect_closed 10.200.0.6 1234 other-repos-builder
          expect_closed 10.255.0.1 2222 host-service
          expect_closed @WANIP@ 2222 host-lan-address
          expect_closed @GITEA@ 22 gitea-other-port
          expect_open   1.1.1.1 443 internet
          exit $bad
      - run: |
          mkdir c && printf 'FROM alpine:3.22\nRUN echo alpha-layer && date +%%N > /stamp\n' > c/Dockerfile
          buildctl build --frontend dockerfile.v0 --local context=c --local dockerfile=c --progress=plain $(mvos-cache-opts demo)
          mvos-s3 object list "cache/{bucket}/" >/dev/null && printf '@%s@\n' own-bucket-ok
          if out=$(mvos-s3 object list cache/@BETABUCKET@/ 2>&1); then echo "$out"; exit 1; fi
          echo "$out"
          grep -qiE 'denied|forbidden|403' <<<"$out" && printf '@%s@\n' other-bucket-denied
          echo x > f
          put() { mvos-s3 object copy ./f "cache/{bucket}/$1/f" 2>&1; }
          put deps/e2e && printf '@%s@\n' deps-writable
          for p in artifacts/x gate staging/other-runner; do
            if out=$(put $p); then echo "$p is writable"; exit 1; fi
            grep -qiE 'denied|forbidden|403' <<<"$out" || { echo "$out"; exit 1; }
          done
          printf '@%s@\n' results-write-protected
  second:
    needs: first
    runs-on: mvos
    steps:
      - run: test ! -e /var/tmp/marker
      - run: |
          mkdir c && printf 'FROM alpine:3.22\nRUN echo alpha-layer && date +%%N > /stamp\n' > c/Dockerfile
          buildctl build --frontend dockerfile.v0 --local context=c --local dockerfile=c --progress=plain $(mvos-cache-opts demo)
  failing:
    runs-on: mvos
    steps:
      - run: echo should-not-be-promoted > "$MVOS_ARTIFACTS_DIR/bad.txt"
      - run: exit 7
EOF
betabucket=$(rc bucket list mvos | grep -oE 'repo-ci-beta-[0-9a-f]{8}' | head -1)
check "beta has a bucket" test -n "$betabucket"
sed -i "s/@WANIP@/$(ip -4 -o addr show eth0 | awk '{print $4}' | cut -d/ -f1)/; s/@GITEA@/$GITEA_IP/; s/@BETABUCKET@/$betabucket/" /tmp/alpha.yml
push alpha .gitea/workflows/ci.yml /tmp/alpha.yml
for j in first second failing; do wait_for 420 "alpha $j" done_job alpha $j; done
check "first job succeeded" test "$(conclusion alpha first)" = success
check "second job succeeded in a clean VM" test "$(conclusion alpha second)" = success
check "failing job failed" test "$(conclusion alpha failing)" = failure
job_log alpha first > /tmp/first.log || true
job_log alpha second > /tmp/second.log || true
check "alpha's VM is 2 vCPU / 2 GiB / 8 GiB" spec_ok /tmp/first.log 2 2048 8
for want in REPO_ENV=alpha-only clock-ok 'ok open storage' 'ok open own-builder' 'ok closed other-repos-builder' \
  'ok closed host-service' 'ok closed host-lan-address' 'ok closed gitea-other-port' \
  'ok open internet' own-bucket-ok other-bucket-denied deps-writable results-write-protected \
  tools-ok docker-build-ok container-net-ok compose-ok; do
  check "job saw: $want" grep -qF "@$want@" /tmp/first.log
done
# "closed" only means something if the thing was listening.
check "the other repo's builder was running" sh -c 'grep -q "running server on" /var/lib/mvos/logs/s1.log && ip netns pids mv1 | grep -q .'
check "the host service was listening" nc -z -w3 10.255.0.1 2222
check "Gitea's other port was listening" nc -z -w3 "$GITEA_IP" 22
check "second VM reused the layer cache" grep -q CACHED /tmp/second.log

echo "== local image cache"
# pattern: the repository path and the client, on one access log line
pulled_by() { grep -qE "/v2/library/alpine/.*$1/" /var/log/mvos/registry.log; }
check "a job's docker pulled through the local mirror" pulled_by docker
check "the builder pulled through the local mirror" pulled_by buildkit
[ $FAILED = 0 ] || { echo "---- registry log"; grep -a . /var/log/mvos/registry.log | tail -n 15 | cut -c1-400; pgrep -a registry || echo "the registry is not running"; }

echo "== CI gate"
alphabucket=$(rc bucket list mvos | grep -oE 'repo-ci-alpha-[0-9a-f]{8}' | head -1)
wait_for 90 "gate verdicts" sh -c "test \$(grep -c 'ci/alpha' /var/lib/mvos/results.jsonl) -ge 3"
rc object list --recursive "mvos/$alphabucket/" > /tmp/objects
check "passing job's artifact was promoted" grep -q 'artifacts/mvos-.*/out.txt' /tmp/objects
check "failing job's artifact was not promoted" sh -c '! grep -q "artifacts/.*bad.txt" /tmp/objects'
check "no staged files left behind" sh -c '! grep -q "staging/" /tmp/objects'
check "verdicts: 2 passed, 1 failed" test "$(jq -s '[.[] | select(.repo=="ci/alpha")] | [(map(select(.passed)) | length), (map(select(.passed | not)) | length)]' -c /var/lib/mvos/results.jsonl)" = "[2,1]"

echo "== nested virtualisation: a job boots Linux in a VM of its own"
# Only for its own push: run again by a later one, it would count as a second
# runner of this repository there.
# Quiet, as every character of the console passes through all the layers: with
# all its messages this took over 4 minutes on an EPYC 7763. QEMU does not start without KVM.
cat > /tmp/kvm.yml <<'EOF'
on:
  push:
    paths: [.gitea/workflows/kvm.yml]
jobs:
  vm:
    runs-on: beta-kvm
    steps:
      - run: /usr/local/lib/mvos/kvm-check
      - run: |
          printf 'FROM alpine:3.24\nRUN apk add --no-cache qemu-system-x86_64 linux-virt\n' | docker build -q -t qemu -
          docker run --rm --device /dev/kvm qemu timeout 240 qemu-system-x86_64 -accel kvm -cpu host -m 256 -nographic -no-reboot \
            -kernel /boot/vmlinuz-virt -append 'console=ttyS0 panic=-1 quiet' < /dev/null | tee boot.log
          grep -q 'Unable to mount root fs' boot.log && printf '@%s@\n' linux-booted
EOF
push beta .gitea/workflows/kvm.yml /tmp/kvm.yml
wait_for 600 "the job with a VM" done_job beta vm
job_log beta vm > /tmp/kvm.log || true
if [ "$(conclusion beta vm)" = success ] && grep -q '@linux-booted@' /tmp/kvm.log; then pass "Linux booted in a VM inside the job"
else fail "Linux booted in a VM inside the job"; tail -40 /tmp/kvm.log; fi

echo "== max runners"
cat > /tmp/two.yml <<'EOF'
on: [push]
jobs:
  one:
    runs-on: beta-small
    steps:
      - run: sleep 20
  two:
    runs-on: beta-small
    steps:
      - run: sleep 20
EOF
push beta .gitea/workflows/two.yml /tmp/two.yml
peak=0
end=$(($(date +%s) + 240))
until done_job beta one && done_job beta two; do
  [ "$(date +%s)" -lt $end ] || { fail "two queued beta jobs did not finish"; break; }
  n=$(runners beta)
  [ "$n" -le "$peak" ] || peak=$n
  sleep 2
done
check "both queued jobs ran" sh -c "test '$(conclusion beta one)$(conclusion beta two)' = successsuccess"
check "the pool never had more than max = 1 runner (saw $peak)" test "$peak" = 1

echo "== job timeout"
cat > /tmp/slow.yml <<'EOF'
on: [push]
jobs:
  slow:
    runs-on: beta-small
    steps:
      - run: sleep 600
EOF
push beta .gitea/workflows/slow.yml /tmp/slow.yml
wait_for 240 "timeout verdict" grep -q '"timed_out":true' /var/lib/mvos/results.jsonl
pass "job over its limit was killed and recorded as failed"

echo "== recycling"
wait_for 120 "the warm runner to return" sh -c "curl -sf -H 'Authorization: token $GITEA_TOKEN' $GITEA_URL/api/v1/repos/ci/alpha/actions/runners | jq -e '[.runners[]? | select(.status != \"offline\" and .busy == false)] | length == 1'"
pass "a fresh idle runner is waiting again"

echo "== reload: a new repository, then another setting for it while its job runs"
api /user/repos -d '{"name":"gamma","auto_init":true,"private":true}' >/dev/null
mvos() { mvos-controller --config /etc/mvos/mvos.toml "$@"; }
names() { api "/repos/ci/$1/actions/runners" | jq -r '.runners[]?.name' | sort | xargs; }
started() { jq .started /var/lib/mvos/status.json; }
# Each push to beta has run all its workflows again. With such a job, three builders
# and gamma's job, the memory budget would leave no room for alpha's idle runner.
cat > /tmp/settled.jq <<'EOF'
def pools(repo): .repos[] | select(.name == repo).pools;
(pools("ci/beta") | all(.queued == 0 and .runners == [])) and (pools("ci/alpha") | any(.[].runners[]; .phase == "idle"))
EOF
wait_for 240 "beta to be done and alpha's runner to wait" jq -e -f /tmp/settled.jq /var/lib/mvos/status.json
alpha_runner=$(names alpha)
# No pool has had a VM of this size: its snapshot is made meanwhile.
cat >> /etc/mvos/mvos.toml <<EOF

[[repo]]
name = "ci/gamma"
provider = "gitea"
api_url = "$GITEA_URL"
token_file = "/etc/mvos/gitea-token"
env = { STAGE = "one" }
  [[repo.pool]]
  label = "gamma"
  vcpus = 1
  memory_mib = 1024
  disk_gib = 5
  max = 2
EOF
snapshots=$(ls /var/lib/mvos/snapshots | wc -l)
mvos reload > /tmp/reload 2>&1 && ok=1 || ok=0
cat /tmp/reload
check "the new repository is taken in" sh -c "[ $ok = 1 ] && grep -qx 'added ci/gamma' /tmp/reload"
check "with a snapshot of its own" test "$(ls /var/lib/mvos/snapshots | wc -l)" = $((snapshots + 1))
# Both only for their own push. The first ends when told to.
cat > /tmp/long.yml <<'EOF'
on:
  push:
    paths: [.gitea/workflows/long.yml]
jobs:
  long:
    runs-on: gamma
    steps:
      - run: |
          for i in $(seq 600); do
            curl -sf -o /dev/null -H "Authorization: token ${{ github.token }}" "$GITHUB_SERVER_URL/api/v1/repos/ci/gamma/contents/go" && break
            sleep 1
          done
          printf '@STAGE=%s@\n' "$STAGE"
EOF
push gamma .gitea/workflows/long.yml /tmp/long.yml
wait_for 180 "the long job to run" sh -c "jq -e '.repos[] | select(.name == \"ci/gamma\").pools[].runners[] | select(.phase == \"busy\")' /var/lib/mvos/status.json"
long_runner=$(names gamma)
sed -i 's/STAGE = "one"/STAGE = "two"/' /etc/mvos/mvos.toml
check "a changed setting is taken in while a job runs" sh -c "mvos-controller --config /etc/mvos/mvos.toml reload | grep -qx 'changed ci/gamma'"
mvos status || true
check "its job goes on" sh -c "mvos-controller --config /etc/mvos/mvos.toml status | grep -q 'gamma: 1 left from before the reload' && [ '$(names gamma)' = '$long_runner' ]"
check "the other repository kept its runner" test "$(names alpha)" = "$alpha_runner"

echo "== restart: for a remote mirror, on a private address, once the job has ended"
sed -i "s|^registry_mirror = .*|registry_mirror = \"http://$MIRROR_IP:5000\"|" /etc/mvos/mvos.toml
check "a reload refuses what it cannot change" sh -c '! mvos-controller --config /etc/mvos/mvos.toml reload'
# With it, VMs are placed on NUMA nodes. This machine has one, so show it two.
sed -i 's/^\[global\]$/&\nnuma = "auto"/' /etc/mvos/mvos.toml
half=$(($(nproc) / 2))
for node in 0 1; do
  mkdir -p /tmp/nodes/node$node
  printf 'Node %s MemTotal: 33554432 kB\nNode %s MemFree: 33554432 kB\n' $node $node > /tmp/nodes/node$node/meminfo
done
echo "0-$((half - 1))" > /tmp/nodes/node0/cpulist
echo "$half-$((half * 2 - 1))" > /tmp/nodes/node1/cpulist
mount --bind /tmp/nodes /sys/devices/system/node
# A node whose memory this container may not use does not count.
echo 0-1 > /tmp/mems
mount --bind /tmp/mems /sys/fs/cgroup/cpuset.mems.effective
before=$(started)
mvos restart | tee /tmp/restart
check "the restart waits for the job" grep -q 'waiting for [1-9]' /tmp/restart
# Two images nothing else here uses, one for each kind of client.
cat > /tmp/gamma.yml <<'EOF'
on:
  push:
    paths: [.gitea/workflows/ci.yml]
jobs:
  pull:
    runs-on: gamma
    steps:
      - run: docker pull busybox:1.37
      - run: mkdir c && printf 'FROM hello-world\n' > c/Dockerfile && buildctl build --frontend dockerfile.v0 --local context=c --local dockerfile=c
      - run: printf '@STAGE=%s@\n' "$STAGE"
EOF
push gamma .gitea/workflows/ci.yml /tmp/gamma.yml
sleep 15
check "no other job is started meanwhile" test "$(names gamma)" = "$long_runner"
check "nor is it cut short" test "$(started)" = "$before"
push gamma go /dev/null
restarted() { [ "$(started)" -gt "$before" ] && mvos status; }
wait_for 300 "the restart" restarted
pass "the same process has started over"
check "the job it waited for succeeded, with the setting it began with" \
  sh -c "[ '$(conclusion gamma long)' = success ] && echo '$(job_log gamma long | grep -o '@STAGE=[a-z]*@' | xargs)' | grep -q '@STAGE=one@'"
wait_for 300 "gamma pull" done_job gamma pull
cat /sys/fs/cgroup/mvos/s*/cpuset.cpus | sort -u > /tmp/places || true
cat /tmp/nodes/node*/cpulist > /tmp/halves
mvos status | grep -E 'numa|node' || true
check "the VMs are on the processors of both nodes, each on those of one" cmp /tmp/places /tmp/halves
# It is written down a moment after the platform knows that the job has ended.
wait_for 60 "the result" jq -se 'map(select(.repo == "ci/gamma")) | last.node | type == "number"' /var/lib/mvos/results.jsonl
pass "the result names the node"
check "the platform says since when a job waits" sh -c "curl -sf -H 'Authorization: token $GITEA_TOKEN' $GITEA_URL/api/v1/repos/ci/gamma/actions/jobs | jq -e '.jobs | length > 0 and all(.created_at | type == \"string\" and (startswith(\"0001\") | not))'"
check "the job using the remote mirror succeeded" test "$(conclusion gamma pull)" = success
check "with the new setting" sh -c "echo '$(job_log gamma pull | grep -o '@STAGE=[a-z]*@' | xargs)' | grep -q '@STAGE=two@'"
curl -sf "http://$MIRROR_IP:5000/v2/_catalog" > /tmp/catalog || true
check "docker pulled through the remote mirror" grep -q '"library/busybox"' /tmp/catalog
check "the builder pulled through the remote mirror" grep -q '"library/hello-world"' /tmp/catalog

echo "== a registration left by a vanished VM is removed"
ghost=$(api /repos/ci/alpha/actions/runners | jq -r '.runners[0].name'); ghost=${ghost%-*-*}-99-dead00
regtoken=$(api /repos/ci/alpha/actions/runners/registration-token -X POST | jq -r .token)
mkdir /tmp/ghost && (cd /tmp/ghost && gitea-runner register --no-interactive --ephemeral --instance "$GITEA_URL" \
  --token "$regtoken" --name "$ghost" --labels mvos:host >/dev/null 2>&1)
listed() { api /repos/ci/alpha/actions/runners | jq -e --arg n "$ghost" 'any(.runners[]?; .name == $n)'; }
check "the leftover was registered" test -f /tmp/ghost/.runner
for _ in $(seq 30); do listed >/dev/null || break; sleep 1; done
check "the controller removed it" sh -c '! curl -sf -H "Authorization: token $GITEA_TOKEN" "$GITEA_URL/api/v1/repos/ci/alpha/actions/runners" | grep -q -- -99-dead00'
check "and said so" grep -q 'removed its leftover registration' /var/log/mvos/controller.log

echo "== the network fails"
mine() { api /repos/ci/alpha/actions/runners | jq -r '.runners[]?.name' | sort | xargs; }
waiting() { api /repos/ci/alpha/actions/runners | jq -e '[.runners[]? | select(.status != "offline" and .busy == false)] | length == 1'; }
wait_for 120 "a warm runner before that" waiting
before=$(mine)
# For the controller, which is killed meanwhile. What it left is unknown to the new one.
nft add chain inet mvos test '{ type filter hook output priority 0; }'
nft add rule inet mvos test ip daddr "$GITEA_IP" tcp dport 3000 reject with tcp reset
kill -KILL $CTL; wait $CTL || true
RUST_LOG=info mvos-controller --config /etc/mvos/mvos.toml run > /var/log/mvos/controller-2.log 2>&1 &
CTL=$!
wait_for 120 "the controller to notice" grep -q 'WARN.*listing runners' /var/log/mvos/controller-2.log
nft delete chain inet mvos test
none_of() { for r in $1; do case " $(mine) " in *" $r "*) return 1 ;; esac; done; }
wait_for 240 "the old registrations to go" none_of "$before"
pass "registrations from before the outage are removed after it"
wait_for 120 "a warm runner after the outage" waiting
# For the runners only.
lost=$(mine)
nft insert rule inet mvos forward iifname "fc*" ip daddr "$GITEA_IP" drop
wait_for 480 "the runner to be given up" grep -q 'offline for too long' /var/log/mvos/controller-2.log
nft -a list chain inet mvos forward | sed -n "s/.*$GITEA_IP drop # handle //p" | xargs nft delete rule inet mvos forward handle
wait_for 240 "another runner in its place" waiting
check "a runner that stays offline is replaced" none_of "$lost"
cat /var/log/mvos/controller-2.log >> /var/log/mvos/controller.log

echo "== status"
mvos-controller --config /etc/mvos/mvos.toml status || true
check "status reports the running controller and its runners" sh -c 'mvos-controller --config /etc/mvos/mvos.toml status | grep -q "mvos: [12] of max 2, min_idle 1"'
check "status lists the last results" sh -c 'mvos-controller --config /etc/mvos/mvos.toml status | grep -A9 "^last results" | grep -q "ci/"'
check "VMs are confined although this host is a container" grep -qv max /sys/fs/cgroup/mvos/s*/memory.max

echo "== shutdown leaves nothing behind"
kill -TERM $CTL; wait $CTL || true
check "status fails once the controller is gone" sh -c '! mvos-controller --config /etc/mvos/mvos.toml status'
check "no namespaces" test -z "$(ip netns list)"
check "no firecracker processes" sh -c '! pgrep -x firecracker'
for p in $(pgrep -x firecracker || true); do echo "  $p: $(grep -E '^(State|PPid)' /proc/$p/status | xargs)"; done
check "no jails" sh -c '! ls /var/lib/mvos/jail/firecracker/* 2>/dev/null | grep -q .'
check "no runners registered" test "$(api /repos/ci/alpha/actions/runners | jq '.runners | length')" = 0
check "firewall sets are empty" sh -c '! nft list set inet mvos guest | grep -q elements'

[ $FAILED = 0 ] && echo "E2E PASSED" || { echo "E2E FAILED"; exit 1; }
