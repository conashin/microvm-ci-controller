# Stands in for Proxmox VE, which has the same LXC and an Ubuntu-derived AppArmor.
FROM ubuntu:26.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    apparmor ca-certificates curl dnsmasq-base iproute2 iptables jq lxc lxc-templates xz-utils >/dev/null
