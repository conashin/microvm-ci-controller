#!/bin/sh
# Bring versions.lock up to date and print a line for every change.
#   deploy/update.sh [NAME...]     default: everything it knows how to follow
# Nothing downloaded is run. An entry that cannot be checked is reported and left
# alone, the others are still updated, and the exit status is 1.
# Not followed: vmlinux-test, and Alpine or Ubuntu releases newer than the pinned.
set -eu
cd "$(dirname "$0")/.."
lock=versions.lock
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
get() { curl -fsSL --retry 3 --max-time 300 "$@"; }
field() { awk -v n="$1" -v f="$2" '$1 == n {print $f}' $lock; }
newer() { [ "$1" != "$2" ] && [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -1)" = "$1" ]; }
swap() { awk -v s="$1" -v a="$2" -v b="$3" 'BEGIN {while (i = index(s, a)) {o = o substr(s, 1, i - 1) b; s = substr(s, i + length(a))} print o s}'; }

# set_entry NAME VERSION URL SHA256 NOTES; without a SHA256 it is computed.
set_entry() {
  # These end up in a file that scripts read and in the text of a pull request.
  echo "$2" | grep -qxE '[0-9][0-9A-Za-z.-]*' || { echo "$1: odd version '$2'" >&2; return 1; }
  sha=$4
  if [ -z "$sha" ]; then
    get -o "$tmp/file" "$3" || return 1
    sha=$(sha256sum "$tmp/file" | cut -d' ' -f1)
  fi
  echo "$sha" | grep -qxE '[0-9a-f]{64}' || { echo "$1: odd checksum '$sha'" >&2; return 1; }
  was=$(field "$1" 2)
  awk -v n="$1" -v l="$1 $2 $sha $3" '$1 == n {$0 = l} {print}' $lock > "$tmp/lock" && cat "$tmp/lock" > $lock
  echo "- \`$1\` $was → $2${5:+ ([notes]($5))}"
}

# release NAME API: the latest stable release on GitHub or Gitea. Its file must
# be named as before, apart from the version.
release() {
  old=$(field "$1" 2)
  set -- "$1" "$2" "$tmp/release.json"
  case $2 in
    https://api.github.com/*) get ${GH_TOKEN:+-H "Authorization: Bearer $GH_TOKEN"} -o "$3" "$2/releases/latest" || return 1 ;;
    *) get -o "$3" "$2/releases/latest" || return 1 ;;
  esac
  new=$(jq -r '.tag_name | ltrimstr("v")' "$3")
  echo "$new" | grep -qxE '[0-9]+(\.[0-9]+)+' || { echo "$1: '$new' is not a stable version" >&2; return 1; }
  newer "$new" "$old" || return 0
  url=$(swap "$(field "$1" 4)" "$old" "$new")
  sha=$(jq -er --arg u "$url" '.assets[] | select(.browser_download_url == $u) | .digest // "" | ltrimstr("sha256:")' "$3") ||
    { echo "$1 $new has no $url" >&2; return 1; }
  set_entry "$1" "$new" "$url" "$sha" "$(jq -r .html_url "$3")"
}

# listed NAME DIRECTORY PATTERN SED: the newest file in a web directory. SED
# turns its name into the version; upstream has renamed files before.
listed() {
  get -o "$tmp/index" "$2" || return 1
  best=$(grep -oE "$3" "$tmp/index" | sort -u | while read -r f; do echo "$(echo "$f" | sed -E "$4") $f"; done | sort -V | tail -1)
  [ -n "$best" ] || { echo "$1: nothing matches in $2" >&2; return 1; }
  newer "${best%% *}" "$(field "$1" 2)" || return 0
  set_entry "$1" "${best%% *}" "$2${best#* }" "" ""
}

alpine() {
  branch=$(field "$1" 2 | cut -d. -f1,2)
  re=$(swap "$branch" . '[.]')
  listed "$1" "https://dl-cdn.alpinelinux.org/alpine/v$branch/releases/cloud/" \
    "(generic_)?alpine-$re\.[0-9]+-x86_64(-bios)?-cloudinit-r[0-9]+\.qcow2" 's/.*alpine-([0-9.]+)-x86_64.*/\1/'
}

lxc_template() {
  branch=$(field lxc-template 2 | cut -d- -f1)
  re=$(swap "$branch" . '[.]')
  listed lxc-template https://download.proxmox.com/images/system/ \
    "alpine-$re-default_[0-9]{8}_amd64\.tar\.xz" 's/alpine-([0-9.]+)-default_([0-9]+)_.*/\1-\2/'
}

# The kernel Ubuntu 24.04 installs by default: three packages of one version.
# The index has the checksums, and Launchpad keeps every version for download.
kernel() {
  : > "$tmp/packages"
  for suite in noble-updates noble-security; do
    get "http://archive.ubuntu.com/ubuntu/dists/$suite/main/binary-amd64/Packages.gz" -o "$tmp/packages.gz" || return 1
    gunzip -c "$tmp/packages.gz" >> "$tmp/packages" || return 1
    echo >> "$tmp/packages"
  done
  value() { awk -v RS= -v p="Package: $1" -v v="$2" -F '\n' '$1 == p && index($0 "\n", "\nVersion: " v "\n") {print; exit}' "$tmp/packages" | sed -n "s/^$3: //p"; }
  old=$(field kernel-image 2)
  new=$(awk -v RS= -F '\n' '$1 == "Package: linux-image-generic"' "$tmp/packages" | sed -n 's/^Version: //p' | sort -V | tail -1)
  [ -n "$new" ] || { echo "kernel: not in the Ubuntu index" >&2; return 1; }
  newer "$new" "$old" || return 0
  for n in kernel-image:linux-image kernel-modules:linux-modules kernel-modules-extra:linux-modules-extra; do
    sum=$(value "${n#*:}-${new%.*}-generic" "$new" SHA256)
    [ -n "$sum" ] || { echo "kernel: no ${n#*:} $new" >&2; return 1; }
    echo "${n%:*} ${n#*:}-${new%.*}-generic_${new}_amd64.deb $sum"
  done > "$tmp/kernel"
  while read -r name file sum; do
    set_entry "$name" "$new" "https://launchpad.net/ubuntu/+archive/primary/+files/$file" "$sum" "" || return 1
  done < "$tmp/kernel"
}

update() {
  case $1 in
    firecracker) release "$1" https://api.github.com/repos/firecracker-microvm/firecracker ;;
    buildkit) release "$1" https://api.github.com/repos/moby/buildkit ;;
    rustfs) release "$1" https://api.github.com/repos/rustfs/rustfs ;;
    rc) release "$1" https://api.github.com/repos/rustfs/cli ;;
    actions-runner) release "$1" https://api.github.com/repos/actions/runner ;;
    registry) release "$1" https://api.github.com/repos/distribution/distribution ;;
    gitea-runner) release "$1" https://gitea.com/api/v1/repos/gitea/runner ;;
    kernel) kernel ;;
    alpine-cloud | alpine-cloud-next) alpine "$1" ;;
    lxc-template) lxc_template ;;
    *) echo "cannot follow $1" >&2; return 1 ;;
  esac
}

[ $# -gt 0 ] || set -- actions-runner firecracker kernel buildkit rustfs rc gitea-runner registry \
  alpine-cloud alpine-cloud-next lxc-template
failed=
for name in "$@"; do
  cp $lock "$tmp/before"
  # All or nothing for each: the kernel has three lines.
  update "$name" > "$tmp/changes" || { failed="$failed $name"; cat "$tmp/before" > $lock; continue; }
  cat "$tmp/changes"
done
[ -z "$failed" ] || { echo "not checked:$failed" >&2; exit 1; }
