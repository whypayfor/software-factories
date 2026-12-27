//! Pushes the memory of one test VM into compressed swap, and nowhere else.

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

const MIB: u64 = 1024 * 1024;
/// Compressed swap that stays free for the rest of the machine.
const SPARE_BYTES: u64 = 512 * MIB;

/// Writes a program into `dir` that starts Firecracker in a user scope of its own.
///
/// Returns `None`, and says why, when this machine cannot run the swap tests.
pub(crate) fn firecracker_in_own_scope(dir: &Path, firecracker: &Path) -> Option<PathBuf> {
    std::fs::create_dir_all(dir).expect("create directory for the firecracker wrapper");
    let wrapper = dir.join("firecracker-in-scope");
    let script = format!(
        "#!/bin/sh\nexport XDG_RUNTIME_DIR=\"${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}\"\n\
         exec systemd-run --user --scope --quiet --collect -- '{}' \"$@\"\n",
        firecracker.display()
    );
    std::fs::write(&wrapper, script).expect("write firecracker wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700))
        .expect("make firecracker wrapper executable");
    let works = Command::new(&wrapper)
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success());
    if !works {
        eprintln!("skipped: cannot start firecracker in a user scope");
        return None;
    }
    has_room(256 * MIB).then_some(wrapper)
}

/// Whether `bytes` fit in compressed swap, which must be the swap used first.
fn has_room(bytes: u64) -> bool {
    let swaps = std::fs::read_to_string("/proc/swaps").unwrap_or_default();
    let first = swaps
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [name, _, size, used, priority] = fields[..] else {
                return None;
            };
            let number = |text: &str| text.parse::<i64>().ok();
            Some((
                number(priority)?,
                name.to_owned(),
                number(size)? - number(used)?,
            ))
        })
        .max();
    let room = match first {
        Some((_, name, free_kib)) if name.starts_with("/dev/zram") => {
            u64::try_from(free_kib).unwrap_or(0) * 1024
        }
        _ => 0,
    };
    let fits = room >= bytes + SPARE_BYTES;
    if !fits {
        eprintln!(
            "skipped: compressed swap has {} MiB free, not enough for {} MiB",
            room / MIB,
            bytes / MIB
        );
    }
    fits
}

/// Asks the kernel to swap out up to `bytes` of process `pid`'s scope.
///
/// Returns `false`, without swapping, when they might not fit in compressed swap.
pub(crate) fn reclaim(pid: u32, bytes: u64) -> bool {
    if !has_room(bytes) {
        return false;
    }
    let groups =
        std::fs::read_to_string(format!("/proc/{pid}/cgroup")).expect("read control group");
    let group = groups
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .expect("process is in a unified control group");
    assert!(
        group.ends_with(".scope"),
        "firecracker must run alone in its scope, not in {group}"
    );
    let _ = std::fs::write(
        format!("/sys/fs/cgroup{group}/memory.reclaim"),
        format!("{bytes} swappiness=200"),
    );
    true
}

/// Bytes of process `pid` that are swapped out.
pub(crate) fn swapped_bytes(pid: u32) -> u64 {
    let status =
        std::fs::read_to_string(format!("/proc/{pid}/status")).expect("read process status");
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmSwap:"))
        .and_then(|value| value.trim().strip_suffix(" kB"))
        .and_then(|value| value.trim().parse::<u64>().ok())
        .expect("status has VmSwap")
        * 1024
}
