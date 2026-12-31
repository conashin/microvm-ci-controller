#!/bin/sh
# Set the version of mvos wherever it is written. Usage: deploy/bump.sh [VERSION]
# Default: the next patch version, or the next release candidate (X.Y.Z-rc.N).
set -eu
cd "$(dirname "$0")/.."
old=$(sed -n 's/^version = "\(.*\)"/\1/p' controller/Cargo.toml | head -1)
new=${1:-${old%.*}.$((${old##*.} + 1))}
echo "$new" | grep -qxE '[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?' || { echo "not a version: $new" >&2; exit 1; }
re=$(echo "$old" | sed 's/\./\\./g')
sed -i "0,/^version = \"$re\"/s//version = \"$new\"/" controller/Cargo.toml
sed -i "/^name = \"mvos-controller\"\$/{n;s/$re/$new/}" controller/Cargo.lock
sed -i "s/mvos-$re/mvos-$new/g" docs/operations.md
echo "$new"
