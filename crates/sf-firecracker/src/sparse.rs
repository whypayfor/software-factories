//! Punching holes in sparse suspend memory files.

use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
};

use nix::{
    fcntl::{FallocateFlags, fallocate},
    unistd::{Whence, lseek},
};

const PAGE_BYTES: u64 = 4096;
const BLOCK_BYTES: usize = 1024 * 1024;

/// Allocated byte counts before and after punching a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PunchReport {
    /// Allocated bytes before punching.
    pub(crate) allocated_before: u64,
    /// Allocated bytes after punching.
    pub(crate) allocated_after: u64,
}

/// Punches holes for runs of zero pages in `path` while keeping its size.
pub(crate) fn punch_zero_pages(path: &Path) -> io::Result<PunchReport> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    let allocated_before = allocated_bytes(&file)?;
    let len = file.metadata()?.len();
    let full_len = len - len % PAGE_BYTES;
    let mut buffer = vec![0u8; BLOCK_BYTES];
    let mut hole_start: Option<u64> = None;
    let mut processed_end = 0u64;
    let mut offset = 0u64;
    let mut skip_holes = true;
    while offset + PAGE_BYTES <= len {
        let block_len = (len - offset).min(BLOCK_BYTES as u64);
        if skip_holes {
            match lseek(&file, offset as i64, Whence::SeekData) {
                Ok(data) => {
                    let data = data as u64;
                    if data > offset {
                        let skip_end = data.min(offset + block_len);
                        let full_end = offset + (skip_end - offset) / PAGE_BYTES * PAGE_BYTES;
                        if full_end > offset {
                            hole_start.get_or_insert(offset);
                            processed_end = full_end;
                            offset = full_end;
                            continue;
                        }
                    }
                }
                Err(nix::errno::Errno::ENXIO) => {
                    if full_len > offset {
                        hole_start.get_or_insert(offset);
                        processed_end = full_len;
                    }
                    break;
                }
                Err(_) => skip_holes = false,
            }
        }
        let wanted = usize::try_from(block_len).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "memory block is too large")
        })?;
        let filled = read_block_at(&file, &mut buffer[..wanted], offset)?;
        if filled == 0 {
            break;
        }
        let pages = filled / PAGE_BYTES as usize;
        for page_index in 0..pages {
            let start = page_index * PAGE_BYTES as usize;
            let page = &buffer[start..start + PAGE_BYTES as usize];
            let page_offset = offset + (page_index as u64) * PAGE_BYTES;
            if page.iter().all(|byte| *byte == 0) {
                hole_start.get_or_insert(page_offset);
            } else if let Some(hole_start) = hole_start.take() {
                punch_hole(&file, hole_start, page_offset - hole_start)?;
            }
        }
        processed_end = offset + (pages as u64) * PAGE_BYTES;
        offset += filled as u64;
        if filled < wanted {
            break;
        }
    }
    if let Some(hole_start) = hole_start
        && processed_end > hole_start
    {
        punch_hole(&file, hole_start, processed_end - hole_start)?;
    }
    file.sync_all()?;
    let allocated_after = allocated_bytes(&file)?;
    Ok(PunchReport {
        allocated_before,
        allocated_after,
    })
}

fn allocated_bytes(file: &File) -> io::Result<u64> {
    file.metadata().map(|metadata| metadata.blocks() * 512)
}

fn read_block_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read_at(&mut buffer[filled..], offset + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

fn punch_hole(file: &File, offset: u64, len: u64) -> io::Result<()> {
    let offset = i64::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset is too large"))?;
    let len = i64::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "length is too large"))?;
    fallocate(
        file,
        FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE,
        offset,
        len,
    )
    .map_err(io::Error::from)
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write as _,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn new(label: &str, contents: &[u8]) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let counter = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "sf-sparse-{label}-{}-{counter}",
                std::process::id()
            ));
            let mut file = File::create(&path).expect("create temp file");
            file.write_all(contents).expect("write temp file");
            file.sync_all().expect("sync temp file");
            Self { path }
        }

        fn metadata(&self) -> std::fs::Metadata {
            std::fs::metadata(&self.path).expect("temp file metadata")
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn allocated(path: &Path) -> u64 {
        std::fs::metadata(path)
            .expect("temp file metadata")
            .blocks()
            * 512
    }

    fn page(fill: u8) -> Vec<u8> {
        vec![fill; PAGE_BYTES as usize]
    }

    #[test]
    fn punches_zero_and_mixed_pages_while_preserving_content_and_size() {
        let page_len = PAGE_BYTES as usize;
        let mut contents = Vec::new();
        contents.extend(page(0x11));
        contents.extend(page(0));
        contents.extend(page(0));
        let mut mixed = page(0);
        mixed[17] = 0x5a;
        mixed[page_len - 1] = 0x7d;
        contents.extend(mixed);
        contents.extend(page(0));
        contents.extend(page(0));
        contents.extend(page(0));
        contents.extend(page(0x22));
        contents.extend(page(0));
        contents.extend(vec![0u8; page_len - 3]);
        contents.extend([0, 0, 0]);
        let original_len = contents.len() as u64;
        let file = TempFile::new("mixed", &contents);
        let before = allocated(&file.path);

        let report = punch_zero_pages(&file.path).expect("punch zero pages");
        let after = allocated(&file.path);

        assert_eq!(report.allocated_before, before);
        assert_eq!(report.allocated_after, after);
        assert!(
            after < before,
            "allocated {after} did not fall from {before}"
        );
        assert_eq!(file.metadata().len(), original_len);
        assert_eq!(std::fs::read(&file.path).expect("read temp file"), contents);
    }

    #[test]
    fn leaves_a_file_without_zero_pages_unchanged() {
        let contents: Vec<u8> = (0..8u64)
            .flat_map(|index| {
                let fill = u8::try_from(index + 1).expect("page fill fits");
                page(fill)
            })
            .collect();
        let file = TempFile::new("dense", &contents);
        let before = allocated(&file.path);

        let report = punch_zero_pages(&file.path).expect("punch zero pages");
        let after = allocated(&file.path);

        assert_eq!(report.allocated_before, before);
        assert_eq!(report.allocated_after, after);
        assert_eq!(report.allocated_after, report.allocated_before);
        assert_eq!(file.metadata().len(), contents.len() as u64);
        assert_eq!(std::fs::read(&file.path).expect("read temp file"), contents);
    }

    #[test]
    fn a_second_pass_changes_nothing() {
        let mut contents = Vec::new();
        contents.extend(page(0x33));
        contents.extend(page(0));
        contents.extend(page(0));
        contents.extend(page(0x44));
        contents.extend(page(0));
        contents.extend(page(0));
        let file = TempFile::new("second", &contents);

        let first = punch_zero_pages(&file.path).expect("first punch");
        let after_first = allocated(&file.path);
        let second = punch_zero_pages(&file.path).expect("second punch");

        assert!(first.allocated_after < first.allocated_before);
        assert_eq!(second.allocated_before, after_first);
        assert_eq!(second.allocated_after, after_first);
        assert_eq!(file.metadata().len(), contents.len() as u64);
        assert_eq!(std::fs::read(&file.path).expect("read temp file"), contents);
    }

    #[test]
    fn preserves_a_tail_shorter_than_a_page() {
        let mut contents = page(0);
        contents.extend(page(0));
        let mut tail = vec![0u8; 100];
        tail[99] = 0x7f;
        contents.extend(&tail);
        let original_len = contents.len() as u64;
        let file = TempFile::new("tail", &contents);
        let before = allocated(&file.path);

        let report = punch_zero_pages(&file.path).expect("punch zero pages");
        let after = allocated(&file.path);

        assert!(
            after < before,
            "allocated {after} did not fall from {before}"
        );
        assert_eq!(report.allocated_after, after);
        assert_eq!(file.metadata().len(), original_len);
        assert_eq!(std::fs::read(&file.path).expect("read temp file"), contents);
    }

    #[test]
    fn merges_zero_runs_across_block_boundaries() {
        let pages_per_block = (BLOCK_BYTES as u64 / PAGE_BYTES) as usize;
        let mut contents = Vec::with_capacity((pages_per_block + 4) * PAGE_BYTES as usize);
        for index in 0..(pages_per_block + 4) {
            if index == 0 || index == pages_per_block + 1 {
                contents.extend(page(0x66));
            } else {
                contents.extend(page(0));
            }
        }
        let file = TempFile::new("boundary", &contents);
        let before = allocated(&file.path);

        let report = punch_zero_pages(&file.path).expect("punch zero pages");
        let after = allocated(&file.path);

        assert!(
            after < before,
            "allocated {after} did not fall from {before}"
        );
        assert_eq!(report.allocated_after, after);
        assert_eq!(file.metadata().len(), contents.len() as u64);
        assert_eq!(std::fs::read(&file.path).expect("read temp file"), contents);
    }
}
