#!/bin/sh
# The build-time CI gate. A deploy bundle is good only if every step passes.
#   ci-gate/gate.sh            everything, in order (needs nested KVM)
#   ci-gate/gate.sh tier1      what needs no KVM: lint rust binary baseline firewall updater
#   ci-gate/gate.sh STEP...    single steps, as .github/workflows/ci.yml runs them
# install-* test the bundle in dist/. So do selftest and e2e on a machine that
# has built nothing; elsewhere they use the build itself.
set -eu
cd "$(dirname "$0")/.."
target=x86_64-unknown-linux-musl
# Only this version's: bundles of earlier releases stay usable.
version=$(sed -n 's/^version = "\(.*\)"/\1/p' controller/Cargo.toml | head -1)
bundle=dist/mvos-$version.tar.gz
say() { printf '\n== %s\n' "$*"; }
locked() { awk -v n="$1" '$1 == n {k = split($4, p, "/"); print p[k]}' versions.lock; }
# Both Alpine releases an operator is likely to create the VM from.
vm_steps=$(awk '/^alpine-cloud/{print "install-vm-" $1}' versions.lock)

need_kvm() {
  # Every VM here runs in a container, so that is where KVM has to be usable.
  docker run --rm --device /dev/kvm alpine:3.24 test -w /dev/kvm ||
    { echo "this step needs /dev/kvm" >&2; exit 1; }
  grep -qs '[Y1]' /sys/module/kvm_intel/parameters/nested /sys/module/kvm_amd/parameters/nested ||
    { echo "this step needs nested KVM" >&2; exit 1; }
  # Results on Intel and AMD do not stand for each other.
  sed -n 's/^model name[^:]*: /CPU: /p' /proc/cpuinfo | head -1
}

run() {
  case $1 in
    lint)
      say "shellcheck"
      docker run --rm -v "$PWD":/src -w /src koalaman/shellcheck:stable -S warning \
        ci-gate/*.sh deploy/*.sh l1/*.sh l1/mvos-update guest/build-rootfs.sh guest/init guest/agent \
        guest/job-started.sh guest/buildctl guest/mvos-s3 guest/mvos-cache-opts
      for s in $vm_steps; do
        grep -qx " *- $s" .github/workflows/ci.yml || { echo "ci.yml does not run $s" >&2; exit 1; }
      done ;;
    rust)
      say "rustfmt, clippy, unit tests"
      ./deploy/cargo.sh fmt --check
      ./deploy/cargo.sh clippy --quiet --all-targets -- -D warnings
      ./deploy/cargo.sh test --quiet ;;
    binary)
      say "static release build"
      ./deploy/cargo.sh build --quiet --release --target $target
      ./deploy/stage.sh --bin-only .cache/stage ;;
    baseline)
      say "static linking and Ivy Bridge CPU baseline"
      docker build -q -t mvos-gate -f ci-gate/check.Dockerfile ci-gate >/dev/null
      docker run --rm --network none -v "$PWD/.cache/stage":/stage:ro -v "$PWD/ci-gate":/gate:ro mvos-gate /gate/cpu-check.sh ;;
    firewall)
      say "firewall rules load and behave"
      docker build -q -t mvos-gate -f ci-gate/check.Dockerfile ci-gate >/dev/null
      docker run --rm --cap-add NET_ADMIN --cap-add SYS_ADMIN --security-opt apparmor=unconfined \
        -v "$PWD/l1":/l1:ro -v "$PWD/ci-gate":/gate:ro mvos-gate /gate/nft-check.sh ;;
    updater)
      say "updates are verified, installed and taken back"
      docker build -q -t mvos-gate -f ci-gate/check.Dockerfile ci-gate >/dev/null
      docker run --rm --network none -v "$PWD/l1/mvos-update":/mvos-update:ro -v "$PWD/ci-gate":/gate:ro mvos-gate /gate/update-check.sh ;;
    rootfs)
      say "root filesystem"
      ./guest/build-rootfs.sh ;;
    guest)
      say "guest tools and the GitHub runner hook"
      ./ci-gate/guest-check.sh ;;
    package)
      say "package"
      ./deploy/package.sh ;;
    selftest)
      need_kvm
      say "selftest: snapshot and restore"
      ./ci-gate/selftest.sh ;;
    e2e)
      need_kvm
      say "end to end with Gitea"
      ./ci-gate/e2e.sh ;;
    install-lxc)
      need_kvm
      say "install the bundle in a privileged Alpine container, as on Proxmox VE, run jobs, reboot"
      LXC="$PWD/.cache/dl/$(locked lxc-template)" ./ci-gate/vm-install.sh "$bundle" ;;
    install-vm-*)
      image=$(locked "${1#install-vm-}")
      [ -n "$image" ] || { echo "not in versions.lock: ${1#install-vm-}" >&2; exit 1; }
      need_kvm
      say "install the bundle on a fresh VM ($image), run jobs, reboot"
      IMAGE="$PWD/.cache/dl/$image" ./ci-gate/vm-install.sh "$bundle" ;;
    *) echo "unknown step: $1" >&2; exit 2 ;;
  esac
}

tier1="lint rust binary baseline firewall updater"
case ${1:-all} in
  tier1)
    for s in $tier1; do run "$s"; done
    echo "tier 1 passed" ;;
  all)
    for s in $tier1; do run "$s"; done
    need_kvm
    rm -f "$bundle" "$bundle.sha256" "$bundle.rejected"
    for s in rootfs guest selftest e2e package; do run "$s"; done
    # From here on a failure is one of the bundle.
    trap 'mv "$bundle" "$bundle.rejected"; rm -f "$bundle.sha256"
      echo "the bundle failed on a real host; kept as $bundle.rejected" >&2' EXIT
    for s in install-lxc $vm_steps; do run "$s"; done
    trap - EXIT
    printf '\nall gates passed: %s\n' "$bundle" ;;
  *)
    for s in "$@"; do run "$s"; done ;;
esac
