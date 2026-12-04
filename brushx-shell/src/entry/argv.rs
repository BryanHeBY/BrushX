use std::ffi::{OsStr, OsString};

use crate::{args::CommandLineArgs, invocation::InvocationError};
use winnow_args::Args as _;

/// The normalized operand of a bare -o or -O. A process argument cannot contain NUL.
pub(crate) const LIST_OPTIONS: &str = "\0";

/// Split Bash short bundles into occurrences. Each o or O consumes the next
/// original word, even when more letters follow it in the current bundle.
pub(crate) fn normalize_shell_argv(
    args: impl IntoIterator<Item = OsString>,
    mut host_option: impl FnMut(&OsStr, &[OsString]) -> Result<Option<usize>, InvocationError>,
) -> Result<Vec<OsString>, InvocationError> {
    let mut words = args.into_iter().collect::<Vec<_>>().into_iter();
    let mut prefix = Vec::new();
    while let Some(word) = words.next() {
        if word == "--" || word == "-" {
            prefix.push("--".into());
            prefix.extend(words);
            break;
        }
        let Some(text) = word.to_str() else {
            prefix.push(word);
            prefix.extend(words);
            break;
        };
        if let Some(long) = text.strip_prefix("--") {
            if let Some(operands) = host_option(&word, words.as_slice())? {
                if operands > words.len() {
                    return Err(InvocationError::new(
                        format!("{text}: missing option argument"),
                        2,
                    ));
                }
                for _ in 0..operands {
                    words.next();
                }
                continue;
            }
            let takes_value = !long.contains('=')
                && CommandLineArgs::help_data().items.iter().any(|item| {
                    item.value_name.is_some()
                        && (item.long == Some(long)
                            || item.aliases.contains(&long)
                            || item.visible_aliases.contains(&long))
                });
            prefix.push(word);
            if takes_value {
                prefix.extend(words.next());
            }
        } else if (text.starts_with('-') || text.starts_with('+')) && text.len() > 1 {
            let mut letters = text.chars();
            let Some(sign) = letters.next() else { continue };
            for letter in letters {
                prefix.push(format!("{sign}{letter}").into());
                if matches!(letter, 'o' | 'O') {
                    prefix.push(words.next().unwrap_or_else(|| LIST_OPTIONS.into()));
                }
            }
        } else {
            prefix.push(word);
            prefix.extend(words);
            break;
        }
    }
    Ok(prefix)
}
