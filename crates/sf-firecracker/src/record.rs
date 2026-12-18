//! Versioned per-computer records and the adoption decision.

use std::{io::Write, path::Path};

use serde::{Deserialize, Serialize};
use sf_core::{compute::ComputerSpec, ids::ComputerId};

use crate::api::{InstanceInfo, InstanceState};

pub(crate) const RECORD_FORMAT: u32 = 1;
pub(crate) const RECORD_FILE: &str = "computer.json";
const RECORD_TMP_FILE: &str = "computer.json.tmp";

/// Lifecycle state stored in a computer record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedState {
    /// The computer has no running process.
    Stopped,
    /// The computer is running.
    Running,
    /// The computer is paused.
    Paused,
}

/// Versioned facts about one computer kept on disk for adoption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ComputerRecord {
    /// Record schema version.
    pub(crate) format: u32,
    /// The computer this record describes.
    pub(crate) computer_id: ComputerId,
    /// The spec the computer was created with.
    pub(crate) spec: ComputerSpec,
    /// Resolved digest of the OCI image it booted from, when known.
    #[serde(default)]
    pub(crate) resolved_digest: Option<String>,
    /// Firecracker binary that started the process.
    pub(crate) firecracker_bin: String,
    /// Firecracker version reported by the process.
    #[serde(default)]
    pub(crate) firecracker_version: Option<String>,
    /// Process id of the Firecracker process.
    #[serde(default)]
    pub(crate) pid: Option<u32>,
    /// Start time of the process from `/proc/<pid>/stat` field 22.
    #[serde(default)]
    pub(crate) pid_start_ticks: Option<u64>,
    /// Host boot id when the process was started.
    #[serde(default)]
    pub(crate) host_boot_id: Option<String>,
    /// Last recorded lifecycle state.
    pub(crate) state: RecordedState,
}

/// Result of reading and parsing a computer record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecordLookup {
    /// No record file exists.
    Missing,
    /// The record is unreadable or malformed.
    Invalid,
    /// The record was written with an unsupported format version.
    UnsupportedFormat(u32),
    /// A record with a known format.
    Valid(Box<ComputerRecord>),
}

#[derive(Debug, Deserialize)]
struct FormatProbe {
    format: Option<u32>,
}

/// Facts about a process read from `/proc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProcFacts {
    /// Start time from `/proc/<pid>/stat` field 22.
    pub(crate) start_ticks: u64,
    /// Whether `/proc/<pid>/cmdline` contains the computer's API socket path.
    pub(crate) cmdline_contains_api_sock: bool,
}

/// Identity and state returned by the Firecracker API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApiAnswer {
    /// Instance id reported by `GET /`.
    pub(crate) id: String,
    /// Instance state reported by `GET /`.
    pub(crate) state: InstanceState,
}

impl ApiAnswer {
    /// Builds an answer from the Firecracker instance info response.
    pub(crate) fn from_info(info: InstanceInfo) -> Self {
        Self {
            id: info.id,
            state: info.state,
        }
    }
}

/// What start-up should do with one computer directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The recorded process is alive and belongs to this computer.
    Adopt,
    /// The computer is not alive and can be cleaned up.
    Dead,
    /// A live process or API socket belongs to something else.
    Foreign,
}

/// Reads a host boot id from `/proc`.
pub(crate) fn read_host_boot_id() -> std::io::Result<String> {
    let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(text.trim().to_owned())
}

/// Parses record bytes into a lookup result.
pub(crate) fn parse_record_bytes(bytes: &[u8]) -> RecordLookup {
    let Ok(probe) = serde_json::from_slice::<FormatProbe>(bytes) else {
        return RecordLookup::Invalid;
    };
    let Some(format) = probe.format else {
        return RecordLookup::Invalid;
    };
    if format != RECORD_FORMAT {
        return RecordLookup::UnsupportedFormat(format);
    }
    match serde_json::from_slice::<ComputerRecord>(bytes) {
        Ok(record) => RecordLookup::Valid(Box::new(record)),
        Err(_) => RecordLookup::Invalid,
    }
}

/// Reads and parses the record in a computer directory.
pub(crate) fn read_record(dir: &Path) -> RecordLookup {
    match std::fs::read(dir.join(RECORD_FILE)) {
        Ok(bytes) => parse_record_bytes(&bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => RecordLookup::Missing,
        Err(_) => RecordLookup::Invalid,
    }
}

/// Writes a record atomically: temporary file, fsync, rename, fsync directory.
pub(crate) fn write_record(dir: &Path, record: &ComputerRecord) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    let tmp_path = dir.join(RECORD_TMP_FILE);
    let record_path = dir.join(RECORD_FILE);
    {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp_path, &record_path)?;
    let directory = std::fs::File::open(dir)?;
    directory.sync_all()?;
    Ok(())
}

struct PidStat {
    state: char,
    start_ticks: u64,
}

fn parse_pid_stat(stat: &str) -> Option<PidStat> {
    let comm_end = stat.rfind(')')?;
    let fields: Vec<&str> = stat[comm_end + 1..].split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let start_ticks = fields.get(19)?.parse().ok()?;
    Some(PidStat { state, start_ticks })
}

fn read_pid_stat(pid: u32) -> Option<PidStat> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_pid_stat(&stat)
}

/// Reads a live process's start time, treating zombies as gone.
pub(crate) fn read_pid_start_ticks(pid: u32) -> Option<u64> {
    let stat = read_pid_stat(pid)?;
    if matches!(stat.state, 'Z' | 'X' | 'x') {
        return None;
    }
    Some(stat.start_ticks)
}

/// Reads `/proc` facts used to verify that a recorded pid is still ours.
pub(crate) fn read_proc_facts(pid: u32, api_sock: &Path) -> Option<ProcFacts> {
    let stat = read_pid_stat(pid)?;
    if matches!(stat.state, 'Z' | 'X' | 'x') {
        return None;
    }
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let needle = api_sock.as_os_str().as_encoded_bytes();
    let cmdline_contains_api_sock =
        !needle.is_empty() && cmdline.windows(needle.len()).any(|window| window == needle);
    Some(ProcFacts {
        start_ticks: stat.start_ticks,
        cmdline_contains_api_sock,
    })
}

/// Decides whether a computer directory should be adopted or cleaned up.
pub(crate) fn decide(
    expected_id: ComputerId,
    record: &RecordLookup,
    host_boot_id: &str,
    proc_facts: Option<&ProcFacts>,
    api_answer: Option<&ApiAnswer>,
) -> Decision {
    let RecordLookup::Valid(record) = record else {
        return Decision::Dead;
    };
    if record.computer_id != expected_id {
        return Decision::Dead;
    }
    if record.host_boot_id.as_deref() != Some(host_boot_id) {
        return Decision::Dead;
    }
    let (Some(_), Some(pid_start_ticks)) = (record.pid, record.pid_start_ticks) else {
        return Decision::Dead;
    };
    let Some(proc_facts) = proc_facts else {
        return Decision::Dead;
    };
    if proc_facts.start_ticks != pid_start_ticks {
        return Decision::Dead;
    }
    if !proc_facts.cmdline_contains_api_sock {
        return Decision::Foreign;
    }
    let Some(api_answer) = api_answer else {
        return Decision::Dead;
    };
    if api_answer.id != expected_id.as_uuid().simple().to_string() {
        return Decision::Foreign;
    }
    match api_answer.state {
        InstanceState::Running | InstanceState::Paused => Decision::Adopt,
        InstanceState::NotStarted => Decision::Dead,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::*;

    fn sample_record(id: ComputerId, host_boot_id: &str) -> ComputerRecord {
        ComputerRecord {
            format: RECORD_FORMAT,
            computer_id: id,
            spec: ComputerSpec {
                boot: sf_core::compute::BootSource::Oci {
                    reference: "local".to_owned(),
                    digest: "sha256:0".to_owned(),
                },
                resources: sf_core::compute::Resources {
                    vcpus: 1,
                    memory_mib: 256,
                    disk_gib: 2,
                },
                retention: sf_core::compute::Retention::Ephemeral { ttl_secs: 60 },
                egress: sf_core::compute::EgressPolicy::default(),
                env: std::collections::BTreeMap::new(),
                min_isolation: sf_core::compute::IsolationLevel::MicroVm,
                arch: None,
                node_selector: std::collections::BTreeMap::new(),
            },
            resolved_digest: Some("sha256:abc".to_owned()),
            firecracker_bin: "/bin/firecracker".to_owned(),
            firecracker_version: Some("1.18.0".to_owned()),
            pid: Some(4242),
            pid_start_ticks: Some(111),
            host_boot_id: Some(host_boot_id.to_owned()),
            state: RecordedState::Running,
        }
    }

    #[test]
    fn adoption_decision_covers_live_foreign_and_dead_cases() {
        let id = ComputerId::new();
        let record = sample_record(id, "boot-a");
        let bytes = serde_json::to_vec(&record).expect("record serializes");
        let valid = parse_record_bytes(&bytes);
        let live_facts = ProcFacts {
            start_ticks: 111,
            cmdline_contains_api_sock: true,
        };
        let live_answer = ApiAnswer {
            id: id.as_uuid().simple().to_string(),
            state: InstanceState::Running,
        };
        struct Case {
            name: &'static str,
            record: RecordLookup,
            boot_id: &'static str,
            proc_facts: Option<ProcFacts>,
            api_answer: Option<ApiAnswer>,
            expected: Decision,
        }
        let cases = vec![
            Case {
                name: "live vm",
                record: valid.clone(),
                boot_id: "boot-a",
                proc_facts: Some(live_facts),
                api_answer: Some(live_answer.clone()),
                expected: Decision::Adopt,
            },
            Case {
                name: "reused pid",
                record: valid.clone(),
                boot_id: "boot-a",
                proc_facts: Some(ProcFacts {
                    start_ticks: 222,
                    cmdline_contains_api_sock: true,
                }),
                api_answer: Some(live_answer.clone()),
                expected: Decision::Dead,
            },
            Case {
                name: "pid alive without socket path",
                record: valid.clone(),
                boot_id: "boot-a",
                proc_facts: Some(ProcFacts {
                    start_ticks: 111,
                    cmdline_contains_api_sock: false,
                }),
                api_answer: Some(live_answer.clone()),
                expected: Decision::Foreign,
            },
            Case {
                name: "different boot id",
                record: valid.clone(),
                boot_id: "boot-b",
                proc_facts: Some(live_facts),
                api_answer: Some(live_answer.clone()),
                expected: Decision::Dead,
            },
            Case {
                name: "api answers another id",
                record: valid.clone(),
                boot_id: "boot-a",
                proc_facts: Some(live_facts),
                api_answer: Some(ApiAnswer {
                    id: ComputerId::new().as_uuid().simple().to_string(),
                    state: InstanceState::Running,
                }),
                expected: Decision::Foreign,
            },
            Case {
                name: "missing record",
                record: RecordLookup::Missing,
                boot_id: "boot-a",
                proc_facts: None,
                api_answer: None,
                expected: Decision::Dead,
            },
            Case {
                name: "newer format",
                record: parse_record_bytes(
                    &serde_json::to_vec(&json!({
                        "format": RECORD_FORMAT + 1,
                        "computer_id": id.to_string(),
                    }))
                    .expect("json serializes"),
                ),
                boot_id: "boot-a",
                proc_facts: Some(live_facts),
                api_answer: Some(live_answer.clone()),
                expected: Decision::Dead,
            },
            Case {
                name: "truncated record",
                record: parse_record_bytes(b"{\"format\":1,\"computer_id\":\""),
                boot_id: "boot-a",
                proc_facts: Some(live_facts),
                api_answer: Some(live_answer),
                expected: Decision::Dead,
            },
        ];
        for case in cases {
            let actual = decide(
                id,
                &case.record,
                case.boot_id,
                case.proc_facts.as_ref(),
                case.api_answer.as_ref(),
            );
            assert_eq!(actual, case.expected, "case: {}", case.name);
        }
    }

    #[test]
    fn interrupted_record_write_leaves_previous_record_readable() {
        static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
        let counter = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sf-firecracker-record-test-{}-{counter}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let id = ComputerId::new();
        let first = sample_record(id, "boot-a");
        write_record(&dir, &first).expect("write first record");
        let truncated = serde_json::to_vec(&first).expect("record serializes");
        std::fs::write(dir.join(RECORD_TMP_FILE), &truncated[..truncated.len() / 2])
            .expect("write truncated temporary record");
        assert_eq!(
            read_record(&dir),
            RecordLookup::Valid(Box::new(first.clone()))
        );
        let mut second = first;
        second.state = RecordedState::Paused;
        write_record(&dir, &second).expect("replace record");
        assert_eq!(read_record(&dir), RecordLookup::Valid(Box::new(second)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
