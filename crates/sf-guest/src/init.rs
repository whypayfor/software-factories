use std::{fs, os::fd::AsRawFd, os::unix::fs::PermissionsExt, path::Path};

use nix::mount::{MsFlags, mount};

use crate::config::{
    AGENT_DEVICE_PATH, AGENT_MANIFEST_FILE, AGENT_MOUNT_PATH, AgentImage, parse_agent_manifest,
};
use nix::sys::socket::{
    AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType, bind, recv, send,
    socket,
};

const RTM_NEWLINK: u16 = 16;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_ACK: u16 = 4;
const NLMSG_ERROR: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const IFF_UP: u32 = 1;

/// Mounts the virtual filesystems, configures loopback and starts zombie reaping.
pub fn setup_init() -> Result<(), String> {
    for dir in ["/proc", "/sys", "/dev", "/tmp", "/run"] {
        fs::create_dir_all(dir).map_err(|error| format!("failed to create {dir}: {error}"))?;
    }
    mount(
        Some("proc"),
        "/proc",
        Some("proc"),
        MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|error| format!("failed to mount /proc: {error}"))?;
    mount(
        Some("sysfs"),
        "/sys",
        Some("sysfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|error| format!("failed to mount /sys: {error}"))?;
    let _ = mount(
        Some("devtmpfs"),
        "/dev",
        Some("devtmpfs"),
        MsFlags::empty(),
        None::<&str>,
    );
    for dir in ["/dev/pts", "/dev/shm"] {
        fs::create_dir_all(dir).map_err(|error| format!("failed to create {dir}: {error}"))?;
    }
    mount(
        Some("devpts"),
        "/dev/pts",
        Some("devpts"),
        MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|error| format!("failed to mount /dev/pts: {error}"))?;
    mount(
        Some("tmpfs"),
        "/tmp",
        Some("tmpfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|error| format!("failed to mount /tmp: {error}"))?;
    fs::set_permissions("/tmp", fs::Permissions::from_mode(0o1777))
        .map_err(|error| format!("failed to set /tmp permissions: {error}"))?;
    mount(
        Some("tmpfs"),
        "/run",
        Some("tmpfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|error| format!("failed to mount /run: {error}"))?;
    nix::unistd::sethostname("computer")
        .map_err(|error| format!("failed to set hostname: {error}"))?;
    if let Some(parent) = std::path::Path::new("/etc/hosts").parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(
        "/etc/hosts",
        "127.0.0.1 localhost\n127.0.1.1 computer\n::1 localhost\n",
    );
    bring_up_loopback().map_err(|error| format!("failed to bring up loopback: {error}"))?;
    crate::children::spawn_reaper();
    Ok(())
}

/// Mounts the attached agent image read-only at `/nix` when present.
pub fn mount_agent_image() -> AgentImage {
    mount_agent_image_at(Path::new(AGENT_DEVICE_PATH), Path::new(AGENT_MOUNT_PATH))
}

fn mount_agent_image_at(device: &Path, mount_point: &Path) -> AgentImage {
    if !device.exists() {
        return AgentImage::NotMounted;
    }
    if let Err(message) = prepare_mount_point(mount_point) {
        return AgentImage::Unavailable { message };
    }
    if let Err(error) = mount(
        Some(device),
        mount_point,
        Some("ext4"),
        MsFlags::MS_RDONLY,
        None::<&str>,
    ) {
        return AgentImage::Unavailable {
            message: format!(
                "failed to mount the agent image at {}: {error}",
                mount_point.display()
            ),
        };
    }
    match read_agent_manifest(mount_point) {
        Ok(binary) => AgentImage::Available { binary },
        Err(message) => AgentImage::Unavailable { message },
    }
}

fn prepare_mount_point(mount_point: &Path) -> Result<(), String> {
    if mount_point.exists() {
        let metadata = fs::metadata(mount_point)
            .map_err(|error| format!("failed to inspect {}: {error}", mount_point.display()))?;
        if !metadata.is_dir() {
            return Err(format!(
                "agent image cannot be mounted: {} exists and is not a directory",
                mount_point.display()
            ));
        }
        let mut entries = fs::read_dir(mount_point)
            .map_err(|error| format!("failed to read {}: {error}", mount_point.display()))?;
        if entries.next().is_some() {
            return Err(format!(
                "agent image cannot be mounted: the image already has a non-empty {} directory",
                mount_point.display()
            ));
        }
        return Ok(());
    }
    fs::create_dir_all(mount_point)
        .map_err(|error| format!("failed to create {}: {error}", mount_point.display()))
}

fn read_agent_manifest(mount_point: &Path) -> Result<String, String> {
    let manifest_path = mount_point.join(AGENT_MANIFEST_FILE);
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|error| format!("failed to read {}: {error}", manifest_path.display()))?;
    let binary = parse_agent_manifest(&raw)?;
    let relative = binary
        .strip_prefix("/nix/")
        .ok_or_else(|| format!("agent manifest path {binary} must be under /nix"))?;
    if !mount_point.join(relative).is_file() {
        return Err(format!("agent manifest names missing binary {binary}"));
    }
    Ok(binary)
}

fn bring_up_loopback() -> Result<(), String> {
    let fd = socket(
        AddressFamily::Netlink,
        SockType::Raw,
        SockFlag::SOCK_CLOEXEC,
        SockProtocol::NetlinkRoute,
    )
    .map_err(|error| error.to_string())?;
    bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 0)).map_err(|error| error.to_string())?;
    let message = loopback_up_message();
    send(fd.as_raw_fd(), &message, MsgFlags::empty()).map_err(|error| error.to_string())?;
    let mut reply = [0u8; 4096];
    let length =
        recv(fd.as_raw_fd(), &mut reply, MsgFlags::empty()).map_err(|error| error.to_string())?;
    if length >= 20 {
        let kind = u16::from_ne_bytes([reply[4], reply[5]]);
        if kind == NLMSG_ERROR {
            let code = i32::from_ne_bytes([reply[16], reply[17], reply[18], reply[19]]);
            if code != 0 {
                return Err(format!("{}", std::io::Error::from_raw_os_error(-code)));
            }
        }
    }
    Ok(())
}

fn loopback_up_message() -> Vec<u8> {
    let name = b"lo\0";
    let attr_length = 4 + name.len();
    let attr_padded = (attr_length + 3) & !3;
    let total = 16 + 16 + attr_padded;
    let mut message = Vec::with_capacity(total);
    push_u32(&mut message, total as u32);
    push_u16(&mut message, RTM_NEWLINK);
    push_u16(&mut message, NLM_F_REQUEST | NLM_F_ACK);
    push_u32(&mut message, 1);
    push_u32(&mut message, 0);
    message.push(0);
    message.push(0);
    push_u16(&mut message, 0);
    push_i32(&mut message, 1);
    push_u32(&mut message, IFF_UP);
    push_u32(&mut message, IFF_UP);
    push_u16(&mut message, attr_length as u16);
    push_u16(&mut message, IFLA_IFNAME);
    message.extend_from_slice(name);
    message.resize(total, 0);
    message
}

fn push_u16(buffer: &mut Vec<u8>, value: u16) {
    buffer.extend_from_slice(&value.to_ne_bytes());
}

fn push_u32(buffer: &mut Vec<u8>, value: u32) {
    buffer.extend_from_slice(&value.to_ne_bytes());
}

fn push_i32(buffer: &mut Vec<u8>, value: i32) {
    buffer.extend_from_slice(&value.to_ne_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_mount_point_rejects_non_empty_nix_with_conflict_message() {
        let base = std::env::temp_dir().join(format!("sf-agent-conflict-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let mount_point = base.join("nix");
        fs::create_dir_all(mount_point.join("store")).expect("creates fixture");
        let error = prepare_mount_point(&mount_point).expect_err("non-empty /nix conflicts");
        assert!(error.contains("non-empty"), "message was {error:?}");
        assert!(error.contains("nix"), "message was {error:?}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn prepare_mount_point_creates_missing_nix_directory() {
        let base = std::env::temp_dir().join(format!("sf-agent-create-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let mount_point = base.join("nix");
        prepare_mount_point(&mount_point).expect("creates mount point");
        assert!(mount_point.is_dir());
        prepare_mount_point(&mount_point).expect("accepts empty mount point");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn missing_agent_device_reports_not_mounted() {
        let device = Path::new("/nonexistent/sf-agent-device");
        let mount_point = Path::new("/nonexistent/sf-agent-mount");
        assert_eq!(
            mount_agent_image_at(device, mount_point),
            AgentImage::NotMounted
        );
    }

    #[test]
    fn loopback_netlink_message_sets_interface_up() {
        let message = loopback_up_message();
        assert_eq!(message.len(), 40);
        assert_eq!(
            u32::from_ne_bytes(message[0..4].try_into().expect("length")),
            40
        );
        assert_eq!(
            u16::from_ne_bytes(message[4..6].try_into().expect("type")),
            16
        );
        assert_eq!(
            u32::from_ne_bytes(message[24..28].try_into().expect("index")),
            1
        );
        assert_eq!(
            u32::from_ne_bytes(message[28..32].try_into().expect("flags")),
            1
        );
        assert_eq!(&message[36..39], b"lo\0");
    }
}
