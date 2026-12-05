//! Private history-file format and transaction helpers.
//!
//! `History` owns the in-memory entries; this module owns the bytes on disk: record boundaries,
//! timestamps, file identity, the read cursor, locking, and atomic replacement.

use std::{
    io::Write as _,
    ops::Range,
    path::{Path, PathBuf},
};

use crate::{error, history::History, sys::fs::HistoryFileIdentity};

/// A byte cursor into a history file.
#[derive(Clone)]
pub(crate) struct ReadPosition {
    /// The file this cursor belongs to.
    pub path: PathBuf,
    /// Number of complete bytes already consumed.
    pub offset: u64,
    /// Identity of the file when the cursor was recorded.
    pub identity: Option<crate::sys::fs::HistoryFileIdentity>,
    /// Checksum of the bytes before `offset`, used to detect in-place replacement.
    pub checksum: u64,
}

/// File-format and cursor state owned by one shell session.
#[derive(Clone, Default)]
pub(crate) struct State {
    /// Byte cursor into the configured history file.
    pub read_position: Option<ReadPosition>,
    /// Cursor into the last alternate file named by a history read.
    pub alternate_read_position: Option<ReadPosition>,
    /// Number of lines reached in the last alternate file, excluding timestamp markers.
    pub alternate_read_lines: usize,
    /// A timestamped read with HISTTIMEFORMAT set enables grouping for later reads.
    pub multiline_reads: bool,
    /// Writes from this session that the read cursor has not passed yet.
    pub own_appends: Vec<OwnAppend>,
}

/// How to recognize timestamp markers and group command lines on import.
#[derive(Clone, Copy)]
pub(crate) enum ImportFormat {
    /// Group the lines following each timestamp, as in BrushX's shared history.
    Stream(u8),
    /// Each nonempty line is a command, including lines beginning with a marker.
    Plain,
    /// Each nonempty line is a command. A marker supplies the next command's timestamp.
    Timestamped(u8),
    /// Each marker begins a command that can span multiple lines.
    Multiline(u8),
}

impl ImportFormat {
    pub(crate) const fn is_marker(self, line: &[u8]) -> bool {
        match self {
            Self::Plain => false,
            Self::Stream(marker) | Self::Timestamped(marker) | Self::Multiline(marker) => {
                is_timestamp_marker(line, marker)
            }
        }
    }

    pub(crate) fn complete_end(self, bytes: &[u8]) -> usize {
        match self {
            Self::Plain => bytes
                .iter()
                .rposition(|&byte| byte == b'\n')
                .map_or(0, |i| i + 1),
            Self::Stream(marker) | Self::Timestamped(marker) | Self::Multiline(marker) => {
                complete_record_end(bytes, marker)
            }
        }
    }
}

/// A batch this session appended, identified by its exact bytes and location.
#[derive(Clone)]
pub(crate) struct OwnAppend {
    pub path: PathBuf,
    pub identity: Option<HistoryFileIdentity>,
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl OwnAppend {
    fn belongs_to(&self, path: &Path, identity: Option<HistoryFileIdentity>) -> bool {
        self.identity == identity && (identity.is_some() || self.path == path)
    }

    fn range_in(&self, bytes: &[u8], offset: u64) -> Option<Range<usize>> {
        let start = usize::try_from(self.offset.checked_sub(offset)?).ok()?;
        let end = start.checked_add(self.bytes.len())?;
        // A previous writer may have left a partial line. Skip complete ranges only.
        if start > 0 && bytes.get(start - 1) != Some(&b'\n') {
            return None;
        }
        (bytes.get(start..end) == Some(self.bytes.as_slice())).then_some(start..end)
    }
}

impl State {
    /// Imports the unread prefix, leaving out precisely the bytes this session wrote.
    pub fn import_new_history(
        &self,
        position: &ReadPosition,
        bytes: &[u8],
        skip: usize,
        format: ImportFormat,
    ) -> Result<History, error::Error> {
        let mut own_ranges: Vec<_> = self
            .own_appends
            .iter()
            .filter(|append| append.belongs_to(&position.path, position.identity))
            .filter_map(|append| append.range_in(bytes, position.offset))
            .collect();
        if own_ranges.is_empty() {
            return History::import_with_format(&bytes[skip..], format);
        }

        own_ranges.sort_unstable_by_key(|range| range.start);
        let mut history = History::default();
        let mut start = skip;
        for range in own_ranges {
            if start < range.start {
                history.append_with_format(&bytes[start..range.start], format)?;
            }
            start = start.max(range.end);
        }
        // Parse foreign chunks independently so removing a local timestamped entry
        // cannot merge text from the next entry into the previous one.
        history.append_with_format(&bytes[start..], format)?;
        Ok(history)
    }

    /// Drops writes the cursor passed, and invalidates writes lost to replacement or truncation.
    pub fn forget_consumed_appends(&mut self, position: &ReadPosition, length: u64) {
        self.own_appends.retain(|append| {
            if append.belongs_to(&position.path, position.identity) {
                let end = append.offset + append.bytes.len() as u64;
                end > position.offset && end <= length
            } else {
                append.path != position.path
            }
        });
    }
}

/// Returns a checksum of the last (up to) 256 bytes of `bytes`.
pub(crate) fn tail_checksum(bytes: &[u8]) -> u64 {
    let start = bytes.len().saturating_sub(256);
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in &bytes[start..] {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// A Bash history timestamp starts with the history comment byte followed by an ASCII
/// digit. The remaining bytes do not affect the record boundary.
pub(crate) const fn is_timestamp_marker(line: &[u8], marker: u8) -> bool {
    matches!(line, [first, b'0'..=b'9', ..] if *first == marker)
}

/// Iterates over complete file lines other than timestamp markers, with their end offsets.
pub(crate) fn history_line_ends(
    bytes: &[u8],
    format: ImportFormat,
) -> impl Iterator<Item = usize> + '_ {
    bytes
        .split_inclusive(|&byte| byte == b'\n')
        .scan(0, |offset, line| {
            *offset += line.len();
            Some((line, *offset))
        })
        .filter_map(move |(line, end)| (!format.is_marker(line)).then_some(end))
}

/// Returns the end of the last complete history record in `bytes`.
///
/// A newline normally completes a record, but in a timestamped file a timestamp without a
/// following command is only half a record. Leave that timestamp for the next read rather than
/// committing the cursor past it.
pub(crate) fn complete_record_end(bytes: &[u8], marker: u8) -> usize {
    let Some(last_newline) = bytes.iter().rposition(|byte| *byte == b'\n') else {
        return 0;
    };
    let end = last_newline + 1;
    let lines: Vec<&[u8]> = bytes[..last_newline].split(|byte| *byte == b'\n').collect();
    let mut offset = 0;
    let mut trailing_timestamp = None;
    let mut has_command = false;
    for line in lines {
        if is_timestamp_marker(line, marker) {
            if has_command || trailing_timestamp.is_none() {
                trailing_timestamp = Some(offset);
                has_command = false;
            }
        } else if !line.strip_suffix(b"\r").unwrap_or(line).is_empty() {
            has_command = true;
        }
        offset += line.len() + 1;
    }

    if trailing_timestamp.is_some() && !has_command {
        trailing_timestamp.unwrap_or(end)
    } else {
        end
    }
}

/// Keeps the last `max_items` entries in a history file's raw bytes.
///
/// Timestamp lines (`#<digits>`) start entries; otherwise each newline-terminated line is an
/// entry. The returned bytes preserve the original encoding, line endings, and timestamp lines.
pub(crate) fn trim_history_bytes(contents: &[u8], max_items: usize, marker: u8) -> Vec<u8> {
    let lines: Vec<&[u8]> = contents.split_inclusive(|byte| *byte == b'\n').collect();
    let mut entries: Vec<Vec<&[u8]>> = Vec::new();
    let mut timed = false;
    for line in lines {
        if is_timestamp_marker(line, marker) {
            timed = true;
            entries.push(vec![line]);
        } else if timed {
            if let Some(entry) = entries.last_mut() {
                entry.push(line);
            }
        } else {
            entries.push(vec![line]);
        }
    }

    if entries.len() <= max_items {
        return contents.to_vec();
    }
    if max_items == 0 {
        return Vec::new();
    }

    entries[entries.len() - max_items..]
        .iter()
        .flatten()
        .flat_map(|line| line.iter().copied())
        .collect()
}

/// Reads a history file, trims it by raw record boundaries, and writes it back with the selected
/// transaction policy. No UTF-8 decoding is performed.
pub(crate) fn trim_history_file(
    path: &Path,
    max_items: usize,
    mode: crate::history::HistoryWriteMode,
    marker: u8,
) -> Result<(), error::Error> {
    if !path.try_exists()? {
        return Ok(());
    }
    // A cooperating writer can append or replace the file while we wait for the lock.
    // Take the snapshot only after obtaining it and keep it through the replacement.
    let _lock = (mode == crate::history::HistoryWriteMode::Portable)
        .then(|| lock_history_file(path))
        .transpose()?;
    let contents = match std::fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let trimmed = trim_history_bytes(&contents, max_items, marker);
    if trimmed == contents {
        return Ok(());
    }
    if mode == crate::history::HistoryWriteMode::Portable {
        atomic_write(path, &trimmed)
    } else {
        write_in_place(path, &trimmed)
    }
}

/// Replaces a history file with `contents` using the configured write policy.
pub(crate) fn replace_contents(
    path: &Path,
    contents: &[u8],
    mode: crate::history::HistoryWriteMode,
) -> Result<(), error::Error> {
    if mode == crate::history::HistoryWriteMode::Portable {
        let _lock = lock_history_file(path)?;
        atomic_write(path, contents)
    } else {
        write_in_place(path, contents)
    }
}

/// Writes `contents` to the target in place, creating a new file privately.
pub(crate) fn write_in_place(path: &Path, contents: &[u8]) -> Result<(), error::Error> {
    write_in_place_file(path, contents).map(drop)
}

fn write_in_place_file(path: &Path, contents: &[u8]) -> Result<std::fs::File, error::Error> {
    let mut file = match crate::sys::fs::create_new_private_file(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(path)?
        }
        Err(error) => return Err(error.into()),
    };
    file.write_all(contents)?;
    file.flush()?;
    Ok(file)
}

/// Rewrites a startup snapshot and identifies the exact file written. The caller handles locking.
pub(crate) fn write_startup_trim(
    path: &Path,
    contents: &[u8],
    mode: crate::history::HistoryWriteMode,
) -> Result<Option<crate::sys::fs::HistoryFileIdentity>, error::Error> {
    let identity = |file: &std::fs::File| {
        crate::sys::fs::history_file_metadata(file)
            .ok()
            .and_then(|(_, identity)| identity)
    };
    if mode == crate::history::HistoryWriteMode::Portable {
        atomic_write_with(path, contents, identity)
    } else {
        write_in_place_file(path, contents).map(|file| identity(&file))
    }
}

/// Locks the history file used at `path`.
pub(crate) fn lock_history_file(
    path: &Path,
) -> Result<crate::sys::fs::HistoryFileLock, error::Error> {
    let file = open_lock_file(&lock_path(path))?;
    Ok(crate::sys::fs::lock_history_file(file)?)
}

/// Returns the sidecar lock file path for a history path.
///
/// The lock lives next to the resolved history target, so every writer of the same file uses
/// one lock regardless of `TMPDIR` or the spelling used to reach it.
pub(crate) fn lock_path(path: &Path) -> PathBuf {
    let target = path.canonicalize().unwrap_or_else(|_| {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir().map_or_else(|_| path.to_path_buf(), |cwd| cwd.join(path))
        };
        let Some(file_name) = absolute.file_name() else {
            return absolute;
        };
        let parent = absolute
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .unwrap_or_else(|| {
                absolute
                    .parent()
                    .map_or_else(|| Path::new("").to_path_buf(), Path::to_path_buf)
            });
        parent.join(file_name)
    });
    let Some(file_name) = target.file_name() else {
        return target.with_extension("brushx-lock");
    };
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(file_name);
    lock_name.push(".brushx-lock");
    target.with_file_name(lock_name)
}

/// Opens a history file for appending, creating a new file privately (0600 on Unix).
pub(crate) fn open_append_file(path: &Path) -> Result<std::fs::File, error::Error> {
    match crate::sys::fs::create_new_private_file(path) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(std::fs::OpenOptions::new().append(true).open(path)?)
        }
        Err(error) => Err(error.into()),
    }
}

/// Opens or creates the sidecar lock file.
pub(crate) fn open_lock_file(path: &Path) -> Result<std::fs::File, error::Error> {
    match crate::sys::fs::create_new_private_file(path) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Ok(std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)?)
        }
        Err(error) => Err(error.into()),
    }
}

/// Writes `contents` to an exclusively-created temporary file next to `target`, then renames
/// it into place. A symlinked target is resolved; existing permissions are preserved.
pub(crate) fn atomic_write(path: &Path, contents: &[u8]) -> Result<(), error::Error> {
    atomic_write_with(path, contents, |_| ())
}

fn atomic_write_with<T>(
    path: &Path,
    contents: &[u8],
    written: impl FnOnce(&std::fs::File) -> T,
) -> Result<T, error::Error> {
    let target = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => std::fs::canonicalize(path)?,
        _ => path.to_path_buf(),
    };
    let target_metadata = match std::fs::metadata(&target) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let permissions = target_metadata.as_ref().map(std::fs::Metadata::permissions);

    let file_name = target.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid history file")
    })?;

    let mut created = None;
    for attempt in 0..100_u32 {
        let mut temp_name = std::ffi::OsString::from(".");
        temp_name.push(file_name);
        temp_name.push(format!(".tmp.{}.{attempt}", std::process::id()));
        let candidate = target.with_file_name(temp_name);
        match crate::sys::fs::new_history_replacement(&candidate) {
            Ok(file) => {
                created = Some((file, candidate));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    let Some((mut file, temp_path)) = created else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create a private history temporary file",
        )
        .into());
    };

    let result = (|| -> Result<T, error::Error> {
        crate::sys::fs::prepare_history_replacement(&file, &target, target_metadata.is_some())?;
        file.write_all(contents)?;
        if let Some(permissions) = permissions {
            std::fs::set_permissions(&temp_path, permissions)?;
        }
        crate::sys::fs::preserve_history_group(&file, target_metadata.as_ref())?;
        file.sync_all()?;
        let written = written(&file);
        drop(file);
        crate::sys::fs::replace_file(&temp_path, &target)?;
        Ok(written)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result
}
