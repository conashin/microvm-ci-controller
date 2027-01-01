//! Keeps each VM on the processors of one NUMA node.
//!
//! Only processors are bound. Linux takes memory from the node a thread runs on
//! and goes to another one when that is full. Binding memory too would have it
//! kill the VM instead.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, ensure};

pub const NODES: &str = "/sys/devices/system/node";
/// How much fuller, as a part of its processors, a runner's node may be for the
/// sake of being the one of its builder.
const NEAR: f64 = 0.25;

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub id: u32,
    /// Those this host may use.
    pub cpus: BTreeSet<u32>,
    memory_mib: u64,
    /// Unused, or used for files only.
    free_mib: u64,
}

/// What a VM takes of a node.
#[derive(Debug, Clone, Copy)]
pub struct Load {
    pub node: u32,
    pub vcpus: u32,
    pub memory_mib: u64,
}

/// Where a VM goes.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub node: u32,
    /// As cpuset.cpus takes it.
    pub cpus: String,
}

/// The nodes of this machine, limited to what the cgroup at `root` has. An error
/// if there is nothing to choose between.
pub fn read(nodes: &Path, root: &Path) -> Result<Vec<Node>> {
    let text = |path: &Path| fs::read_to_string(path).with_context(|| format!("reading {}", path.display()));
    let has_cpuset = text(&root.join("cgroup.controllers"))?.split_whitespace().any(|c| c == "cpuset");
    ensure!(has_cpuset, "this host has no cpuset cgroup controller");
    let cpus = parse_list(&text(&root.join("cpuset.cpus.effective"))?)?;
    let mems = parse_list(&text(&root.join("cpuset.mems.effective"))?)?;
    let mut ids = Vec::new();
    for entry in fs::read_dir(nodes).with_context(|| format!("reading {}", nodes.display()))? {
        let name = entry?.file_name();
        ids.extend(name.to_str().and_then(|n| n.strip_prefix("node")?.parse::<u32>().ok()));
    }
    ids.sort();
    let mut all = Vec::new();
    let mut bare = Vec::new();
    for &id in &ids {
        let dir = nodes.join(format!("node{id}"));
        let own = parse_list(&text(&dir.join("cpulist"))?)?;
        let usable: BTreeSet<u32> = own.intersection(&cpus).copied().collect();
        if !mems.contains(&id) || (usable.is_empty() && !own.is_empty()) {
            continue;
        }
        let info = text(&dir.join("meminfo"))?;
        // Node 0 MemTotal:       65831152 kB
        let mib = |key: &str| {
            let line = info.lines().find_map(|l| l.split_once(&format!(" {key}:")))?;
            Some(line.1.split_whitespace().next()?.parse::<u64>().ok()? / 1024)
        };
        let memory_mib = mib("MemTotal").with_context(|| format!("node {id} does not tell its memory"))?;
        let free = mib("MemFree").unwrap_or(0) + mib("FilePages").unwrap_or(0);
        let node = Node { id, cpus: usable, memory_mib, free_mib: free.saturating_sub(mib("Shmem").unwrap_or(0)) };
        if own.is_empty() { bare.push(node) } else { all.push(node) }
    }
    // Memory without processors serves those next to it. Some firmware puts most of
    // a socket's memory in such a node and calls it equally far from all others:
    // then it belongs to the one that is short of memory.
    let own: Vec<u64> = all.iter().map(|n| n.memory_mib).collect();
    for b in bare {
        let row = text(&nodes.join(format!("node{}/distance", b.id))).unwrap_or_default();
        let row: Vec<u32> = row.split_whitespace().filter_map(|d| d.parse().ok()).collect();
        let distance =
            |id: u32| ids.iter().position(|&i| i == id).and_then(|i| row.get(i)).copied().unwrap_or(u32::MAX);
        let Some(i) = (0..all.len()).min_by_key(|&i| (distance(all[i].id), own[i])) else { continue };
        all[i].memory_mib += b.memory_mib;
        all[i].free_mib += b.free_mib;
    }
    ensure!(all.len() > 1, "this host has only one NUMA node");
    Ok(all)
}

/// The node with the most processors to spare among those with room for the VM.
/// `near` wins if it is not much fuller. `None` if the VM fits nowhere: it may
/// then run anywhere.
pub fn place(nodes: &[Node], loads: &[Load], vcpus: u32, memory_mib: u64, near: Option<u32>) -> Option<Place> {
    let on = |id: u32| loads.iter().filter(move |l| l.node == id);
    let fullness = |n: &Node| (on(n.id).map(|l| l.vcpus).sum::<u32>() + vcpus) as f64 / n.cpus.len() as f64;
    let fits = |n: &Node| {
        // VMs that have just started have not taken their memory yet.
        let promised = on(n.id).map(|l| l.memory_mib).sum::<u64>() + memory_mib;
        n.cpus.len() >= vcpus as usize && promised <= n.memory_mib && memory_mib <= n.free_mib
    };
    let fitting: Vec<(f64, &Node)> = nodes.iter().filter(|n| fits(n)).map(|n| (fullness(n), n)).collect();
    let &(least, best) = fitting.iter().min_by(|a, b| a.0.total_cmp(&b.0))?;
    // Rather on all processors than queueing for these while others are idle.
    if least > 1.0 && nodes.iter().any(|n| fullness(n) < least) {
        return None;
    }
    let close = fitting.iter().find(|(f, n)| Some(n.id) == near && *f <= least + NEAR);
    let node = close.map_or(best, |c| c.1);
    Some(Place { node: node.id, cpus: format_list(&node.cpus) })
}

/// For the operator.
pub fn describe(nodes: &[Node], loads: &[Load]) -> String {
    let one = |n: &Node| {
        let vcpus: u32 = loads.iter().filter(|l| l.node == n.id).map(|l| l.vcpus).sum();
        format!("node {} has {vcpus} vCPUs on {} CPUs", n.id, n.cpus.len())
    };
    nodes.iter().map(one).collect::<Vec<_>>().join(", ")
}

/// Such as `1-23,25-47`.
fn parse_list(text: &str) -> Result<BTreeSet<u32>> {
    let mut all = BTreeSet::new();
    for part in text.trim().split(',').filter(|p| !p.is_empty()) {
        let (from, to) = part.split_once('-').unwrap_or((part, part));
        let number = |s: &str| s.parse::<u32>().with_context(|| format!("odd list {text:?}"));
        all.extend(number(from)?..=number(to)?);
    }
    Ok(all)
}

fn format_list(all: &BTreeSet<u32>) -> String {
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for &n in all {
        match ranges.last_mut() {
            Some((_, to)) if *to + 1 == n => *to = n,
            _ => ranges.push((n, n)),
        }
    }
    let one = |&(from, to): &(u32, u32)| if from == to { from.to_string() } else { format!("{from}-{to}") };
    ranges.iter().map(one).collect::<Vec<_>>().join(",")
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// As many nodes with as many processors each.
    pub fn nodes(count: u32, cpus: u32) -> Vec<Node> {
        let node = |id| Node { id, cpus: (id * cpus..(id + 1) * cpus).collect(), memory_mib: 8192, free_mib: 8192 };
        (0..count).map(node).collect()
    }

    #[test]
    fn reads_what_the_container_may_use_of_each_node() {
        let dir = std::env::temp_dir().join(format!("mvos-numa-test-{}", std::process::id()));
        let write = |file: &str, text: &str| {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write("cgroup.controllers", "cpuset cpu memory\n");
        write("cpuset.cpus.effective", "1-23,25-47\n");
        write("cpuset.mems.effective", "0-1\n");
        write("nodes/possible", "0-1\n");
        for (id, cpus) in [(1, "12-23,36-47"), (0, "0-11,24-35")] {
            write(&format!("nodes/node{id}/cpulist"), &format!("{cpus}\n"));
            let info = [("MemTotal", 8192), ("MemFree", 1024), ("FilePages", 2048), ("Shmem", 512)];
            let info: String = info.iter().map(|(k, mib)| format!("Node {id} {k}:   {} kB\n", mib * 1024)).collect();
            write(&format!("nodes/node{id}/meminfo"), &info);
        }
        let nodes = read(&dir.join("nodes"), &dir).unwrap();
        let seen: Vec<_> = nodes.iter().map(|n| (n.id, format_list(&n.cpus), n.memory_mib, n.free_mib)).collect();
        assert_eq!(seen, [(0, "1-11,25-35".into(), 8192, 2560), (1, "12-23,36-47".into(), 8192, 2560)]);

        for (file, text, reason) in [
            ("cpuset.cpus.effective", "0-3\n", "only one"),
            ("cpuset.mems.effective", "0\n", "only one"),
            ("cgroup.controllers", "cpu memory\n", "no cpuset"),
        ] {
            let before = fs::read_to_string(dir.join(file)).unwrap();
            write(file, text);
            let error = read(&dir.join("nodes"), &dir).unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
            write(file, &before);
        }

        // A node that is only memory, as far from one as from the other.
        write("cpuset.mems.effective", "0-2\n");
        write("nodes/node0/meminfo", "Node 0 MemTotal: 2048000 kB\nNode 0 MemFree: 102400 kB\n");
        write("nodes/node2/meminfo", "Node 2 MemTotal: 65536000 kB\nNode 2 MemFree: 51200000 kB\n");
        write("nodes/node2/cpulist", "\n");
        let memory = || {
            let nodes = read(&dir.join("nodes"), &dir).unwrap();
            nodes.iter().map(|n| (n.id, n.memory_mib, n.free_mib)).collect::<Vec<_>>()
        };
        for row in ["20 20 10\n", "10 20 10\n"] {
            write("nodes/node2/distance", row);
            assert_eq!(memory(), [(0, 2000 + 64000, 100 + 50000), (1, 8192, 2560)]);
        }
        write("nodes/node2/distance", "20 12 10\n");
        assert_eq!(memory(), [(0, 2000, 100), (1, 8192 + 64000, 2560 + 50000)]);
        // One whose processors this host may not use is nobody else's.
        write("nodes/node2/cpulist", "48-59\n");
        assert_eq!(memory(), [(0, 2000, 100), (1, 8192, 2560)]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_vm_goes_where_there_is_room() {
        let node = |id, cpus| Node { id, cpus, memory_mib: 8192, free_mib: 8192 };
        let mut nodes = vec![node(0, (1..11).collect()), node(1, (12..24).collect())];
        let load = |node, vcpus, memory_mib| Load { node, vcpus, memory_mib };
        let chosen =
            |nodes: &[Node], loads: &[Load], vcpus, near| place(nodes, loads, vcpus, 2048, near).map(|p| p.node);
        assert_eq!(place(&nodes, &[], 2, 2048, None), Some(Place { node: 1, cpus: "12-23".into() }));
        // By share of the processors, not by their number.
        assert_eq!(chosen(&nodes, &[load(0, 4, 0), load(1, 4, 0)], 2, None), Some(1));
        assert_eq!(chosen(&nodes, &[load(0, 2, 0), load(1, 6, 0)], 2, None), Some(0));
        // Next to its builder, unless that node is much fuller.
        assert_eq!(chosen(&nodes, &[load(0, 2, 0)], 2, Some(0)), Some(0));
        assert_eq!(chosen(&nodes, &[load(0, 8, 0)], 2, Some(0)), Some(1));
        // More vCPUs than processors are fine, but not within one VM.
        assert_eq!(chosen(&nodes, &[load(0, 30, 0), load(1, 30, 0)], 12, None), Some(1));
        assert_eq!(chosen(&nodes, &[], 13, None), None);
        // No queueing for the only node with memory while the other is idle.
        let lopsided = [Node { memory_mib: 1024, ..nodes[0].clone() }, nodes[1].clone()];
        assert_eq!(chosen(&lopsided, &[load(1, 10, 0)], 2, None), Some(1));
        assert_eq!(chosen(&lopsided, &[load(1, 11, 0)], 2, None), None);
        // Memory that is promised, and memory that others have taken.
        assert_eq!(chosen(&nodes, &[load(1, 1, 7000)], 2, None), Some(0));
        nodes[0].free_mib = 1000;
        assert_eq!(chosen(&nodes, &[load(1, 1, 7000)], 2, None), None);
        assert_eq!(
            describe(&nodes, &[load(1, 1, 0), load(1, 2, 0)]),
            "node 0 has 0 vCPUs on 10 CPUs, node 1 has 3 vCPUs on 12 CPUs"
        );
    }

    #[test]
    fn lists_are_read_and_written() {
        for list in ["", "0", "0-3", "1-11,25-35", "0,2,4-5"] {
            assert_eq!(format_list(&parse_list(&format!("{list}\n")).unwrap()), list);
        }
        assert!(parse_list("0-x").is_err());
    }
}
