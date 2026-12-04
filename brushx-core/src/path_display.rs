//! Formatting for shell-facing current-directory output. Never modifies OS paths.

use crate::options::RuntimeOptions;
use std::borrow::Cow;

/// Render a path for the prompt or pwd, without changing the native value used by the shell.
pub fn native(path: &str, options: &RuntimeOptions) -> String {
    if !crate::sys::fs::HAS_WINDOWS_DRIVES {
        return path.to_owned();
    }

    // Windows canonicalization returns a verbatim path. Use familiar drive
    // and UNC spelling in shell output, without changing the actual OS path.
    let path = if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        Cow::Owned(format!(r"\\{unc}"))
    } else if let Some(drive) = path.strip_prefix(r"\\?\")
        && let [letter, b':', b'\\', ..] = drive.as_bytes()
        && letter.is_ascii_alphabetic()
    {
        Cow::Borrowed(drive)
    } else {
        Cow::Borrowed(path)
    };

    if options.windows_forward_slashes {
        path.replace('\\', "/")
    } else {
        path.into_owned()
    }
}

/// Renders an absolute drive path in the virtual namespace. UNC and other native paths have
/// no virtual equivalent and are left to the caller.
pub fn virtual_drive(path: &std::path::Path) -> Option<String> {
    crate::sys::fs::display_virtual_drive(path)
}
