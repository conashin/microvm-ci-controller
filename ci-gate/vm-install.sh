#!/bin/sh
# Tier 3: install the real bundle on a real Alpine VM, the way the docs say,
# run a job on it, reboot it and run another. Needs /dev/kvm with nesting.
#   [IMAGE=/path/to/alpine.qcow2] ci-gate/vm-install.sh dist/mvos-<version>.tar.gz
# With LXC=/path/to/template.tar.xz the bundle goes into a privileged Alpine
# container instead, as on Proxmox VE. That needs AppArmor but no nesting.
set -eu
cd "$(dirname "$0")/.."
bundle=$(realpath "${1:?usage: ci-gate/vm-install.sh BUNDLE}")
net=mvos-vmtest
gitea=mvos-vmtest-gitea
vm=mvos-vmtest-host
gitea_ip=172.30.98.10

cleanup() {
  [ "${KEEP:-0}" = 1 ] && { echo "containers kept: $gitea $vm"; return; }
  docker rm -fv $vm $gitea >/dev/null 2>&1 || true
  docker network rm $net >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM
if [ -n "${LXC:-}" ]; then
  docker build -q -t mvos-lxctest -f ci-gate/lxc.Dockerfile ci-gate >/dev/null
else
  docker build -q -t mvos-vmtest -f ci-gate/vm.Dockerfile ci-gate >/dev/null
fi
docker rm -fv $vm $gitea >/dev/null 2>&1 || true
docker network inspect $net >/dev/null 2>&1 || docker network create --subnet 172.30.98.0/24 $net >/dev/null

docker run -d --name $gitea --network $net --ip $gitea_ip \
  -e GITEA__security__INSTALL_LOCK=true -e GITEA__database__DB_TYPE=sqlite3 \
  -e GITEA__server__ROOT_URL=http://$gitea_ip:3000/ -e GITEA__actions__ENABLED=true \
  gitea/gitea:28.5.0 >/dev/null
i=0
until docker exec $gitea curl -sf http://localhost:3000/api/healthz >/dev/null 2>&1; do
  i=$((i + 1)); [ $i -lt 90 ] || { docker logs $gitea | tail -20; exit 1; }
  sleep 1
done
docker exec -u git $gitea gitea admin user create --username ci --password "e2e-$(head -c12 /dev/urandom | od -An -tx1 | tr -d ' \n')" \
  --email ci@example.invalid --admin --must-change-password=false >/dev/null
token=$(docker exec -u git $gitea gitea admin user generate-access-token --username ci --scopes all --raw)

if [ -n "${LXC:-}" ]; then
  ./deploy/fetch.sh lxc-template
else
  # shellcheck disable=SC2046 # one name each
  ./deploy/fetch.sh vmlinux-test $(awk '/^alpine-cloud/{print $1}' versions.lock)
fi
kernel=$PWD/.cache/dl/$(awk '$1 == "vmlinux-test" {n = split($4, p, "/"); print p[n]}' versions.lock)

if [ -n "${LXC:-}" ]; then
  # On a volume: PVE does not keep containers on an overlay file system either.
  set -- --privileged -v /var/lib/lxc -v "$LXC":/template.tar.xz:ro -v "$PWD/docs/operations.md":/operations.md:ro
  run=mvos-lxctest
else
  set -- --device /dev/kvm -v "$kernel":/test-vmlinux:ro -v "${IMAGE:-$PWD/.cache/dl/$(awk '$1 == "alpine-cloud" {n = split($4, p, "/"); print p[n]}' versions.lock)}":/base.qcow2:ro
  run=mvos-vmtest
fi
docker run --rm --name $vm --network $net "$@" -v "$bundle":/bundle.tar.gz:ro -v "$PWD/ci-gate":/gate:ro \
  -e GITEA_URL=http://$gitea_ip:3000 -e GITEA_IP=$gitea_ip -e GITEA_TOKEN="$token" \
  $run bash /gate/vm-install-inner.sh
