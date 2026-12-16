use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;

use nix::mount::{MsFlags, mount};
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
