//! Versioned per-computer records and the adoption decision.

use std::{io::Write, path::Path};

use serde::{Deserialize, Serialize};
use sf_compute::BackendError;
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
    /// The computer's memory and state were written to snapshot files.
    Suspended,
    /// The computer process exited unexpectedly and its disk was kept.
    Crashed,
}

/// File names of one recorded snapshot in a computer directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecordedSnapshot {
    /// File name of the microVM state file.
    pub(crate) vmstate_file: String,
    /// File name of the guest memory file.
    pub(crate) mem_file: String,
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
    /// SHA-256 of the agent image linked into the computer directory, when known.
    #[serde(default)]
    pub(crate) agent_image_digest: Option<String>,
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
    /// Snapshot files written by the last suspend.
    #[serde(default)]
    pub(crate) snapshot: Option<RecordedSnapshot>,
    /// Memory file currently mapped by a resumed microVM.
    #[serde(default)]
    pub(crate) mapped_mem_file: Option<String>,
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
    /// The computer is not alive and its disk must be kept for a restart.
    Crashed {
        /// The adoption check that failed.
        reason: &'static str,
    },
    /// The computer was stopped on purpose; its disk is kept and it stays stopped.
    Stopped,
    /// The computer was suspended and its snapshot can be resumed.
    Suspended,
    /// The directory has no readable record and can be removed.
    Remove,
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
        return Decision::Remove;
    };
    if record.computer_id != expected_id {
        return Decision::Crashed {
            reason: "record is for another computer",
        };
    }
    if record.state == RecordedState::Stopped {
        return Decision::Stopped;
    }
    match record.host_boot_id.as_deref() {
        None => {
            return Decision::Crashed {
                reason: "record has no host boot id",
            };
        }
        Some(recorded) if recorded != host_boot_id => {
            return Decision::Crashed {
                reason: "host boot id does not match record",
            };
        }
        Some(_) => {}
    }
    if record.state == RecordedState::Suspended {
        return if record.snapshot.is_some() {
            Decision::Suspended
        } else {
            Decision::Crashed {
                reason: "record has no snapshot",
            }
        };
    }
    let (Some(_), Some(pid_start_ticks)) = (record.pid, record.pid_start_ticks) else {
        return Decision::Crashed {
            reason: "record has no firecracker process",
        };
    };
    let Some(proc_facts) = proc_facts else {
        return Decision::Crashed {
            reason: "firecracker process is not running",
        };
    };
    if proc_facts.start_ticks != pid_start_ticks {
        return Decision::Crashed {
            reason: "firecracker process start time does not match record",
        };
    }
    if !proc_facts.cmdline_contains_api_sock {
        return Decision::Crashed {
            reason: "process command line does not contain the api socket",
        };
    }
    let Some(api_answer) = api_answer else {
        return Decision::Crashed {
            reason: "firecracker api did not answer",
        };
    };
    if api_answer.id != expected_id.as_uuid().simple().to_string() {
        return Decision::Crashed {
            reason: "firecracker api reported another computer id",
        };
    }
    match api_answer.state {
        InstanceState::Running | InstanceState::Paused => Decision::Adopt,
        InstanceState::NotStarted => Decision::Crashed {
            reason: "firecracker instance is not started",
        },
    }
}

/// Returns the snapshot state and memory file names for a snapshot number.
pub(crate) fn snapshot_file_names(number: u32) -> (String, String) {
    (
        format!("snap-{number}.vmstate"),
        format!("snap-{number}.mem"),
    )
}

/// Returns the consumed marker file name for a snapshot state file.
pub(crate) fn consumed_vmstate_name(vmstate_file: &str) -> String {
    format!("{vmstate_file}.consumed")
}

fn snapshot_number_from_name(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("snap-")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    if !matches!(rest[digits.len()..].chars().next(), Some('.')) {
        return None;
    }
    digits.parse().ok()
}

/// Chooses a snapshot number whose files have not been used and are not mapped.
pub(crate) fn next_snapshot_number(
    existing_names: impl IntoIterator<Item = String>,
    mapped_mem_file: Option<&str>,
) -> u32 {
    let mut highest = 0_u32;
    for name in existing_names {
        if let Some(number) = snapshot_number_from_name(&name) {
            highest = highest.max(number);
        }
    }
    if let Some(number) = mapped_mem_file.and_then(snapshot_number_from_name) {
        highest = highest.max(number);
    }
    highest.saturating_add(1).max(1)
}

/// Selects the recorded snapshot only when its files are present and unconsumed.
pub(crate) fn loadable_snapshot<'a>(
    record: &'a ComputerRecord,
    files: &[String],
) -> Option<&'a RecordedSnapshot> {
    let snapshot = record.snapshot.as_ref()?;
    let consumed = consumed_vmstate_name(&snapshot.vmstate_file);
    let has_vmstate = files.iter().any(|name| name == &snapshot.vmstate_file);
    let has_memory = files.iter().any(|name| name == &snapshot.mem_file);
    let is_consumed = files.iter().any(|name| name == &consumed);
    (has_vmstate && has_memory && !is_consumed).then_some(snapshot)
}

/// Checks that the available Firecracker and agent image match the snapshot.
pub(crate) fn check_resume_compatible(
    record: &ComputerRecord,
    available_version: &str,
    available_digest: Option<&str>,
) -> Result<(), BackendError> {
    let recorded_version = record.firecracker_version.as_deref();
    if recorded_version != Some(available_version) {
        return Err(BackendError::IncompatibleSnapshot(format!(
            "snapshot firecracker version {} does not match available {}",
            recorded_version.unwrap_or("unknown"),
            available_version
        )));
    }
    match (record.agent_image_digest.as_deref(), available_digest) {
        (Some(recorded), Some(available)) if recorded == available => Ok(()),
        (Some(recorded), Some(available)) => Err(BackendError::IncompatibleSnapshot(format!(
            "snapshot agent image digest {recorded} does not match available {available}"
        ))),
        (Some(recorded), None) => Err(BackendError::IncompatibleSnapshot(format!(
            "snapshot requires agent image {recorded} but none is configured"
        ))),
        (None, _) => Err(BackendError::IncompatibleSnapshot(
            "snapshot has no recorded agent image digest".to_owned(),
        )),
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
            agent_image_digest: Some("a".repeat(64)),
            firecracker_bin: "/bin/firecracker".to_owned(),
            firecracker_version: Some("1.18.0".to_owned()),
            pid: Some(4242),
            pid_start_ticks: Some(111),
            host_boot_id: Some(host_boot_id.to_owned()),
            snapshot: None,
            mapped_mem_file: None,
            state: RecordedState::Running,
        }
    }

    #[test]
    fn adoption_decision_covers_live_crashed_and_unreadable_cases() {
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
        let mut stopped = record.clone();
        stopped.state = RecordedState::Stopped;
        stopped.pid = None;
        stopped.pid_start_ticks = None;
        let stopped = parse_record_bytes(&serde_json::to_vec(&stopped).expect("serializes"));
        assert_eq!(
            decide(id, &stopped, "boot-a", None, None),
            Decision::Stopped
        );
        assert_eq!(
            decide(id, &stopped, "boot-b", None, None),
            Decision::Stopped
        );
        let mut no_process = record.clone();
        no_process.pid = None;
        no_process.pid_start_ticks = None;
        let mut no_boot_id = record.clone();
        no_boot_id.host_boot_id = None;
        let mut other_computer = record.clone();
        other_computer.computer_id = ComputerId::new();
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
                name: "paused vm",
                record: valid.clone(),
                boot_id: "boot-a",
                proc_facts: Some(live_facts),
                api_answer: Some(ApiAnswer {
                    id: id.as_uuid().simple().to_string(),
                    state: InstanceState::Paused,
                }),
                expected: Decision::Adopt,
            },
            Case {
                name: "process missing",
                record: valid.clone(),
                boot_id: "boot-a",
                proc_facts: None,
                api_answer: None,
                expected: Decision::Crashed {
                    reason: "firecracker process is not running",
                },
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
                expected: Decision::Crashed {
                    reason: "firecracker process start time does not match record",
                },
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
                expected: Decision::Crashed {
                    reason: "process command line does not contain the api socket",
                },
            },
            Case {
                name: "different boot id",
                record: valid.clone(),
                boot_id: "boot-b",
                proc_facts: Some(live_facts),
                api_answer: Some(live_answer.clone()),
                expected: Decision::Crashed {
                    reason: "host boot id does not match record",
                },
            },
            Case {
                name: "missing boot id",
                record: RecordLookup::Valid(Box::new(no_boot_id)),
                boot_id: "boot-a",
                proc_facts: None,
                api_answer: None,
                expected: Decision::Crashed {
                    reason: "record has no host boot id",
                },
            },
            Case {
                name: "missing process record",
                record: RecordLookup::Valid(Box::new(no_process)),
                boot_id: "boot-a",
                proc_facts: None,
                api_answer: None,
                expected: Decision::Crashed {
                    reason: "record has no firecracker process",
                },
            },
            Case {
                name: "record names another computer",
                record: RecordLookup::Valid(Box::new(other_computer)),
                boot_id: "boot-a",
                proc_facts: Some(live_facts),
                api_answer: Some(live_answer.clone()),
                expected: Decision::Crashed {
                    reason: "record is for another computer",
                },
            },
            Case {
                name: "api does not answer",
                record: valid.clone(),
                boot_id: "boot-a",
                proc_facts: Some(live_facts),
                api_answer: None,
                expected: Decision::Crashed {
                    reason: "firecracker api did not answer",
                },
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
                expected: Decision::Crashed {
                    reason: "firecracker api reported another computer id",
                },
            },
            Case {
                name: "api instance not started",
                record: valid.clone(),
                boot_id: "boot-a",
                proc_facts: Some(live_facts),
                api_answer: Some(ApiAnswer {
                    id: id.as_uuid().simple().to_string(),
                    state: InstanceState::NotStarted,
                }),
                expected: Decision::Crashed {
                    reason: "firecracker instance is not started",
                },
            },
            Case {
                name: "missing record",
                record: RecordLookup::Missing,
                boot_id: "boot-a",
                proc_facts: None,
                api_answer: None,
                expected: Decision::Remove,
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
                expected: Decision::Remove,
            },
            Case {
                name: "truncated record",
                record: parse_record_bytes(b"{\"format\":1,\"computer_id\":\""),
                boot_id: "boot-a",
                proc_facts: Some(live_facts),
                api_answer: Some(live_answer),
                expected: Decision::Remove,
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
    fn record_round_trip_preserves_snapshot_and_image_fields() {
        let id = ComputerId::new();
        let mut record = sample_record(id, "boot-a");
        record.state = RecordedState::Suspended;
        record.pid = None;
        record.pid_start_ticks = None;
        record.snapshot = Some(RecordedSnapshot {
            vmstate_file: "snap-2.vmstate".to_owned(),
            mem_file: "snap-2.mem".to_owned(),
        });
        record.mapped_mem_file = Some("snap-1.mem".to_owned());
        let bytes = serde_json::to_vec(&record).expect("record serializes");
        let parsed = parse_record_bytes(&bytes);
        assert_eq!(parsed, RecordLookup::Valid(Box::new(record.clone())));
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("record is json");
        assert_eq!(json["state"], "suspended");
        assert_eq!(json["snapshot"]["vmstate_file"], "snap-2.vmstate");
        assert_eq!(json["snapshot"]["mem_file"], "snap-2.mem");
        assert_eq!(json["agent_image_digest"], "a".repeat(64));
        assert_eq!(json["mapped_mem_file"], "snap-1.mem");
    }

    #[test]
    fn old_record_without_new_fields_loads() {
        let id = ComputerId::new();
        let record = sample_record(id, "boot-a");
        let mut json = serde_json::to_value(&record).expect("record serializes");
        let object = json.as_object_mut().expect("record is an object");
        object.remove("agent_image_digest");
        object.remove("snapshot");
        object.remove("mapped_mem_file");
        let bytes = serde_json::to_vec(&json).expect("old record serializes");
        let parsed = parse_record_bytes(&bytes);
        let RecordLookup::Valid(loaded) = parsed else {
            panic!("old record should load, got {parsed:?}");
        };
        assert_eq!(loaded.computer_id, id);
        assert_eq!(loaded.firecracker_version.as_deref(), Some("1.18.0"));
        assert_eq!(loaded.agent_image_digest, None);
        assert_eq!(loaded.snapshot, None);
        assert_eq!(loaded.mapped_mem_file, None);
    }

    #[test]
    fn snapshot_names_advance_and_never_reuse_a_mapped_memory_file() {
        let names = vec![
            "disk.ext4".to_owned(),
            "snap-1.vmstate".to_owned(),
            "snap-1.mem".to_owned(),
        ];
        let second = next_snapshot_number(names.clone(), Some("snap-1.mem"));
        assert_eq!(second, 2);
        let (vmstate, mem) = snapshot_file_names(second);
        assert_eq!(vmstate, "snap-2.vmstate");
        assert_eq!(mem, "snap-2.mem");
        assert_ne!(mem, "snap-1.mem");
        let mut names = names;
        names.push(consumed_vmstate_name("snap-1.vmstate"));
        names.push(vmstate);
        names.push(mem);
        let third = next_snapshot_number(names, Some("snap-2.mem"));
        assert_eq!(third, 3);
        assert_eq!(
            snapshot_file_names(third),
            ("snap-3.vmstate".to_owned(), "snap-3.mem".to_owned())
        );
        assert_eq!(next_snapshot_number(Vec::new(), None), 1);
        assert_ne!(snapshot_file_names(2).1, "snap-1.mem");
    }

    #[test]
    fn consumed_snapshot_is_not_selected_for_loading() {
        let id = ComputerId::new();
        let mut record = sample_record(id, "boot-a");
        record.state = RecordedState::Suspended;
        record.pid = None;
        record.pid_start_ticks = None;
        record.snapshot = Some(RecordedSnapshot {
            vmstate_file: "snap-1.vmstate".to_owned(),
            mem_file: "snap-1.mem".to_owned(),
        });
        let active = vec!["snap-1.vmstate".to_owned(), "snap-1.mem".to_owned()];
        assert_eq!(
            loadable_snapshot(&record, &active),
            record.snapshot.as_ref()
        );
        let consumed = vec![
            "snap-1.vmstate.consumed".to_owned(),
            "snap-1.mem".to_owned(),
        ];
        assert_eq!(loadable_snapshot(&record, &consumed), None);
        let both = vec![
            "snap-1.vmstate".to_owned(),
            "snap-1.vmstate.consumed".to_owned(),
            "snap-1.mem".to_owned(),
        ];
        assert_eq!(loadable_snapshot(&record, &both), None);
    }

    #[test]
    fn resume_compatibility_reports_incompatible_snapshot_and_keeps_record_suspended() {
        let id = ComputerId::new();
        let mut record = sample_record(id, "boot-a");
        record.state = RecordedState::Suspended;
        record.pid = None;
        record.pid_start_ticks = None;
        record.snapshot = Some(RecordedSnapshot {
            vmstate_file: "snap-1.vmstate".to_owned(),
            mem_file: "snap-1.mem".to_owned(),
        });
        let digest = record
            .agent_image_digest
            .clone()
            .expect("sample has digest");
        assert!(check_resume_compatible(&record, "1.18.0", Some(&digest)).is_ok());
        let other_digest = "b".repeat(64);
        let digest_error =
            check_resume_compatible(&record, "1.18.0", Some(&other_digest)).expect_err("mismatch");
        assert!(
            matches!(digest_error, BackendError::IncompatibleSnapshot(_)),
            "expected incompatible snapshot, got {digest_error:?}"
        );
        let version_error =
            check_resume_compatible(&record, "1.17.0", Some(&digest)).expect_err("mismatch");
        assert!(
            matches!(version_error, BackendError::IncompatibleSnapshot(_)),
            "expected incompatible snapshot, got {version_error:?}"
        );
        assert_eq!(record.state, RecordedState::Suspended);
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
