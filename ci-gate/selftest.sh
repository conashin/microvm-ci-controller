#!/bin/sh
# Tier 2: `mvos-controller selftest` (bake + repeated restore) in a container.
set -eu
cd "$(dirname "$0")/.."
./deploy/stage.sh .cache/stage
docker build -q -t mvos-e2e-l1 -f ci-gate/l1.Dockerfile ci-gate >/dev/null
log=$(mktemp)
trap 'rm -f "$log"' EXIT
status=0
docker run --rm --privileged --device /dev/kvm \
  -v "$PWD/.cache/stage":/stage:ro -v "$PWD/ci-gate":/gate:ro mvos-e2e-l1 /gate/selftest-l1.sh > "$log" 2>&1 || status=$?
cat "$log"
[ $status = 0 ] || exit $status
grep -q 'note: firewall features ok' "$log" || { echo "  FAIL the shipped kernel's firewall features were not checked"; exit 1; }
grep -q 'note: nested virtualisation ok' "$log" || { echo "  FAIL no VM ran inside a guest"; exit 1; }
