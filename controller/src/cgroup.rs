//! Lets the jailer put CPU and memory limits on VMs when this host is itself a container.

use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};

pub const ROOT: &str = "/sys/fs/cgroup";
const CONTROLLERS: [&str; 2] = ["cpu", "memory"];

/// A cgroup may hold processes or pass controllers on to its children, not both.
/// Only the machine's real root is exempt. What a container sees as the root is
/// an ordinary cgroup, so everything in it moves to a leaf first.
pub fn delegate(root: &Path) -> Result<()> {
    // The real root has no such file, and neither has cgroup v1.
    if !root.join("cgroup.type").exists() {
        return Ok(());
    }
    let has_all = |file: &str| -> Result<bool> {
        let text = fs::read_to_string(root.join(file)).with_context(|| format!("reading {file}"))?;
        Ok(CONTROLLERS.iter().all(|c| text.split_whitespace().any(|w| w == *c)))
    };
    if has_all("cgroup.subtree_control")? {
        return Ok(());
    }
    ensure!(has_all("cgroup.controllers")?, "this container was not given the cpu and memory cgroup controllers");
    let leaf = root.join("init");
    fs::create_dir_all(&leaf).context("creating a cgroup; is /sys/fs/cgroup read-only?")?;
    let mut attempt = 0;
    loop {
        for pid in fs::read_to_string(root.join("cgroup.procs"))?.lines() {
            // It may have exited since.
            let _ = fs::write(leaf.join("cgroup.procs"), pid);
        }
        match fs::write(root.join("cgroup.subtree_control"), "+cpu +memory") {
            Ok(()) => return Ok(()),
            // A process that forked while we were moving it left a child behind.
            Err(_) if attempt < 20 => attempt += 1,
            Err(e) => return Err(e).context("enabling the cpu and memory cgroup controllers"),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_containers_root_is_touched() {
        let root = std::env::temp_dir().join(format!("mvos-cgroup-test-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let write = |file: &str, text: &str| fs::write(root.join(file), text).unwrap();
        write("cgroup.controllers", "cpuset cpu io memory pids\n");
        write("cgroup.subtree_control", "");
        write("cgroup.procs", "1\n");
        delegate(&root).unwrap();
        assert!(!root.join("init").exists(), "the real root must be left alone");

        write("cgroup.type", "domain\n");
        delegate(&root).unwrap();
        assert_eq!(fs::read_to_string(root.join("init/cgroup.procs")).unwrap(), "1");
        assert_eq!(fs::read_to_string(root.join("cgroup.subtree_control")).unwrap(), "+cpu +memory");

        write("cgroup.controllers", "cpuset pids\n");
        write("cgroup.subtree_control", "");
        assert!(delegate(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
