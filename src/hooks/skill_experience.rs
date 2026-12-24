//! Experiences for a skill (`skillExperience`): when a tool call of the newest model step opened
//! a skill's file, the next model call gets notes from earlier sessions that fit the skill. A
//! skill says how something is done, an experience what went wrong the last time.

use regex::Regex;
use sha2::{Digest, Sha256};

use super::error_recall::{distinctive_words, first_chars, search_notes, Kind, ModelCall, Search};
use super::transcript::OpenedSkill;

const KIND: Kind = Kind {
    source: "skill-experience",
    event: "skill_experience",
    searched: |state| &mut state.skill_searches,
};

/// Characters of the query.
const QUERY_CHARS: usize = 300;

/// Words that are common in the descriptions of skills, whatever a skill is for. Like the common
/// words of error messages, they do not tell which note fits. Sorted.
const STOCK_WORDS: &str = "agent agents also another ask asks both check create creating current \
    each every existing fix generate guidance guide how like make mentions need needs own per \
    read reads says skill skills step steps task tasks their them they through tool tools via \
    want wants what whenever who work write writing";

/// Searches for the first of the `opened` skills that the conversation has not searched for, and
/// returns the block to inject. `None` when there is none, or no note fits.
pub(super) async fn recall(call: &mut ModelCall<'_>, opened: &[OpenedSkill]) -> Option<String> {
    let searches: Vec<Search> = opened.iter().filter_map(|s| search_for(call, s)).collect();
    search_notes(call, &KIND, &searches).await
}

/// What to search for: name and description, as the block at the top of the file has them, and
/// else the name of the folder. `None` when a filter of the user drops it.
fn search_for(call: &ModelCall<'_>, skill: &OpenedSkill) -> Option<Search> {
    let block = front_matter(&skill.text).unwrap_or_default();
    let name = value(&block, "name").unwrap_or_else(|| skill.folder.clone());
    let description = value(&block, "description").unwrap_or_default();
    let pattern = name_pattern(&name)?;
    // Credentials go before the text is cut to size, so no part of one stays behind.
    let text = format!("{name}\n{description}");
    let text = first_chars(&call.redactor.redact(&text), QUERY_CHARS);
    let query = call.filtered(&KIND, &text)?;
    let mut words = distinctive_words(&query);
    words.retain(|word| !STOCK_WORDS.split(' ').any(|stock| stock == word));
    let known_as = name_parts(&name).join("-").to_lowercase();
    Some(Search {
        signature: hex::encode(Sha256::digest(known_as)),
        heading: format!(
            "The skill `{}` was opened. Notes from earlier sessions that mention it or its subject;\nthey may not apply here:",
            first_chars(&name, QUERY_CHARS)
        ),
        query,
        words,
        name: Some(pattern),
    })
}

/// The lines of the YAML block that a skill's file starts with. A tool call shows them as they
/// are or with a number before each (`1: ---`), and can say something about the file first.
/// `None` without a whole block.
fn front_matter(shown: &str) -> Option<Vec<&str>> {
    let mut lines = shown.lines().map(str::trim_end);
    let numbered = lines.find(|line| matches!(*line, "---" | "1: ---"))? != "---";
    let mut block = Vec::new();
    loop {
        let mut line = lines.next()?;
        if numbered {
            line = line.split_once(": ").map_or("", |(_, line)| line);
        }
        if line == "---" {
            return Some(block);
        }
        block.push(line);
    }
}

/// The value of `key` in a YAML block, on one line. It can go on over indented lines, as a block
/// (`>-`) or in quotes, which is how long descriptions are written.
fn value(block: &[&str], key: &str) -> Option<String> {
    let mut lines = block.iter();
    let first = lines.find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?;
    let first = first.trim();
    let first = Some(first).filter(|text| !text.starts_with(['>', '|']));
    let more = lines.take_while(|line| line.is_empty() || line.starts_with([' ', '\t']));
    let text: Vec<&str> = first
        .into_iter()
        .chain(more.copied())
        .flat_map(str::split_whitespace)
        .collect();
    let text = text.join(" ");
    let quoted = |quote: char| text.strip_prefix(quote)?.strip_suffix(quote);
    let text = if let Some(inner) = quoted('"') {
        serde_json::from_str(&text).unwrap_or_else(|_| inner.to_string())
    } else if let Some(inner) = quoted('\'') {
        inner.replace("''", "'")
    } else {
        text
    };
    Some(text).filter(|text| !text.trim().is_empty())
}

/// The parts of a name: `cargo` and `release` of `cargo-release`, `cargo_release` and `cargo
/// release`.
fn name_parts(name: &str) -> Vec<&str> {
    name.split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .collect()
}

/// Matches a text that has the name as a whole, however its parts are joined. `None` when it is
/// no name, as `.` for a file without a folder.
fn name_pattern(name: &str) -> Option<Regex> {
    if !name.contains(char::is_alphanumeric) {
        return None;
    }
    let parts: Vec<String> = name_parts(name).into_iter().map(regex::escape).collect();
    let name = parts.join(r"[-_\s]+");
    Regex::new(&format!("(?i)(?:^|[^a-z0-9]){name}(?:$|[^a-z0-9])")).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_words_are_sorted_and_could_be_distinctive() {
        let stock: Vec<&str> = STOCK_WORDS.split(' ').collect();
        assert!(stock.is_sorted_by(|a, b| a < b), "{stock:?}");
        let distinctive = distinctive_words(STOCK_WORDS);
        let useless: Vec<_> = stock
            .iter()
            .filter(|w| !distinctive.contains(**w))
            .collect();
        assert!(useless.is_empty(), "{useless:?}");
    }

    #[test]
    fn values_of_a_yaml_block_come_as_one_line() {
        let described = |yaml: &str| {
            let file = format!("---\nname: x\n{yaml}\nlicense: MIT\n---\ndescription: no\n");
            value(&front_matter(&file).unwrap(), "description")
        };
        for (yaml, expected) in [
            ("description: Ship it.", "Ship it."),
            (
                "description: Ship it\n  to the: shop.",
                "Ship it to the: shop.",
            ),
            (
                "description: >-\n  Ship it\n  to the shop.",
                "Ship it to the shop.",
            ),
            (
                "description: |\n  Ship it.\n\n  Then rest.",
                "Ship it. Then rest.",
            ),
            ("description:\n  Ship it.", "Ship it."),
            (r#"description: "Say \"ship\".""#, r#"Say "ship"."#),
            ("description: \"Ship \u{4e2d}\n  it.\"", "Ship \u{4e2d} it."),
            (r#"description: "\x41 ship""#, r"\x41 ship"),
            ("description: 'It''s\n  shipped.'", "It's shipped."),
            (
                "metadata:\n  description: other\ndescription: Ship.",
                "Ship.",
            ),
        ] {
            assert_eq!(described(yaml).as_deref(), Some(expected), "{yaml}");
        }
        for yaml in [
            "descriptions: many",
            "description:",
            "description: ''",
            "tags: a",
        ] {
            assert_eq!(described(yaml), None, "{yaml}");
        }
    }

    #[test]
    fn the_block_is_read_with_and_without_line_numbers() {
        for shown in [
            "---\nname: a\n---\ntext",
            "A preview:\n\n---\r\nname: a\r\n---\r\n",
            "1: ---\n2: name: a\n3: ---\n4: text",
            "Total Lines: 3\n1: ---\n2: name: a\n3: ---",
        ] {
            assert_eq!(front_matter(shown), Some(vec!["name: a"]), "{shown:?}");
        }
        for shown in [
            "",
            "---\nname: a",
            "1: ---\n2: name: a",
            "2: ---\n3: name: a\n4: ---",
            "1: # a\n2: 1: ---\n3: name: a\n4: ---",
        ] {
            assert_eq!(front_matter(shown), None, "{shown:?}");
        }
    }

    #[test]
    fn a_name_counts_as_a_whole_however_its_parts_are_joined() {
        let named = |name: &str, text: &str| name_pattern(name).unwrap().is_match(text);
        for text in [
            "cargo-release",
            "Use Cargo_Release.",
            "the cargo  release skill",
            "`cargo-\nrelease`:",
            "先用cargo-release发布",
        ] {
            assert!(named("cargo-release", text), "{text}");
            assert!(named("Cargo release", text), "{text}");
        }
        for text in [
            "cargo-releases",
            "mycargo-release",
            "cargo: release",
            "cargorelease",
        ] {
            assert!(!named("cargo-release", text), "{text}");
        }
        assert!(named("代码审查", "先做代码审查再发布"));
        assert!(named("c++", "Use c++ here"));
        for name in ["", ".", ". .", "-_ "] {
            assert!(name_pattern(name).is_none(), "{name:?}");
        }
    }
}
