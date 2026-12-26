#!/bin/sh
# Tier 2: the whole system against a real Gitea, inside throwaway containers.
# Needs Docker and /dev/kvm. Nothing on the host network is changed.
#   ci-gate/e2e.sh            run and clean up
#   KEEP=1 ci-gate/e2e.sh     leave the containers for inspection
set -eu
cd "$(dirname "$0")/.."
net=mvos-e2e
gitea=mvos-e2e-gitea
l1=mvos-e2e-l1
gitea_ip=172.30.99.10
# Stands in for an operator's own mirror elsewhere on their network.
mirror=mvos-e2e-mirror
mirror_ip=172.30.99.20

cleanup() {
  [ "${KEEP:-0}" = 1 ] && { echo "containers kept: $gitea $l1"; return; }
  docker rm -f $l1 $gitea $mirror >/dev/null 2>&1 || true
  docker network rm $net >/dev/null 2>&1 || true
  docker volume rm mvos-e2e-state >/dev/null 2>&1 || true
}
trap cleanup EXIT INT TERM

for f in dist/rootfs.ext4 .cache/target/x86_64-unknown-linux-musl/release/mvos-controller; do
  [ -f "$f" ] || { echo "missing $f (build it first, see ci-gate/gate.sh)" >&2; exit 1; }
done
./deploy/stage.sh .cache/stage
docker build -q -t mvos-e2e-l1 -f ci-gate/l1.Dockerfile ci-gate >/dev/null

docker rm -f $l1 $gitea $mirror >/dev/null 2>&1 || true
docker volume rm mvos-e2e-state >/dev/null 2>&1 || true
docker network inspect $net >/dev/null 2>&1 || docker network create --subnet 172.30.99.0/24 $net >/dev/null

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

docker run -d --name $mirror --network $net --ip $mirror_ip \
  -e REGISTRY_PROXY_REMOTEURL=https://registry-1.docker.io -e OTEL_TRACES_EXPORTER=none registry:3.1.5 >/dev/null

docker run -d --name $l1 --network $net --privileged --device /dev/kvm \
  -v "$PWD/.cache/stage":/stage:ro -v "$PWD/ci-gate":/gate:ro -v mvos-e2e-state:/var/lib/mvos \
  -e GITEA_URL=http://$gitea_ip:3000 -e GITEA_IP=$gitea_ip -e GITEA_TOKEN="$token" \
  -e MIRROR_IP=$mirror_ip -e FREE_PAGE_REPORTING="${FREE_PAGE_REPORTING:-true}" \
  mvos-e2e-l1 sleep infinity >/dev/null

docker exec $l1 /gate/e2e-l1.sh
