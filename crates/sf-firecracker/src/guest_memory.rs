//! Checking that a diff snapshot holds every page of guest memory.
//!
//! Firecracker finds the pages of an untracked diff snapshot with `mincore`,
//! which misses pages that are swapped out and pages of the previous memory
//! file that left the page cache. It reports success anyway. This module brings
//! such pages back before the snapshot and compares the written file with the
//! page tables afterwards, while the guest is still paused.

use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{self, ErrorKind},
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use nix::{
    errno::Errno,
    unistd::{Whence, lseek},
};

const PAGE_BYTES: u64 = 4096;
const BUFFER_BYTES: usize = 1024 * 1024;
const ENTRY_BYTES: u64 = 8;
const ENTRY_PRESENT: u64 = 1 << 63;
const ENTRY_SWAPPED: u64 = 1 << 62;
const ENTRY_FILE_PAGE: u64 = 1 << 61;
/// Guest memory above this size is split in two regions around the device hole.
const LOW_MEMORY_BYTES: u64 = 3 * 1024 * 1024 * 1024;

/// Why a memory file could not be checked.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GuestMemoryError {
    /// The process's memory map does not look like guest memory we know.
    #[error("unknown guest memory layout: {0}")]
    UnknownLayout(&'static str),
    /// The file system cannot show which 4 KiB pages of a file hold data.
    #[error("the file system does not report holes page by page")]
    CoarseHoles,
    /// The memory file has another size than guest memory.
    #[error("memory file has {actual} bytes instead of {expected}")]
    WrongSize {
        /// Guest memory size.
        expected: u64,
        /// Size of the file.
        actual: u64,
    },
    /// Reading `/proc` or a memory file failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Guest memory of a paused Firecracker process.
#[derive(Debug, Clone)]
pub(crate) struct GuestMemory {
    pid: u32,
    size: u64,
    previous: Option<PathBuf>,
}

/// What was read back before a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ReadBack {
    /// Pages that were swapped out.
    pub(crate) swapped: u64,
    /// Whether those pages could be read back.
    pub(crate) readable: bool,
}

/// Pages a memory file lacks or should not have.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Verdict {
    /// Missing pages that are swapped out.
    pub(crate) missing_swapped: u64,
    /// Missing pages that are in memory.
    pub(crate) missing_present: u64,
    /// Missing pages, by number, that only the previous memory file holds.
    pub(crate) missing_previous: Vec<u64>,
    /// Pages of a freshly booted guest that it does not own.
    pub(crate) unexpected: u64,
}

impl Verdict {
    /// Whether the file can stand for guest memory.
    pub(crate) fn is_complete(&self) -> bool {
        self.lacks_only_previous() && self.missing_previous.is_empty()
    }

    /// Whether nothing is wrong apart from pages the previous file still holds.
    pub(crate) fn lacks_only_previous(&self) -> bool {
        self.missing_swapped == 0 && self.missing_present == 0 && self.unexpected == 0
    }
}

/// A run of guest memory that is one piece of the process's memory map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Piece {
    address: u64,
    offset: u64,
    len: u64,
    from_previous: bool,
}

struct Mapping {
    start: u64,
    end: u64,
    offset: u64,
    path: Option<PathBuf>,
}

impl Mapping {
    fn len(&self) -> u64 {
        self.end - self.start
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owned {
    No,
    Present,
    Swapped,
}

impl GuestMemory {
    /// Describes the guest memory of process `pid`, resumed from `previous` if any.
    pub(crate) fn new(pid: u32, size: u64, previous: Option<PathBuf>) -> Self {
        Self {
            pid,
            size,
            previous,
        }
    }

    /// Brings swapped pages and the previous memory file back into memory.
    pub(crate) fn read_back(&self) -> Result<ReadBack, GuestMemoryError> {
        let pieces = self.pieces()?;
        let mut result = ReadBack {
            swapped: 0,
            readable: true,
        };
        let memory = match File::open(format!("/proc/{}/mem", self.pid)) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == ErrorKind::PermissionDenied => None,
            Err(error) => return Err(error.into()),
        };
        result.readable = memory.is_some();
        let mut buffer = vec![0u8; BUFFER_BYTES];
        let pagemap = self.pagemap()?;
        for piece in &pieces {
            for run in swapped_runs(&pagemap, piece)? {
                result.swapped += (run.end - run.start) / PAGE_BYTES;
                if let Some(memory) = &memory {
                    read_range(memory, run, &mut buffer)?;
                }
            }
        }
        if let Some(previous) = &self.previous {
            let file = File::open(previous)?;
            let len = file.metadata()?.len();
            for run in data_runs(&file, len)? {
                read_range(&file, run, &mut buffer)?;
            }
        }
        Ok(result)
    }

    /// Compares a written memory file with what the paused guest owns.
    pub(crate) fn check(&self, mem_file: &Path) -> Result<Verdict, GuestMemoryError> {
        let directory = mem_file.parent().unwrap_or(Path::new("."));
        if !reports_single_page_holes(directory)? {
            return Err(GuestMemoryError::CoarseHoles);
        }
        let written = self.pages_with_data(mem_file)?;
        let previous = match &self.previous {
            Some(path) => Some(self.pages_with_data(path)?),
            None => None,
        };
        compare(
            &self.pieces()?,
            &self.pagemap()?,
            &written,
            previous.as_deref(),
        )
    }

    /// Copies pages into `mem_file` from the previous memory file, which never changes.
    pub(crate) fn copy_from_previous(&self, mem_file: &Path, pages: &[u64]) -> io::Result<()> {
        let Some(previous) = &self.previous else {
            return Err(io::Error::other("there is no previous memory file"));
        };
        let from = File::open(previous)?;
        let to = OpenOptions::new().write(true).open(mem_file)?;
        let mut page = [0u8; PAGE_BYTES as usize];
        for number in pages {
            from.read_exact_at(&mut page, number * PAGE_BYTES)?;
            to.write_all_at(&page, number * PAGE_BYTES)?;
        }
        to.sync_all()
    }

    fn pieces(&self) -> Result<Vec<Piece>, GuestMemoryError> {
        let maps = std::fs::read_to_string(format!("/proc/{}/maps", self.pid))?;
        locate(&maps, self.size, self.previous.as_deref())
    }

    fn pagemap(&self) -> io::Result<File> {
        File::open(format!("/proc/{}/pagemap", self.pid))
    }

    fn pages_with_data(&self, path: &Path) -> Result<Vec<bool>, GuestMemoryError> {
        let file = File::open(path)?;
        let actual = file.metadata()?.len();
        if actual != self.size {
            return Err(GuestMemoryError::WrongSize {
                expected: self.size,
                actual,
            });
        }
        let mut pages = vec![false; page_index(self.size)?];
        for run in data_runs(&file, self.size)? {
            let first = page_index(run.start)?;
            let last = page_index(run.end.next_multiple_of(PAGE_BYTES))?;
            pages[first..last].fill(true);
        }
        Ok(pages)
    }
}

fn page_index(offset: u64) -> io::Result<usize> {
    usize::try_from(offset / PAGE_BYTES).map_err(io::Error::other)
}

fn parse_mappings(maps: &str) -> Option<Vec<Mapping>> {
    maps.lines()
        .map(|line| {
            let mut rest = line;
            let mut field = || {
                let trimmed = rest.trim_start();
                let (value, tail) = trimmed
                    .split_once(char::is_whitespace)
                    .unwrap_or((trimmed, ""));
                rest = tail;
                value
            };
            let (start, end) = field().split_once('-')?;
            let _permissions = field();
            let offset = field();
            let _device = field();
            let _inode = field();
            let path = rest.trim();
            Some(Mapping {
                start: u64::from_str_radix(start, 16).ok()?,
                end: u64::from_str_radix(end, 16).ok()?,
                offset: u64::from_str_radix(offset, 16).ok()?,
                path: (!path.is_empty()).then(|| PathBuf::from(path)),
            })
        })
        .collect()
}

/// Finds where each part of guest memory is mapped in the process.
fn locate(maps: &str, size: u64, previous: Option<&Path>) -> Result<Vec<Piece>, GuestMemoryError> {
    let mappings =
        parse_mappings(maps).ok_or(GuestMemoryError::UnknownLayout("unreadable memory map"))?;
    match previous {
        Some(path) => locate_resumed(&mappings, size, path),
        None => locate_booted(&mappings, size),
    }
}

/// After a boot, guest memory is anonymous: one mapping, or two regions that
/// may be merged into one with the second region first.
fn locate_booted(mappings: &[Mapping], size: u64) -> Result<Vec<Piece>, GuestMemoryError> {
    let only = |len: u64| {
        let mut found = mappings
            .iter()
            .filter(|mapping| mapping.path.is_none() && mapping.len() == len);
        match (found.next(), found.next()) {
            (Some(mapping), None) => Ok(mapping.start),
            (None, _) => Err(GuestMemoryError::UnknownLayout("no mapping of that size")),
            (Some(_), Some(_)) => Err(GuestMemoryError::UnknownLayout(
                "several mappings of that size",
            )),
        }
    };
    let piece = |address, offset, len| Piece {
        address,
        offset,
        len,
        from_previous: false,
    };
    if size <= LOW_MEMORY_BYTES {
        return Ok(vec![piece(only(size)?, 0, size)]);
    }
    let high = size - LOW_MEMORY_BYTES;
    if let Ok(start) = only(size) {
        return Ok(vec![
            piece(start + high, 0, LOW_MEMORY_BYTES),
            piece(start, LOW_MEMORY_BYTES, high),
        ]);
    }
    Ok(vec![
        piece(only(LOW_MEMORY_BYTES)?, 0, LOW_MEMORY_BYTES),
        piece(only(high)?, LOW_MEMORY_BYTES, high),
    ])
}

/// After a resume, guest memory maps the previous memory file, with anonymous
/// pieces where the guest has freed memory since.
fn locate_resumed(
    mappings: &[Mapping],
    size: u64,
    previous: &Path,
) -> Result<Vec<Piece>, GuestMemoryError> {
    let mut regions = vec![(0, size.min(LOW_MEMORY_BYTES))];
    if size > LOW_MEMORY_BYTES {
        regions.push((LOW_MEMORY_BYTES, size));
    }
    let of_file = |mapping: &&Mapping| mapping.path.as_deref() == Some(previous);
    let mut pieces = Vec::new();
    for (low, high) in regions {
        let mut base = None;
        for mapping in mappings.iter().filter(of_file) {
            if mapping.offset >= high || mapping.offset + mapping.len() <= low {
                continue;
            }
            let own = mapping
                .start
                .checked_sub(mapping.offset)
                .ok_or(GuestMemoryError::UnknownLayout("mapping below its offset"))?;
            if base.replace(own).is_some_and(|other| other != own) {
                return Err(GuestMemoryError::UnknownLayout(
                    "a region is mapped in several places",
                ));
            }
        }
        let base = base.ok_or(GuestMemoryError::UnknownLayout(
            "a region no longer maps the previous file",
        ))?;
        let mut address = base + low;
        for mapping in mappings {
            if mapping.end <= address || mapping.start >= base + high {
                continue;
            }
            let from_previous = of_file(&mapping);
            if mapping.start > address
                || !(from_previous || mapping.path.is_none())
                || (from_previous && mapping.start.wrapping_sub(mapping.offset) != base)
            {
                return Err(GuestMemoryError::UnknownLayout(
                    "a foreign or missing piece",
                ));
            }
            let end = mapping.end.min(base + high);
            pieces.push(Piece {
                address,
                offset: address - base,
                len: end - address,
                from_previous,
            });
            address = end;
        }
        if address != base + high {
            return Err(GuestMemoryError::UnknownLayout("guest memory ends early"));
        }
    }
    Ok(pieces)
}

fn owned(entry: u64) -> Owned {
    if entry & ENTRY_SWAPPED != 0 {
        Owned::Swapped
    } else if entry & ENTRY_PRESENT != 0 && entry & ENTRY_FILE_PAGE == 0 {
        Owned::Present
    } else {
        Owned::No
    }
}

/// Calls `visit` with the guest page number and owner of every page in `piece`.
fn visit_pages(pagemap: &File, piece: &Piece, mut visit: impl FnMut(u64, Owned)) -> io::Result<()> {
    let mut buffer = vec![0u8; BUFFER_BYTES];
    let pages = piece.len / PAGE_BYTES;
    let first_entry = piece.address / PAGE_BYTES * ENTRY_BYTES;
    let first_page = piece.offset / PAGE_BYTES;
    let mut done = 0;
    while done < pages {
        let count = (pages - done).min(BUFFER_BYTES as u64 / ENTRY_BYTES);
        let bytes = usize::try_from(count * ENTRY_BYTES).map_err(io::Error::other)?;
        pagemap.read_exact_at(&mut buffer[..bytes], first_entry + done * ENTRY_BYTES)?;
        for (page, entry) in
            (first_page + done..).zip(buffer[..bytes].as_chunks::<{ ENTRY_BYTES as usize }>().0)
        {
            visit(page, owned(u64::from_ne_bytes(*entry)));
        }
        done += count;
    }
    Ok(())
}

/// Returns the address ranges of `piece` that are swapped out.
fn swapped_runs(pagemap: &File, piece: &Piece) -> io::Result<Vec<std::ops::Range<u64>>> {
    let mut runs: Vec<std::ops::Range<u64>> = Vec::new();
    visit_pages(pagemap, piece, |page, state| {
        if state != Owned::Swapped {
            return;
        }
        let start = piece.address + page * PAGE_BYTES - piece.offset;
        match runs.last_mut() {
            Some(run) if run.end == start => run.end += PAGE_BYTES,
            _ => runs.push(start..start + PAGE_BYTES),
        }
    })?;
    Ok(runs)
}

fn compare(
    pieces: &[Piece],
    pagemap: &File,
    written: &[bool],
    previous: Option<&[bool]>,
) -> Result<Verdict, GuestMemoryError> {
    let mut verdict = Verdict::default();
    let mut states = BTreeMap::new();
    for piece in pieces {
        let mut outside = false;
        visit_pages(pagemap, piece, |page, state| {
            let has = |pages: &[bool]| {
                usize::try_from(page)
                    .ok()
                    .and_then(|i| pages.get(i))
                    .copied()
            };
            let Some(is_written) = has(written) else {
                outside = true;
                return;
            };
            match (state, is_written) {
                (Owned::Swapped, false) => verdict.missing_swapped += 1,
                (Owned::Present, false) => verdict.missing_present += 1,
                (Owned::No, false)
                    if piece.from_previous && previous.and_then(has).unwrap_or(false) =>
                {
                    verdict.missing_previous.push(page);
                }
                (Owned::No, true) if previous.is_none() => verdict.unexpected += 1,
                _ => {}
            }
        })?;
        if outside {
            return Err(GuestMemoryError::UnknownLayout("a piece past the end"));
        }
        states.insert(piece.offset, piece.offset + piece.len);
    }
    let end = states
        .into_iter()
        .try_fold(0, |reached, (start, end)| (start == reached).then_some(end));
    if end.map(page_index).transpose()? != Some(written.len()) {
        return Err(GuestMemoryError::UnknownLayout("pieces do not add up"));
    }
    Ok(verdict)
}

/// Returns the byte ranges of a file that hold data.
fn data_runs(file: &File, len: u64) -> io::Result<Vec<std::ops::Range<u64>>> {
    let seek = |offset: u64, whence| {
        lseek(
            file,
            i64::try_from(offset).map_err(io::Error::other)?,
            whence,
        )
        .map(i64::unsigned_abs)
        .map_err(io::Error::from)
    };
    let mut runs = Vec::new();
    let mut offset = 0;
    while offset < len {
        let start = match seek(offset, Whence::SeekData) {
            Ok(start) => start,
            Err(error) if error.raw_os_error() == Some(Errno::ENXIO as i32) => break,
            Err(error) => return Err(error),
        };
        let end = seek(start, Whence::SeekHole)?;
        runs.push(start..end);
        offset = end;
    }
    Ok(runs)
}

/// Writes one page between two holes and looks whether the file system shows it so.
fn reports_single_page_holes(directory: &Path) -> io::Result<bool> {
    let path = directory.join("hole-probe");
    let _ = std::fs::remove_file(&path);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let runs = file
        .set_len(4 * PAGE_BYTES)
        .and_then(|()| file.write_all_at(&[1; PAGE_BYTES as usize], 2 * PAGE_BYTES))
        .and_then(|()| data_runs(&file, 4 * PAGE_BYTES));
    std::fs::remove_file(&path)?;
    let runs = runs?;
    Ok(runs.len() == 1 && runs[0] == (2 * PAGE_BYTES..3 * PAGE_BYTES))
}

fn read_range(file: &File, range: std::ops::Range<u64>, buffer: &mut [u8]) -> io::Result<()> {
    let mut offset = range.start;
    while offset < range.end {
        let wanted = usize::try_from(range.end - offset)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        match file.read_at(&mut buffer[..wanted], offset) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(read) => offset += read as u64,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use sf_compute::ComputeBackend;
    use sf_core::{
        compute::{BootSource, ComputerSpec, EgressPolicy, IsolationLevel, Resources, Retention},
        ids::ComputerId,
    };

    use super::*;
    use crate::{
        FirecrackerBackend, FirecrackerConfig,
        api::{FirecrackerApi, SnapshotCreate, SnapshotType},
        swap,
    };

    const PREVIOUS: &str = "/state/snap-1.mem";
    const GIB: u64 = 1024 * 1024 * 1024;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "sf-guest-memory-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn sparse(&self, name: &str, pages: u64, data: &[u64]) -> PathBuf {
            let path = self.0.join(name);
            let file = File::create(&path).expect("create sparse file");
            file.set_len(pages * PAGE_BYTES).expect("size sparse file");
            for page in data {
                let fill = [u8::try_from(page % 250 + 1).expect("fits"); PAGE_BYTES as usize];
                file.write_all_at(&fill, page * PAGE_BYTES)
                    .expect("write page");
            }
            path
        }

        fn pagemap(&self, piece: &Piece, entries: &[u64]) -> File {
            let path = self.0.join("pagemap");
            let file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)
                .expect("open pagemap");
            for (index, entry) in entries.iter().enumerate() {
                let slot = (piece.address / PAGE_BYTES + index as u64) * ENTRY_BYTES;
                file.write_all_at(&entry.to_ne_bytes(), slot)
                    .expect("write entry");
            }
            file
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn piece(address: u64, offset: u64, len: u64, from_previous: bool) -> Piece {
        Piece {
            address,
            offset,
            len,
            from_previous,
        }
    }

    fn anonymous(start: u64, len: u64) -> String {
        format!("{start:x}-{:x} rw-p 00000000 00:00 0 \n", start + len)
    }

    fn of_previous(start: u64, len: u64, offset: u64) -> String {
        format!(
            "{start:x}-{:x} rw-p {offset:08x} 08:21 77                         {PREVIOUS}\n",
            start + len
        )
    }

    const NOISE: &str = "5000-9000 r-xp 00000000 08:21 12 /bin/firecracker\n\
                         20000-41000 rw-p 00000000 00:00 0                          [heap]\n";

    #[test]
    fn booted_guest_memory_is_one_region_up_to_three_gib() {
        let maps = format!("{NOISE}{}", anonymous(0x7000_0000, 2 * GIB));
        assert_eq!(
            locate(&maps, 2 * GIB, None).expect("known layout"),
            vec![piece(0x7000_0000, 0, 2 * GIB, false)]
        );
    }

    #[test]
    fn booted_guest_memory_above_three_gib_starts_with_its_second_region() {
        let start = 0x7000_0000_0000;
        let maps = format!("{NOISE}{}", anonymous(start, 8 * GIB));
        assert_eq!(
            locate(&maps, 8 * GIB, None).expect("known layout"),
            vec![
                piece(start + 5 * GIB, 0, 3 * GIB, false),
                piece(start, 3 * GIB, 5 * GIB, false),
            ]
        );
        let apart = format!(
            "{}{}",
            anonymous(start, 5 * GIB),
            anonymous(start + 6 * GIB, 3 * GIB)
        );
        assert_eq!(
            locate(&apart, 8 * GIB, None).expect("known layout"),
            vec![
                piece(start + 6 * GIB, 0, 3 * GIB, false),
                piece(start, 3 * GIB, 5 * GIB, false),
            ]
        );
    }

    #[test]
    fn resumed_guest_memory_keeps_offsets_around_freed_pieces() {
        let base = 0x7000_0000_0000;
        let mib = 1024 * 1024;
        let maps = format!(
            "{NOISE}{}{}{}",
            of_previous(base, 4 * mib, 0),
            anonymous(base + 4 * mib, 2 * mib),
            of_previous(base + 6 * mib, 2 * mib, 6 * mib),
        );
        assert_eq!(
            locate(&maps, 8 * mib, Some(Path::new(PREVIOUS))).expect("known layout"),
            vec![
                piece(base, 0, 4 * mib, true),
                piece(base + 4 * mib, 4 * mib, 2 * mib, false),
                piece(base + 6 * mib, 6 * mib, 2 * mib, true),
            ]
        );
    }

    #[test]
    fn resumed_guest_memory_above_three_gib_has_two_places() {
        let base = 0x7000_0000_0000;
        let maps = format!(
            "{}{}",
            of_previous(base, GIB, 3 * GIB),
            of_previous(base + GIB, 3 * GIB, 0),
        );
        assert_eq!(
            locate(&maps, 4 * GIB, Some(Path::new(PREVIOUS))).expect("known layout"),
            vec![
                piece(base + GIB, 0, 3 * GIB, true),
                piece(base, 3 * GIB, GIB, true),
            ]
        );
    }

    #[test]
    fn unknown_layouts_are_errors() {
        let base = 0x7000_0000_0000;
        let previous = Some(Path::new(PREVIOUS));
        for (maps, size, previous) in [
            (NOISE.to_owned(), GIB, None),
            (
                format!("{}{}", anonymous(base, GIB), anonymous(base + 2 * GIB, GIB)),
                GIB,
                None,
            ),
            ("nonsense".to_owned(), GIB, None),
            (anonymous(base, GIB), GIB, previous),
            (of_previous(base, GIB / 2, 0), GIB, previous),
            (
                format!(
                    "{}{}",
                    of_previous(base, GIB / 2, 0),
                    of_previous(base + GIB, GIB / 2, GIB / 2)
                ),
                GIB,
                previous,
            ),
        ] {
            assert!(
                matches!(
                    locate(&maps, size, previous),
                    Err(GuestMemoryError::UnknownLayout(_))
                ),
                "accepted {maps}"
            );
        }
    }

    #[test]
    fn check_finds_each_kind_of_missing_page() {
        let dir = TempDir::new();
        let whole = piece(0x10_0000, 0, 6 * PAGE_BYTES, true);
        let shared = ENTRY_PRESENT | ENTRY_FILE_PAGE;
        let pagemap = dir.pagemap(
            &whole,
            &[ENTRY_PRESENT, ENTRY_SWAPPED, shared, 0, shared, 0],
        );
        let memory = GuestMemory::new(1, 6 * PAGE_BYTES, None);
        let previous = memory
            .pages_with_data(&dir.sparse("previous", 6, &[0, 1, 2, 3]))
            .expect("previous pages");
        let verdict = |data: &[u64]| {
            let written = memory
                .pages_with_data(&dir.sparse("written", 6, data))
                .expect("written pages");
            compare(&[whole], &pagemap, &written, Some(&previous)).expect("compares")
        };
        assert!(verdict(&[0, 1, 2, 3]).is_complete());
        assert!(verdict(&[0, 1, 2, 3, 4, 5]).is_complete());
        assert_eq!(verdict(&[0, 2, 3]).missing_swapped, 1);
        assert_eq!(verdict(&[1, 2, 3]).missing_present, 1);
        let cold = verdict(&[0, 1]);
        assert_eq!(cold.missing_previous, vec![2, 3]);
        assert!(cold.lacks_only_previous() && !cold.is_complete());
    }

    #[test]
    fn a_booted_guest_accepts_no_page_it_does_not_own() {
        let dir = TempDir::new();
        let whole = piece(0x10_0000, 0, 2 * PAGE_BYTES, false);
        let pagemap = dir.pagemap(&whole, &[ENTRY_PRESENT, 0]);
        let exact = compare(&[whole], &pagemap, &[true, false], None).expect("compares");
        assert!(exact.is_complete());
        let extra = compare(&[whole], &pagemap, &[true, true], None).expect("compares");
        assert_eq!(extra.unexpected, 1);
        assert!(!extra.is_complete());
    }

    #[test]
    fn pieces_must_cover_all_of_guest_memory() {
        let dir = TempDir::new();
        let half = piece(0x10_0000, 0, PAGE_BYTES, false);
        let pagemap = dir.pagemap(&half, &[ENTRY_PRESENT]);
        assert!(matches!(
            compare(&[half], &pagemap, &[true, true], None),
            Err(GuestMemoryError::UnknownLayout(_))
        ));
        assert!(matches!(
            compare(&[half], &pagemap, &[], None),
            Err(GuestMemoryError::UnknownLayout(_))
        ));
    }

    #[test]
    fn swapped_pages_become_address_ranges() {
        let dir = TempDir::new();
        let part = piece(0x10_0000, 8 * PAGE_BYTES, 5 * PAGE_BYTES, false);
        let pagemap = dir.pagemap(
            &part,
            &[
                ENTRY_PRESENT,
                ENTRY_SWAPPED,
                ENTRY_SWAPPED,
                0,
                ENTRY_SWAPPED,
            ],
        );
        assert_eq!(
            swapped_runs(&pagemap, &part).expect("reads pagemap"),
            vec![
                0x10_0000 + PAGE_BYTES..0x10_0000 + 3 * PAGE_BYTES,
                0x10_0000 + 4 * PAGE_BYTES..0x10_0000 + 5 * PAGE_BYTES,
            ]
        );
    }

    #[test]
    fn missing_pages_are_copied_from_the_previous_file() {
        let dir = TempDir::new();
        let previous = dir.sparse("previous", 4, &[0, 1, 3]);
        let written = dir.sparse("written", 4, &[0]);
        let memory = GuestMemory::new(1, 4 * PAGE_BYTES, Some(previous.clone()));
        memory
            .copy_from_previous(&written, &[1, 3])
            .expect("copies pages");
        assert_eq!(
            std::fs::read(&written).expect("read written"),
            std::fs::read(&previous).expect("read previous")
        );
        assert_eq!(
            memory.pages_with_data(&written).expect("pages"),
            vec![true, true, false, true]
        );
    }

    #[test]
    fn a_file_of_another_size_is_refused() {
        let dir = TempDir::new();
        let short = dir.sparse("short", 3, &[0]);
        assert!(matches!(
            GuestMemory::new(1, 4 * PAGE_BYTES, None).pages_with_data(&short),
            Err(GuestMemoryError::WrongSize { .. })
        ));
    }

    #[test]
    fn hole_probe_leaves_nothing_behind() {
        let dir = TempDir::new();
        reports_single_page_holes(&dir.0).expect("probes");
        assert_eq!(std::fs::read_dir(&dir.0).expect("list dir").count(), 0);
    }

    /// The control for the swap tests: without the read back, Firecracker must
    /// leave pages out and the check must see it.
    #[tokio::test]
    async fn plain_diff_of_a_swapped_guest_fails_the_check() {
        let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
        let (Some(firecracker), Some(kernel), Some(rootfs)) = (
            var("SF_TEST_FC_BIN"),
            var("SF_TEST_FC_KERNEL"),
            var("SF_TEST_FC_ROOTFS"),
        ) else {
            return;
        };
        let dir = TempDir::new();
        let Some(firecracker_bin) = swap::firecracker_in_own_scope(&dir.0, &firecracker) else {
            return;
        };
        let backend = FirecrackerBackend::new(FirecrackerConfig {
            firecracker_bin,
            kernel_path: kernel,
            rootfs_path: rootfs,
            agent_image_path: None,
            state_dir: dir.0.clone(),
            resize2fs_bin: None,
            e2fsck_bin: None,
            free_page_reporting: true,
        })
        .expect("create backend");
        let id = ComputerId::new();
        let spec = ComputerSpec {
            boot: BootSource::Oci {
                reference: "local".to_owned(),
                digest: "sha256:0".to_owned(),
            },
            resources: Resources {
                vcpus: 1,
                memory_mib: 256,
                disk_gib: 2,
            },
            retention: Retention::Ephemeral { ttl_secs: 60 },
            egress: EgressPolicy::default(),
            env: BTreeMap::new(),
            min_isolation: IsolationLevel::MicroVm,
            arch: None,
            node_selector: BTreeMap::new(),
        };
        backend.create(id, spec).await.expect("create");
        backend.start(id).await.expect("start");
        let computer = dir.0.join(id.to_string());
        let socket = computer.join("api.sock");
        let pid = std::fs::read_dir("/proc")
            .expect("list processes")
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
            .find(|pid| {
                std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| {
                    line.split(|byte| *byte == 0)
                        .any(|argument| argument == socket.as_os_str().as_encoded_bytes())
                })
            })
            .expect("firecracker runs");
        let api = FirecrackerApi::new(&socket);
        api.pause().await.expect("pause");
        if !swap::reclaim(pid, 64 * 1024 * 1024) {
            backend.shutdown().await;
            return;
        }
        assert!(swap::swapped_bytes(pid) > 0, "nothing was swapped out");
        let memory = GuestMemory::new(pid, 256 * 1024 * 1024, None);
        let diff = async |name: &str| {
            let path = computer.join(name);
            api.create_snapshot(&SnapshotCreate {
                snapshot_type: Some(SnapshotType::Diff),
                snapshot_path: computer.join("vmstate").to_string_lossy().into_owned(),
                mem_file_path: path.to_string_lossy().into_owned(),
            })
            .await
            .expect("diff snapshot");
            memory.check(&path).expect("checks the file")
        };
        let plain = diff("plain").await;
        assert!(plain.missing_swapped > 0, "{plain:?}");
        assert!(!plain.is_complete());
        memory.read_back().expect("reads back");
        let read_back = diff("read-back").await;
        assert!(read_back.is_complete(), "{read_back:?}");
        backend.shutdown().await;
    }
}
