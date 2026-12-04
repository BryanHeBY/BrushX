use std::sync::Arc;

use tokio::sync::Mutex;

/// A reference-counted, thread-safe reference to a `brushx_core::Shell`.
#[allow(type_alias_bounds)]
pub type ShellRef<
    SE: brushx_core::ShellExtensions = brushx_core::extensions::DefaultShellExtensions,
> = Arc<Mutex<brushx_core::Shell<SE>>>;
