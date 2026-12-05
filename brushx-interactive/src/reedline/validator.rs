//! Validates Reedline submissions with the shell parser.

use crate::refs;

pub(crate) struct ReedlineValidator<SE: brushx_core::ShellExtensions> {
    pub shell: refs::ShellRef<SE>,
}

impl<SE: brushx_core::ShellExtensions> reedline::Validator for ReedlineValidator<SE> {
    fn validate(&self, line: &str) -> reedline::ValidationResult {
        if crate::completeness::needs_more_input(&self.shell, line) {
            reedline::ValidationResult::Incomplete
        } else {
            reedline::ValidationResult::Complete
        }
    }
}

#[cfg(feature = "hosted-session")]
pub(super) struct RoundValidator(pub std::sync::Arc<crate::session::InputRoundSnapshot>);

#[cfg(feature = "hosted-session")]
impl reedline::Validator for RoundValidator {
    fn validate(&self, line: &str) -> reedline::ValidationResult {
        if self.0.parse_input_unit(line).is_none() {
            reedline::ValidationResult::Incomplete
        } else {
            reedline::ValidationResult::Complete
        }
    }
}
