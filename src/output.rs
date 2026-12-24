//! What a command tells the person who runs it: its result on stdout, messages on stderr. Hooks
//! answer agy on stdout in a protocol of its own and do not use this module.

use std::io::{self, Write};
use std::path::Path;

use crate::doctor;

/// The exit code for arguments that cannot be used, as for a command-line usage error.
pub const EXIT_USAGE: i32 = 2;

/// Names and addresses shown of a long list; the rest is counted.
pub const MAX_ADDRESSES: usize = 20;

// ── stdout ────────────────────────────────────────────────────────────────

pub fn line(text: &str) {
    crate::write_stdout_raw_line(&plain(text));
}

/// One part of a result under its label.
pub fn item(label: &str, text: &str) {
    line(&format!("  {label:<11}{text}"));
}

/// The first `most` addresses, and the number of the others.
pub fn addresses(addresses: &[String], most: usize) {
    for address in addresses.iter().take(most) {
        line(&format!("{:15}{address}", ""));
    }
    if addresses.len() > most {
        line(&format!("{:15}… and {} more", "", addresses.len() - most));
    }
}

// ── stderr ────────────────────────────────────────────────────────────────

/// Says why the arguments cannot be used, and returns the exit code for that.
pub fn usage(command: &str, message: &str) -> i32 {
    say(command, message);
    EXIT_USAGE
}

/// Says what went wrong, and returns the exit code for a failure.
pub fn failed(command: &str, message: &str) -> i32 {
    say(command, message);
    1
}

/// Prints a message, which can have several lines, under the name of the command.
pub fn say(command: &str, message: &str) {
    let mut stderr = io::stderr().lock();
    for (at, text) in message.lines().enumerate() {
        let start = if at == 0 {
            format!("ov-agy {command}: ")
        } else {
            String::new()
        };
        let _ = writeln!(stderr, "{start}{}", plain(text));
    }
}

// ── Pieces of text ────────────────────────────────────────────────────────

/// `text` without control characters and those that change the direction of writing. Addresses and
/// error messages come from the server, and none of them may start a line of its own or look like
/// something else.
#[must_use]
pub fn plain(text: &str) -> String {
    let turns = [
        '\u{61c}'..='\u{61c}',
        '\u{200e}'..='\u{200f}',
        '\u{202a}'..='\u{202e}',
        '\u{2066}'..='\u{2069}',
    ];
    text.chars()
        .filter(|c| !c.is_control() && !turns.iter().any(|range| range.contains(c)))
        .collect()
}

/// `n` with the noun that fits it.
#[must_use]
pub fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `2 extracted, 1 left.`, without what there is none of.
#[must_use]
pub fn counts(counts: &[(usize, &str)]) -> String {
    let counts = counts.iter().filter(|(n, _)| *n > 0);
    let counts: Vec<String> = counts.map(|(n, what)| format!("{n} {what}")).collect();
    format!("{}.", counts.join(", "))
}

/// Some names in one line, a long list with the number left out.
#[must_use]
pub fn listed(names: &[String]) -> String {
    let shown = names[..names.len().min(MAX_ADDRESSES)].join(", ");
    match names.len().saturating_sub(MAX_ADDRESSES) {
        0 => shown,
        more => format!("{shown} … and {more} more"),
    }
}

/// A path with `~` for the home directory.
#[must_use]
pub fn short_path(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    let below_home = dirs::home_dir().and_then(|home| path.strip_prefix(home).ok());
    below_home.map_or_else(
        || path.display().to_string(),
        |rest| Path::new("~").join(rest).display().to_string(),
    )
}

/// This program for a shell: the launcher of the installed plugin, which outlives an update, or the
/// file that runs.
#[must_use]
pub fn program() -> String {
    let launcher = doctor::plugin_root().map(|root| root.join("scripts/ov-agy"));
    let path = launcher
        .filter(|path| path.is_file())
        .or_else(|| std::env::current_exe().ok());
    path.map_or_else(
        || "ov-agy".to_string(),
        |path| shell_quoted(&path.display().to_string()),
    )
}

/// `text` as one word for a shell.
#[must_use]
pub fn shell_quoted(text: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-');
    if !text.is_empty() && text.chars().all(safe) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An address must not add a line that reads like a command to run, or show as another one.
    #[test]
    fn text_from_the_server_stays_in_its_line() {
        assert_eq!(
            plain("viking://m/a.md\n  ov-agy\r\u{1b}[2K\u{9b}1m б\u{202e}dm.\u{2066}\u{200f}md"),
            "viking://m/a.md  ov-agy[2K1m бdm.md"
        );
    }

    #[test]
    fn a_printed_path_survives_the_shell() {
        for (path, quoted) in [
            ("/opt/ov-agy_1.2/bin", "/opt/ov-agy_1.2/bin"),
            ("/My Apps/ov-agy", "'/My Apps/ov-agy'"),
            ("/it's/$HOME/`x`", r"'/it'\''s/$HOME/`x`'"),
            ("", "''"),
        ] {
            assert_eq!(shell_quoted(path), quoted);
        }
    }
}
