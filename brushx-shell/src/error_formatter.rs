#[derive(Debug, Default, Clone)]
pub(crate) struct Formatter {
    pub use_color: bool,
}

impl brushx_core::extensions::ErrorFormatter for Formatter {
    fn format_error(
        &self,
        err: &brushx_core::error::Error,
        _shell: &brushx_core::Shell<impl brushx_core::ShellExtensions>,
    ) -> String {
        let prefix = if self.use_color {
            color_print::cstr!("<red>error:</red> ")
        } else {
            "error: "
        };

        std::format!("{prefix}{err:#}\n")
    }
}
