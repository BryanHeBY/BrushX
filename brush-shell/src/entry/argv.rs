const SEPARATOR: &str = "--";

pub(super) struct DeferredOperands(Vec<String>);

/// Parsing the prefix determines whether the first separator is syntax or an operand.
pub(super) fn split_shell_argv(
    args: impl IntoIterator<Item = String>,
) -> (Vec<String>, Option<DeferredOperands>) {
    let mut words = args.into_iter().skip(1);
    let mut prefix = Vec::new();
    for word in words.by_ref() {
        if word == SEPARATOR {
            return (prefix, Some(DeferredOperands(words.collect())));
        }
        prefix.push(word);
    }
    (prefix, None)
}

impl DeferredOperands {
    pub(super) fn append_to(self, operands: &mut Vec<String>) {
        // Bash stops parsing options at the script path or `-c` command.
        if !operands.is_empty() {
            operands.push(SEPARATOR.to_owned());
        }
        operands.extend(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separator_remains_literal_only_after_first_operand() {
        for (original, expected) in [
            (vec![], vec!["--", "last"]),
            (vec!["script"], vec!["script", "--", "--", "last"]),
        ] {
            let (prefix, deferred) =
                split_shell_argv(["brush", "-s", "--", "--", "last"].map(String::from));
            assert_eq!(prefix, ["-s"]);
            let mut operands: Vec<_> = original.into_iter().map(String::from).collect();
            let appended = deferred.map(|deferred| {
                deferred.append_to(&mut operands);
                operands
            });
            assert_eq!(
                appended,
                Some(expected.into_iter().map(String::from).collect())
            );
        }
    }

    #[test]
    fn absent_separator_keeps_the_owned_prefix_and_has_no_tail() {
        let (prefix, tail) = split_shell_argv(["brush", "-s", "arg"].map(String::from));
        assert_eq!(prefix, ["-s", "arg"]);
        assert!(tail.is_none());
    }
}
