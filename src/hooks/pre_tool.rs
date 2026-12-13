//! Synchronous `< 1ms` `PreToolUse` safety guard blocking local access to `viking://` URIs.
//!
//! Every path returns an explicit decision. A reply without one denies the call in the agy CLI
//! before 1.5.30, which made the decision optional, and the desktop app's release notes through
//! 2.40.0 have no such change. A hook that times out fails the call in the CLI before 1.5.25 and
//! in the desktop app before 2.39.0. `allow` would auto-approve and bypass the user's own `ask`
//! rules. `ask` hands a file tool to the user's normal permission flow, which checks the tool's
//! `read_file`/`write_file` permission resource as if no hook ran (measured on agy 1.5.16 with
//! `always-proceed` and in Auto mode). A tool without a static permission resource,
//! such as `search_web`, leaves that flow nothing to check, so since agy 1.5.27 `ask` makes it
//! prompt, or fail in headless and autonomous runs. `hooks.json` therefore sends file tools
//! only.

use serde_json::{json, Value};

use crate::config;
use crate::wire::{PreToolInput, PreToolOutput};

const SCHEME: &str = "viking://";

/// Evaluates a `PreToolUse` payload synchronously without allocating an async runtime.
#[must_use]
pub fn run_sync(raw_stdin: &str) -> PreToolOutput {
    if config::is_env_explicitly_disabled() {
        return PreToolOutput::ask();
    }

    let parsed: PreToolInput = match serde_json::from_str(raw_stdin) {
        Ok(val) => val,
        Err(err) => {
            config::debug_log_from_env(
                "hook.pre_tool",
                "parse_error",
                json!({ "error": err.to_string() }),
            );
            return PreToolOutput::ask();
        }
    };

    let found = [
        parsed.tool_call.as_ref().map(|call| &call.args),
        Some(&parsed.tool_input),
    ]
    .into_iter()
    .flatten()
    .find_map(|args| viking_location(args).map(|uri| (uri, args)));
    if let Some((uri, args)) = found {
        let tool = parsed.effective_tool_name();
        config::debug_log_from_env(
            "hook.pre_tool",
            "denied_viking_uri",
            json!({ "tool": tool }),
        );
        return PreToolOutput::deny(&deny_reason(tool, &uri, args));
    }

    PreToolOutput::ask()
}

/// The first location argument (a key ending in path, file, directory or folder, or their
/// plurals) that holds a `viking://` URI. Text and search patterns may quote a URI, and so
/// may a privacy reference (`{{ov_privacy:...}}`), which never starts with the scheme.
fn viking_location(args: &Value) -> Option<String> {
    const LOCATION_SUFFIXES: [&str; 8] = [
        "path",
        "paths",
        "file",
        "files",
        "directory",
        "directories",
        "folder",
        "folders",
    ];
    args.as_object()?.iter().find_map(|(key, value)| {
        let key = key.to_ascii_lowercase();
        if !LOCATION_SUFFIXES.iter().any(|suffix| key.ends_with(suffix)) {
            return None;
        }
        match value {
            Value::Array(values) => values.iter().find_map(viking_uri),
            other => viking_uri(other),
        }
    })
}

fn viking_uri(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    text.get(..SCHEME.len())
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case(SCHEME))
        .then(|| text.to_string())
}

/// The deny reason in the upstream guard's words: the `OpenViking` MCP tool that does what the
/// file tool tried, with an example call that uses the server's parameter names.
fn deny_reason(tool: &str, uri: &str, args: &Value) -> String {
    let (replacement, example) = replacement(tool, uri, args);
    format!(
        "viking:// URIs are OpenViking virtual paths, not local filesystem paths.\n\
         Use the OpenViking MCP {replacement} tool instead.\n\
         Example: {example}"
    )
}

fn replacement(tool: &str, uri: &str, args: &Value) -> (&'static str, String) {
    let name = tool.to_ascii_lowercase();
    let named = |words: &[&str]| words.iter().any(|word| name.contains(word));
    let at = quote(uri);
    let writes = named(&["write"]);
    // `sed` only as a whole word: as a substring it would also catch names like `used`.
    let edits = named(&["replace", "edit"])
        || name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "sed");
    if writes || edits {
        return match skill_target(uri) {
            Some(target) => ("add_skill", add_skill_example(&target, !writes)),
            None if writes => ("write", format!("write(uri={at}, content=\"...\")")),
            None => (
                "edit",
                format!("edit(uri={at}, old_string=\"...\", new_string=\"...\")"),
            ),
        };
    }
    if named(&["grep"]) {
        let pattern = text_arg(args, &["Query", "Pattern", "query", "pattern"])
            .unwrap_or_else(|| "...".to_string());
        // The server's grep takes a list of patterns.
        return (
            "grep",
            format!("grep(uri={at}, pattern=[{}])", quote(&pattern)),
        );
    }
    if named(&["search"]) {
        let query = text_arg(args, &["Query", "query"]).unwrap_or_else(|| "...".to_string());
        return (
            "search",
            format!("search(query={}, target_uri={at})", quote(&query)),
        );
    }
    if named(&["find", "glob"]) {
        let pattern = text_arg(args, &["Pattern", "pattern"])
            .map_or_else(|| "**/*".to_string(), |pattern| recursive(&pattern));
        return (
            "glob",
            format!("glob(pattern={}, uri={at})", quote(&pattern)),
        );
    }
    if named(&["list"]) {
        return ("list", format!("list(uri={at})"));
    }
    ("read", format!("read(uri={at})"))
}

/// A text argument copied into the example, clipped so a long value cannot bloat the reason.
fn text_arg(args: &Value, keys: &[&str]) -> Option<String> {
    const MAX_CHARS: usize = 120;
    keys.iter().find_map(|key| {
        let text = args.get(*key)?.as_str()?.trim();
        if text.is_empty() {
            return None;
        }
        Some(match text.char_indices().nth(MAX_CHARS) {
            Some((cut, _)) => format!("{}…", &text[..cut]),
            None => text.to_string(),
        })
    })
}

/// `find_by_name` matches its pattern at any depth below the search directory.
fn recursive(pattern: &str) -> String {
    if pattern.contains('/') || pattern.starts_with("**") {
        pattern.to_string()
    } else {
        format!("**/{pattern}")
    }
}

/// JSON quoting keeps the example well-formed when a value holds quotes or newlines.
fn quote(text: &str) -> String {
    Value::from(text).to_string()
}

/// A write or edit aimed at a skill. The user's skills (`viking://~/skills`,
/// `viking://user/<id>/skills`) are read-only to `write` and `edit`, and a plain write under
/// the account-wide `viking://agent/skills` skips installation, so both take `add_skill`.
struct SkillTarget {
    /// The skills root, a skill directory or its `SKILL.md`, as opposed to a helper file.
    whole_skill: bool,
    /// Under `viking://agent/skills`, shared with the whole account.
    shared: bool,
}

fn skill_target(uri: &str) -> Option<SkillTarget> {
    let path = uri.get(SCHEME.len()..)?.to_ascii_lowercase();
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let (below, shared) = match parts.as_slice() {
        ["agent", "skills", below @ ..] => (below, true),
        ["~", "skills", below @ ..] | ["user", _, "skills", below @ ..] => (below, false),
        _ => return None,
    };
    let whole_skill = match below {
        [] | [_] => true,
        [_, file] => *file == "skill.md",
        _ => false,
    };
    Some(SkillTarget {
        whole_skill,
        shared,
    })
}

/// `add_skill` replaces `SKILL.md` and adds the files it is given while keeping the rest, so
/// a helper file goes back in with its skill folder.
fn add_skill_example(target: &SkillTarget, edited: bool) -> String {
    let shared = if target.shared {
        ", target_uri=\"viking://agent/skills\""
    } else {
        ""
    };
    if target.whole_skill {
        let edited = if edited { "edited " } else { "" };
        format!("add_skill(data=\"<the full {edited}SKILL.md text>\"{shared})")
    } else {
        format!(
            "add_skill(path=\"<local skill folder with the changed file, or its .zip>\"{shared})"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(raw: &str) -> String {
        let output = serde_json::to_value(run_sync(raw)).expect("decisions serialize");
        assert_eq!(output["decision"], "deny", "{raw}");
        output["reason"]
            .as_str()
            .expect("a deny carries a reason")
            .to_string()
    }

    fn example(raw: &str) -> String {
        let reason = reason(raw);
        let (_, example) = reason
            .rsplit_once("\nExample: ")
            .expect("the reason ends with an example");
        example.to_string()
    }

    #[test]
    fn denies_viking_uris_in_the_upstream_words() {
        assert_eq!(
            reason(
                r#"{"toolCall":{"id":"1","name":"view_file","args":{"AbsolutePath":"viking://~/memories/foo.md"}}}"#
            ),
            "viking:// URIs are OpenViking virtual paths, not local filesystem paths.\n\
             Use the OpenViking MCP read tool instead.\n\
             Example: read(uri=\"viking://~/memories/foo.md\")"
        );
    }

    #[test]
    fn hints_name_the_matching_tool_with_the_server_parameters() {
        for (raw, expected) in [
            (
                r#"{"toolName":"read_file","toolInput":{"Path":"viking://resources/a.md"}}"#,
                r#"read(uri="viking://resources/a.md")"#,
            ),
            (
                r#"{"toolName":"write_file","toolInput":{"Path":"viking://~/notes/todo.md","Content":"x"}}"#,
                r#"write(uri="viking://~/notes/todo.md", content="...")"#,
            ),
            (
                r#"{"toolName":"edit_file","toolInput":{"Path":"viking://~/notes/todo.md","Target":"a","Replacement":"b"}}"#,
                r#"edit(uri="viking://~/notes/todo.md", old_string="...", new_string="...")"#,
            ),
            (
                r#"{"toolCall":{"id":"2","name":"multi_replace_file_content","args":{"TargetFile":"viking://resources/a.md"}}}"#,
                r#"edit(uri="viking://resources/a.md", old_string="...", new_string="...")"#,
            ),
            (
                r#"{"toolName":"sed_file","toolInput":{"Path":"viking://resources/a.md"}}"#,
                r#"edit(uri="viking://resources/a.md", old_string="...", new_string="...")"#,
            ),
            (
                r#"{"toolName":"list_dir","toolInput":{"DirectoryPath":"VIKING://~/memories"}}"#,
                r#"list(uri="VIKING://~/memories")"#,
            ),
            (
                r#"{"toolName":"grep_search","toolInput":{"SearchPath":"viking://resources","Query":"say \"hi\""}}"#,
                r#"grep(uri="viking://resources", pattern=["say \"hi\""])"#,
            ),
            (
                r#"{"toolName":"codebase_search","toolInput":{"Query":"auth flow","TargetDirectories":["/tmp","viking://resources/docs"]}}"#,
                r#"search(query="auth flow", target_uri="viking://resources/docs")"#,
            ),
            (
                r#"{"toolName":"find_by_name","toolInput":{"SearchDirectory":"viking://~/memories","Pattern":"*.md"}}"#,
                r#"glob(pattern="**/*.md", uri="viking://~/memories")"#,
            ),
            (
                r#"{"toolName":"find_by_name","toolInput":{"SearchDirectory":"viking://resources"}}"#,
                r#"glob(pattern="**/*", uri="viking://resources")"#,
            ),
        ] {
            assert_eq!(example(raw), expected, "{raw}");
        }

        let long = format!(
            r#"{{"toolName":"grep_search","toolInput":{{"SearchPath":"viking://resources","Query":"{}"}}}}"#,
            "a".repeat(500)
        );
        let clipped = example(&long);
        assert!(
            clipped.contains(&format!("{}…", "a".repeat(120))),
            "{clipped}"
        );
        assert!(clipped.len() < 200, "{clipped}");
    }

    #[test]
    fn skill_writes_and_edits_point_to_add_skill() {
        for (raw, expected) in [
            (
                r#"{"toolName":"write_to_file","toolInput":{"TargetFile":"viking://agent/skills/deploy/SKILL.md","CodeContent":"x"}}"#,
                r#"add_skill(data="<the full SKILL.md text>", target_uri="viking://agent/skills")"#,
            ),
            (
                r#"{"toolName":"edit_file","toolInput":{"Path":"viking://~/skills/deploy/SKILL.md","Target":"a","Replacement":"b"}}"#,
                r#"add_skill(data="<the full edited SKILL.md text>")"#,
            ),
            (
                r#"{"toolName":"write_file","toolInput":{"Path":"viking://~/skills/deploy","Content":"x"}}"#,
                r#"add_skill(data="<the full SKILL.md text>")"#,
            ),
            (
                r#"{"toolName":"replace_file_content","toolInput":{"TargetFile":"viking://user/alice/skills/deploy/scripts/run.sh"}}"#,
                r#"add_skill(path="<local skill folder with the changed file, or its .zip>")"#,
            ),
            (
                r#"{"toolName":"write_file","toolInput":{"Path":"viking://resources/skills/notes.md","Content":"x"}}"#,
                r#"write(uri="viking://resources/skills/notes.md", content="...")"#,
            ),
            (
                r#"{"toolName":"write_file","toolInput":{"Path":"viking://~/skillsets/notes.md","Content":"x"}}"#,
                r#"write(uri="viking://~/skillsets/notes.md", content="...")"#,
            ),
            (
                r#"{"toolName":"view_file","toolInput":{"AbsolutePath":"viking://~/skills/deploy/SKILL.md"}}"#,
                r#"read(uri="viking://~/skills/deploy/SKILL.md")"#,
            ),
        ] {
            assert_eq!(example(raw), expected, "{raw}");
        }
    }

    #[test]
    fn defers_everything_else_to_the_user_policy() {
        for raw in [
            r#"{"toolCall":{"id":"2","name":"view_file","args":{"Path":"/tmp/local.md"}}}"#,
            r#"{"toolCall":{"id":"2","name":"read_file","args":{"Path":"/Users/dev/.ssh/config"}}}"#,
            r#"{"toolCall":{"id":"3","name":"write_to_file","args":{"TargetFile":"/tmp/out.md","CodeContent":"ok"}}}"#,
            r#"{"toolCall":{"id":"6","name":"write_file","args":{"Path":"/tmp/out.md","Content":"ok"}}}"#,
            r#"{"toolName":"write_file","toolInput":{"Path":"/tmp/out.md","Content":"viking://~/skills"}}"#,
            r#"{"toolName":"grep_search","toolInput":{"SearchPath":"/tmp","Query":"viking://resources"}}"#,
            r#"{"toolName":"read_file","toolInput":{"Path":"{{ov_privacy:me:viking://~/privacy/x#/values/token}}"}}"#,
            r#"{"toolName":"read_resource","toolInput":{"ServerName":"openviking","Uri":"viking://~/memories"}}"#,
            "not json",
        ] {
            assert_eq!(
                run_sync(raw),
                PreToolOutput::ask(),
                "local or unparseable calls must keep the user's permission flow: {raw}"
            );
        }
    }

    /// agy runs the guard only for tools the `hooks.json` matcher names, and its `ask` is
    /// neutral only for tools with a file permission resource.
    #[test]
    fn hooks_json_sends_file_tools_only() {
        let hooks: Value =
            serde_json::from_str(include_str!("../../hooks.json")).expect("hooks.json parses");
        let matcher = hooks["openviking"]["PreToolUse"][0]["matcher"]
            .as_str()
            .expect("the guard has a matcher");
        // agy compiles it with Go's RE2; check it both as a full match and as a search.
        let anchored = regex::Regex::new(&format!("^(?:{matcher})$")).expect("matcher compiles");
        let search = regex::Regex::new(matcher).expect("matcher compiles");
        for re in [&anchored, &search] {
            for tool in [
                "read_file",
                "write_file",
                "edit_file",
                "view_file",
                "write_to_file",
                "replace_file_content",
                "multi_replace_file_content",
                "view_file_outline",
                "view_code_item",
                "list_dir",
                "grep_search",
                "find_by_name",
                "codebase_search",
            ] {
                assert!(re.is_match(tool), "{tool} takes a local path: {re}");
            }
            // Since agy 1.5.27 `ask` makes these prompt, or fail in `-p` runs.
            for tool in [
                "search_web",
                "read_url_content",
                "view_content_chunk",
                "read_terminal",
                "run_command",
                "call_mcp_tool",
                "update_steps",
                "ask_question",
                "finish",
                "send_message",
                "invoke_subagent",
            ] {
                assert!(!re.is_match(tool), "{tool} takes no local path: {re}");
            }
        }
    }
}
