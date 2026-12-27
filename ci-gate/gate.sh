#!/bin/sh
# The build-time CI gate. A deploy bundle is produced only if every tier passes.
#   ci-gate/gate.sh          tier 1 (no KVM), tier 2 (KVM), package, tier 3 (nested KVM)
#   ci-gate/gate.sh tier1    static checks only
set -eu
cd "$(dirname "$0")/.."
target=x86_64-unknown-linux-musl
step() { printf '\n== %s\n' "$*"; }

tier1() {
  step "shellcheck"
  docker run --rm -v "$PWD":/src -w /src koalaman/shellcheck:stable -S warning \
    ci-gate/*.sh deploy/*.sh l1/*.sh guest/build-rootfs.sh guest/init guest/agent \
    guest/job-started.sh guest/buildctl guest/mvos-s3 guest/mvos-cache-opts

  step "rustfmt, clippy, unit tests"
  ./deploy/cargo.sh fmt --check
  ./deploy/cargo.sh clippy --quiet --all-targets -- -D warnings
  ./deploy/cargo.sh test --quiet

  step "static release build"
  ./deploy/cargo.sh build --quiet --release --target $target
  ./deploy/stage.sh --bin-only .cache/stage
  docker build -q -t mvos-gate -f ci-gate/check.Dockerfile ci-gate >/dev/null

  step "static linking and Ivy Bridge CPU baseline"
  docker run --rm --network none -v "$PWD/.cache/stage":/stage:ro -v "$PWD/ci-gate":/gate:ro mvos-gate /gate/cpu-check.sh

  step "firewall rules load and behave"
  docker run --rm --cap-add NET_ADMIN --cap-add SYS_ADMIN --security-opt apparmor=unconfined \
    -v "$PWD/l1":/l1:ro -v "$PWD/ci-gate":/gate:ro mvos-gate /gate/nft-check.sh
}

tier2() {
  step "root filesystem"
  ./guest/build-rootfs.sh
  step "guest tools and the GitHub runner hook"
  ./ci-gate/guest-check.sh
  step "selftest: snapshot and restore"
  ./ci-gate/selftest.sh
  step "end to end with Gitea"
  ./ci-gate/e2e.sh
}

tier1
if [ "${1:-all}" = tier1 ]; then
  echo "tier 1 passed"
  exit 0
fi
# Every VM below runs in a container, so that is where KVM has to be usable.
docker run --rm --device /dev/kvm alpine:3.24 test -w /dev/kvm ||
  { echo "tier 2 needs /dev/kvm; no bundle produced" >&2; exit 1; }
grep -qs '[Y1]' /sys/module/kvm_intel/parameters/nested /sys/module/kvm_amd/parameters/nested ||
  { echo "tier 3 needs nested KVM; no bundle produced" >&2; exit 1; }
# Only this version's: bundles of earlier releases stay usable.
version=$(sed -n 's/^version = "\(.*\)"/\1/p' controller/Cargo.toml | head -1)
bundle=dist/mvos-$version.tar.gz
rm -f "$bundle" "$bundle.sha256" "$bundle.rejected"
tier2
step "package"
./deploy/package.sh
reject() {
  mv "$bundle" "$bundle.rejected"
  rm -f "$bundle.sha256"
  echo "the bundle failed on a real host; kept as $bundle.rejected" >&2
  exit 1
}
# Both Alpine releases an operator is likely to create the VM from.
for image in $(awk '/^alpine-cloud/{n = split($4, p, "/"); print p[n]}' versions.lock); do
  step "tier 3: install the bundle on a fresh VM ($image), run jobs, reboot"
  if ! IMAGE="$PWD/.cache/dl/$image" ./ci-gate/vm-install.sh "$bundle"; then
    reject
  fi
done
lock() { awk -v n="$1" '$1 == n {k = split($4, p, "/"); print p[k]}' versions.lock; }
step "tier 3: the same in a privileged Alpine container, as on Proxmox VE"
if ! IMAGE="$PWD/.cache/dl/$(lock lxc-host)" LXC="$PWD/.cache/dl/$(lock lxc-template)" ./ci-gate/vm-install.sh "$bundle"; then
  reject
fi
echo
echo "all gates passed: $bundle"
