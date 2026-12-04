//! File descriptor utilities.

use std::{
    fs::File,
    io::{self, Seek as _},
};

use crate::{ShellFd, error, openfiles};

/// Stub implementation for platforms that do not support enumerating file descriptors.
pub fn try_iter_open_fds() -> impl Iterator<Item = (ShellFd, openfiles::OpenFile)> {
    std::iter::empty()
}

/// Stub implementation for platforms that do not support opening file descriptors.
pub fn try_get_file_for_open_fd(_fd: ShellFd) -> Option<openfiles::OpenFile> {
    None
}

/// Native shell descriptors are unavailable on this platform.
pub(crate) fn open_regular_file(_file: &openfiles::OpenFile) -> io::Result<File> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Reads a file region. The caller owns the handle on platforms without native descriptors.
pub(crate) fn read_file_from(mut file: &File, offset: u64) -> io::Result<impl io::Read> {
    file.seek(io::SeekFrom::Start(offset))?;
    Ok(file)
}
