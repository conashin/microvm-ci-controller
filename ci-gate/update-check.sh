#!/bin/sh
# l1/mvos-update against stand-ins for the network, OpenRC and the controller.
# Runs in an Alpine container, see gate.sh.
set -eu
FAILED=0
s=/usr/local/bin
dir=/var/lib/mvos/update
www=/srv/www
mkdir -p /etc/mvos $www
cp /mvos-update $s/
printf 'define WAN = "eth0"\ndefine SVC = 10.255.0.1\ndefine ADMIN4 = 10.1.0.0/16\n' > /etc/mvos/nft-vars.nft

cat > $s/curl <<'E2'
#!/bin/sh
for u in "$@"; do :; done
case $u in https://api.github.com/repos/conashin/microvm-ci-controller/releases/latest) exec cat /srv/www/latest ;; esac
while [ "$1" != -o ]; do shift; done
exec cp "/srv/www/${u#https://github.com/conashin/microvm-ci-controller/releases/download/}" "$2"
E2
# Accepts a "signature" that names the identity asked for.
cat > $s/cosign <<'E2'
#!/bin/sh
[ "$1 $2 $4 $6 $7" = "verify-blob --bundle --certificate-identity --certificate-oidc-issuer https://token.actions.githubusercontent.com" ] || exit 2
[ "$(cat "$3")" = "$5 $(sha256sum < "$8")" ]
E2
# The lock test: what is started here lives on, as the real daemon does.
cat > $s/rc-service <<'E2'
#!/bin/sh
echo "$2" >> /tmp/calls
[ "$2" = start ] || exit 0
sleep 1000 > /dev/null 2>&1 &
E2
chmod +x $s/*

release() { # version, what is wrong with it
  d=/tmp/mvos-$1
  mkdir -p "$d/bin" "$d/l1"
  cat > "$d/bin/mvos-controller" <<E2
#!/bin/sh
case \$1 in
  --version) echo "mvos-controller $1" ;;
  status) echo "mvos-controller $1: running, up 1s" ;;
  $2) exit 1 ;;
esac
E2
  chmod +x "$d/bin/mvos-controller"
  printf '#!/bin/sh\n[ "$ADMIN_CIDR $WAN ${NESTED-unset}" = "10.1.0.0/16 eth0 unset" ] || exit 1\nexec install "${0%%/l1/*}"/bin/* /usr/local/bin/\n' > "$d/l1/install.sh"
  chmod +x "$d/l1/install.sh"
  (cd "$d" && find . -type f ! -name SHA256SUMS -exec sha256sum {} + > SHA256SUMS)
  mkdir -p "$www/v$1"
  f=$www/v$1/mvos-$1.tar.gz
  tar -C /tmp -czf "$f" "mvos-$1"
  sign "$1" "v$1"
  echo "{\"tag_name\": \"v$1\"}" > $www/latest
}
sign() { # version, tag
  f=$www/v$1/mvos-$1.tar.gz
  echo "https://github.com/conashin/microvm-ci-controller/.github/workflows/ci.yml@refs/tags/$2 $(sha256sum < "$f")" > "$f.sigstore.json"
}
is() { # what, expected, got
  if [ "$2" = "$3" ]; then echo "  PASS  $1"; else echo "  FAIL  $1: expected '$2', got '$3'"; FAILED=1; fi
}
version() { mvos-controller --version | cut -d' ' -f2; }
try() { if NESTED=1 mvos-update "$@" > /tmp/out 2>&1; then echo yes; else echo no; fi; }

release 0.9.0 nothing
install /tmp/mvos-0.9.0/bin/* $s/
is "nothing to do on the newest release" "" "$(mvos-update check)"
release 0.10.0 nothing
is "0.10.0 is newer than 0.9.0" 0.10.0 "$(mvos-update check)"
release 0.8.9 nothing
is "never an older one" "" "$(mvos-update check)"
echo '{"tag_name": "v1.0.0; reboot"}' > $www/latest
is "an odd version is refused" no "$(try check)"
is "a version that is a path is refused" no "$(try fetch ../../etc)"

sign 0.10.0 v0.9.0
is "a signature for another tag is refused" "no 0*" "$(try fetch 0.10.0) $(cd $dir && echo 0*)"
sign 0.10.0 v0.10.0
is "nothing is installed unfetched" "no 0.9.0" "$(try apply 0.10.0) $(version)"
is "fetching" "yes 0.10.0 0.9.0" "$(try fetch 0.10.0) $(cd $dir && echo 0*)"
: > /tmp/calls
is "installing" "yes 0.10.0" "$(try apply 0.10.0) $(version)"
is "with the controller stopped" "stop start" "$(xargs < /tmp/calls)"
is "it is kept to go back to, the one before is not" 0.10.0 "$(cd $dir && echo 0*)"
is "the lock is free although the controller runs" yes "$(flock -n $dir/lock echo yes)"

for wrong in check-config selftest; do
  release 0.11.0 $wrong
  is "a release whose $wrong fails is taken back" "yes no 0.10.0" "$(try fetch 0.11.0) $(try apply 0.11.0) $(version)"
  is "and noted" "0.11.0" "$(cut -d' ' -f1 $dir/failed)"
  is "and leaves nothing" "0.10.0 " "$(cd $dir && echo 0*) $(ls $dir/applying 2>/dev/null || true)"
done

# A power cut in the middle: the new program is there, the rest perhaps not.
release 0.12.0 nothing
try fetch 0.12.0 > /dev/null
echo "0.12.0 0.10.0" > $dir/applying
install /tmp/mvos-0.12.0/bin/* $s/
is "an interrupted update is offered again" 0.12.0 "$(mvos-update check)"
is "but not while it runs" "" "$(flock -o $dir/lock timeout 2 mvos-update check)"
is "nor started twice" no "$(flock -o $dir/lock mvos-update fetch 0.12.0 2>/dev/null && echo yes || echo no)"
is "and can be finished" "yes yes 0.12.0" "$(try fetch 0.12.0) $(try apply 0.12.0) $(version)"
is "which forgets the failure before" "" "$(ls $dir/failed $dir/applying 2>/dev/null || true)"

# Candidates are installed by hand; GitHub never calls one the latest release.
release 0.13.0-rc.2 nothing
is "a candidate can be installed" "yes yes 0.13.0-rc.2" "$(try fetch 0.13.0-rc.2) $(try apply 0.13.0-rc.2) $(version)"
release 0.12.0 nothing
is "it is newer than the release before" "" "$(mvos-update check)"
release 0.13.0 nothing
is "and older than its own" 0.13.0 "$(mvos-update check)"

[ $FAILED = 0 ] || { cat /tmp/out; echo "UPDATER CHECK FAILED"; exit 1; }
echo "updater check passed"
