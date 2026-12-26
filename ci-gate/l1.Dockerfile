# Stands in for the Alpine L1 VM during the end-to-end test.
FROM alpine:3.24
RUN apk add -q --no-cache bash coreutils curl jq iproute2 nftables conntrack-tools e2fsprogs util-linux netcat-openbsd
