#!/bin/sh
# Checks on the built guest image that need no VM and no CI platform.
set -eu
cd "$(dirname "$0")/.."
want=$(awk '$1 == "actions-runner" {print $2}' versions.lock)
got=$(docker run --rm --network none --user runner mvos-rootfs /opt/actions-runner/bin/Runner.Listener --version)
[ "$got" = "$want" ] || { echo "  FAIL actions runner reports '$got', expected $want"; exit 1; }
echo "  ok   GitHub runner $got starts as the job user"

# The runner picks the shell from the extension and refuses anything else.
hook=$(sed -n 's/.*ACTIONS_RUNNER_HOOK_JOB_STARTED=//p' guest/agent)
case $hook in
  *.sh) ;;
  *) echo "  FAIL hook '$hook' must end in .sh"; exit 1 ;;
esac
# Invoke it the way the runner does; a tty provides /dev/console.
out=$(docker run --rm --network none -t -e GITHUB_RUN_ID=4242 mvos-rootfs \
  bash --noprofile --norc -e -o pipefail "$hook" | tr -d '\r')
case $out in
  *'@@mvos {"event":"job-started","run_id":"4242"}'*) echo "  ok   job-started hook reports the run id" ;;
  *) echo "  FAIL hook printed: $out"; exit 1 ;;
esac
