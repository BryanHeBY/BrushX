//! Formatting for shell-facing current-directory output. Never modifies OS paths.

use crate::options::RuntimeOptions;

/// Render a path for the prompt or pwd, without changing the native value used by the shell.
pub fn native(path: &str, options: &RuntimeOptions) -> String {
    if crate::sys::fs::HAS_WINDOWS_DRIVES && options.windows_forward_slashes {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    }
}

/// Renders an absolute drive path in the virtual namespace. UNC and other native paths have
/// no virtual equivalent and are left to the caller.
pub fn virtual_drive(path: &std::path::Path) -> Option<String> {
    crate::sys::fs::display_virtual_drive(path)
}
