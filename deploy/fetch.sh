#!/bin/sh
# Download pinned artifacts into .cache/dl and verify them.
# Usage: deploy/fetch.sh [NAME...]   (names from versions.lock; default: all)
set -eu
cd "$(dirname "$0")/.."
mkdir -p .cache/dl
for want in "$@"; do
  awk -v n="$want" '$1 == n {found = 1} END {exit !found}' versions.lock ||
    { echo "not in versions.lock: $want" >&2; exit 1; }
done
grep -v '^#' versions.lock | while read -r name version sha url; do
  [ -n "$name" ] || continue
  if [ $# -gt 0 ]; then
    case " $* " in *" $name "*) ;; *) continue ;; esac
  fi
  out=.cache/dl/${url##*/}
  if [ ! -f "$out" ] || ! echo "$sha  $out" | sha256sum -c - >/dev/null 2>&1; then
    echo "fetch $name $version"
    curl -fsSL --retry 3 -o "$out.part" "$url"
    echo "$sha  $out.part" | sha256sum -c - >/dev/null || { echo "checksum mismatch: $name" >&2; exit 1; }
    mv "$out.part" "$out"
  fi
done
