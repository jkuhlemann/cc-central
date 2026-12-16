//! Resource sampling on a background thread: host CPU, memory, swap, disk and
//! network, plus the process tree under each Claude Code session (MCP servers,
//! tool shells, builds it started).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use sysinfo::{Disks, Networks, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::app::Msg;
use crate::sessions;

const EVERY: Duration = Duration::from_secs(2);
/// Disk space changes slowly; refresh it every 15 samples (30 s).
const DISK_EVERY: u64 = 15;

/// Resource use of a process tree. `cpu` is top-style: 100 = one full core.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Tree {
    pub procs: usize,
    pub cpu: f32,
    pub rss: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// Host CPU across all cores, 0–100.
    pub cpu: f32,
    pub cores: usize,
    pub load: [f64; 3],
    pub mem_used: u64,
    pub mem_total: u64,
    pub swap_used: u64,
    pub swap_total: u64,
    /// Volume holding `$HOME` (transcripts, worktrees, build output).
    pub disk_free: u64,
    pub disk_total: u64,
    /// Bytes per second over non-loopback interfaces.
    pub net_rx: u64,
    pub net_tx: u64,
    /// All live sessions' trees combined.
    pub claude: Tree,
    pub sessions: usize,
    pub per_session: HashMap<String, Tree>,
}

pub fn spawn(sessions_dir: PathBuf, tx: Sender<Msg>) {
    std::thread::Builder::new()
        .name("sysmon".into())
        .spawn(move || run(&sessions_dir, tx))
        .expect("spawn sysmon thread");
}

fn run(sessions_dir: &Path, tx: Sender<Msg>) {
    let procs = || ProcessRefreshKind::nothing().with_cpu().with_memory();
    let mut sys = System::new();
    sys.refresh_cpu_usage();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, procs());
    let mut nets = Networks::new_with_refreshed_list();
    let mut disks = Disks::new_with_refreshed_list();
    let home = dirs::home_dir().unwrap_or_else(|| "/".into());
    let mut last = Instant::now();
    let mut disk = (0, 0);

    for n in 0u64.. {
        std::thread::sleep(EVERY);
        sys.refresh_cpu_usage();
        sys.refresh_memory();
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, procs());
        nets.refresh(true);
        let secs = last.elapsed().as_secs_f64().max(0.1);
        last = Instant::now();
        if n.is_multiple_of(DISK_EVERY) {
            disks.refresh(true);
            disk = disks
                .iter()
                .filter(|d| home.starts_with(d.mount_point()))
                .max_by_key(|d| d.mount_point().as_os_str().len())
                .map(|d| (d.available_space(), d.total_space()))
                .unwrap_or_default();
        }
        let (rx, tx_bytes) = nets
            .iter()
            .filter(|(name, _)| !name.starts_with("lo"))
            .fold((0, 0), |(r, t), (_, d)| (r + d.received(), t + d.transmitted()));

        let la = System::load_average();
        let mut snap = Snapshot {
            cpu: sys.global_cpu_usage(),
            cores: sys.cpus().len(),
            load: [la.one, la.five, la.fifteen],
            mem_used: sys.used_memory(),
            mem_total: sys.total_memory(),
            swap_used: sys.used_swap(),
            swap_total: sys.total_swap(),
            disk_free: disk.0,
            disk_total: disk.1,
            net_rx: (rx as f64 / secs) as u64,
            net_tx: (tx_bytes as f64 / secs) as u64,
            ..Default::default()
        };

        let table = sys.processes();
        let roots: HashMap<u32, String> = sessions::entries(sessions_dir)
            .into_iter()
            .filter(|(pid, _)| *pid > 0 && table.contains_key(&sysinfo::Pid::from_u32(*pid as u32)))
            .map(|(pid, id)| (pid as u32, id))
            .collect();
        let parents: HashMap<u32, u32> =
            table.iter().filter_map(|(pid, p)| Some((pid.as_u32(), p.parent()?.as_u32()))).collect();
        let root_set: HashSet<u32> = roots.keys().copied().collect();
        for (pid, root) in owners(&parents, &root_set) {
            let Some(p) = table.get(&sysinfo::Pid::from_u32(pid)) else { continue };
            for t in [snap.per_session.entry(roots[&root].clone()).or_default(), &mut snap.claude] {
                t.procs += 1;
                t.cpu += p.cpu_usage();
                t.rss += p.memory();
            }
        }
        snap.sessions = roots.len();
        if tx.send(Msg::Sys(Box::new(snap))).is_err() {
            return;
        }
    }
}

/// Every pid that is a root or descends from one → its nearest root.
fn owners(parents: &HashMap<u32, u32>, roots: &HashSet<u32>) -> HashMap<u32, u32> {
    let mut out = HashMap::new();
    for &pid in parents.keys().chain(roots) {
        let mut p = pid;
        // bounded walk: guards against parent cycles from pid reuse
        for _ in 0..64 {
            if roots.contains(&p) {
                out.insert(pid, p);
                break;
            }
            match parents.get(&p) {
                Some(&q) if q != p => p = q,
                _ => break,
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_nearest_root() {
        // 1 → 10 (claude) → 11 → 12 ; 10 → 20 (nested claude) → 21 ; 1 → 30 (unrelated)
        let parents = HashMap::from([(10, 1), (11, 10), (12, 11), (20, 10), (21, 20), (30, 1), (40, 40)]);
        let roots = HashSet::from([10, 20]);
        let got = owners(&parents, &roots);
        assert_eq!(got.get(&12), Some(&10));
        assert_eq!(got.get(&10), Some(&10));
        assert_eq!(got.get(&21), Some(&20));
        assert_eq!(got.get(&20), Some(&20));
        assert_eq!(got.get(&30), None);
        assert_eq!(got.get(&40), None);
        assert_eq!(got.len(), 5);
    }
}
