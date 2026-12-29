//! Library implementing interactive command input and completion for the brushx shell.
//!
//! See [`docs::migrations`] for guidance on migrating between crate versions.

/// Guides for users of this crate.
pub mod docs {
    #[doc = include_str!("../migrations/unreleased.md")]
    pub mod migrations {}
}

mod error;
mod hangup;
pub use error::ShellError;

mod interactive_shell;
pub use interactive_shell::{InteractiveExecutionResult, InteractiveOptions, InteractiveShell};

mod zsh_hooks;
pub use zsh_hooks::init as init_zsh_style_hooks;

mod input_backend;
pub use input_backend::{
    EditorReadOptions, EditorReadResult, InputBackend, InputCapabilities, InteractivePrompt,
    ReadResult,
};

mod options;
pub use options::{HistoryNavigationDedup, UIOptions};

/// Host integration for interactive sessions.
pub mod session;

/// Shared contexts and refresh reasons for editor presentation providers.
pub mod presentation;

/// Shared interactive palette and style overrides.
#[cfg(feature = "highlighting")]
pub mod theme;

mod refs;
pub use refs::ShellRef;

mod completeness;
mod term_detection;
mod term_integration;
mod trace_categories;

#[cfg(feature = "highlighting")]
pub mod highlighting;
#[cfg(feature = "highlighting")]
#[allow(
    dead_code,
    reason = "highlighting can be enabled without an input backend"
)]
mod styles;

#[cfg(feature = "completion")]
mod completion;

// Reedline-based shell
#[cfg(reedline_backend)]
mod reedline;
/// Terminal events accepted by a hosted Reedline editor.
#[cfg(reedline_backend)]
pub use crossterm::event::Event as HostedInputEvent;
#[cfg(reedline_backend)]
pub use reedline::ReedlineInputBackend;

// Minimal shell
#[cfg(feature = "minimal")]
mod minimal;
#[cfg(feature = "minimal")]
pub use minimal::MinimalInputBackend;

// Line editing over plain bytes
#[cfg(feature = "vt")]
pub mod vt;
#[cfg(feature = "vt")]
pub use vt::VtInputBackend;

#[cfg(any(feature = "vt", reedline_backend))]
mod terminal_keys;
