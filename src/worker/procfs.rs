//! Builder CPU time, read from the outside.
//!
//! The daemon reports a build's CPU time only when it runs builds in cgroups
//! (`use-cgroups`), which most machines do not. But the daemon worker behind
//! a connection is the process that reaps the builder, so the kernel adds the
//! builder tree's CPU time to the worker's `cutime` and `cstime` in
//! `/proc/PID/stat`. The difference across one job is that job's CPU time.
//! This only works when the worker runs on this machine.

use std::collections::BTreeSet;
use std::fs;
use std::time::Duration;

/// `/proc` reports in USER_HZ, which is 100 on every Linux architecture.
const USER_HZ: u64 = 100;

/// `cutime + cstime` of `pid`: the CPU time of its reaped descendants.
pub fn children_cpu(pid: u32) -> Option<Duration> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_children_cpu(&stat)
}

fn parse_children_cpu(stat: &str) -> Option<Duration> {
    // comm can hold spaces and parens; the fields start after the last ')'
    let fields: Vec<&str> = stat[stat.rfind(')')? + 1..].split_whitespace().collect();
    // field 3 (state) is index 0, so cutime (16) and cstime (17) are 13 and 14
    let ticks: u64 = fields.get(13)?.parse::<u64>().ok()? + fields.get(14)?.parse::<u64>().ok()?;
    Some(Duration::from_millis(ticks * 1000 / USER_HZ))
}

/// Every process named `nix-daemon`. Diffed around a connect, it names the
/// worker the daemon forked for us.
pub fn daemon_pids() -> BTreeSet<u32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return BTreeSet::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|c| c.trim() == "nix-daemon")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_cutime_and_cstime_past_an_odd_comm() {
        let stat = "1234 (nix (daemon) x) S 1 1234 1234 0 -1 4194560 100 200 0 0 7 3 250 50 20 0 1 0 100 1000 10";
        assert_eq!(parse_children_cpu(stat), Some(Duration::from_secs(3)));
    }

    #[test]
    fn our_own_process_has_a_stat() {
        assert!(children_cpu(std::process::id()).is_some());
    }
}
