use std::sync::PoisonError;

use super::prompt::SharedContinuation;
use crate::refs;

pub(crate) struct ReedlineValidator<SE: brush_core::ShellExtensions> {
    pub shell: refs::ShellRef<SE>,
    pub(super) continuation: SharedContinuation,
}

impl<SE: brush_core::ShellExtensions> reedline::Validator for ReedlineValidator<SE> {
    fn validate(&self, line: &str) -> reedline::ValidationResult {
        if crate::completeness::needs_more_input(&self.shell, line) {
            let expand_ps2 = self
                .continuation
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .expand_ps2;
            if expand_ps2 {
                // Reedline validates on submission. Repaints only use this
                // cached text and therefore never repeat prompt side effects.
                let text = tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(async {
                        let mut shell = self.shell.lock().await;
                        if !shell.options().interactive {
                            return String::new();
                        }
                        let text = match shell.compose_continuation_prompt().await {
                            Ok(text) => text,
                            Err(error) => {
                                let _ = shell.display_error(&mut shell.stderr(), &error);
                                "> ".to_owned()
                            }
                        };
                        drop(shell);
                        text
                    })
                });
                self.continuation
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .text = Some(text);
            }
            reedline::ValidationResult::Incomplete
        } else {
            reedline::ValidationResult::Complete
        }
    }
}
