#!/bin/sh
# Download every pinned artifact into .cache/dl and verify it. Usage: deploy/fetch.sh
set -eu
cd "$(dirname "$0")/.."
mkdir -p .cache/dl
grep -v '^#' versions.lock | while read -r name version sha url; do
  [ -n "$name" ] || continue
  out=.cache/dl/${url##*/}
  if [ ! -f "$out" ] || ! echo "$sha  $out" | sha256sum -c - >/dev/null 2>&1; then
    echo "fetch $name $version"
    curl -fsSL --retry 3 -o "$out.part" "$url"
    echo "$sha  $out.part" | sha256sum -c - >/dev/null || { echo "checksum mismatch: $name" >&2; exit 1; }
    mv "$out.part" "$out"
  fi
done
