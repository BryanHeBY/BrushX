//! Parsing for shell instances.

use std::io::Read;

use crate::{Shell, extensions, trace_categories};

impl<SE: extensions::ShellExtensions> Shell<SE> {
    /// Parses the given reader as a shell program, returning the resulting Abstract Syntax Tree
    /// for the program.
    pub fn parse<R: Read>(
        &self,
        reader: R,
    ) -> Result<brushx_parser::ast::Program, brushx_parser::ParseError> {
        let mut parser = create_parser(reader, &self.parser_options());

        tracing::debug!(target: trace_categories::PARSE, "Parsing reader as program...");
        parser.parse_program()
    }

    /// Parses the given string as a shell program, returning the resulting Abstract Syntax Tree
    /// for the program.
    ///
    /// # Arguments
    ///
    /// * `s` - The string to parse as a program.
    pub fn parse_string<S: Into<String>>(
        &self,
        s: S,
    ) -> Result<brushx_parser::ast::Program, brushx_parser::ParseError> {
        let s: String = s.into();
        parse_string_impl(&s, &self.parser_options())
    }

    /// Parses a unit of line-oriented shell input. Returns `None` when further
    /// input could complete the current command.
    ///
    /// At EOF, callers can use [`Self::parse_string`] to report incomplete input.
    pub fn parse_input_unit(
        &self,
        text: &str,
    ) -> Option<Result<brushx_parser::ast::Program, brushx_parser::ParseError>> {
        Shell::parse_input_unit_with_options(text, &self.parser_options())
    }

    /// Returns the options that should be used for parsing shell programs; reflects
    /// the current configuration state of the shell and may change over time.
    pub const fn parser_options(&self) -> brushx_parser::ParserOptions {
        brushx_parser::ParserOptions {
            enable_extended_globbing: self.options.extended_globbing,
            posix_mode: self.options.posix_mode,
            sh_mode: self.options.sh_mode,
            tilde_expansion_at_word_start: true,
            tilde_expansion_after_colon: false,
            parser_impl: self.parser_impl,
        }
    }
}

impl Shell {
    /// Parses line-oriented input with captured options. Returns `None` for
    /// incomplete input, just as [`Self::parse_input_unit`] does.
    pub fn parse_input_unit_with_options(
        text: &str,
        options: &brushx_parser::ParserOptions,
    ) -> Option<Result<brushx_parser::ast::Program, brushx_parser::ParseError>> {
        use brushx_parser::ParseError;

        let parse = parse_string_impl(text, options);
        match &parse {
            Err(ParseError::Tokenizing { inner, .. }) if inner.is_incomplete() => None,
            Err(ParseError::ParsingAtEndOfInput) => None,
            // A trailing backslash-newline is dropped by the tokenizer. Without
            // the newline an unclosed escape tells us that the unit continues.
            Ok(_)
                if text.strip_suffix('\n').is_some_and(|line| {
                    line.ends_with('\\')
                        && matches!(
                            parse_string_impl(line, options),
                            Err(ParseError::Tokenizing { inner, .. }) if inner.is_incomplete()
                        )
                }) =>
            {
                None
            }
            _ => Some(parse),
        }
    }
}

#[cached::macros::cached(
    max_size = 64,
    key = "(String, brushx_parser::ParserOptions)",
    convert = r#"{ (s.to_owned(), parser_options.to_owned()) }"#
)]
fn parse_string_impl(
    s: &str,
    parser_options: &brushx_parser::ParserOptions,
) -> Result<brushx_parser::ast::Program, brushx_parser::ParseError> {
    let mut parser = create_parser(s.as_bytes(), parser_options);

    tracing::debug!(target: trace_categories::PARSE, "Parsing string as program...");
    parser.parse_program()
}

pub(super) fn create_parser<R: Read>(
    r: R,
    parser_options: &brushx_parser::ParserOptions,
) -> brushx_parser::Parser<std::io::BufReader<R>> {
    let reader = std::io::BufReader::new(r);
    brushx_parser::Parser::new(reader, parser_options)
}
