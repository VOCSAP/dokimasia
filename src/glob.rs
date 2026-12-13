//! Path globs of the project configuration: `*` and `?` stay within one segment, `**` spans
//! segments.

use regex::Regex;

use crate::contract::{ExitCode, Failure};

#[derive(Debug, Clone, Default)]
pub struct Globs(Vec<Regex>);

impl Globs {
    /// `key` names the configuration entry in the refusal of a pattern.
    pub fn new(key: &str, patterns: &[String]) -> Result<Globs, Failure> {
        let compile = |pattern: &String| {
            let refused = |why: String| {
                Failure::new(ExitCode::Usage, format!("{key}: glob {pattern:?}: {why}"))
            };
            // A literal reading would match nothing without a word.
            if pattern.contains(['[', ']', '{', '}']) {
                return Err(refused("[] and {} are not supported".to_string()));
            }
            Regex::new(&translate(pattern)).map_err(|e| refused(e.to_string()))
        };
        patterns
            .iter()
            .map(compile)
            .collect::<Result<_, _>>()
            .map(Globs)
    }

    /// `path` is project relative, with forward slashes.
    pub fn matches(&self, path: &str) -> bool {
        self.0.iter().any(|glob| glob.is_match(path))
    }
}

fn translate(pattern: &str) -> String {
    let mut rest = pattern.strip_prefix("./").unwrap_or(pattern);
    let mut out = String::from("^");
    while let Some(next) = rest.chars().next() {
        let (piece, length) = if rest.starts_with("**/") {
            ("(?:.*/)?".to_string(), 3)
        } else if rest.starts_with("**") {
            (".*".to_string(), 2)
        } else if next == '*' {
            ("[^/]*".to_string(), 1)
        } else if next == '?' {
            ("[^/]".to_string(), 1)
        } else {
            (regex::escape(&rest[..next.len_utf8()]), next.len_utf8())
        };
        out.push_str(&piece);
        rest = &rest[length..];
    }
    out.push('$');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(pattern: &str, path: &str) -> bool {
        Globs::new("k", &[pattern.to_string()])
            .unwrap()
            .matches(path)
    }

    #[test]
    fn a_star_stays_within_a_segment() {
        assert!(matches("tests/*.test.ts", "tests/a.test.ts"));
        assert!(!matches("tests/*.test.ts", "tests/sub/a.test.ts"));
        assert!(matches("./tests/?.ts", "tests/a.ts"));
        assert!(!matches("tests/a.ts", "tests/abts"));
    }

    #[test]
    fn a_double_star_spans_any_number_of_segments() {
        assert!(matches("**/*.ts", "a.ts"));
        assert!(matches("**/*.ts", "a/b/c.ts"));
        assert!(matches("**/node_modules/**", "node_modules/p/i.js"));
        assert!(matches("**/node_modules/**", "app/node_modules/p/i.js"));
        assert!(matches("support/**", "support/a/b.ts"));
        assert!(!matches("support/**", "support.ts"));
    }

    #[test]
    fn classes_and_braces_are_refused_by_name() {
        for pattern in ["a[0].ts", "a.{ts,js}"] {
            let failure = Globs::new("affected.tests", &[pattern.to_string()]).unwrap_err();
            assert_eq!(failure.code, ExitCode::Usage);
            assert!(
                failure.reason.contains("affected.tests"),
                "{}",
                failure.reason
            );
        }
    }
}
