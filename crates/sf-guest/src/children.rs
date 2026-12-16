use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex, PoisonError},
};

use nix::sys::wait::{WaitPidFlag, waitpid};
use nix::unistd::Pid;

static TRACKED: LazyLock<Mutex<HashSet<i32>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Keeps a directly spawned child out of the orphan reaper's reach.
pub(crate) struct TrackedChild {
    pid: Option<i32>,
}

impl TrackedChild {
    /// Starts tracking `pid` until the guard is dropped.
    pub(crate) fn new(pid: u32) -> Self {
        let Some(pid) = i32::try_from(pid).ok() else {
            return Self { pid: None };
        };
        TRACKED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(pid);
        Self { pid: Some(pid) }
    }
}

impl Drop for TrackedChild {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            TRACKED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&pid);
        }
    }
}

/// Periodically reaps zombie processes reparented to this process.
pub(crate) fn spawn_reaper() {
    tokio::spawn(async move {
        loop {
            reap_orphans();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    });
}

fn reap_orphans() {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[close + 2..].split_whitespace();
        let Some(state) = fields.next() else {
            continue;
        };
        let Some(ppid) = fields.next().and_then(|value| value.parse::<i32>().ok()) else {
            continue;
        };
        if state != "Z" || ppid != 1 {
            continue;
        }
        let tracked = TRACKED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&pid);
        if tracked {
            continue;
        }
        let _ = waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG));
    }
}
