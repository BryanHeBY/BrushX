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
