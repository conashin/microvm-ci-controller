#!/bin/sh
# Create the IAM user the controller uses to mint per-job credentials, and the
# `rc` alias it administers buckets with. RustFS must be running.
# Needs RUSTFS_ACCESS_KEY / RUSTFS_SECRET_KEY (the root keys) in the environment.
set -eu
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
endpoint=${1:-http://10.255.0.1:9000}
dir=${MVOS_ETC:-/etc/mvos}
umask 077

i=0
until curl -s -o /dev/null "$endpoint/"; do
  i=$((i + 1)); [ $i -lt 60 ] || { echo "RustFS is not answering on $endpoint" >&2; exit 1; }
  sleep 1
done
rc alias set mvos "$endpoint" "$RUSTFS_ACCESS_KEY" "$RUSTFS_SECRET_KEY" --bucket-lookup path >/dev/null

[ -s "$dir/sts-access-key" ] || echo "mvos-minter" > "$dir/sts-access-key"
[ -s "$dir/sts-secret-key" ] || head -c 30 /dev/urandom | base64 | tr -d '/+=' > "$dir/sts-secret-key"

policy=$(mktemp)
trap 'rm -f "$policy"' EXIT
# Session policies can only narrow this: every per-repo bucket is named repo-*.
cat > "$policy" <<'JSON'
{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["s3:*"],
 "Resource":["arn:aws:s3:::repo-*","arn:aws:s3:::repo-*/*"]}]}
JSON
rc admin user add mvos "$(cat "$dir/sts-access-key")" "$(cat "$dir/sts-secret-key")" >/dev/null
rc admin policy create mvos mvos-minter "$policy" >/dev/null 2>&1 || true
rc admin policy attach mvos mvos-minter --user "$(cat "$dir/sts-access-key")" >/dev/null
echo "storage ready"
