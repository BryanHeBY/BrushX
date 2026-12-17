//! Reedline input, completion, history, and interactive presentation adapters.

mod completer;
mod edit_mode;
mod highlighter;
mod history;
mod input_backend;
#[cfg(test)]
#[cfg(feature = "hosted-session")]
mod key_sequence_tests;
mod presentation;
mod prompt;
mod readline;
mod terminal_input;
mod validator;

pub(crate) use edit_mode::{equivalent_host_sequences, normalize_host_sequence};
pub use input_backend::ReedlineInputBackend;
