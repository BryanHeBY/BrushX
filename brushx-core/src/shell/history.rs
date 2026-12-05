//! History management for shells.

use std::{
    collections::BTreeSet,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use crate::{
    ExecutionParameters, error,
    history::{History, HistoryControl, HistoryWriteMode},
    history_file::{
        ImportFormat, ReadPosition, complete_record_end, history_line_ends, is_timestamp_marker,
        lock_history_file, tail_checksum, trim_history_bytes, write_startup_trim,
    },
    openfiles, patterns,
    sys::{
        fd::{open_regular_file, read_file_from},
        fs::{HistoryFileIdentity, history_file_identity_at_path, history_file_metadata},
    },
};

/// Joins the lines of a multi-line command the way bash's `cmdhist` does.
///
/// The tokenizer identifies continuations and the newline tokens eligible for joining. The
/// parser then checks whether each eligible newline can become `"; "` or a space. This keeps
/// separate commands in a block while allowing a space after `then`, `do`, or a trailing pipe.
fn join_multiline_command(command: &str, parser_options: &brushx_parser::ParserOptions) -> String {
    if !command.contains('\n') {
        return command.to_owned();
    }

    let Ok(layout) = brushx_parser::multiline_layout(command, parser_options) else {
        return command.to_owned();
    };
    if layout.has_here_document {
        // Keep here-document lines together as entered, including their terminal newline.
        return if command.ends_with('\n') {
            command.to_owned()
        } else {
            format!("{command}\n")
        };
    }
    if layout.line_breaks.is_empty() {
        return command.to_owned();
    }
    let mut lines = Vec::with_capacity(layout.line_breaks.len() + 1);
    let mut separators = Vec::with_capacity(layout.line_breaks.len());
    let mut remaining = command;
    let mut start = 0;
    for line_break in layout.line_breaks {
        let (offset, length, separator) = match line_break {
            brushx_parser::SourceLineBreak::Newline(offset) => (offset, 1, "\n"),
            brushx_parser::SourceLineBreak::Continuation(offset) => (offset - 1, 2, ""),
        };
        if offset + length == command.len() && separator == "\n" {
            break;
        }
        let (line, tail) = remaining.split_at(offset - start);
        lines.push(line);
        separators.push(separator);
        remaining = tail.split_at(length).1;
        start = offset + length;
    }
    lines.push(remaining);

    if let Some(replacements) = layout.newline_replacements {
        for (separator, (_, replacement)) in separators.iter_mut().zip(replacements) {
            *separator = replacement;
        }
        return render_history_lines(&lines, &separators);
    }

    let parse = |source: &str| {
        brushx_parser::Parser::new(source.as_bytes(), parser_options)
            .parse_program()
            .map(|_| ())
    };
    for boundary in 0..separators.len() {
        if separators[boundary].is_empty() {
            continue;
        }

        separators[boundary] = "; ";
        if parse(&render_history_lines(&lines, &separators)).is_err() {
            separators[boundary] = " ";
            if parse(&render_history_lines(&lines, &separators)).is_err() {
                separators[boundary] = "\n";
            }
        }
    }

    let joined = render_history_lines(&lines, &separators);
    if parse(&joined).is_ok() {
        joined
    } else {
        command.to_owned()
    }
}

/// Renders source spans with the chosen history separators.
fn render_history_lines(lines: &[&str], separators: &[&str]) -> String {
    let mut rendered = String::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            rendered.push_str(separators[index - 1]);
        }
        rendered.push_str(line);
    }
    rendered
}

/// A cheap checksum of the last (up to) 256 bytes of `bytes`, used to notice that a file's
/// prefix was replaced in place even when its size and inode did not change.
/// Splits `HISTIGNORE` on unescaped colons, removing the backslash that escapes a colon.
fn split_ignore_patterns(ignore: &str) -> Vec<String> {
    let mut patterns = Vec::new();
    let mut current = String::new();
    let mut characters = ignore.chars();

    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                if let Some(next) = characters.next() {
                    if next != ':' {
                        current.push('\\');
                    }
                    current.push(next);
                } else {
                    current.push('\\');
                }
            }
            ':' => patterns.push(std::mem::take(&mut current)),
            _ => current.push(character),
        }
    }
    patterns.push(current);
    patterns
}

/// A history size variable's explicit state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HistoryLimit {
    /// The variable was not set; a default may apply.
    Unset,
    /// The variable was set to an empty, non-numeric, or negative value.
    Unlimited,
    /// The variable was set to a non-negative integer.
    Limited(usize),
}

/// The startup bytes and the metadata of the handle that supplied them.
struct StartupHistorySnapshot {
    bytes: Vec<u8>,
    file: Option<(std::fs::Metadata, Option<HistoryFileIdentity>)>,
}

const MAX_FILE_SIZE_FOR_HISTORY_IMPORT: u64 = 1024 * 1024 * 1024; // 1 GiB

/// Reads the tail and its checksum prefix, with the same size limit as startup imports.
fn read_history_tail(
    file: &std::fs::File,
    start: u64,
    length: u64,
) -> Result<Vec<u8>, error::Error> {
    if length - start > MAX_FILE_SIZE_FOR_HISTORY_IMPORT {
        return Err(error::ErrorKind::HistoryFileTooLargeToImport.into());
    }
    let mut bytes = Vec::new();
    read_file_from(file, start)?
        .take(MAX_FILE_SIZE_FOR_HISTORY_IMPORT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_SIZE_FOR_HISTORY_IMPORT {
        return Err(error::ErrorKind::HistoryFileTooLargeToImport.into());
    }
    Ok(bytes)
}

impl StartupHistorySnapshot {
    fn read(file: openfiles::OpenFile) -> Result<Option<Self>, error::Error> {
        Self::read_with_limit(file, MAX_FILE_SIZE_FOR_HISTORY_IMPORT)
    }

    fn read_with_limit(
        mut file: openfiles::OpenFile,
        limit: u64,
    ) -> Result<Option<Self>, error::Error> {
        let mut bytes = Vec::new();
        let file = if let openfiles::OpenFile::File(handle) = &file {
            let (metadata, identity) = history_file_metadata(handle)?;
            let file_size = metadata.len();
            // Also skip non-regular files that report size zero despite having contents.
            if file_size == 0 {
                return Ok(None);
            }
            if file_size > limit {
                return Err(error::ErrorKind::HistoryFileTooLargeToImport.into());
            }
            // Keep appends after this size observation for the next incremental read.
            file.take(file_size).read_to_end(&mut bytes)?;
            Some((metadata, identity))
        } else {
            file.read_to_end(&mut bytes)?;
            None
        };
        Ok(Some(Self { bytes, file }))
    }

    fn trim(
        &mut self,
        path: &Path,
        limit: usize,
        mode: HistoryWriteMode,
        marker: u8,
    ) -> Result<(), error::Error> {
        let Some((original, identity)) = &mut self.file else {
            return Ok(());
        };
        let trimmed = trim_history_bytes(&self.bytes, limit, marker);
        if trimmed.len() == self.bytes.len() {
            return Ok(());
        }

        // The portable lock covers cooperating writers. Leave a changed path or file for
        // the next incremental read if a writer outside that lock has already modified it.
        let (current, current_identity) = history_file_metadata(&std::fs::File::open(path)?)?;
        if current_identity != *identity
            || current.len() != self.bytes.len() as u64
            || current.modified().ok() != original.modified().ok()
        {
            return Ok(());
        }
        *identity = write_startup_trim(path, &trimmed, mode)?;
        self.bytes = trimmed;
        Ok(())
    }
}

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    pub(super) fn load_startup_history(&mut self) -> Result<(), error::Error> {
        let Some(path) = self.history_file_path() else {
            return Ok(());
        };

        let mut file_limit = self.history_file_size_limit();
        // Take the writer lock before the snapshot if startup may trim the file. A session
        // that cannot lock the file can still import it and track future appends.
        let _lock = if file_limit.is_some() && self.history_write_mode == HistoryWriteMode::Portable
        {
            if path.metadata().is_ok_and(|metadata| {
                metadata.is_file()
                    && (1..=MAX_FILE_SIZE_FOR_HISTORY_IMPORT).contains(&metadata.len())
            }) {
                match lock_history_file(&path) {
                    Ok(lock) => Some(lock),
                    Err(error) => {
                        tracing::warn!("could not lock history file for startup trim: {error}");
                        file_limit = None;
                        None
                    }
                }
            } else {
                file_limit = None;
                None
            }
        } else {
            None
        };

        let file = self.open_file(
            std::fs::File::options().read(true),
            &path,
            &self.default_exec_params(),
        )?;
        if let Some(snapshot) = StartupHistorySnapshot::read(file)? {
            self.install_startup_history(path, snapshot, file_limit)?;
        }
        Ok(())
    }

    fn install_startup_history(
        &mut self,
        path: PathBuf,
        mut snapshot: StartupHistorySnapshot,
        file_limit: Option<usize>,
    ) -> Result<(), error::Error> {
        let original_len = snapshot.bytes.len();
        let marker = self.env.history_comment();
        let complete_end = complete_record_end(&snapshot.bytes, marker);
        // Automatic history loading preserves saved multiline entries across sessions.
        let mut history = History::import_with_format(
            &snapshot.bytes[..complete_end],
            ImportFormat::Stream(marker),
        )?;
        self.history_file_state.multiline_reads |=
            self.env.is_set("HISTTIMEFORMAT") && is_timestamp_marker(&snapshot.bytes, marker);
        if let Some(limit) = self.history_size_limit() {
            history.retain_last(limit);
        }
        history.set_write_mode(self.history_write_mode);
        if let Some(limit) = file_limit
            && let Err(error) = snapshot.trim(&path, limit, self.history_write_mode, marker)
        {
            tracing::warn!("could not trim history file at startup: {error}");
        }

        // Trimming retains a suffix. Translate the consumed boundary to that suffix, including
        // when the rewrite kept only an unfinished record or left the file empty.
        let end = complete_end.saturating_sub(original_len - snapshot.bytes.len());
        self.history_file_state.read_position = snapshot.file.map(|(_, identity)| ReadPosition {
            path,
            offset: end as u64,
            identity,
            checksum: tail_checksum(&snapshot.bytes[..end]),
        });
        self.history = Some(history);
        Ok(())
    }

    /// Returns the number of entries the in-memory history may hold, or `None` for no limit.
    /// `HISTSIZE` takes precedence; an inputrc `history-size` still caps a history that the
    /// environment leaves uncapped.
    fn history_size_limit(&self) -> Option<usize> {
        match self.env_history_limit("HISTSIZE") {
            HistoryLimit::Limited(limit) => Some(
                self.readline_options
                    .history_size
                    .map_or(limit, |readline| limit.min(readline)),
            ),
            HistoryLimit::Unlimited => self.readline_options.history_size,
            HistoryLimit::Unset => self.readline_options.history_size,
        }
    }

    /// Returns the number of entries the history file may hold, or `None` for no limit.
    fn history_file_size_limit(&self) -> Option<usize> {
        match self.env_history_limit("HISTFILESIZE") {
            HistoryLimit::Limited(limit) => Some(limit),
            HistoryLimit::Unlimited => None,
            // Bash defaults HISTFILESIZE to HISTSIZE after startup. Only an unset
            // HISTFILESIZE gets this default; explicit empty, non-numeric, or negative values
            // disable trimming.
            HistoryLimit::Unset => self.history_size_limit(),
        }
    }

    /// Parses a history size variable, preserving the difference between unset, explicitly
    /// unlimited, and a numeric limit.
    fn env_history_limit(&self, name: &str) -> HistoryLimit {
        let Some(value) = self.env_str(name) else {
            return HistoryLimit::Unset;
        };
        match value.trim().parse::<i64>() {
            Ok(value) if value >= 0 => {
                usize::try_from(value).map_or(HistoryLimit::Unlimited, HistoryLimit::Limited)
            }
            _ => HistoryLimit::Unlimited,
        }
    }

    /// Returns whether `HISTIGNORE` says to leave `command` out. Patterns are shell globs, and
    /// a pattern of `&` means the command just recorded before this one.
    fn history_ignored(&self, command: &str) -> Result<bool, error::Error> {
        let Some(ignore) = self.env_str("HISTIGNORE") else {
            return Ok(false);
        };
        let previous = self
            .history
            .as_ref()
            .and_then(crate::history::History::last)
            .map(|item| item.command_line.as_str());

        for pattern in split_ignore_patterns(&ignore) {
            if pattern.is_empty() {
                continue;
            }
            if pattern == "&" {
                if previous == Some(command) {
                    return Ok(true);
                }
                continue;
            }

            let pattern = patterns::Pattern::from(pattern.as_str())
                .set_extended_globbing(self.options.extended_globbing);
            if pattern.exactly_matches(command)? {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Returns the configured history file write policy.
    pub const fn history_write_mode(&self) -> crate::history::HistoryWriteMode {
        self.history_write_mode
    }

    /// Sets the history file write policy, including for an already-loaded history.
    #[expect(
        clippy::missing_const_for_fn,
        reason = "updating the loaded history requires a mutable borrow, which is not const"
    )]
    pub fn set_history_write_mode(&mut self, mode: crate::history::HistoryWriteMode) {
        self.history_write_mode = mode;
        if let Some(history) = &mut self.history {
            history.set_write_mode(mode);
        }
    }

    /// Returns the history list, creating it for an explicit history operation if needed.
    /// This does not enable automatic recording of commands.
    pub fn history_mut_or_init(&mut self) -> &mut crate::history::History {
        self.history.get_or_insert_with(|| {
            let mut history = crate::history::History::default();
            history.set_write_mode(self.history_write_mode);
            history
        })
    }

    /// Returns the path to the history file used by the shell, if one is set.
    pub fn history_file_path(&self) -> Option<PathBuf> {
        self.env_str("HISTFILE")
            .filter(|s| !s.is_empty())
            .map(|s| self.absolute_path(s.as_ref()))
    }

    /// Returns the path to the history file used by the shell, if one is set.
    pub fn history_time_format(&self) -> Option<String> {
        self.env_str("HISTTIMEFORMAT").map(|s| s.into_owned())
    }

    /// Adds an explicit history entry using this session's current timestamp marker.
    pub fn record_history_entry(&mut self, command: impl Into<String>) -> Result<(), error::Error> {
        let marker = self.env.history_comment();
        self.history_mut_or_init().add_recorded(command, marker)
    }

    /// Rewrites the selected file using the session's history settings.
    pub fn write_history_file(&mut self, path: &Path) -> Result<(), error::Error> {
        let path = self.absolute_path(path);
        let marker = self.history_write_marker();
        self.history_mut_or_init()
            .flush_with_marker(path, false, false, marker)
    }

    fn history_write_marker(&self) -> Option<u8> {
        self.env
            .is_set("HISTTIMEFORMAT")
            .then(|| self.env.history_comment())
    }

    /// Reads history from `path` (or the shell's history file) into the current session.
    ///
    /// `new_only` reads entries past the last consumed position. When a read switches between
    /// alternate files, it skips the number of lines reached in the previous alternate file.
    /// The configured history file keeps its own cursor, including for automatic sharing.
    /// A shorter alternate file advances the line position to its end. Replacement of the
    /// configured file is recovered from the beginning, with overlap against the in-memory
    /// history removed.
    pub fn read_history_file(
        &mut self,
        path: Option<&Path>,
        new_only: bool,
    ) -> Result<(), error::Error> {
        self.read_history_file_impl(path, new_only, None)
    }

    /// Imports a history file for `history -r` or `history -n`.
    ///
    /// Descriptor paths use this command's redirections, and timestamped entries follow
    /// the session's Bash history-file reading rules. Incremental reads share the cursors
    /// used by [`Shell::read_history_file`](crate::Shell::read_history_file).
    pub fn read_history_file_in_context(
        &mut self,
        path: Option<&Path>,
        new_only: bool,
        params: &ExecutionParameters,
    ) -> Result<(), error::Error> {
        self.read_history_file_impl(path, new_only, Some(params))
    }

    fn read_history_file_impl(
        &mut self,
        path: Option<&Path>,
        new_only: bool,
        params: Option<&ExecutionParameters>,
    ) -> Result<(), error::Error> {
        let configured_path = self.history_file_path();
        let Some(mut path) = path
            .map(|path| self.absolute_path(path))
            .or_else(|| configured_path.clone())
        else {
            return Ok(());
        };

        let mut alternate = configured_path.as_ref() != Some(&path);
        let result: Result<(), error::Error> = (|| {
            let file = if let Some(params) = params
                && let Some(fd) = super::fs::shell_fd_path_to_fd(&path)
            {
                let file = params
                    .try_fd(self, fd)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
                open_regular_file(&file)?
            } else {
                if params.is_some() && !path.metadata()?.is_file() {
                    return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
                }
                std::fs::File::open(&path)?
            };
            let (metadata, file_id) = history_file_metadata(&file)?;
            if alternate
                && let Some(configured) = configured_path
                && file_id.is_some()
                && history_file_identity_at_path(&configured) == file_id
            {
                // A link to HISTFILE shares its read cursor, including with automatic reads.
                alternate = false;
                path = configured;
            }
            let format = if params.is_some() {
                self.explicit_history_import_format(&file)?
            } else {
                ImportFormat::Stream(self.env.history_comment())
            };
            let position = ReadPosition {
                path,
                offset: 0,
                identity: file_id,
                checksum: 0,
            };
            self.read_open_history_file(
                &file,
                position,
                metadata.len(),
                alternate,
                new_only,
                format,
            )?;
            self.history_file_state.multiline_reads |= matches!(format, ImportFormat::Multiline(_));
            Ok(())
        })();
        if alternate
            && result
                .as_ref()
                .is_err_and(|err| err.as_io_error().is_some())
        {
            self.history_file_state.alternate_read_lines = 0;
            self.history_file_state.alternate_read_position = None;
        }
        result
    }

    fn explicit_history_import_format(
        &self,
        file: &std::fs::File,
    ) -> Result<ImportFormat, error::Error> {
        let mut first_bytes = [0; 2];
        match read_file_from(file, 0)?.read_exact(&mut first_bytes) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => (),
            Err(error) => return Err(error.into()),
        }
        Ok(self.history_import_format(&first_bytes))
    }

    fn history_import_format(&self, bytes: &[u8]) -> ImportFormat {
        let marker = self.env.history_comment();
        let starts_with_timestamp = is_timestamp_marker(bytes, marker);
        let time_format_set = self.env.is_set("HISTTIMEFORMAT");
        if self.history_file_state.multiline_reads || (starts_with_timestamp && time_format_set) {
            ImportFormat::Multiline(marker)
        } else if starts_with_timestamp || time_format_set {
            ImportFormat::Timestamped(marker)
        } else {
            ImportFormat::Plain
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "only the checksum prefix length, at most 256 bytes, is converted to usize"
    )]
    #[allow(
        clippy::too_many_lines,
        reason = "a flat incremental-read state machine"
    )]
    fn read_open_history_file(
        &mut self,
        file: &std::fs::File,
        mut position: ReadPosition,
        length: u64,
        alternate: bool,
        new_only: bool,
        format: ImportFormat,
    ) -> Result<(), error::Error> {
        let read_position = if alternate {
            &self.history_file_state.alternate_read_position
        } else {
            &self.history_file_state.read_position
        };
        let stored = if new_only {
            read_position.clone()
        } else {
            None
        };
        let candidate = stored.as_ref().and_then(|stored| {
            (stored.offset <= length
                && stored.identity == position.identity
                && (position.identity.is_some() || stored.path == position.path))
                .then_some(stored.offset)
        });

        let read_from = candidate.map_or(0, |position| position.saturating_sub(256));
        let mut bytes = read_history_tail(file, read_from, length)?;

        let mut offset = candidate.unwrap_or(0);
        let mut prefix_len = (offset - read_from) as usize;
        if offset > 0
            && stored.as_ref().is_some_and(|position| {
                bytes
                    .get(..prefix_len)
                    .is_none_or(|prefix| tail_checksum(prefix) != position.checksum)
            })
        {
            offset = 0;
            prefix_len = 0;
            bytes = read_history_tail(file, 0, length)?;
        }

        let new_bytes = &bytes[prefix_len..];
        let complete_end = format.complete_end(new_bytes);
        let complete_bytes = &new_bytes[..complete_end];
        let mut skip_bytes = 0;
        if alternate {
            let lines_read = self.history_file_state.alternate_read_lines;
            let mut line_ends = history_line_ends(complete_bytes, format);
            // A different or shortened named file still starts at the previous
            // line position. The configured file has its own recovery cursor.
            let mut skipped = 0;
            if offset == 0 && stored.is_some() {
                for end in line_ends.by_ref().take(lines_read) {
                    skip_bytes = end;
                    skipped += 1;
                }
            }
            let previous = if offset == 0 { 0 } else { lines_read };
            self.history_file_state.alternate_read_lines = previous + skipped + line_ends.count();
        }
        position.offset = offset;
        if complete_end == 0 {
            position.checksum = tail_checksum(&bytes[..prefix_len]);
            self.record_history_read(position, alternate, length);
            return Ok(());
        }

        let cursor_reset = !alternate
            && new_only
            && stored.as_ref().is_some_and(|stored| {
                stored.path == position.path && stored.offset > 0 && offset == 0
            });
        let imported = if new_only {
            self.history_file_state.import_new_history(
                &position,
                complete_bytes,
                skip_bytes,
                format,
            )?
        } else {
            History::import_with_format(complete_bytes, format)?
        };
        let size_limit = self.history_size_limit();
        let Some(history) = &mut self.history else {
            return Err(error::ErrorKind::HistoryNotEnabled.into());
        };
        let overlap = if cursor_reset {
            let imported_lines: Vec<_> = imported
                .iter()
                .map(|item| item.command_line.as_str())
                .collect();
            let all_existing: Vec<_> = history
                .iter()
                .map(|item| item.command_line.as_str())
                .collect();
            let existing_lines: Vec<_> = all_existing
                .iter()
                .rev()
                .take(imported_lines.len())
                .copied()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let mut skip = 0;
            for count in 1..=existing_lines.len().min(imported_lines.len()) {
                if existing_lines[existing_lines.len() - count..] == imported_lines[..count] {
                    skip = count;
                }
            }
            skip
        } else {
            0
        };
        for item in imported.iter().skip(overlap) {
            history.append_item_from(&imported, item)?;
        }
        if let Some(limit) = size_limit {
            history.retain_last_preserving_retry(limit);
        }
        position.offset += complete_end as u64;
        position.checksum = tail_checksum(&bytes[..prefix_len + complete_end]);
        self.record_history_read(position, alternate, length);

        Ok(())
    }

    fn record_history_read(&mut self, position: ReadPosition, alternate: bool, length: u64) {
        self.history_file_state
            .forget_consumed_appends(&position, length);
        if alternate {
            self.history_file_state.alternate_read_position = Some(position);
        } else {
            self.history_file_state.read_position = Some(position);
        }
    }

    /// Records that the complete history file was just written through `offset`.
    fn remember_history_file_end(&mut self) {
        let Some(path) = self.history_file_path() else {
            return;
        };
        let Ok(mut file) = std::fs::File::open(&path) else {
            return;
        };
        let Ok((metadata, file_id)) = crate::sys::fs::history_file_metadata(&file) else {
            return;
        };
        let offset = metadata.len();
        let start = offset.saturating_sub(256);
        let mut tail = Vec::new();
        if file.seek(SeekFrom::Start(start)).is_err()
            || file
                .by_ref()
                .take(offset - start)
                .read_to_end(&mut tail)
                .is_err()
            || tail.len() as u64 != offset - start
        {
            return;
        }
        let checksum = tail_checksum(&tail);
        self.record_history_read(
            ReadPosition {
                path,
                offset,
                identity: file_id,
                checksum,
            },
            false,
            offset,
        );
    }

    /// Reads entries other sessions appended to the shell's history file since this session last
    /// read or saved it.
    pub fn read_new_history(&mut self) -> Result<(), error::Error> {
        // A session that has not saved yet has no file; that is not an error for share mode.
        let Some(path) = self.history_file_path() else {
            return Ok(());
        };
        if !path.exists() {
            return Ok(());
        }
        self.read_history_file(Some(&path), true)
    }

    /// Appends the session's unsaved entries to the history file, regardless of `histappend`.
    ///
    /// Immediate appends and share mode must never rewrite the file mid-session: another
    /// session may have written entries this shell has not seen. The final save decides
    /// whether the session appends or overwrites.
    pub fn append_history(&mut self) -> Result<(), error::Error> {
        let Some(history_file_path) = self.history_file_path() else {
            return Ok(());
        };
        self.append_history_file(&history_file_path)?;
        if let Some(limit) = self.history_size_limit()
            && let Some(history) = &mut self.history
        {
            history.retain_last(limit);
        }
        Ok(())
    }

    /// Appends the session's unsaved entries to the given history file.
    ///
    /// Later incremental reads skip these writes. The cursor and the in-memory history size
    /// are unchanged, so entries written by other sessions remain available to read.
    pub fn append_history_file(&mut self, path: &Path) -> Result<(), error::Error> {
        if !self.history.as_ref().is_some_and(History::has_unsaved) {
            return Ok(());
        }
        let path = self.absolute_path(path);
        let _lock = if self.history_write_mode == crate::history::HistoryWriteMode::Portable {
            Some(match lock_history_file(&path) {
                Ok(lock) => lock,
                Err(error) => {
                    if let Some(history) = &mut self.history {
                        history.mark_dirty_retry();
                    }
                    return Err(error);
                }
            })
        } else {
            None
        };
        self.append_history_unlocked(&path)
    }

    /// Appends under the caller's lock when the portable write policy is in use.
    fn append_history_unlocked(&mut self, path: &Path) -> Result<(), error::Error> {
        let marker = self.history_write_marker();
        if let Some(history) = &mut self.history {
            match history.append_unsaved(path, marker) {
                Ok(append) => self.history_file_state.own_appends.extend(append),
                Err(error) => {
                    history.mark_dirty_retry();
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Imports and appends in one transaction for an explicit share session.
    ///
    /// Pending local entries are held aside while foreign records are imported, so a
    /// HISTSIZE trim cannot discard a command that has not reached disk yet.
    pub fn share_history(&mut self) -> Result<(), error::Error> {
        let Some(history_file_path) = self.history_file_path() else {
            return Ok(());
        };
        let _lock = if self.history_write_mode == crate::history::HistoryWriteMode::Portable {
            Some(match lock_history_file(history_file_path.as_path()) {
                Ok(lock) => lock,
                Err(error) => {
                    if let Some(history) = &mut self.history {
                        history.mark_dirty_retry();
                    }
                    return Err(error);
                }
            })
        } else {
            None
        };
        let pending = self
            .history
            .as_mut()
            .map(crate::history::History::take_dirty)
            .unwrap_or_default();

        let read_result = if history_file_path.exists() {
            self.read_history_file(Some(history_file_path.as_path()), true)
        } else {
            Ok(())
        };

        if let Some(history) = &mut self.history {
            for (item, timestamp) in pending {
                history.add_with_timestamp(item, timestamp)?;
            }
        }
        read_result?;

        self.append_history_unlocked(&history_file_path)?;
        if let Some(limit) = self.history_size_limit()
            && let Some(history) = &mut self.history
        {
            history.retain_last(limit);
        }

        Ok(())
    }

    /// Saves history back to any backing storage.
    pub fn save_history(&mut self) -> Result<(), error::Error> {
        if let Some(history_file_path) = self.history_file_path() {
            // See if there's *any* time format configured. That triggers writing out
            // timestamps.
            let write_timestamps = self.env.is_set("HISTTIMEFORMAT");
            let marker = self.env.history_comment();
            // BrushX appends by default; `shopt -u histappend` selects bash's overwrite.
            // Non-interactive shells have no `histappend` setting of their own and keep the
            // historical append behavior when history is enabled explicitly.
            let append = !self.options.interactive || self.options.append_to_history_file;
            let file_limit = self.history_file_size_limit();

            if let Some(history) = &mut self.history {
                history.save_with_file_settings(
                    history_file_path.as_path(),
                    append,
                    append, /* unsaved items only when appending */
                    write_timestamps,
                    marker,
                    file_limit,
                )?;
            }

            // Remember where this session's writes end, so share mode doesn't import them
            // again as if another shell had written them.
            self.remember_history_file_end();
        }

        Ok(())
    }

    /// Adds a command to history. Like bash, an interactive shell leaves it out or makes room
    /// for it as the colon-separated values of `HISTCONTROL` say:
    ///
    /// - `ignorespace`: leave it out if it starts with a space.
    /// - `ignoredups`: leave it out if it's the same as the last entry.
    /// - `ignoreboth`: both of those.
    /// - `erasedups`: first remove any earlier entries the same as it.
    pub fn add_to_history(&mut self, command: &str) -> Result<(), error::Error> {
        // `set +o history` turns off automatic recording; explicit `history -s` still adds.
        if !self.options.enable_command_history {
            return Ok(());
        }

        // Like bash, save the command as typed, surrounding whitespace and all, but leave out
        // blank ones.
        if command.trim().is_empty() {
            return Ok(());
        }

        // `cmdhist` joins the lines of a multi-line command into one entry; `lithist` keeps
        // them. The caller has already trimmed the final newline.
        let command = if self.options.save_multiline_cmds_in_history
            && !self.options.embed_newlines_in_multiline_cmds_in_history
        {
            std::borrow::Cow::Owned(join_multiline_command(command, &self.parser_options()))
        } else {
            std::borrow::Cow::Borrowed(command)
        };
        let command = command.as_ref();

        if self.options.interactive && self.history_ignored(command)? {
            return Ok(());
        }

        let controls = if self.options.interactive {
            self.env_str("HISTCONTROL")
                .map(|value| HistoryControl::parse_list(&value))
                .unwrap_or_default()
        } else {
            BTreeSet::new()
        };

        let size_limit = self.history_size_limit();
        let marker = self.env.history_comment();
        let history = self.history_mut_or_init();

        if controls.contains(&HistoryControl::IgnoreSpace) && command.starts_with(' ') {
            return Ok(());
        }

        if controls.contains(&HistoryControl::IgnoreDups)
            && history
                .last()
                .is_some_and(|last| last.command_line == command)
        {
            return Ok(());
        }
        if controls.contains(&HistoryControl::EraseDups) {
            history.retain(|item| item.command_line != command);
        }

        history.add_recorded(command, marker)?;
        if let Some(limit) = size_limit {
            history.retain_last_preserving_retry(limit);
        }

        Ok(())
    }
}

#[cfg(test)]
#[allow(
    clippy::panic_in_result_fn,
    clippy::expect_used,
    reason = "assertions and fixture lookups in fallible tests"
)]
mod tests {
    use super::*;
    use crate::{ProfileLoadBehavior, RcLoadBehavior, variables::ShellVariable};
    use std::io::Write as _;

    #[test]
    fn cmdhist_joins_ordinary_lines_around_a_quoted_newline() {
        let options = brushx_parser::ParserOptions::default();
        let source = "if (( 1 << 2 )); then\n  : '<<\n' é#word\n  : next\nfi\n";
        let expected = "if (( 1 << 2 )); then   : '<<\n' é#word;   : next; fi\n";
        assert_eq!(join_multiline_command(source, &options), expected);
    }

    #[test]
    fn cmdhist_joins_each_non_comment_boundary() {
        let options = brushx_parser::ParserOptions::default();
        let source = "if true; then\n: foo#bar\n: safe # comment\\\n: next\nfi";
        let expected = "if true; then : foo#bar; : safe # comment\\\n: next; fi";
        assert_eq!(join_multiline_command(source, &options), expected);
    }

    #[test]
    fn cmdhist_keeps_the_source_of_a_nested_here_document() {
        let options = brushx_parser::ParserOptions::default();
        let source = ": \"$(cat <<-'END' # comment\n\tbody\n\tEND\n)\" <<<word\n: next";
        assert_eq!(
            join_multiline_command(source, &options),
            format!("{source}\n"),
        );
    }

    async fn startup_shell(path: &Path) -> Result<crate::Shell, error::Error> {
        crate::Shell::builder()
            .interactive(true)
            .do_not_inherit_env(true)
            .skip_well_known_vars(true)
            .profile(ProfileLoadBehavior::Skip)
            .rc(RcLoadBehavior::Skip)
            .var(
                "HISTFILE",
                ShellVariable::new(path.to_string_lossy().into_owned()),
            )
            .build()
            .await
    }

    fn history_lines(shell: &crate::Shell) -> Vec<&str> {
        shell
            .history()
            .expect("history")
            .iter()
            .map(|item| item.command_line.as_str())
            .collect()
    }

    #[tokio::test]
    async fn linked_history_file_uses_the_configured_read_cursor() -> Result<(), error::Error> {
        if !crate::sys::fs::SUPPORTS_HISTORY_FILE_IDENTITY {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        let alias = dir.path().join("alias");
        std::fs::write(&path, b"startup\n")?;
        std::fs::hard_link(&path, &alias)?;

        let mut shell = startup_shell(&path).await?;
        shell.load_startup_history()?;
        shell
            .history_mut_or_init()
            .add(crate::history::Item::new("local"))?;
        shell.append_history_file(&alias)?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"external\n")?;

        shell.read_history_file(Some(&alias), true)?;
        shell.read_new_history()?;
        assert_eq!(history_lines(&shell), ["startup", "local", "external"]);
        Ok(())
    }

    #[tokio::test]
    async fn startup_cursor_tracks_appends_on_both_sides_of_the_snapshot()
    -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, b"original\n")?;
        let mut shell = startup_shell(&path).await?;

        let opened = std::fs::File::open(&path)?;
        let mut writer = std::fs::OpenOptions::new().append(true).open(&path)?;
        writer.write_all(b"before-snapshot\n")?;
        let snapshot = StartupHistorySnapshot::read(opened.into())?.expect("snapshot");
        writer.write_all(b"after-snapshot\n")?;
        // The startup trim must also leave this uncoordinated append in place.
        shell.install_startup_history(path, snapshot, Some(1))?;
        assert_eq!(history_lines(&shell), ["original", "before-snapshot"]);
        writer.write_all(b"after-import\n")?;

        shell.read_new_history()?;
        shell.read_new_history()?;
        assert_eq!(
            history_lines(&shell),
            [
                "original",
                "before-snapshot",
                "after-snapshot",
                "after-import"
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_uses_the_identity_of_the_handle_it_reads() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, b"old-one\nold-two\n")?;
        let mut shell = startup_shell(&path).await?;

        let opened = std::fs::File::open(&path)?;
        let (_, identity) = history_file_metadata(&opened)?;
        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, b"rotated-one\nrotated-two\n")?;
        std::fs::rename(&replacement, &path)?;
        let snapshot = StartupHistorySnapshot::read(opened.into())?.expect("snapshot");
        shell.install_startup_history(path.clone(), snapshot, Some(1))?;
        let cursor = shell
            .history_file_state
            .read_position
            .as_ref()
            .expect("cursor");
        assert_eq!(cursor.identity, identity);
        assert_eq!(cursor.offset, 16);
        assert_eq!(history_lines(&shell), ["old-one", "old-two"]);
        assert_eq!(std::fs::read(&path)?, b"rotated-one\nrotated-two\n");

        shell.read_new_history()?;
        shell.read_new_history()?;
        assert_eq!(
            history_lines(&shell),
            ["old-one", "old-two", "rotated-one", "rotated-two"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_cursor_recovers_after_in_place_truncation() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, b"long-before-truncation\n")?;
        let mut shell = startup_shell(&path).await?;
        let snapshot =
            StartupHistorySnapshot::read(std::fs::File::open(&path)?.into())?.expect("snapshot");
        std::fs::write(&path, b"short\n")?;
        shell.install_startup_history(path.clone(), snapshot, None)?;

        shell.read_new_history()?;
        std::fs::write(&path, b"regrown-past-that-cursor\n")?;
        shell.read_new_history()?;
        shell.read_new_history()?;
        assert_eq!(
            history_lines(&shell),
            [
                "long-before-truncation",
                "short",
                "regrown-past-that-cursor"
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_trim_tracks_the_written_suffix_and_leaves_partial_records_pending()
    -> Result<(), error::Error> {
        for mode in [HistoryWriteMode::Portable, HistoryWriteMode::Bash] {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("history");
            let retained = b"#1700000002\nkept\n";
            let partial = b"#1700000003\nincomplete";
            std::fs::write(
                &path,
                [&b"#1700000001\nremoved\n"[..], retained, partial].concat(),
            )?;
            let mut shell = startup_shell(&path).await?;
            shell.set_env_global("HISTFILESIZE", ShellVariable::new("2"))?;
            shell.set_history_write_mode(mode);
            shell
                .load_config(&ProfileLoadBehavior::Skip, &RcLoadBehavior::Skip)
                .await?;

            assert_eq!(history_lines(&shell), ["removed", "kept"]);
            assert_eq!(std::fs::read(&path)?, [&retained[..], partial].concat());
            let cursor = shell
                .history_file_state
                .read_position
                .as_ref()
                .expect("cursor");
            let (_, identity) = history_file_metadata(&std::fs::File::open(&path)?)?;
            assert_eq!(cursor.identity, identity);
            assert_eq!(cursor.offset, retained.len() as u64);
            shell.read_new_history()?;
            assert_eq!(history_lines(&shell), ["removed", "kept"]);

            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)?
                .write_all(b"-done\n")?;
            shell.read_new_history()?;
            shell.read_new_history()?;
            assert_eq!(
                history_lines(&shell),
                ["removed", "kept", "incomplete-done"]
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn startup_consumes_invalid_complete_lines_but_leaves_partial_lines_pending()
    -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        let complete = b"invalid-\xff\nvalid\n";
        std::fs::write(&path, [&complete[..], b"partial"].concat())?;
        let mut shell = startup_shell(&path).await?;
        shell.load_startup_history()?;
        assert_eq!(history_lines(&shell), ["valid"]);
        let cursor = shell
            .history_file_state
            .read_position
            .as_ref()
            .expect("cursor");
        assert_eq!(cursor.offset, complete.len() as u64);
        assert_eq!(cursor.checksum, tail_checksum(complete));

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"-done\n")?;
        shell.read_new_history()?;
        assert_eq!(history_lines(&shell), ["valid", "partial-done"]);
        Ok(())
    }

    #[tokio::test]
    async fn startup_zero_file_limit_still_reads_the_first_append() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, b"before-trim\n")?;
        let mut shell = startup_shell(&path).await?;
        shell.set_env_global("HISTFILESIZE", ShellVariable::new("0"))?;
        shell.load_startup_history()?;

        assert_eq!(history_lines(&shell), ["before-trim"]);
        assert_eq!(std::fs::metadata(&path)?.len(), 0);
        assert_eq!(
            shell
                .history_file_state
                .read_position
                .as_ref()
                .expect("cursor")
                .offset,
            0
        );

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"after-trim\n")?;
        shell.read_new_history()?;
        assert_eq!(history_lines(&shell), ["before-trim", "after-trim"]);
        Ok(())
    }

    #[test]
    fn startup_rejects_files_above_the_import_limit() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        let source = b"command\n";
        std::fs::write(&path, source)?;
        let opened = || std::fs::File::open(&path).map(Into::into);
        let limit = source.len() as u64;
        assert!(matches!(
            StartupHistorySnapshot::read_with_limit(opened()?, limit - 1),
            Err(error) if matches!(error.kind(), error::ErrorKind::HistoryFileTooLargeToImport)
        ));
        let snapshot =
            StartupHistorySnapshot::read_with_limit(opened()?, limit)?.expect("snapshot");
        assert_eq!(snapshot.bytes, source);
        Ok(())
    }

    #[tokio::test]
    async fn share_reads_new_entries_after_an_atomic_rewrite() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, "old-entry\n")?;

        let mut shell = startup_shell(&path).await?;
        shell.load_startup_history()?;

        // Simulate another session's normal exit: the whole file is moved into a new inode
        // while retaining the old prefix and adding one record.
        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, "old-entry\nnew-entry\n")?;
        std::fs::rename(&replacement, &path)?;

        shell.read_new_history()?;

        let lines: Vec<_> = shell
            .history()
            .expect("history")
            .iter()
            .map(|item| item.command_line.as_str())
            .collect();
        assert_eq!(
            lines.iter().filter(|line| **line == "old-entry").count(),
            1,
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|line| **line == "new-entry").count(),
            1,
            "{lines:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn share_history_protects_pending_commands_from_histsize() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, "external\n")?;

        let mut shell = crate::Shell::builder().build().await?;
        shell.set_env_global(
            "HISTFILE",
            ShellVariable::new(path.to_string_lossy().to_string()),
        )?;
        shell.set_env_global("HISTSIZE", ShellVariable::new("1"))?;
        shell.history = Some(History::default());
        shell
            .history_mut()
            .expect("history")
            .add(crate::history::Item::new("local-pending"))?;

        shell.share_history()?;

        let contents = std::fs::read_to_string(&path)?;
        assert!(contents.contains("external"), "{contents:?}");
        assert!(contents.contains("local-pending"), "{contents:?}");
        assert!(
            shell
                .history()
                .expect("history")
                .iter()
                .any(|item| item.command_line == "local-pending")
        );
        Ok(())
    }

    #[tokio::test]
    async fn append_history_does_not_import_other_sessions() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, "external\n")?;

        let mut shell = crate::Shell::builder().build().await?;
        shell.set_env_global(
            "HISTFILE",
            ShellVariable::new(path.to_string_lossy().to_string()),
        )?;
        shell.history = Some(History::default());
        shell
            .history_mut()
            .expect("history")
            .add(crate::history::Item::new("local-only"))?;

        shell.append_history()?;

        let lines: Vec<_> = shell
            .history()
            .expect("history")
            .iter()
            .map(|item| item.command_line.as_str())
            .collect();
        assert_eq!(lines, ["local-only"]);
        let contents = std::fs::read_to_string(&path)?;
        assert!(contents.contains("external"), "{contents:?}");
        assert!(contents.contains("local-only"), "{contents:?}");
        Ok(())
    }

    #[tokio::test]
    async fn explicit_read_does_not_filter_own_command_from_another_file()
    -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, "")?;
        let other = dir.path().join("other-history");
        std::fs::write(&other, ": same\n")?;

        let mut shell = crate::Shell::builder().build().await?;
        shell.set_env_global(
            "HISTFILE",
            ShellVariable::new(path.to_string_lossy().to_string()),
        )?;
        shell.history = Some(History::default());
        shell
            .history_mut()
            .expect("history")
            .add(crate::history::Item::new(": same"))?;
        shell.append_history()?;

        shell.read_history_file(Some(&other), false)?;
        let count = shell
            .history()
            .expect("history")
            .iter()
            .filter(|item| item.command_line == ": same")
            .count();
        assert_eq!(count, 2, "explicit full read was filtered");
        Ok(())
    }

    #[tokio::test]
    async fn incremental_reads_skip_local_multiline_writes_to_a_named_file()
    -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        for (index, mode) in [HistoryWriteMode::Portable, HistoryWriteMode::Bash]
            .into_iter()
            .enumerate()
        {
            for timestamps in [false, true] {
                let path = dir.path().join(format!("named-{index}-{timestamps}"));
                std::fs::write(&path, ": earlier\n")?;
                let mut shell = crate::Shell::builder().build().await?;
                shell.set_history_write_mode(mode);
                if timestamps {
                    shell.set_env_global("HISTTIMEFORMAT", ShellVariable::new("%s "))?;
                }
                let local = ": first-local-line\n: second-local-line";
                shell
                    .history_mut_or_init()
                    .add(crate::history::Item::new(local))?;
                shell.append_history_file(&path)?;

                // The session's multiline write lies between two groups of unread data.
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)?
                    .write_all(b"#1700000000\n: later\n: continuation\n")?;
                shell.read_history_file(Some(&path), true)?;
                shell.read_history_file(Some(&path), true)?;
                assert_eq!(
                    history_lines(&shell),
                    [local, ": earlier", ": later\n: continuation"]
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn immediate_append_keeps_the_read_cursor_before_external_records()
    -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, "old-entry\n")?;

        let mut shell = startup_shell(&path).await?;
        shell.load_startup_history()?;

        shell
            .history_mut()
            .expect("history")
            .add(crate::history::Item::new("local-entry"))?;
        shell.append_history()?;

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"external-entry\n")?;
        shell.read_new_history()?;

        let lines: Vec<_> = shell
            .history()
            .expect("history")
            .iter()
            .map(|item| item.command_line.as_str())
            .collect();
        assert_eq!(
            lines
                .iter()
                .filter(|line| **line == "external-entry")
                .count(),
            1,
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|line| **line == "local-entry").count(),
            1,
            "{lines:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn lock_failure_marks_pending_entries_for_retry() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, "")?;
        let lock_path = crate::history_file::lock_path(&path);
        std::fs::create_dir_all(&lock_path)?;

        let mut shell = crate::Shell::builder().build().await?;
        shell.set_env_global(
            "HISTFILE",
            ShellVariable::new(path.to_string_lossy().to_string()),
        )?;
        shell.set_env_global("HISTSIZE", ShellVariable::new("1"))?;
        shell.history = Some(History::default());
        shell
            .history_mut()
            .expect("history")
            .add(crate::history::Item::new("first-locked"))?;

        assert!(shell.append_history().is_err());
        let history = shell.history_mut().expect("history");
        history.add(crate::history::Item::new("second-locked"))?;
        history.retain_last_preserving_retry(1);
        assert!(
            history
                .iter()
                .any(|item| item.command_line == "first-locked"),
            "lock failure lost the pending command"
        );

        std::fs::remove_dir(&lock_path)?;
        shell.append_history()?;
        let contents = std::fs::read_to_string(&path)?;
        assert!(contents.contains("first-locked"), "{contents:?}");
        assert!(contents.contains("second-locked"), "{contents:?}");
        Ok(())
    }

    #[tokio::test]
    async fn startup_trim_failure_keeps_loaded_history() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, ": one\n: two\n")?;
        std::fs::create_dir_all(crate::history_file::lock_path(&path))?;

        let mut shell = startup_shell(&path).await?;
        shell.set_env_global("HISTSIZE", ShellVariable::new("1"))?;
        shell.set_env_global("HISTFILESIZE", ShellVariable::new("0"))?;

        shell.load_startup_history()?;
        assert_eq!(history_lines(&shell), [": two"]);
        assert_eq!(std::fs::read_to_string(&path)?, ": one\n: two\n");
        let cursor = shell
            .history_file_state
            .read_position
            .as_ref()
            .expect("cursor");
        assert_eq!(cursor.offset, 12);

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b": three\n")?;
        shell.read_new_history()?;
        assert_eq!(history_lines(&shell), [": three"]);
        Ok(())
    }

    #[tokio::test]
    async fn failed_append_keeps_pending_entries_under_histsize() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::create_dir(&path)?;

        let mut shell = crate::Shell::builder().build().await?;
        shell.set_env_global(
            "HISTFILE",
            ShellVariable::new(path.to_string_lossy().to_string()),
        )?;
        shell.set_env_global("HISTSIZE", ShellVariable::new("1"))?;
        shell.history = Some(History::default());
        shell
            .history_mut()
            .expect("history")
            .add(crate::history::Item::new("delayed-by-write-error"))?;

        assert!(shell.append_history().is_err());

        let history = shell.history_mut().expect("history");
        history.add(crate::history::Item::new("second-command"))?;
        history.retain_last_preserving_retry(1);
        assert!(
            history
                .iter()
                .any(|item| item.command_line == "delayed-by-write-error"),
            "HISTSIZE discarded the pending command"
        );

        std::fs::remove_dir(&path)?;
        shell.append_history()?;
        let contents = std::fs::read_to_string(&path)?;
        assert!(contents.contains("delayed-by-write-error"), "{contents:?}");
        assert!(contents.contains("second-command"), "{contents:?}");
        Ok(())
    }

    #[test]
    fn complete_record_end_waits_for_a_timestamped_command() {
        assert_eq!(complete_record_end(b"#1700000000\n", b'#'), 0);
        assert_eq!(complete_record_end(b"#1700000000\ncmd\n", b'#'), 16);
        assert_eq!(
            complete_record_end(b"#1700000000\ncmd\n#1700000001\n", b'#'),
            16
        );
        assert_eq!(complete_record_end(b"cmd\n", b'#'), 4);
        assert_eq!(
            complete_record_end(b"#1700000000\nonly-one\n#1\n", b'#'),
            21
        );
        assert_eq!(complete_record_end(b"#1\n#2\nbody\n", b'#'), 11);
        assert_eq!(complete_record_end(b"#1\n#2\n", b'#'), 0);
        assert_eq!(complete_record_end(b"#1\n\r\n", b'#'), 0);
        assert_eq!(complete_record_end(b"#1\nbody\n#2\n#3\n", b'#'), 8);
        let prefix = b"#-5\r\n# 7\r\n";
        let pending = b"#9223372036854775808\r\n#123suffix\r\n";
        let partial = [prefix.as_slice(), pending, b"echo"].concat();
        assert_eq!(complete_record_end(&partial, b'#'), prefix.len());
        let complete = [partial.as_slice(), b" ok\r\n"].concat();
        assert_eq!(complete_record_end(&complete, b'#'), complete.len());
        let raw = [
            prefix.as_slice(),
            b"#123suffix\r\nfirst\r\n#-6\r\n#456\xff\r\nlast\r\n",
        ]
        .concat();
        assert_eq!(
            crate::history_file::trim_history_bytes(&raw, 2, b'#'),
            &raw[prefix.len()..]
        );
        assert_eq!(
            crate::history_file::trim_history_bytes(&raw, 3, b'#'),
            &raw[b"#-5\r\n".len()..]
        );
    }

    #[tokio::test]
    async fn read_new_history_retains_unfinished_bash_markers() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, b"earliest\n")?;
        let mut shell = startup_shell(&path).await?;
        shell.load_startup_history()?;
        let mut writer = std::fs::OpenOptions::new().append(true).open(&path)?;
        writer.write_all(b"#-5\r\n# 7\r\n#9223372036854775808\r\n#123suffix\r\necho")?;
        shell.read_new_history()?;
        assert_eq!(history_lines(&shell), ["earliest", "#-5", "# 7"]);

        writer.write_all(b" complete\r\n")?;
        shell.read_new_history()?;
        shell.read_new_history()?;
        assert_eq!(
            history_lines(&shell),
            ["earliest", "#-5", "# 7", "echo complete"]
        );
        assert_eq!(
            shell
                .history()
                .and_then(History::last)
                .and_then(|item| item.timestamp),
            crate::history::ItemTimestamp::from_unix_seconds(123)
        );
        Ok(())
    }

    #[tokio::test]
    async fn shared_history_remembers_custom_markers_across_trim_and_append()
    -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, b"@1\nold\n@2 stamp\nfirst line\nsecond line\n")?;

        let mut shell = startup_shell(&path).await?;
        shell.set_env_global("histchars", ShellVariable::new("!^@"))?;
        shell.set_env_global("HISTFILESIZE", ShellVariable::new("1"))?;
        shell.set_env_global("HISTTIMEFORMAT", ShellVariable::new("%s "))?;
        shell.load_startup_history()?;
        assert_eq!(history_lines(&shell), ["old", "first line\nsecond line"]);
        assert_eq!(
            std::fs::read(&path)?,
            b"@2 stamp\nfirst line\nsecond line\n"
        );

        shell.set_env_global("histchars", ShellVariable::new("!^%"))?;
        shell.record_history_entry("local")?;
        shell.set_env_global("histchars", ShellVariable::new("!^@"))?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"@3\nforeign\n")?;
        shell.share_history()?;
        shell.read_new_history()?;
        assert_eq!(
            history_lines(&shell),
            ["old", "first line\nsecond line", "foreign", "local"]
        );
        assert!(std::fs::read_to_string(&path)?.contains("\n%"));
        Ok(())
    }

    #[tokio::test]
    async fn share_rechecks_a_same_length_replacement() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        let filler = "x".repeat(300);
        std::fs::write(&path, format!("OLD-ENTRY\n{filler}\n"))?;
        let old_len = std::fs::metadata(&path)?.len();

        let mut shell = startup_shell(&path).await?;
        shell.load_startup_history()?;

        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, format!("NEW-ENTRY\n{filler}\n"))?;
        assert_eq!(std::fs::metadata(&replacement)?.len(), old_len);
        std::fs::rename(&replacement, &path)?;

        shell.read_new_history()?;
        assert!(
            shell
                .history()
                .expect("history")
                .iter()
                .any(|item| item.command_line == "NEW-ENTRY"),
            "same-length replacement was skipped"
        );
        Ok(())
    }

    #[tokio::test]
    async fn share_does_not_duplicate_records_dropped_by_a_trim() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, "one\ntwo\nthree\n")?;

        let mut shell = startup_shell(&path).await?;
        shell.load_startup_history()?;

        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, "two\nthree\nnew\n")?;
        std::fs::rename(&replacement, &path)?;

        shell.read_new_history()?;

        let lines: Vec<_> = shell
            .history()
            .expect("history")
            .iter()
            .map(|item| item.command_line.as_str())
            .collect();
        assert_eq!(
            lines.iter().filter(|line| **line == "two").count(),
            1,
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|line| **line == "three").count(),
            1,
            "{lines:?}"
        );
        assert_eq!(
            lines.iter().filter(|line| **line == "new").count(),
            1,
            "{lines:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn share_imports_a_rotated_file_once() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, "old-one\nold-two\n")?;

        let mut shell = startup_shell(&path).await?;
        shell.load_startup_history()?;

        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, "rotated-one\nrotated-two\n")?;
        std::fs::rename(&replacement, &path)?;
        shell.read_new_history()?;
        shell.read_new_history()?;

        let lines: Vec<_> = shell
            .history()
            .expect("history")
            .iter()
            .map(|item| item.command_line.as_str())
            .collect();
        for expected in ["old-one", "old-two", "rotated-one", "rotated-two"] {
            assert_eq!(
                lines.iter().filter(|line| **line == expected).count(),
                1,
                "{expected} duplicated in {lines:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn share_reads_foreign_entries_before_advancing_the_cursor() -> Result<(), error::Error> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("history");
        std::fs::write(&path, "foreign-before-append\n")?;

        let mut shell = crate::Shell::builder().build().await?;
        shell.set_env_global(
            "HISTFILE",
            ShellVariable::new(path.to_string_lossy().to_string()),
        )?;
        shell.history = Some(History::default());
        shell
            .history_mut()
            .expect("history")
            .add(crate::history::Item::new("mine"))?;

        shell.share_history()?;

        let lines: Vec<_> = shell
            .history()
            .expect("history")
            .iter()
            .map(|item| item.command_line.as_str())
            .collect();
        assert!(lines.contains(&"foreign-before-append"), "{lines:?}");
        assert!(lines.contains(&"mine"), "{lines:?}");

        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)?
            .write_all(b"foreign-after-append\n")?;
        shell.read_new_history()?;
        assert!(
            shell
                .history()
                .expect("history")
                .iter()
                .any(|item| item.command_line == "foreign-after-append")
        );

        Ok(())
    }
}
