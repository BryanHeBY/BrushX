//! Owned syntax inputs for one hosted editing round.

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use super::SyntaxSource;

/// Owned classification inputs. File probes use the frozen cwd and PATH.
pub(crate) struct RoundSyntax {
    parser: brushx_parser::ParserOptions,
    cwd: PathBuf,
    path: String,
    keywords: Arc<HashSet<&'static str>>,
    aliases: Arc<HashSet<String>>,
    functions: Arc<HashSet<String>>,
    builtins: Arc<HashSet<String>>,
}

impl RoundSyntax {
    pub(crate) fn capture(
        shell: &brushx_core::Shell<impl brushx_core::ShellExtensions>,
        previous: Option<&Arc<Self>>,
    ) -> Option<Arc<Self>> {
        if cfg!(windows) && shell.options().windows_virtual_root {
            return None;
        }
        let parser = shell.parser_options();
        let cwd = shell.working_dir();
        let path = shell.env_str("PATH").unwrap_or_default();
        let aliases = share_names(
            || shell.aliases().keys().map(String::as_str),
            previous.map(|old| &old.aliases),
        );
        let functions = share_names(
            || shell.funcs().iter().map(|(name, _)| name.as_str()),
            previous.map(|old| &old.functions),
        );
        let builtins = share_names(
            || shell.builtins().names(),
            previous.map(|old| &old.builtins),
        );

        if let Some(previous) = previous
            && parser == previous.parser
            && cwd == previous.cwd
            && path == previous.path
            && Arc::ptr_eq(&aliases, &previous.aliases)
            && Arc::ptr_eq(&functions, &previous.functions)
            && Arc::ptr_eq(&builtins, &previous.builtins)
        {
            return Some(previous.clone());
        }

        let keywords = previous
            .filter(|old| old.parser.sh_mode == parser.sh_mode)
            .map_or_else(
                || Arc::new(shell.get_keywords().into_iter().collect()),
                |old| old.keywords.clone(),
            );

        Some(Arc::new(Self {
            parser,
            cwd: cwd.to_path_buf(),
            path: path.into_owned(),
            keywords,
            aliases,
            functions,
            builtins,
        }))
    }

    pub(crate) fn parse_input_unit(
        &self,
        text: &str,
    ) -> Option<Result<brushx_parser::ast::Program, brushx_parser::ParseError>> {
        brushx_core::Shell::parse_input_unit_with_options(text, &self.parser)
    }
}

fn share_names<'a, I: Iterator<Item = &'a str>>(
    names: impl Fn() -> I,
    previous: Option<&Arc<HashSet<String>>>,
) -> Arc<HashSet<String>> {
    if let Some(previous) = previous {
        let mut count = 0;
        let known = names().all(|name| {
            count += 1;
            previous.contains(name)
        });
        if known && count == previous.len() {
            return previous.clone();
        }
    }
    Arc::new(names().map(str::to_owned).collect())
}

impl SyntaxSource for RoundSyntax {
    fn parser_options(&self) -> brushx_parser::ParserOptions {
        self.parser.clone()
    }
    fn is_keyword(&self, word: &str) -> bool {
        self.keywords.contains(word)
    }
    fn is_alias(&self, word: &str) -> bool {
        self.aliases.contains(word)
    }
    fn is_function(&self, word: &str) -> bool {
        self.functions.contains(word)
    }
    fn is_builtin(&self, word: &str) -> bool {
        self.builtins.contains(word)
    }
    fn is_external(&self, word: &str) -> bool {
        if brushx_core::sys::fs::contains_path_separator(word) {
            self.cwd.join(word).exists()
        } else {
            let paths =
                brushx_core::sys::fs::split_paths(&self.path).map(|path| self.cwd.join(path));
            brushx_core::pathsearch::search_for_executable(paths, word)
                .next()
                .is_some()
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[tokio::test]
    async fn resolves_relative_path_entries_in_the_captured_working_directory() {
        use super::*;

        let executable = std::env::current_exe().unwrap();
        let name = executable.file_name().unwrap().to_str().unwrap();
        let mut shell = brushx_core::Shell::builder().build().await.unwrap();
        shell.set_working_dir(executable.parent().unwrap()).unwrap();
        shell
            .set_env_global("PATH", brushx_core::ShellVariable::new("."))
            .unwrap();
        let round = RoundSyntax::capture(&shell, None).unwrap();
        shell
            .set_working_dir(executable.parent().unwrap().parent().unwrap())
            .unwrap();
        let next_round = RoundSyntax::capture(&shell, Some(&round)).unwrap();

        assert!(round.is_external(name));
        assert!(!next_round.is_external(name));
    }
}
