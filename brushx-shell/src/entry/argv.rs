use std::ffi::{OsStr, OsString};

use crate::{args::CommandLineArgs, invocation::InvocationError};
use brushx_core::namedoptions::{ShellOptionKind, options as named_options};
use winnow_args::Args as _;

/// The normalized operand of a bare -o or -O. A process argument cannot contain NUL.
pub(crate) const LIST_OPTIONS: &str = "\0";

pub(crate) struct NormalizedArgv {
    pub words: Vec<OsString>,
    pub usage_error_status: u8,
}

/// Split short bundles without losing native operands. Each o or O consumes
/// the next original word, including when other letters follow in the bundle.
pub(crate) fn normalize_shell_argv(
    args: impl IntoIterator<Item = OsString>,
    mut host_option: impl FnMut(&OsStr, &[OsString]) -> Result<Option<usize>, InvocationError>,
) -> Result<NormalizedArgv, InvocationError> {
    let mut words = args.into_iter().collect::<Vec<_>>().into_iter();
    let mut prefix = Vec::new();
    let help = CommandLineArgs::help_data();
    let mut saw_short = false;
    let mut show_help = false;
    let mut show_version = false;
    let mut errexit = false;
    while let Some(word) = words.next() {
        let text = word.to_str().unwrap_or_default();
        if word == "--" || word == "-" {
            if !show_help && !show_version {
                prefix.push("--".into());
                prefix.extend(words);
            }
            break;
        }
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
            let (name, attached) = long
                .split_once('=')
                .map_or((long, false), |(name, _)| (name, true));
            if saw_short && is_bash_long_option(name) {
                return Err(InvocationError::new(
                    format!("brushx: {text}: invalid option after a short option"),
                    usage_error_status(errexit),
                ));
            }
            if attached && matches!(name, "rcfile" | "init-file" | "help") {
                return Err(InvocationError::new(
                    format!("brushx: {text}: invalid option"),
                    2,
                ));
            }
            if name == "help" {
                show_help = true;
                continue;
            }
            show_version |= name == "version";
            let takes_value = !attached
                && help.items.iter().any(|item| {
                    item.value_name.is_some()
                        && (item.long == Some(name)
                            || item.aliases.contains(&name)
                            || item.visible_aliases.contains(&name))
                });
            let value = if takes_value {
                Some(words.next().ok_or_else(|| {
                    InvocationError::new(
                        format!("brushx: {text}: option requires an argument"),
                        usage_error_status(errexit),
                    )
                })?)
            } else {
                None
            };
            prefix.push(word);
            prefix.extend(value);
        } else if let Some(sign) = text.chars().next().filter(|&c| c == '-' || c == '+')
            && text.len() > 1
        {
            if show_help || show_version {
                break;
            }
            saw_short = true;
            append_short_bundle(text, sign, &mut words, &mut prefix, &mut errexit)?;
        } else {
            if !show_help && !show_version {
                prefix.push(word);
                prefix.extend(words);
            }
            break;
        }
    }
    // The parser prints help immediately. Defer the flag until the remaining
    // long options have been checked, then stop before the first short option.
    if show_help {
        prefix.push("--help".into());
    }
    Ok(NormalizedArgv {
        words: prefix,
        usage_error_status: usage_error_status(errexit),
    })
}

fn append_short_bundle(
    text: &str,
    sign: char,
    words: &mut impl Iterator<Item = OsString>,
    prefix: &mut Vec<OsString>,
    errexit: &mut bool,
) -> Result<(), InvocationError> {
    for letter in text.chars().skip(1) {
        if !CommandLineArgs::help_data().items.iter().any(|item| {
            let spelling = if sign == '-' { item.short } else { item.plus };
            spelling == Some(letter)
        }) {
            return Err(InvocationError::new(
                format!("brushx: {sign}{letter}: invalid option"),
                usage_error_status(*errexit),
            ));
        }
        prefix.push(format!("{sign}{letter}").into());
        if matches!(letter, 'o' | 'O') {
            let name = words.next().unwrap_or_else(|| LIST_OPTIONS.into());
            validate_named_option(letter, &name)?;
            if letter == 'o' && name == "errexit" {
                *errexit = sign == '-';
            }
            prefix.push(name);
        } else if letter == 'e' {
            *errexit = sign == '-';
        }
    }
    Ok(())
}

// Invalid named options have status 2 independently of errexit.
const fn usage_error_status(errexit: bool) -> u8 {
    if errexit { 1 } else { 2 }
}

fn validate_named_option(letter: char, name: &OsStr) -> Result<(), InvocationError> {
    let (kind, diagnostic) = if letter == 'o' {
        (ShellOptionKind::SetO, "invalid option name")
    } else {
        (ShellOptionKind::Shopt, "invalid shell option name")
    };
    if name
        .to_str()
        .is_some_and(|name| name == LIST_OPTIONS || named_options(kind).get(name).is_some())
    {
        return Ok(());
    }
    Err(InvocationError::new(
        format!("brushx: {}: {diagnostic}", name.to_string_lossy()),
        2,
    ))
}

// BrushX and embedding-host options can still be accepted among short flags.
fn is_bash_long_option(name: &str) -> bool {
    matches!(
        name,
        "debugger"
            | "dump-po-strings"
            | "dump-strings"
            | "help"
            | "init-file"
            | "login"
            | "noediting"
            | "noprofile"
            | "norc"
            | "posix"
            | "pretty-print"
            | "rcfile"
            | "restricted"
            | "verbose"
            | "version"
    )
}
