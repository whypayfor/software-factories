//! Host process CPU time readings for the suspend quiet check.

use std::path::PathBuf;

use sf_core::ids::ComputerId;

use crate::dispatch::CpuTimeReader;

const DEFAULT_CLOCK_TICKS_PER_SECOND: u64 = 100;

/// Reads CPU time from the Firecracker process serving a computer.
#[derive(Debug, Clone)]
pub struct FirecrackerCpuTime {
    vms_dir: PathBuf,
}

impl FirecrackerCpuTime {
    /// Creates a reader for Firecracker computers stored under `vms_dir`.
    pub fn new(vms_dir: PathBuf) -> Self {
        Self { vms_dir }
    }

    fn pid_for(&self, computer_id: ComputerId) -> Option<u32> {
        let api_sock = self.vms_dir.join(computer_id.to_string()).join("api.sock");
        let needle = api_sock.as_os_str().as_encoded_bytes();
        let entries = std::fs::read_dir("/proc").ok()?;
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == 0 {
                continue;
            }
            let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            if cmdline_has_api_sock(&cmdline, needle) {
                return Some(pid);
            }
        }
        None
    }
}

impl CpuTimeReader for FirecrackerCpuTime {
    fn cpu_millis(&self, computer_id: ComputerId) -> Option<u64> {
        let pid = self.pid_for(computer_id)?;
        let ticks = process_cpu_ticks(pid)?;
        Some(ticks_to_millis(ticks, clock_ticks_per_second()))
    }
}

fn cmdline_has_api_sock(cmdline: &[u8], api_sock: &[u8]) -> bool {
    if api_sock.is_empty() {
        return false;
    }
    let mut args = cmdline.split(|byte| *byte == 0);
    while let Some(arg) = args.next() {
        if arg == b"--api-sock" && args.next() == Some(api_sock) {
            return true;
        }
    }
    false
}

fn process_cpu_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_cpu_ticks(&stat)
}

fn parse_cpu_ticks(stat: &str) -> Option<u64> {
    let comm_end = stat.rfind(')')?;
    let fields: Vec<&str> = stat[comm_end + 1..].split_whitespace().collect();
    let utime = fields.get(11)?.parse::<u64>().ok()?;
    let stime = fields.get(12)?.parse::<u64>().ok()?;
    Some(utime.saturating_add(stime))
}

fn clock_ticks_per_second() -> u64 {
    nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|value| u64::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_CLOCK_TICKS_PER_SECOND)
}

fn ticks_to_millis(ticks: u64, ticks_per_second: u64) -> u64 {
    if ticks_per_second == 0 {
        return 0;
    }
    ticks.saturating_mul(1000) / ticks_per_second
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_utime_and_stime_after_the_comm_field() {
        let stat = "1234 (firecracker) S 1 2 3 4 5 6 7 8 9 10 250 75 0 0 20 0 1 0 100 0";
        assert_eq!(parse_cpu_ticks(stat), Some(325));
    }

    #[test]
    fn comm_with_spaces_and_parentheses_is_skipped() {
        let stat = "7 (fire (cracker) vm) R 1 2 3 4 5 6 7 8 9 10 12 8 0 0 20 0 1 0 100 0";
        assert_eq!(parse_cpu_ticks(stat), Some(20));
    }

    #[test]
    fn converts_ticks_to_milliseconds() {
        assert_eq!(ticks_to_millis(325, 100), 3250);
        assert_eq!(ticks_to_millis(1, 250), 4);
    }

    #[test]
    fn cmdline_matches_the_exact_api_socket_path() {
        let cmdline = b"firecracker\0--api-sock\0/vms/cmp-one/api.sock\0--id\0one\0";
        assert!(cmdline_has_api_sock(cmdline, b"/vms/cmp-one/api.sock"));
        assert!(!cmdline_has_api_sock(cmdline, b"/vms/cmp-two/api.sock"));
        assert!(!cmdline_has_api_sock(
            b"firecracker\0--api-sock=/vms/cmp-one/api.sock\0",
            b"/vms/cmp-one/api.sock"
        ));
    }
}
