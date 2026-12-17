//! Experimental builtins.

// See the equivalent note in `brushx-builtins`: `brushx_core::builtins::Builtin::execute` is async
// by contract (the trait declares a desugared `-> impl Future<...> + Send` so that the dispatch
// path can box every builtin uniformly), so a builtin that does purely synchronous work still
// implements `execute` as an `async fn` with no `.await`.
#![allow(
    clippy::unused_async_trait_impl,
    reason = "builtins implement a trait whose `execute` is async by contract"
)]

#[cfg(feature = "builtin.save")]
mod save;

use brushx_core::builtins;

/// Reads shell state from JSON in the format produced by the experimental `save` builtin.
/// The caller must register the builtins to make available in the restored shell.
#[cfg(feature = "shell-state")]
pub fn load_shell_state<SE: brushx_core::ShellExtensions>(
    reader: impl std::io::Read,
) -> std::io::Result<brushx_core::Shell<SE>> {
    serde_json::from_reader(reader).map_err(std::io::Error::other)
}

/// Returns the set of experimental built-in commands.
pub fn experimental_builtins<SE: brushx_core::extensions::ShellExtensions>()
-> std::collections::HashMap<String, builtins::Registration<SE>> {
    std::collections::HashMap::from([
        #[cfg(feature = "builtin.save")]
        (
            "save".into(),
            builtins::Registration::of::<save::SaveCommand>(),
        ),
    ])
}

/// Extension trait that simplifies adding experimental builtins to a shell builder.
pub trait ShellBuilderExt {
    /// Add experimental builtins to the shell being built.
    #[must_use]
    fn experimental_builtins(self) -> Self;
}

impl<SE: brushx_core::extensions::ShellExtensions, S: brushx_core::ShellBuilderState>
    ShellBuilderExt for brushx_core::ShellBuilder<SE, S>
{
    fn experimental_builtins(self) -> Self {
        self.builtins(crate::experimental_builtins())
    }
}
