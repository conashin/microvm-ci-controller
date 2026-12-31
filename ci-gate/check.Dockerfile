FROM ubuntu:24.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    binutils iproute2 iputils-ping jq netcat-openbsd nftables qemu-user-static >/dev/null
