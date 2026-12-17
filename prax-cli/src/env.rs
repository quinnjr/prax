//! Variable lookup for `${VAR}` references in `prax.toml`: the process
//! environment first, then a `.env` file in the project directory.
//!
//! `.env` is read, never loaded into the process environment, so a value
//! the environment already sets always wins and nothing else changes.
//!
//! `.env` follows the usual dotenv rules (the `dotenvy` crate's): a value in
//! single quotes is taken literally; an unquoted or double-quoted value
//! expands `$VAR` and `${VAR}` (an unset one becomes empty) and treats `\`
//! as an escape. A line that does not parse (a stray quote, backslash or
//! space in an unquoted value) is reported with its file and line, never
//! silently skipped: see [`DotenvIssue`].

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The value of `name` from the environment, else from `<dir>/.env`. An
/// empty value counts as unset. Lines of `.env` that do not parse are
/// reported as warnings (once per line per run).
pub fn var_in(dir: &Path, name: &str) -> Option<String> {
    if let Ok(value) = std::env::var(name)
        && !value.is_empty()
    {
        return Some(value);
    }
    let file = read_dotenv(&dir.join(".env"))?;
    report_issues(&file.issues);
    file.value(name).map(str::to_string)
}

/// The value `name` has in the `.env` file at `path`, if it sets one (the
/// last assignment wins, as when the file is sourced; an empty value counts
/// as unset). Lines that do not parse are ignored here: see
/// [`read_dotenv`] for them.
pub fn dotenv_var(path: &Path, name: &str) -> Option<String> {
    read_dotenv(path)?.value(name).map(str::to_string)
}

/// One `KEY=value` line of a `.env` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotenvEntry {
    /// The variable.
    pub key: String,
    /// Its value, after unquoting, escapes and `$VAR` expansion.
    pub value: String,
    /// The 1-based line the assignment starts on (`None` if it could not be
    /// determined).
    pub line: Option<usize>,
    /// The assignment as written (one or more lines, without the newline).
    pub raw: String,
}

/// A `.env` line that does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DotenvIssue {
    /// The `.env` file.
    pub path: PathBuf,
    /// The 1-based line the bad assignment starts on (`None` if it could not
    /// be determined).
    pub line: Option<usize>,
    /// The variable the line assigns, when it can be told.
    pub key: Option<String>,
    /// Why it was not read.
    pub reason: String,
}

impl fmt::Display for DotenvIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path.display())?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
        }
        write!(f, ": {}", self.reason)
    }
}

/// A `.env` file: the assignments that parsed, in order, and the lines
/// that did not.
#[derive(Debug, Clone, Default)]
pub struct DotenvFile {
    /// Assignments, in file order.
    pub entries: Vec<DotenvEntry>,
    /// Lines that do not parse.
    pub issues: Vec<DotenvIssue>,
}

impl DotenvFile {
    /// The value of the last non-empty assignment of `name`.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|e| e.key == name && !e.value.is_empty())
            .map(|e| e.value.as_str())
    }
}

/// Read the `.env` file at `path`; `None` when there is none.
pub fn read_dotenv(path: &Path) -> Option<DotenvFile> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            return Some(DotenvFile {
                entries: Vec::new(),
                issues: vec![DotenvIssue {
                    path: path.to_path_buf(),
                    line: None,
                    key: None,
                    reason: format!("cannot be read: {e}"),
                }],
            });
        }
    };
    Some(parse_dotenv(path, &content))
}

/// Parse `.env` content read from `path` (used in messages). A UTF-8 byte
/// order mark at the start is skipped.
fn parse_dotenv(path: &Path, content: &str) -> DotenvFile {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let lines = logical_lines(content);
    let items: Vec<_> = dotenvy::from_read_iter(content.as_bytes()).collect();
    // `lines` mirrors how dotenvy splits the file; if the two ever
    // disagree, report without line numbers rather than wrong ones.
    let located = lines.len() == items.len();
    let mut file = DotenvFile::default();
    for (i, item) in items.into_iter().enumerate() {
        let (line, raw) = match located.then(|| &lines[i]) {
            Some((line, raw)) => (Some(*line), raw.clone()),
            None => (None, String::new()),
        };
        match item {
            Ok((key, value)) => file.entries.push(DotenvEntry {
                key,
                value,
                line,
                raw,
            }),
            Err(e) => {
                let key = assigned_key(&raw);
                let reason = match (&e, &key) {
                    (dotenvy::Error::LineParse(..), Some(key)) => format!(
                        "the value of {key} cannot be parsed, so {key} is not read from it; \
                         quote the value: single quotes keep it literal (KEY='value'), and \
                         in double quotes write \\\\, \\\" and \\$ for \\, \" and $"
                    ),
                    (dotenvy::Error::LineParse(..), None) => {
                        "this line cannot be parsed (expected KEY=value)".to_string()
                    }
                    (other, _) => other.to_string(),
                };
                file.issues.push(DotenvIssue {
                    path: path.to_path_buf(),
                    line,
                    key,
                    reason,
                });
            }
        }
    }
    file
}

/// The variable a raw `.env` assignment names (`KEY=...` or
/// `export KEY=...`), if it does.
fn assigned_key(raw: &str) -> Option<String> {
    let text = raw.trim_start();
    let text = text.strip_prefix("export ").unwrap_or(text).trim_start();
    let (key, _) = text.split_once('=')?;
    let key = key.trim_end();
    let valid = key.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    valid.then(|| key.to_string())
}

/// Report each issue once per run, as a warning.
fn report_issues(issues: &[DotenvIssue]) {
    static REPORTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    let mut reported = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    let reported = reported.get_or_insert_with(HashSet::new);
    for issue in issues {
        let text = issue.to_string();
        if reported.insert(text.clone()) {
            crate::output::warn(&text);
        }
    }
}

/// How dotenvy's line reader ends a logical line (a line can continue
/// inside quotes or after a backslash).
#[derive(Clone, Copy, PartialEq, Eq)]
enum LineState {
    Complete,
    Escape,
    StrongOpen,
    StrongOpenEscape,
    WeakOpen,
    WeakOpenEscape,
    Comment,
    WhiteSpace,
}

/// The state after reading `text` from `prev`, and where a comment starts
/// (a mirror of dotenvy 0.15's `eval_end_state`).
fn end_state(prev: LineState, text: &str) -> (usize, LineState) {
    use LineState::*;
    let mut state = prev;
    let mut at = 0;
    for (pos, c) in text.char_indices() {
        at = pos;
        state = match state {
            WhiteSpace => match c {
                '#' => return (at, Comment),
                '\\' => Escape,
                '"' => WeakOpen,
                '\'' => StrongOpen,
                _ => Complete,
            },
            Escape => Complete,
            Complete => match c {
                c if c.is_whitespace() && c != '\n' && c != '\r' => WhiteSpace,
                '\\' => Escape,
                '"' => WeakOpen,
                '\'' => StrongOpen,
                _ => Complete,
            },
            WeakOpen => match c {
                '\\' => WeakOpenEscape,
                '"' => Complete,
                _ => WeakOpen,
            },
            WeakOpenEscape => WeakOpen,
            StrongOpen => match c {
                '\\' => StrongOpenEscape,
                '\'' => Complete,
                _ => StrongOpen,
            },
            StrongOpenEscape => StrongOpen,
            Comment => return (at, Comment),
        };
    }
    (at, state)
}

/// The logical lines dotenvy turns into an entry or an error, in order,
/// with the 1-based line each starts on: blank and comment-only lines are
/// left out, as dotenvy skips them.
fn logical_lines(content: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut start = 0;
    let mut state = LineState::Complete;
    let keep = |text: &str| {
        let trimmed = text.trim();
        !trimmed.is_empty() && !trimmed.starts_with('#')
    };
    for (i, line) in content.split_inclusive('\n').enumerate() {
        if buf.is_empty() {
            start = i + 1;
            state = LineState::Complete;
        }
        let line_start = buf.len();
        buf.push_str(line);
        if buf.trim_start().starts_with('#') {
            buf.clear();
            continue;
        }
        let (at, next) = end_state(state, line);
        state = next;
        match state {
            LineState::Complete => {
                let text = buf.trim_end_matches('\n').trim_end_matches('\r');
                if keep(text) {
                    out.push((start, text.to_string()));
                }
                buf.clear();
            }
            LineState::Comment => {
                buf.truncate(line_start + at);
                if keep(&buf) {
                    out.push((start, buf.clone()));
                }
                buf.clear();
            }
            _ => {}
        }
    }
    // An unfinished line (an open quote at the end of the file) is an
    // error dotenvy reports, whatever it holds.
    if !buf.is_empty() && state != LineState::Complete {
        out.push((start, buf.trim_end_matches('\n').to_string()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A UTF-8 byte order mark (as some Windows editors write) is not part
    /// of the first variable's name.
    #[test]
    fn a_byte_order_mark_is_ignored() {
        let file = parse_dotenv(
            Path::new(".env"),
            "\u{feff}DATABASE_URL=postgres://u@h/d\nOTHER=1\n",
        );
        assert!(file.issues.is_empty(), "{:?}", file.issues);
        assert_eq!(file.value("DATABASE_URL"), Some("postgres://u@h/d"));
        assert_eq!(file.entries[0].line, Some(1));
        assert_eq!(file.value("OTHER"), Some("1"));
        assert_eq!(file.entries[1].line, Some(2));
    }

    #[test]
    fn dotenv_values_are_read_and_the_last_assignment_wins() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "# comment\nPRAX_ENV_TEST_A=one\nexport PRAX_ENV_TEST_B=\"two words\"\n\
             PRAX_ENV_TEST_A=three\nPRAX_ENV_TEST_EMPTY=\n",
        )
        .unwrap();
        assert_eq!(
            var_in(dir.path(), "PRAX_ENV_TEST_A").as_deref(),
            Some("three")
        );
        assert_eq!(
            var_in(dir.path(), "PRAX_ENV_TEST_B").as_deref(),
            Some("two words")
        );
        assert_eq!(var_in(dir.path(), "PRAX_ENV_TEST_EMPTY"), None);
        assert_eq!(var_in(dir.path(), "PRAX_ENV_TEST_MISSING"), None);
        // No .env at all.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(var_in(empty.path(), "PRAX_ENV_TEST_A"), None);
    }

    /// A line that does not parse is reported with its file, line and
    /// variable, and the lines around it are still read. An open quote
    /// takes the rest of the file with it, as dotenvy reads it.
    #[test]
    fn unparseable_lines_are_reported_with_file_and_line() {
        let path = Path::new("/project/.env");
        let content = "# header\n\
                       \n\
                       SPACED=a b\n\
                       BACKSLASH=pa\\ss\n\
                       GOOD=ok\n\
                       QUOTED='it''s'\n\
                       export LATE=1 # trailing comment\n\
                       DATABASE_URL=postgres://u:pa'ss@h/d\n\
                       AFTER=lost\n";
        let file = parse_dotenv(path, content);
        let lines: Vec<_> = file
            .issues
            .iter()
            .map(|i| (i.line, i.key.as_deref()))
            .collect();
        assert_eq!(
            lines,
            [
                (Some(3), Some("SPACED")),
                (Some(4), Some("BACKSLASH")),
                (Some(8), Some("DATABASE_URL")),
            ],
            "{:#?}",
            file.issues
        );
        let text = file.issues[2].to_string();
        assert!(text.starts_with("/project/.env:8: "), "{text}");
        assert!(text.contains("DATABASE_URL"), "{text}");
        // The secret itself is not echoed.
        assert!(!text.contains("pa'ss"), "{text}");
        assert_eq!(file.value("GOOD"), Some("ok"));
        assert_eq!(file.value("LATE"), Some("1"));
        assert_eq!(file.value("DATABASE_URL"), None);
        let good = file.entries.iter().find(|e| e.key == "GOOD").unwrap();
        assert_eq!(good.line, Some(5));
        assert_eq!(good.raw, "GOOD=ok");
    }

    /// The line numbers follow dotenvy's own splitting, multi-line quoted
    /// values included.
    #[test]
    fn line_numbers_follow_multi_line_values() {
        let file = parse_dotenv(
            Path::new(".env"),
            "A=\"one\ntwo\"\n# c\nB=2\nC='x\ny'\nD=4\n",
        );
        assert!(file.issues.is_empty(), "{:?}", file.issues);
        let at: Vec<_> = file
            .entries
            .iter()
            .map(|e| (e.key.as_str(), e.line))
            .collect();
        assert_eq!(
            at,
            [
                ("A", Some(1)),
                ("B", Some(4)),
                ("C", Some(5)),
                ("D", Some(7))
            ]
        );
        assert_eq!(file.value("A"), Some("one\ntwo"));
    }
}
