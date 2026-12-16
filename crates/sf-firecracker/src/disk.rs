//! Root filesystem sizing decisions and ext4 growth.

use std::{
    path::Path,
    process::{Output, Stdio},
};

use tokio::process::Command;

/// One GiB in bytes.
pub(crate) const GIB: u64 = 1024 * 1024 * 1024;

/// What to do to a copied root filesystem to match the requested disk size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiskResize {
    /// The copied image already matches the requested size.
    None,
    /// The image must be extended to this many bytes.
    GrowTo(u64),
}

/// Decides whether a copied root filesystem needs resizing.
pub(crate) fn plan_resize(base_bytes: u64, disk_gib: u32) -> Result<DiskResize, String> {
    let requested = u64::from(disk_gib) * GIB;
    if requested < base_bytes {
        return Err(format!(
            "requested disk size {disk_gib} GiB is smaller than the base rootfs image ({base_bytes} bytes)"
        ));
    }
    if requested == base_bytes {
        Ok(DiskResize::None)
    } else {
        Ok(DiskResize::GrowTo(requested))
    }
}

/// Extends `disk` to `target_bytes` and grows its ext4 filesystem.
pub(crate) async fn grow_disk(
    disk: &Path,
    target_bytes: u64,
    resize2fs_bin: Option<&Path>,
    e2fsck_bin: Option<&Path>,
) -> Result<(), String> {
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(disk)
        .await
        .map_err(|error| {
            format!(
                "failed to open rootfs image {} for resizing: {error}",
                disk.display()
            )
        })?;
    file.set_len(target_bytes).await.map_err(|error| {
        format!(
            "failed to extend rootfs image {} to {target_bytes} bytes: {error}",
            disk.display()
        )
    })?;
    drop(file);

    let resize2fs = resize2fs_bin.unwrap_or_else(|| Path::new("resize2fs"));
    let first = run(resize2fs, &[disk])
        .await
        .map_err(|error| format!("failed to run resize2fs {}: {error}", resize2fs.display()))?;
    if first.status.success() {
        return Ok(());
    }
    let first_error = describe_failure(resize2fs, &first);

    let e2fsck = e2fsck_bin.unwrap_or_else(|| Path::new("e2fsck"));
    let fsck = run(e2fsck, &[Path::new("-fy"), disk])
        .await
        .map_err(|error| format!("failed to run e2fsck {}: {error}", e2fsck.display()))?;
    if !e2fsck_succeeded(fsck.status.code()) {
        return Err(format!(
            "{first_error}; {}",
            describe_failure(e2fsck, &fsck)
        ));
    }

    let retry = run(resize2fs, &[disk]).await.map_err(|error| {
        format!(
            "failed to run resize2fs {} after e2fsck: {error}",
            resize2fs.display()
        )
    })?;
    if retry.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{first_error}; {}",
            describe_failure(resize2fs, &retry)
        ))
    }
}

async fn run(program: &Path, args: &[&Path]) -> std::io::Result<Output> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
}

fn e2fsck_succeeded(code: Option<i32>) -> bool {
    matches!(code, Some(0 | 1))
}

fn describe_failure(program: &Path, output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if detail.is_empty() {
        format!("{} exited with {}", program.display(), output.status)
    } else {
        format!(
            "{} exited with {}: {detail}",
            program.display(),
            output.status
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_disk_smaller_than_base_image() {
        let base = 1536 * 1024 * 1024;
        let error = plan_resize(base, 1).expect_err("1 GiB is smaller than a 1.5 GiB image");
        assert!(
            error.contains("smaller than the base rootfs image"),
            "{error}"
        );
    }

    #[test]
    fn skips_resize_when_requested_size_matches_base_image() {
        assert_eq!(plan_resize(2 * GIB, 2), Ok(DiskResize::None));
    }

    #[test]
    fn grows_disk_larger_than_base_image() {
        let base = 1536 * 1024 * 1024;
        assert_eq!(plan_resize(base, 2), Ok(DiskResize::GrowTo(2 * GIB)));
    }
}
