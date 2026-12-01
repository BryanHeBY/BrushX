//! Formatting for shell-facing current-directory output. Never modifies OS paths.

use crate::options::RuntimeOptions;

/// Render a path for the prompt or pwd, without changing the native value used by the shell.
pub fn native(path: &str, options: &RuntimeOptions) -> String {
    if cfg!(windows) && options.windows_forward_slashes {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    }
}

/// Renders an absolute drive path in the virtual namespace. UNC and other native paths have
/// no virtual equivalent and are left to the caller.
#[cfg(windows)]
pub fn virtual_drive(path: &std::path::Path) -> Option<String> {
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    let Component::Prefix(prefix) = parts.next()? else {
        return None;
    };
    let drive = match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive.to_ascii_lowercase(),
        _ => return None,
    };
    if !matches!(parts.next(), Some(Component::RootDir)) {
        return None;
    }
    let mut output = format!("/{}", char::from(drive));
    for part in parts {
        output.push('/');
        output.push_str(&part.as_os_str().to_string_lossy());
    }
    Some(output)
}
