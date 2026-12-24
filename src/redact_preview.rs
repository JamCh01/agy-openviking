//! `ov-agy redact`: what `redactSecrets` removes from a text, for a user who has yet to turn it
//! on or who suspects that it removes too much. The text is redacted as a captured user message
//! is. Nothing else sees it: the command writes no file, connects to nothing and logs nothing,
//! and stderr names kinds and counts only.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use crate::cli::RedactArgs;
use crate::config::ResolvedConfig;
use crate::redact::Redactor;

/// The largest input accepted.
const MAX_INPUT_BYTES: u64 = 16 * 1024 * 1024;

/// Prints the redacted text on stdout and one line about it on stderr. Returns 0 when the text
/// was processed, 1 when it could not be written, and 2 for input that cannot be processed.
pub fn run(args: &RedactArgs) -> i32 {
    let text = match read_input(&args.file) {
        Ok(text) => text,
        Err(reason) => {
            say(&format!("ov-agy redact: {reason}"));
            return 2;
        }
    };
    let mut cfg = ResolvedConfig::load(None);
    // The output shows what the setting does when it is on, so its own value does not matter.
    cfg.redact_secrets = true;
    let mut redactor = Redactor::new(&cfg);
    redactor.learn(&text);
    let (redacted, counts) = redactor.redact_counted(&text);
    if let Err(err) = write_text(&redacted, &mut io::stdout().lock()) {
        say(&format!("ov-agy redact: cannot write the text: {err}"));
        return 1;
    }
    say(&summary(&counts));
    0
}

/// The whole input, or why it cannot be processed. The reason does not repeat `file`, which can
/// be the text itself, passed by mistake.
fn read_input(file: &Path) -> Result<String, String> {
    if file.as_os_str() == "-" {
        return read_text(io::stdin().lock());
    }
    read_text(File::open(file).map_err(|err| unreadable(&err))?)
}

fn read_text(input: impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    input
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| unreadable(&err))?;
    if bytes.len() as u64 > MAX_INPUT_BYTES {
        return Err("the input is larger than 16 MiB".to_string());
    }
    String::from_utf8(bytes).map_err(|_| "the input is not UTF-8".to_string())
}

fn unreadable(err: &io::Error) -> String {
    format!("cannot read the input: {err}")
}

/// Writes `text` and nothing else. A reader that has enough and leaves, as `head` does, is not a
/// failure.
fn write_text(text: &str, out: &mut impl Write) -> io::Result<()> {
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        written => written,
    }
}

/// What was replaced: `redacted 3 values: 2 password, 1 github token`.
fn summary(counts: &[(&str, usize)]) -> String {
    if counts.is_empty() {
        return "nothing to redact".to_string();
    }
    let total: usize = counts.iter().map(|(_, count)| count).sum();
    let kinds: Vec<String> = counts
        .iter()
        .map(|(kind, count)| format!("{count} {}", kind.replace('-', " ")))
        .collect();
    format!(
        "redacted {total} value{}: {}",
        if total == 1 { "" } else { "s" },
        kinds.join(", ")
    )
}

fn say(line: &str) {
    let _ = writeln!(io::stderr(), "{line}");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stdout that fails with the given error.
    struct Failing(io::ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_limit_itself_is_accepted() {
        let read = |bytes: u64| read_text(io::repeat(b'x').take(bytes)).map(|text| text.len());
        assert_eq!(read(MAX_INPUT_BYTES), Ok(16 * 1024 * 1024));
        assert_eq!(
            read(MAX_INPUT_BYTES + 1),
            Err("the input is larger than 16 MiB".to_string())
        );
    }

    /// A text that did not get out whole must not look like one that did, unless its reader
    /// stopped reading.
    #[test]
    fn only_a_reader_that_left_excuses_a_failed_write() {
        let mut out = Vec::new();
        assert!(write_text("text", &mut out).is_ok());
        assert_eq!(out, b"text");
        assert!(write_text("text", &mut Failing(io::ErrorKind::BrokenPipe)).is_ok());
        assert!(write_text("text", &mut Failing(io::ErrorKind::StorageFull)).is_err());
    }
}
