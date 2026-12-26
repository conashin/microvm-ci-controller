#!/bin/bash
# Load the real l1/nftables.nft in a throwaway namespace with two fake guests, a
# fake LAN host and a fake internet host, and assert what may talk to what.
set -euo pipefail
mkdir -p /etc/mvos/nft.d
cat > /etc/mvos/nft-vars.nft <<'EOF'
define WAN = "wan0"
define SVC = 10.255.0.1
define ADMIN4 = 192.168.77.9
EOF
echo 'add element inet mvos allow4 { 192.168.77.5 . 3000 }' > /etc/mvos/nft.d/allow.nft
FAILED=0

# name, interface in this namespace, host address, peer address, prefix length
peer() {
  ip netns add "$1"
  ip link add "$2" type veth peer name eth0 netns "$1"
  ip addr add "$3/$5" dev "$2"; ip link set "$2" up
  ip -n "$1" addr add "$4/$5" dev eth0; ip -n "$1" link set eth0 up; ip -n "$1" link set lo up
  ip -n "$1" route add default via "$3"
}
mount -t tmpfs run /run && mkdir -p /run/netns
ip link set lo up
ip addr add 10.255.0.1/32 dev lo
peer g1 fc1 10.200.0.5 10.200.0.6 30     # same /30 layout as the controller
peer g2 fc2 10.200.0.9 10.200.0.10 30
peer lan wan0 192.168.77.1 192.168.77.5 24
ip -n lan addr add 192.168.77.9/24 dev eth0     # the admin's workstation
ip -n lan addr add 93.184.216.34/32 dev lo       # "the internet"
ip route add 93.184.216.34/32 via 192.168.77.5
sysctl -qw net.ipv4.ip_forward=1 2>/dev/null || true
[ "$(cat /proc/sys/net/ipv4/ip_forward)" = 1 ] || { echo "cannot enable forwarding"; exit 1; }
nft -f /l1/nftables.nft
nft 'add element inet mvos guest { "fc1" . 10.200.0.6, "fc2" . 10.200.0.10 }'

serve() { ip netns exec "$1" sh -c "while :; do nc -l -k $2 >/dev/null 2>&1; sleep 1; done" & }
serve lan 3000; serve lan 4000; serve g2 1234
sh -c 'while :; do nc -l -k 9000 >/dev/null 2>&1; sleep 1; done' &
sh -c 'while :; do nc -l -k 22 >/dev/null 2>&1; sleep 1; done' &
sleep 1

tcp() { ip netns exec "$1" nc -z -w2 ${4:+-s "$4"} "$2" "$3" >/dev/null 2>&1; }
allow() { local d=$1; shift; if tcp "$@"; then echo "  ok   allowed: $d"; else echo "  FAIL blocked: $d"; FAILED=1; fi; }
deny()  { local d=$1; shift; if tcp "$@"; then echo "  FAIL allowed: $d"; FAILED=1; else echo "  ok   blocked: $d"; fi; }

allow "guest to object storage"            g1 10.255.0.1 9000
deny  "guest to host SSH (service IP)"     g1 10.255.0.1 22
deny  "guest to host SSH (LAN address)"    g1 192.168.77.1 22
deny  "guest to host SSH (its gateway)"    g1 10.200.0.5 22
allow "guest to internet"                  g1 93.184.216.34 4000
deny  "guest to a LAN host"                g1 192.168.77.5 4000
allow "guest to an allow4 exception"       g1 192.168.77.5 3000
deny  "guest to another guest"             g1 10.200.0.10 1234
nft 'add element inet mvos buildpair { "fc1" . 10.200.0.10 . 1234 }'
allow "guest to its paired builder"        g1 10.200.0.10 1234
ip -n g1 addr add 10.200.0.77/32 dev eth0
deny  "guest with a spoofed source"        g1 10.255.0.1 9000 10.200.0.77
allow "admin to SSH"                       lan 192.168.77.1 22 192.168.77.9
deny  "other LAN host to SSH"              lan 192.168.77.1 22 192.168.77.5
deny  "LAN host to object storage"         lan 10.255.0.1 9000

# An uplink with a small MTU must not black-hole large replies to guests. veth
# offloading hides real packet loss, so the far end drops the connection outright
# if the guest still advertises more than the path can carry.
ip link set wan0 mtu 1280
ip netns exec lan nft -f - <<'NFT'
table inet path {
  chain in {
    type filter hook input priority 0;
    tcp flags syn tcp option maxseg size gt 1240 drop
  }
}
NFT
allow "segment size is clamped to a 1280 byte uplink"  g1 93.184.216.34 4000
exit $FAILED
