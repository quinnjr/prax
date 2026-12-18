//! Styled terminal output utilities.

use std::io::IsTerminal;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use owo_colors::OwoColorize;

/// Which stream text is written to: color depends on whether it is a
/// terminal.
#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

/// Whether to color output, from `NO_COLOR` and `FORCE_COLOR` /
/// `CLICOLOR_FORCE` (each counts when set to a non-empty value other than
/// `0`; `NO_COLOR` counts when non-empty, see <https://no-color.org>) and
/// whether the stream is a terminal. `NO_COLOR` wins; forcing colors
/// overrides a non-terminal stream.
fn color_choice(no_color: Option<&str>, force: Option<&str>, is_terminal: bool) -> bool {
    if no_color.is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if force.is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    is_terminal
}

/// [`color_choice`] for `stream`, from the environment (read once).
fn colors(stream: Stream) -> bool {
    static STDOUT: OnceLock<bool> = OnceLock::new();
    static STDERR: OnceLock<bool> = OnceLock::new();
    let (cell, is_terminal): (&OnceLock<bool>, fn() -> bool) = match stream {
        Stream::Stdout => (&STDOUT, || std::io::stdout().is_terminal()),
        Stream::Stderr => (&STDERR, || std::io::stderr().is_terminal()),
    };
    *cell.get_or_init(|| {
        let no_color = std::env::var("NO_COLOR").ok();
        let force = std::env::var("FORCE_COLOR")
            .ok()
            .or_else(|| std::env::var("CLICOLOR_FORCE").ok());
        color_choice(no_color.as_deref(), force.as_deref(), is_terminal())
    })
}

/// `text` styled by `style` when `stream` gets colors, else as is.
fn paint<T: std::fmt::Display + ?Sized>(
    stream: Stream,
    text: &T,
    style: impl FnOnce(&T) -> String,
) -> String {
    if colors(stream) {
        style(text)
    } else {
        text.to_string()
    }
}

/// Whether the messages below (headers, steps, notes, summaries) go to
/// stderr, set by [`chrome_to_stderr`].
static CHROME_TO_STDERR: AtomicBool = AtomicBool::new(false);

/// Send every message of this module (except prompts) to stderr from now
/// on, so stdout holds only what a command prints as its result (e.g. `db
/// pull --output -`, whose stdout is the schema).
pub fn chrome_to_stderr() {
    CHROME_TO_STDERR.store(true, Ordering::Relaxed);
}

/// The stream messages go to.
fn chrome() -> Stream {
    if CHROME_TO_STDERR.load(Ordering::Relaxed) {
        Stream::Stderr
    } else {
        Stream::Stdout
    }
}

/// Write a message line to [`chrome`]'s stream.
fn emit(line: std::fmt::Arguments<'_>) {
    match chrome() {
        Stream::Stdout => println!("{line}"),
        Stream::Stderr => eprintln!("{line}"),
    }
}

/// [`paint`] for the messages' stream.
fn out<T: std::fmt::Display + ?Sized>(text: &T, style: impl FnOnce(&T) -> String) -> String {
    paint(chrome(), text, style)
}

/// Print a header/title
pub fn header(text: &str) {
    emit(format_args!(""));
    emit(format_args!(
        "{}",
        out(text, |t| t.bold().cyan().to_string())
    ));
    emit(format_args!(
        "{}",
        out(&"─".repeat(text.len()), |t| t.dimmed().to_string())
    ));
    emit(format_args!(""));
}

/// Print the Prax logo
pub fn logo() {
    let logo = r#"
    ██████╗ ██████╗  █████╗ ██╗  ██╗
    ██╔══██╗██╔══██╗██╔══██╗╚██╗██╔╝
    ██████╔╝██████╔╝███████║ ╚███╔╝
    ██╔═══╝ ██╔══██╗██╔══██║ ██╔██╗
    ██║     ██║  ██║██║  ██║██╔╝ ██╗
    ╚═╝     ╚═╝  ╚═╝╚═╝  ╚═╝╚═╝  ╚═╝
    "#;
    emit(format_args!(
        "{}",
        out(logo, |t| t.bright_cyan().bold().to_string())
    ));
}

/// Print a section header
pub fn section(text: &str) {
    emit(format_args!(
        "{}",
        out(text, |t| t.bold().white().to_string())
    ));
}

/// Print a key-value pair
pub fn kv(key: &str, value: &str) {
    emit(format_args!(
        "  {}: {}",
        out(key, |t| t.dimmed().to_string()),
        value
    ));
}

/// Print a success message
pub fn success(text: &str) {
    emit(format_args!(
        "{} {}",
        out("✔", |t| t.green().bold().to_string()),
        out(text, |t| t.green().to_string())
    ));
}

/// Print an info message
pub fn info(text: &str) {
    emit(format_args!(
        "{} {}",
        out("ℹ", |t| t.blue().bold().to_string()),
        text
    ));
}

/// `n` and the noun, singular for 1 and plural otherwise: `count(1,
/// "migration", "migrations")` is "1 migration".
pub fn count(n: usize, singular: &str, plural: &str) -> String {
    format!("{n} {}", if n == 1 { singular } else { plural })
}

/// Print a warning message
pub fn warn(text: &str) {
    emit(format_args!(
        "{} {}",
        out("⚠", |t| t.yellow().bold().to_string()),
        out(text, |t| t.yellow().to_string())
    ));
}

/// Print an error message
pub fn error(text: &str) {
    eprintln!(
        "{} {}",
        paint(Stream::Stderr, "✖", |t| t.red().bold().to_string()),
        paint(Stream::Stderr, text, |t| t.red().to_string())
    );
}

/// Print a step indicator
pub fn step(current: usize, total: usize, text: &str) {
    emit(format_args!(
        "{} {}",
        out(&format!("[{}/{}]", current, total), |t| t
            .dimmed()
            .to_string()),
        text
    ));
}

/// Print a list header
pub fn list(text: &str) {
    emit(format_args!("{}", text));
}

/// Print a list item
pub fn list_item(text: &str) {
    emit(format_args!(
        "  {} {}",
        out("•", |t| t.dimmed().to_string()),
        text
    ));
}

/// Print a numbered list item
pub fn numbered_item(number: usize, text: &str) {
    emit(format_args!(
        "  {}. {}",
        out(&number, |t| t.dimmed().to_string()),
        text
    ));
}

/// Print a newline
pub fn newline() {
    emit(format_args!(""));
}

/// Print dimmed text
pub fn dim(text: &str) {
    emit(format_args!("{}", out(text, |t| t.dimmed().to_string())));
}

/// Print code block with syntax highlighting hint
pub fn code(code: &str, _language: &str) {
    emit(format_args!(""));
    for line in code.lines() {
        emit(format_args!(
            "  {}",
            out(line, |t| t.bright_white().to_string())
        ));
    }
    emit(format_args!(""));
}

/// Style text as success (green)
pub fn style_success(text: &str) -> String {
    out(text, |t| t.green().to_string())
}

/// Style text as pending (yellow)
pub fn style_pending(text: &str) -> String {
    out(text, |t| t.yellow().to_string())
}

/// Style text as error (red)
pub fn style_error(text: &str) -> String {
    out(text, |t| t.red().to_string())
}

/// Ask for confirmation
pub fn confirm(prompt: &str) -> bool {
    use std::io::{self, Write};

    print!("{} {} ", prompt, out("[y/N]", |t| t.dimmed().to_string()));
    io::stdout().flush().ok();

    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() {
        return false;
    }

    matches!(input.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Ask for text input
pub fn input(prompt: &str) -> Option<String> {
    use std::io::{self, Write};

    print!("{}: ", prompt);
    io::stdout().flush().ok();

    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() {
        return None;
    }

    let trimmed = input.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Ask user to select from options
pub fn select(prompt: &str, options: &[&str]) -> Option<usize> {
    use std::io::{self, Write};

    println!("{}", prompt);
    for (i, option) in options.iter().enumerate() {
        println!(
            "  {} {}",
            out(&format!("{})", i + 1), |t| t.dimmed().to_string()),
            option
        );
    }

    print!("{}: ", out("Select", |t| t.dimmed().to_string()));
    io::stdout().flush().ok();

    let mut input = String::new();
    if io::stdin().read_line(&mut input).is_err() {
        return None;
    }

    input
        .trim()
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0 && n <= options.len())
        .map(|n| n - 1)
}

#[cfg(test)]
mod tests {
    use super::color_choice;

    #[test]
    fn color_follows_no_color_force_color_and_the_terminal() {
        assert!(color_choice(None, None, true));
        assert!(!color_choice(None, None, false));
        // NO_COLOR, when non-empty, turns color off, even when forced.
        assert!(!color_choice(Some("1"), None, true));
        assert!(!color_choice(Some("1"), Some("1"), true));
        assert!(color_choice(Some(""), None, true));
        // Forcing colors a non-terminal stream; "0" or empty does not force.
        assert!(color_choice(None, Some("1"), false));
        assert!(!color_choice(None, Some("0"), false));
        assert!(!color_choice(None, Some(""), false));
    }
}
