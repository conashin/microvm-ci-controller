//! Per-slot network: a namespace holding the TAP, routed to the host by a veth pair.
//!
//! Every guest is identical inside (`tap0`, 172.16.0.2) so one snapshot can be
//! restored many times; the namespace source-NATs it to the slot's own address.

use std::net::Ipv4Addr;

use anyhow::{Context, Result};

use crate::sys::{run, run_stdin};

pub const GUEST_IP: &str = "172.16.0.2";
pub const GUEST_GW: &str = "172.16.0.1";
pub const GUEST_MAC: &str = "06:00:ac:10:00:02";
const TAP_MAC: &str = "02:00:ac:10:00:01";
pub const BUILDKIT_PORT: u16 = 1234;
/// 10.200.0.0/16 holds this many /30 networks.
pub const MAX_SLOTS: u32 = 16384;

pub fn netns(slot: u32) -> String {
    format!("mv{slot}")
}
pub fn veth(slot: u32) -> String {
    format!("fc{slot}")
}
/// (host end, namespace end) of the slot's /30.
pub fn addrs(slot: u32) -> (Ipv4Addr, Ipv4Addr) {
    let base = u32::from(Ipv4Addr::new(10, 200, 0, 0)) + slot * 4;
    (Ipv4Addr::from(base + 1), Ipv4Addr::from(base + 2))
}

/// Refuse to start VMs unless the host firewall (l1/nftables.nft) is loaded.
pub async fn require_firewall() -> Result<()> {
    run("nft", &["list", "table", "inet", "mvos"])
        .await
        .context("firewall table `inet mvos` is not loaded; refusing to start VMs")?;
    Ok(())
}

/// Let guests reach a private service the operator configured. Adding it again is harmless.
pub async fn allow_service(ip: Ipv4Addr, port: u16) -> Result<()> {
    run("nft", &["add", "element", "inet", "mvos", "allow4", &format!("{{ {ip} . {port} }}")]).await?;
    Ok(())
}

fn namespace_rules(ns_ip: Ipv4Addr, builder: bool) -> String {
    let (dnat_accept, dnat) = if builder {
        (
            format!("iifname \"up0\" ip daddr {GUEST_IP} tcp dport {BUILDKIT_PORT} accept"),
            format!(
                "chain pre {{\n    type nat hook prerouting priority -100;\n    iifname \"up0\" ip daddr {ns_ip} tcp dport {BUILDKIT_PORT} dnat to {GUEST_IP}\n  }}"
            ),
        )
    } else {
        (String::new(), String::new())
    };
    format!(
        "table ip mvos {{
  chain forward {{
    type filter hook forward priority 0; policy drop;
    iifname \"tap0\" ip saddr {GUEST_IP} oifname \"up0\" accept
    iifname \"up0\" ct state established,related accept
    {dnat_accept}
  }}
  chain input {{
    type filter hook input priority 0; policy accept;
    iifname \"tap0\" drop
  }}
  chain post {{
    type nat hook postrouting priority 100;
    oifname \"up0\" ip saddr {GUEST_IP} snat to {ns_ip}
  }}
  {dnat}
}}
"
    )
}

pub async fn setup(slot: u32, uid: u32, builder: bool) -> Result<()> {
    teardown(slot).await;
    let (ns, dev) = (netns(slot), veth(slot));
    let (host_ip, ns_ip) = addrs(slot);
    let uid = uid.to_string();
    run("ip", &["netns", "add", &ns]).await?;
    run("ip", &["link", "add", &dev, "type", "veth", "peer", "name", "up0", "netns", &ns]).await?;
    run("ip", &["addr", "add", &format!("{host_ip}/30"), "dev", &dev]).await?;
    run("ip", &["link", "set", &dev, "up"]).await?;
    let inside: [&[&str]; 8] = [
        &["link", "set", "lo", "up"],
        &["addr", "add", &format!("{ns_ip}/30"), "dev", "up0"],
        &["link", "set", "up0", "up"],
        &["route", "add", "default", "via", &host_ip.to_string()],
        &["tuntap", "add", "tap0", "mode", "tap", "user", &uid, "group", &uid],
        &["link", "set", "tap0", "address", TAP_MAC],
        &["addr", "add", &format!("{GUEST_GW}/30"), "dev", "tap0"],
        &["link", "set", "tap0", "up"],
    ];
    for args in inside {
        let mut full = vec!["-n", ns.as_str()];
        full.extend_from_slice(args);
        run("ip", &full).await?;
    }
    run("ip", &["netns", "exec", &ns, "sysctl", "-qw", "net.ipv4.ip_forward=1"]).await?;
    // Best effort: absent when the kernel has IPv6 disabled altogether.
    let _ = run("ip", &["netns", "exec", &ns, "sysctl", "-qw", "net.ipv6.conf.all.disable_ipv6=1"]).await;
    run_stdin("ip", &["netns", "exec", &ns, "nft", "-f", "-"], &namespace_rules(ns_ip, builder)).await?;
    run("nft", &["add", "element", "inet", "mvos", "guest", &format!("{{ \"{dev}\" . {ns_ip} }}")]).await?;
    Ok(())
}

/// Let one job slot reach one builder slot's BuildKit port.
pub async fn allow_builder(job_slot: u32, builder_slot: u32) -> Result<()> {
    let element = builder_element(job_slot, builder_slot);
    run("nft", &["add", "element", "inet", "mvos", "buildpair", &element]).await?;
    Ok(())
}

pub async fn revoke_builder(job_slot: u32, builder_slot: u32) {
    let element = builder_element(job_slot, builder_slot);
    let _ = run("nft", &["delete", "element", "inet", "mvos", "buildpair", &element]).await;
}

fn builder_element(job_slot: u32, builder_slot: u32) -> String {
    format!("{{ \"{}\" . {} . {BUILDKIT_PORT} }}", veth(job_slot), addrs(builder_slot).1)
}

/// Remove everything belonging to a slot. Safe to call for a slot that does not exist.
pub async fn teardown(slot: u32) {
    let (_, ns_ip) = addrs(slot);
    let element = format!("{{ \"{}\" . {ns_ip} }}", veth(slot));
    let _ = run("nft", &["delete", "element", "inet", "mvos", "guest", &element]).await;
    let _ = run("ip", &["link", "del", &veth(slot)]).await;
    let _ = run("ip", &["netns", "del", &netns(slot)]).await;
    // Forget old flows so the next user of this address does not inherit them.
    let _ = run("conntrack", &["-D", "-s", &ns_ip.to_string()]).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_do_not_overlap() {
        assert_eq!(addrs(1), (Ipv4Addr::new(10, 200, 0, 5), Ipv4Addr::new(10, 200, 0, 6)));
        assert_eq!(addrs(64).0, Ipv4Addr::new(10, 200, 1, 1));
        assert_eq!(addrs(MAX_SLOTS - 1).1, Ipv4Addr::new(10, 200, 255, 254));
    }

    #[test]
    fn only_builders_get_dnat() {
        let ip = addrs(3).1;
        assert!(namespace_rules(ip, true).contains("dnat to"));
        assert!(!namespace_rules(ip, false).contains("dnat"));
    }
}
