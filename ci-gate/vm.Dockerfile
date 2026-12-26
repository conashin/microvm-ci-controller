FROM ubuntu:24.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    ca-certificates curl genisoimage jq openssh-client qemu-system-x86 qemu-utils >/dev/null
