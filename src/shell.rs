//! Reads a Bash command line just far enough to tell which repository a `git push` targets.

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Word {
    pub text: String,
    /// The shell rewrites the word before the command sees it, so `text` is not its value.
    pub opaque: bool,
}

pub(crate) type Command = Vec<Word>;

/// The simple commands of `line` joined by `&&` alone, redirections dropped. `None` for any
/// other composition: a pipe, `;`, `||`, `&`, a new line between commands, a subshell.
pub(crate) fn chain(line: &str) -> Option<Vec<Command>> {
    let mut chars = line.trim().chars().peekable();
    let mut commands = Vec::new();
    let mut words = Words::default();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' => words.end(),
            '\n' => {
                words.end();
                if !words.command.is_empty() {
                    return None;
                }
            }
            '#' if words.current.is_none() => while chars.next_if(|c| *c != '\n').is_some() {},
            '&' if chars.next_if_eq(&'&').is_some() => {
                words.end();
                if words.command.is_empty() {
                    return None;
                }
                commands.push(std::mem::take(&mut words.command));
            }
            // `&>file`: the `>` that follows does the rest.
            '&' if chars.peek() == Some(&'>') => words.end(),
            '>' => {
                let descriptor = words.current.as_ref().is_some_and(|word| {
                    !word.text.is_empty() && word.text.bytes().all(|b| b.is_ascii_digit())
                });
                if descriptor {
                    words.current = None;
                }
                words.end();
                chars.next_if(|c| matches!(c, '>' | '|'));
                chars.next_if_eq(&'&');
                words.redirected = true;
            }
            '&' | '|' | ';' | '<' | '(' | ')' | '`' => return None,
            '\'' => loop {
                match chars.next()? {
                    '\'' => {
                        words.word();
                        break;
                    }
                    c => words.word().text.push(c),
                }
            },
            '"' => loop {
                let word = words.word();
                match chars.next()? {
                    '"' => break,
                    '`' => return None,
                    '\\' => match chars.next()? {
                        '\n' => {}
                        c @ ('$' | '`' | '"' | '\\') => word.text.push(c),
                        c => word.text.extend(['\\', c]),
                    },
                    '$' if chars.peek() == Some(&'(') => return None,
                    '$' => {
                        word.opaque = true;
                        word.text.push('$');
                    }
                    c => word.text.push(c),
                }
            },
            '\\' => match chars.next()? {
                '\n' => {}
                c => words.word().text.push(c),
            },
            '$' if chars.peek() == Some(&'(') => return None,
            c => {
                let word = words.word();
                word.opaque |=
                    matches!(c, '$' | '*' | '?' | '[' | '{') || (c == '~' && word.text.is_empty());
                word.text.push(c);
            }
        }
    }
    words.end();
    if !words.command.is_empty() {
        commands.push(words.command);
    } else if !commands.is_empty() {
        return None;
    }
    Some(commands)
}

#[derive(Default)]
struct Words {
    command: Command,
    current: Option<Word>,
    /// The next word names the target of a redirection, not an argument.
    redirected: bool,
}

impl Words {
    fn word(&mut self) -> &mut Word {
        self.current.get_or_insert_default()
    }

    fn end(&mut self) {
        if let Some(word) = self.current.take()
            && !std::mem::take(&mut self.redirected)
        {
            self.command.push(word);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Commands as word lists, an opaque word prefixed with `?`.
    fn read(line: &str) -> Option<Vec<Vec<String>>> {
        let shown = |word: &Word| format!("{}{}", if word.opaque { "?" } else { "" }, word.text);
        chain(line).map(|commands| {
            commands
                .iter()
                .map(|command| command.iter().map(shown).collect())
                .collect()
        })
    }

    #[test]
    fn words_follow_the_quoting_of_bash() {
        for (line, words) in [
            ("git push", vec!["git", "push"]),
            (" git\tpush\n", vec!["git", "push"]),
            ("git -C \"a b\" push", vec!["git", "-C", "a b", "push"]),
            (
                r#"git -C 'c:\x y' push"#,
                vec!["git", "-C", r"c:\x y", "push"],
            ),
            (r#"git -C "c:\x" push"#, vec!["git", "-C", r"c:\x", "push"]),
            (r"git -C a\ b push", vec!["git", "-C", "a b", "push"]),
            ("git -C a\"b c\"d push", vec!["git", "-C", "ab cd", "push"]),
            ("git -C \"\" push", vec!["git", "-C", "", "push"]),
            ("git \\\n  push", vec!["git", "push"]),
            ("echo 'a && b; c | $(d)'", vec!["echo", "a && b; c | $(d)"]),
            ("echo \"a \\\"b\\\"\nc\"", vec!["echo", "a \"b\"\nc"]),
            ("git push # && cd x", vec!["git", "push"]),
            ("echo a#b", vec!["echo", "a#b"]),
        ] {
            assert_eq!(read(line), Some(vec![words_of(&words)]), "{line:?}");
        }
    }

    fn words_of(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn words_the_shell_rewrites_are_marked() {
        for (line, word) in [
            ("x $HOME", "?$HOME"),
            ("x \"a/$B\"", "?a/$B"),
            ("x a*", "?a*"),
            ("x ~/a", "?~/a"),
            ("x a~1", "a~1"),
            ("x '$HOME'", "$HOME"),
            (r"x \$HOME", "$HOME"),
        ] {
            assert_eq!(read(line).unwrap()[0][1], word, "{line:?}");
        }
    }

    #[test]
    fn and_chains_are_split_and_redirections_dropped() {
        for (line, commands) in [
            ("a && b c", vec![vec!["a"], vec!["b", "c"]]),
            ("a&&b", vec![vec!["a"], vec!["b"]]),
            ("a &&\n\n  b", vec![vec!["a"], vec!["b"]]),
            ("# note\na", vec![vec!["a"]]),
            ("a 2>&1 && b >x.log", vec![vec!["a"], vec!["b"]]),
            ("a >> \"o ut\" c", vec![vec!["a", "c"]]),
            ("a &>x 2>/dev/null >|y", vec![vec!["a"]]),
            ("a 12 >x", vec![vec!["a", "12"]]),
            ("a x2>y", vec![vec!["a", "x2"]]),
        ] {
            let expected: Vec<_> = commands.iter().map(|words| words_of(words)).collect();
            assert_eq!(read(line), Some(expected), "{line:?}");
        }
    }

    #[test]
    fn any_other_composition_is_refused() {
        for line in [
            "a | b",
            "a |& b",
            "a || b",
            "a; b",
            "a\nb",
            "a & b",
            "a &",
            "a &&",
            "&& a",
            "(a)",
            "a $(b)",
            "a \"$(b)\"",
            "a `b`",
            "a \"`b`\"",
            "a <(b)",
            "a << EOF",
            "a 'open",
            "a \"open",
        ] {
            assert_eq!(read(line), None, "{line:?}");
        }
    }
}
