//! Built-in secret redaction for what the plugin sends on its own: captured messages (text,
//! tool inputs and tool outputs), recall queries, and the offline queue that holds them.
//!
//! A rule finds a credential by its context (a password flag, an `Authorization` header, a
//! `user:pass@host` URL, a `*_PASSWORD=` assignment, "password is …", a terminal prompt that
//! asked for one) or by a vendor format (`ghp_…`, `sk-…`, `AKIA…`, JWTs, private-key blocks),
//! and replaces only the secret, so `--password=[REDACTED]` keeps saying what was there. A
//! value a rule found is then removed wherever else it appears in the same batch: the password
//! a user typed into the conversation is also gone from the terminal input that used it.
//!
//! Code and ordinary output stay as they are: identifiers, type annotations
//! (`password: String`), placeholders (`$DB_PASSWORD`, `<password>`, `***`), hashes, UUIDs,
//! numbers, ports (`ssh -p 22`) and file paths are not credentials. The configured `OpenViking`
//! key and any credential in `OPENVIKING_EXTRA_HEADERS` are removed by exact match.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{LazyLock, OnceLock};

use aho_corasick::AhoCorasick;
use regex::{Captures, Match, Regex};
use serde_json::{Map, Value};

use crate::config::ResolvedConfig;
use crate::wire::OvMessagePart;

/// What replaces a secret found in context; the context names what it was.
pub const REDACTED: &str = "[REDACTED]";

/// Shortest value removed everywhere in a batch once a rule has found it. Shorter ones are
/// removed only where the rule saw them, since `admin` or `1234` also appear as ordinary text.
const MIN_PROPAGATED_CHARS: usize = 6;

/// Shortest configured credential matched verbatim.
const MIN_KNOWN_CHARS: usize = 8;

/// More than any marker has.
const MAX_MARKER_BYTES: usize = 40;

/// How a captured value is judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    /// A vendor token format: the format itself is the evidence.
    Format,
    /// A value in a credential slot (a password flag, a header, a URL, a secret-named variable).
    Slot,
    /// A value someone states (`password = …`, "password is …"): a bare value must look like a
    /// credential rather than a word or code.
    Statement,
    /// "密码是 …": like `Statement`, but an explicit 是/为/： makes any ASCII value count.
    CjkStatement,
}

/// Extra test on the whole match, e.g. that a variable's name is secret.
type Gate = fn(&Captures<'_>) -> bool;

struct Rule {
    kind: &'static str,
    check: Check,
    re: Regex,
    gate: Option<Gate>,
}

/// A value that a rule found by its context.
struct Found {
    value: String,
    kind: &'static str,
}

/// A value followed by its quoting; every slot rule ends with one.
const VALUE: &str = r#"(?:"(?P<dq>[^"\n]*)"|'(?P<sq>[^'\n]*)'|(?P<bare>[^\s"'`]+))"#;

static RULES: LazyLock<Vec<Rule>> = LazyLock::new(build_rules);

#[allow(clippy::too_many_lines)]
fn build_rules() -> Vec<Rule> {
    let v = VALUE;
    let specs: Vec<(&'static str, Check, String, Option<Gate>)> = vec![
        // ── Vendor formats ─────────────────────────────────────────────────────────
        (
            "github-token",
            Check::Format,
            r"(?-u:\b)(?P<s>gh[pousr]_[A-Za-z0-9]{36,255}|github_pat_[A-Za-z0-9_]{60,255})".into(),
            None,
        ),
        ("gitlab-token", Check::Format, r"(?-u:\b)(?P<s>glpat-[A-Za-z0-9_-]{20,})".into(), None),
        ("slack-token", Check::Format, r"(?-u:\b)(?P<s>xox[abposr]-[A-Za-z0-9-]{10,})".into(), None),
        (
            "api-key",
            Check::Format,
            r"(?-u:\b)(?P<s>sk-(?:ant-|proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,})".into(),
            Some(sk_key_shape),
        ),
        (
            "aws-access-key",
            Check::Format,
            r"(?-u:\b)(?P<s>(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16})(?-u:\b)".into(),
            None,
        ),
        ("google-api-key", Check::Format, r"(?-u:\b)(?P<s>AIza[0-9A-Za-z_-]{35})".into(), None),
        (
            "stripe-key",
            Check::Format,
            r"(?-u:\b)(?P<s>(?:sk|rk)_(?:live|test)_[0-9A-Za-z]{16,})".into(),
            None,
        ),
        ("npm-token", Check::Format, r"(?-u:\b)(?P<s>npm_[A-Za-z0-9]{36})(?-u:\b)".into(), None),
        ("pypi-token", Check::Format, r"(?-u:\b)(?P<s>pypi-[A-Za-z0-9_-]{50,})".into(), None),
        (
            "huggingface-token",
            Check::Format,
            r"(?-u:\b)(?P<s>hf_[A-Za-z0-9]{30,})(?-u:\b)".into(),
            None,
        ),
        (
            "jwt",
            Check::Format,
            r"(?-u:\b)(?P<s>eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,})".into(),
            None,
        ),
        (
            "telegram-bot-token",
            Check::Format,
            r"(?-u:\b)(?P<s>\d{8,10}:AA[A-Za-z0-9_-]{33})".into(),
            None,
        ),
        // ── Headers ────────────────────────────────────────────────────────────────
        (
            "token",
            Check::Slot,
            r#"(?i)(?-u:\b)(?:proxy-)?authorization["']?\s*[:=]\s*["']?(?:bearer|basic|token|digest|negotiate|apikey|api-key|sso-key)\s+(?P<s>[A-Za-z0-9._~+/=:-]{8,})"#.into(),
            None,
        ),
        (
            "token",
            Check::Slot,
            r#"(?i)(?-u:\b)(?:proxy-)?authorization["']?\s*[:=]\s*["']?(?P<s>[A-Za-z0-9._~+/=-]{20,})"#.into(),
            None,
        ),
        (
            "token",
            Check::Slot,
            r"(?i)(?-u:\b)bearer\s+(?P<s>[A-Za-z0-9._~+/-]{16,}=*)".into(),
            Some(bearer_shape),
        ),
        (
            "api-key",
            Check::Slot,
            r#"(?i)["']?(?-u:\b)(?:x-api-key|api-key|x-auth-token|x-access-token|x-openviking-api-key|x-goog-api-key|private-token|x-gitlab-token|x-github-token|x-vault-token|x-amz-security-token|x-functions-key|ocp-apim-subscription-key)["']?\s*[:=]\s*["']?(?P<s>[^\s"',;}]{8,})"#.into(),
            None,
        ),
        // ── Connection strings ─────────────────────────────────────────────────────
        (
            "password",
            Check::Slot,
            r#"(?i)(?-u:\b)[a-z][a-z0-9+.-]{1,30}://[^\s:/@?#"'<>]*:(?P<s>[^\s/@?#"'<>]+)@"#.into(),
            None,
        ),
        (
            "password",
            Check::Slot,
            r#"(?:^|[\s"'=(,])[A-Za-z0-9._%+-]{1,64}:(?P<s>[^\s:@/"'<>]{3,128})@(?:(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,63}|localhost|\d{1,3}(?:\.\d{1,3}){3})(?-u:\b)"#.into(),
            Some(not_code_secret),
        ),
        // ── Command lines ──────────────────────────────────────────────────────────
        (
            "password",
            Check::Slot,
            format!(
                r#"(?i)(?:^|[\s"'(])--?(?:password|passwd|pass|db-password|admin-password|root-password|new-password|old-password|http-password|ftp-password|proxy-password|token|api-key|apikey|api-token|access-token|auth-token|refresh-token|bot-token|client-secret|secret-key|access-key|secret-access-key|passphrase|key-password|keystore-password|storepass|keypass|srcstorepass|deststorepass)(?:=|\s+){v}"#
            ),
            Some(flag_value),
        ),
        (
            "password",
            Check::Slot,
            r#"(?-u:\b)(?:mysql|mysqldump|mysqladmin|mysqlimport|mysqlshow|mysqlcheck|mariadb|mariadb-dump|mycli)\b[^\n|;&]*?\s-p(?:"(?P<dq>[^"\n]*)"|'(?P<sq>[^'\n]*)'|(?P<bare>[^\s"'`]+))"#.into(),
            None,
        ),
        ("password", Check::Slot, format!(r"(?-u:\b)sshpass\s+(?:-v\s+)?-p\s*{v}"), None),
        ("password", Check::Slot, format!(r"(?-u:\b)redis-cli\b[^\n|;&]*?\s-a\s+{v}"), None),
        (
            "password",
            Check::Slot,
            r#"(?-u:\b)curl\b[^\n|;&]*?\s(?:-u|--user|--proxy-user|-U)\s*["']?[^\s:"']*:(?P<s>[^\s"']+)"#.into(),
            None,
        ),
        ("password", Check::Slot, format!(r"(?-u:\b)docker\s+login\b[^\n|;&]*?\s-p\s+{v}"), None),
        (
            "password",
            Check::Slot,
            r#"\s-(?:passin|passout|pass|k)\s+pass:(?P<s>[^\s"']+)"#.into(),
            None,
        ),
        (
            "password",
            Check::Slot,
            r#"(?-u:\b)(?:echo|printf)\s+(?:-[neE]+\s+)?(?:"(?P<dq>[^"\n]*)"|'(?P<sq>[^'\n]*)'|(?P<bare>[^\s|"'`;&]+))\s*\|\s*(?:sudo\b[^\n|;&]*\s-S\b|passwd\b|chpasswd\b|su\b|sshpass\b)"#.into(),
            None,
        ),
        (
            "password",
            Check::Slot,
            format!(r"(?-u:\b)(?:sudo\b[^\n|;&]*\s-S\b|passwd\b|chpasswd\b)[^\n|;&]*<<<\s*{v}"),
            None,
        ),
        (
            "password",
            Check::Slot,
            r#"(?i)expect\s+[^\n;]*(?:assword|passphrase|密码)[^\n;]*[;\n][ \t]*send\s+(?:--\s+)?(?:"(?P<dq>[^"\n]*)"|'(?P<sq>[^'\n]*)'|\{(?P<bq>[^}\n]*)\})"#.into(),
            None,
        ),
        (
            "password",
            Check::Slot,
            r#"(?i)\.expect\s*\(\s*[^)\n]*(?:assword|passphrase|密码)[^)\n]*\)[ \t]*[;\n]?\s*[\w.]*\.?send(?:line)?\s*\(\s*(?:"(?P<dq>[^"\n]*)"|'(?P<sq>[^'\n]*)')"#.into(),
            None,
        ),
        // ── Variables and settings ─────────────────────────────────────────────────
        (
            "secret",
            Check::Slot,
            format!(
                r#"(?m)(?:^|[\s;&|(`'"]|\$env:)(?:export\s+|ENV\s+|set\s+|setx\s+)?(?P<name>[A-Z][A-Z0-9_]{{1,80}})["']?(?:\s*=\s*|\s*:[ \t]*){v}"#
            ),
            Some(secret_env_name),
        ),
        (
            "secret",
            Check::Statement,
            format!(
                r#"(?i)(?:^|[^A-Za-z0-9_])["']?(?P<key>[A-Za-z0-9_.-]{{0,40}}?(?:password|passwd|passphrase|secret|token|api[_-]?key|apikey|access[_-]?key|private[_-]?key|client[_-]?secret|auth[_-]?token|credentials?))["']?\s*(?:=|:)[ \t]*{v}"#
            ),
            Some(secret_setting_key),
        ),
        // ── Statements ─────────────────────────────────────────────────────────────
        (
            "password",
            Check::Statement,
            format!(
                r"(?i)(?-u:\b)(?:password|passwd|passphrase|passcode|pass\s?word)(?:\s+for\s+[\w@.:-]+)?\s+(?:is|was)\s+{v}"
            ),
            None,
        ),
        (
            "password",
            Check::CjkStatement,
            r#"(?:密码|口令|密钥|秘钥|令牌)(?P<sep>\s*(?:是|为|：|:|=)\s*|\s+)(?:"(?P<dq>[^"\n]*)"|'(?P<sq>[^'\n]*)'|“(?P<cq>[^”\n]*)”|「(?P<jq>[^」\n]*)」|`(?P<bq>[^`\n]*)`|(?P<bare>[!-~]+))"#.into(),
            None,
        ),
    ];
    specs
        .into_iter()
        .filter_map(|(kind, check, pattern, gate)| {
            Regex::new(&pattern).ok().map(|re| Rule {
                kind,
                check,
                re,
                gate,
            })
        })
        .collect()
}

/// Removes credentials from text and JSON values. Built once per batch (or per recall query)
/// from the configuration, then taught the secrets the batch itself reveals.
#[derive(Debug, Clone)]
pub struct Redactor {
    enabled: bool,
    /// The values to remove wherever they appear, and the kind of each.
    known: BTreeMap<String, &'static str>,
    /// Finds the `known` values. Built when first needed, because a batch has many texts.
    finder: OnceLock<Finder>,
}

impl Redactor {
    /// A redactor for `cfg`: on unless `redactSecrets` is off, and already holding the
    /// configured `OpenViking` key and the credentials in `OPENVIKING_EXTRA_HEADERS`.
    #[must_use]
    pub fn new(cfg: &ResolvedConfig) -> Self {
        let mut redactor = Self::with_rules(cfg.redact_secrets);
        redactor.add_known(cfg.api_key.trim(), "openviking-api-key", MIN_KNOWN_CHARS);
        for (name, value) in &cfg.extra_headers {
            let name = name.to_ascii_lowercase();
            if ["auth", "token", "key", "secret", "cookie", "session"]
                .iter()
                .any(|word| name.contains(word))
            {
                let value = value.trim();
                redactor.add_known(value, "header", MIN_KNOWN_CHARS);
                if let Some((_, credential)) = value.split_once(char::is_whitespace) {
                    redactor.add_known(credential.trim(), "header", MIN_KNOWN_CHARS);
                }
            }
        }
        redactor
    }

    /// Whether redaction is on.
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// A redactor that leaves everything as it is.
    #[cfg(test)]
    #[must_use]
    pub fn off() -> Self {
        Self::with_rules(false)
    }

    /// A redactor with the rules only, no configured credentials.
    #[cfg(test)]
    #[must_use]
    pub fn rules_only() -> Self {
        Self::with_rules(true)
    }

    fn with_rules(enabled: bool) -> Self {
        Self {
            enabled,
            known: BTreeMap::new(),
            finder: OnceLock::new(),
        }
    }

    fn add_known(&mut self, value: &str, kind: &'static str, min_chars: usize) {
        if value.chars().count() >= min_chars
            && !is_placeholder(value)
            && !self.known.contains_key(value)
        {
            self.known.insert(value.to_string(), kind);
            self.finder.take();
        }
    }

    /// Records the secrets the rules find in `text`, so they vanish everywhere in the batch.
    pub fn learn(&mut self, text: &str) {
        if !self.enabled || text.is_empty() {
            return;
        }
        let mut found = Vec::new();
        let _ = apply_rules(text, &mut found, None);
        for secret in found {
            self.learn_secret(&secret.value, secret.kind);
        }
    }

    /// Records the secrets in a JSON value: rule matches in its strings, and the whole string
    /// under a secret-named key.
    pub fn learn_value(&mut self, value: &Value) {
        if !self.enabled {
            return;
        }
        match value {
            Value::String(s) => self.learn(s),
            Value::Array(items) => items.iter().for_each(|item| self.learn_value(item)),
            Value::Object(map) => {
                for (key, item) in map {
                    match item {
                        Value::String(s) if is_secret_key(key) => {
                            self.learn_secret(s, kind_for_name(key));
                        }
                        _ => self.learn_value(item),
                    }
                }
            }
            _ => {}
        }
    }

    /// Records one secret found outside the rules, such as what was typed at a password
    /// prompt. Short or word-like values are not spread across the batch.
    pub fn learn_secret(&mut self, value: &str, kind: &'static str) {
        let value = value.trim_matches(|c: char| c.is_whitespace());
        if propagates(value) {
            self.add_known(value, kind, MIN_PROPAGATED_CHARS);
        }
    }

    /// `text` without the credentials the rules and the learned values find.
    #[must_use]
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.redact_with(text, None)
    }

    /// The same result as `redact`, and how many values of each kind it replaced, most frequent
    /// first: one for each marker the result has and `text` had not.
    #[must_use]
    pub fn redact_counted<'a>(&self, text: &'a str) -> (Cow<'a, str>, Vec<(&'static str, usize)>) {
        let mut tally = Tally::default();
        let out = self.redact_with(text, Some(&mut tally));
        (out, tally.counts())
    }

    fn redact_with<'a>(&self, text: &'a str, mut tally: Option<&mut Tally>) -> Cow<'a, str> {
        if !self.enabled || text.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut found = Vec::new();
        let out = apply_rules(text, &mut found, tally.as_deref_mut());
        // A secret the rules found in this text is also removed where it appears bare.
        found.retain(|secret| propagates(&secret.value) && !self.known.contains_key(&secret.value));
        if found.is_empty() {
            let finder = self.finder.get_or_init(|| Finder::new(&self.known));
            return finder.remove_from(out, tally);
        }
        let mut values = self.known.clone();
        for secret in found {
            values.entry(secret.value).or_insert(secret.kind);
        }
        Finder::new(&values).remove_from(out, tally)
    }

    /// A copy of `value` without credentials: the whole string under a secret-named key,
    /// and rule matches in every other string.
    #[must_use]
    pub fn redact_value(&self, value: &Value) -> Value {
        if !self.enabled {
            return value.clone();
        }
        match value {
            Value::String(s) => Value::String(self.redact(s).into_owned()),
            Value::Array(items) => {
                Value::Array(items.iter().map(|v| self.redact_value(v)).collect())
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, item)| {
                        let item = match item {
                            Value::String(s) if is_secret_key(key) && !is_placeholder(s) => {
                                Value::String(REDACTED.to_string())
                            }
                            other => self.redact_value(other),
                        };
                        (key.clone(), item)
                    })
                    .collect::<Map<String, Value>>(),
            ),
            other => other.clone(),
        }
    }

    /// Records the secrets in a tool call and its output, also what it typed at a password prompt.
    /// `prompt_open` says whether the output before it ends with one, and then whether its own
    /// does. Returns whether the call typed a password.
    pub fn learn_tool(
        &mut self,
        name: &str,
        input: Option<&Value>,
        output: &str,
        prompt_open: &mut bool,
    ) -> bool {
        let typed = input
            .and_then(|input| typed_input(name, input))
            .filter(|_| *prompt_open);
        if let Some(typed) = typed {
            self.learn_secret(typed, "password");
        }
        if let Some(input) = input {
            self.learn_value(input);
        }
        self.learn(output);
        *prompt_open = ends_with_password_prompt(output);
        typed.is_some()
    }

    /// Records the secrets in captured message parts. `prompt_open` is that of `learn_tool`.
    pub fn learn_parts(&mut self, parts: &[OvMessagePart], prompt_open: &mut bool) {
        if !self.enabled {
            return;
        }
        for part in parts {
            match part {
                OvMessagePart::Text { text } => self.learn(text),
                OvMessagePart::Tool {
                    tool_name,
                    tool_input,
                    tool_output,
                    ..
                } => {
                    let output = tool_output.as_deref().unwrap_or_default();
                    self.learn_tool(tool_name, tool_input.as_ref(), output, prompt_open);
                }
            }
        }
    }

    /// Redacts captured message parts in place, as queued by an older build or with redaction
    /// off. `prompt_open` is that of `learn_parts`.
    pub fn redact_parts(&self, parts: &mut [OvMessagePart], prompt_open: &mut bool) {
        if !self.enabled {
            return;
        }
        for part in parts {
            match part {
                OvMessagePart::Text { text } => {
                    if let Cow::Owned(clean) = self.redact(text) {
                        *text = clean;
                    }
                }
                OvMessagePart::Tool {
                    tool_name,
                    tool_input,
                    tool_output,
                    ..
                } => {
                    if let Some(input) = tool_input.as_mut() {
                        *input = if *prompt_open && typed_input(tool_name, input).is_some() {
                            redact_typed_input(input)
                        } else {
                            self.redact_value(input)
                        };
                    }
                    *prompt_open = tool_output
                        .as_deref()
                        .is_some_and(ends_with_password_prompt);
                    if let Some(output) = tool_output.as_mut() {
                        if let Cow::Owned(clean) = self.redact(output) {
                            *output = clean;
                        }
                    }
                }
            }
        }
    }
}

/// Whether the last lines of a command's output ask for a password, so the next input typed
/// into it is one (`Password:`, `[sudo] password for jam:`, `root@host's password:`,
/// `Enter passphrase for key …:`, `请输入密码：`).
#[must_use]
pub fn ends_with_password_prompt(output: &str) -> bool {
    static PROMPT: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:password|passphrase|pass phrase|passcode|密码|口令|\bpin\b)[^\n]{0,80}[:：]\s*$",
        )
        .ok()
    });
    let Some(prompt) = PROMPT.as_ref() else {
        return false;
    };
    output
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(2)
        .any(|line| prompt.is_match(line.trim_end()))
}

/// The text a terminal-input tool call typed into a running command: agy's
/// `manage_task(Action="send_input", Input=…)`, or a `send_input`-style tool.
#[must_use]
pub fn typed_input<'a>(tool_name: &str, input: &'a Value) -> Option<&'a str> {
    let field = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| input.get(*name).and_then(Value::as_str))
    };
    match tool_name {
        "manage_task" => {
            let action = input.get("Action").and_then(Value::as_str)?;
            (action.trim_matches('"') == "send_input")
                .then(|| field(&["Input", "input"]))
                .flatten()
        }
        "send_input" | "send_command_input" | "write_stdin" | "terminal_input" => {
            field(&["Input", "input", "Text", "text", "Chars", "chars"])
        }
        _ => None,
    }
}

/// The JSON for a terminal-input call with what it typed replaced.
#[must_use]
pub fn redact_typed_input(input: &Value) -> Value {
    let mut out = input.clone();
    if let Some(map) = out.as_object_mut() {
        for key in ["Input", "input", "Text", "text", "Chars", "chars"] {
            if let Some(slot) = map.get_mut(key) {
                if slot.is_string() {
                    *slot = Value::String(REDACTED.to_string());
                }
            }
        }
    }
    out
}

/// Counts the values a redaction replaces, by following their markers from pass to pass. A later
/// pass can replace a value that holds an earlier marker, as in `token: "Bearer [REDACTED:jwt]"`,
/// so only the markers still there at the end count.
#[derive(Default)]
struct Tally {
    /// Where each marker starts in the text of the last pass, and the kind of value it replaced.
    marks: Vec<(usize, &'static str)>,
    /// What the current pass replaces, in text order: the range, the marker's length, the kind.
    edits: Vec<(Range<usize>, usize, &'static str)>,
}

impl Tally {
    fn replaced(&mut self, range: Range<usize>, marker: &str, kind: &'static str) {
        self.edits.push((range, marker.len(), kind));
    }

    /// Drops the marks inside the ranges the pass replaced and moves the others with the text.
    fn end_pass(&mut self) {
        let mut earlier = std::mem::take(&mut self.marks).into_iter().peekable();
        // How many bytes the pass took out and put in ahead of the current position.
        let (mut taken, mut put) = (0, 0);
        for (range, marker, kind) in self.edits.drain(..) {
            while let Some((start, kind)) = earlier.next_if(|(start, _)| *start < range.end) {
                if start < range.start {
                    self.marks.push((start + put - taken, kind));
                }
            }
            self.marks.push((range.start + put - taken, kind));
            taken += range.len();
            put += marker;
        }
        self.marks
            .extend(earlier.map(|(start, kind)| (start + put - taken, kind)));
    }

    /// How many markers of each kind are left, most frequent first, then by name.
    fn counts(&self) -> Vec<(&'static str, usize)> {
        let mut by_kind = BTreeMap::new();
        for (_, kind) in &self.marks {
            *by_kind.entry(*kind).or_insert(0) += 1;
        }
        let mut counts: Vec<_> = by_kind.into_iter().collect();
        counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        counts
    }
}

fn apply_rules<'a>(
    text: &'a str,
    found: &mut Vec<Found>,
    mut tally: Option<&mut Tally>,
) -> Cow<'a, str> {
    let mut out = redact_private_keys(text, tally.as_deref_mut());
    for rule in RULES.iter() {
        if let Some(next) = replace_rule(rule, &out, found, tally.as_deref_mut()) {
            out = Cow::Owned(next);
        }
    }
    out
}

/// `text` with the secrets `rule` accepts replaced, or `None` when it accepted none.
fn replace_rule(
    rule: &Rule,
    text: &str,
    found: &mut Vec<Found>,
    mut tally: Option<&mut Tally>,
) -> Option<String> {
    if !rule.re.is_match(text) {
        return None;
    }
    let mut changed = false;
    let replaced = rule.re.replace_all(text, |caps: &Captures<'_>| {
        let Some(whole) = caps.get(0) else {
            return String::new();
        };
        if rule.gate.is_some_and(|gate| !gate(caps)) {
            return whole.as_str().to_string();
        }
        let Some((secret, quoted)) = secret_of(caps) else {
            return whole.as_str().to_string();
        };
        let span = if quoted {
            secret.range()
        } else {
            trimmed_span(&secret)
        };
        let Some(span) = outside_markers(text, span) else {
            return whole.as_str().to_string();
        };
        let value = &text[span.clone()];
        if !accepts(rule.check, value, quoted, caps) {
            return whole.as_str().to_string();
        }
        changed = true;
        if rule.check != Check::Format {
            found.push(Found {
                value: value.to_string(),
                kind: kind_of(rule, caps),
            });
        }
        let label = if rule.check == Check::Format {
            format!("[REDACTED:{}]", rule.kind)
        } else {
            REDACTED.to_string()
        };
        if let Some(tally) = tally.as_deref_mut() {
            tally.replaced(span.clone(), &label, kind_of(rule, caps));
        }
        let rel_start = span.start - whole.start();
        let rel_end = span.end - whole.start();
        let w = whole.as_str();
        format!("{}{label}{}", &w[..rel_start], &w[rel_end..])
    });
    if let Some(tally) = tally {
        tally.end_pass();
    }
    changed.then(|| replaced.into_owned())
}

/// What a variable or setting rule found, by the name it was found under.
fn kind_of(rule: &Rule, caps: &Captures<'_>) -> &'static str {
    match caps.name("name").or_else(|| caps.name("key")) {
        Some(named) if rule.kind == "secret" => kind_for_name(named.as_str()),
        _ => rule.kind,
    }
}

fn kind_for_name(name: &str) -> &'static str {
    let upper = name.to_ascii_uppercase();
    if upper.contains("PASS") || upper.ends_with("PWD") {
        "password"
    } else if upper.contains("TOKEN") || upper.ends_with("AUTH") {
        "token"
    } else if upper.contains("KEY") {
        "api-key"
    } else {
        "secret"
    }
}

/// The secret a rule captured and whether it was quoted.
fn secret_of<'t>(caps: &Captures<'t>) -> Option<(Match<'t>, bool)> {
    if let Some(m) = caps.name("s") {
        return Some((m, false));
    }
    for name in ["dq", "sq", "cq", "jq", "bq"] {
        if let Some(m) = caps.name(name) {
            return Some((m, true));
        }
    }
    caps.name("bare").map(|m| (m, false))
}

/// A bare value without the punctuation that ends the sentence or the expression around it.
fn trimmed_span(m: &Match<'_>) -> Range<usize> {
    let s = m.as_str();
    let trimmed = s.trim_end_matches([',', ';', '.', ')', ']', '}', '>', '，', '。', '；', '）']);
    m.start()..m.start() + trimmed.len()
}

/// The part of `span` that can be a secret when it starts or ends inside the marker of an earlier
/// rule. In `https://[REDACTED:github-token]:hunter2@host` the match begins at the marker's own
/// colon, and the password after the next one. `None` when nothing but the marker is left.
fn outside_markers(text: &str, mut span: Range<usize>) -> Option<Range<usize>> {
    if let Some(marker) = marker_around(text, span.end) {
        span.end = marker.end;
    }
    if let Some(marker) = marker_around(text, span.start) {
        let colon = text.get(marker.end..span.end)?.find(':')?;
        span.start = marker.end + colon + 1;
    }
    Some(span)
}

/// The marker that `at` splits, if there is one.
fn marker_around(text: &str, at: usize) -> Option<Range<usize>> {
    static MARKER: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\[REDACTED(?::[a-z-]+)?\]").ok());
    let from = floor_char_boundary(text, at.saturating_sub(MAX_MARKER_BYTES));
    let to = floor_char_boundary(text, (at + MAX_MARKER_BYTES).min(text.len()));
    MARKER
        .as_ref()?
        .find_iter(&text[from..to])
        .map(|marker| from + marker.start()..from + marker.end())
        .find(|marker| marker.start < at && at < marker.end)
}

fn accepts(check: Check, value: &str, quoted: bool, caps: &Captures<'_>) -> bool {
    if value.is_empty() || is_placeholder(value) {
        return false;
    }
    match check {
        Check::Format => true,
        Check::Slot => quoted || value.chars().count() >= 3,
        Check::Statement => {
            if quoted {
                value.chars().count() >= 3
            } else {
                credential_shape(value) && !is_code_like(value)
            }
        }
        Check::CjkStatement => {
            if quoted {
                return value.chars().count() >= 3;
            }
            let explicit = caps
                .name("sep")
                .is_some_and(|sep| sep.as_str().trim().chars().next().is_some());
            if explicit {
                value.chars().count() >= 4 && !is_code_like(value)
            } else {
                credential_shape(value) && !is_code_like(value)
            }
        }
    }
}

/// A bare value that reads as a credential: at least four characters with a digit or a symbol.
fn credential_shape(value: &str) -> bool {
    value.chars().count() >= 4
        && value
            .chars()
            .any(|c| c.is_ascii_digit() || "!@#$%^&*+=?~/\\|".contains(c))
}

/// What is not a credential: an empty or masked value, a variable or template reference, an
/// angle-bracket placeholder, or a stand-in word.
fn is_placeholder(value: &str) -> bool {
    let t = value.trim();
    if t.is_empty() {
        return true;
    }
    if t.starts_with('$')
        || t.starts_with('%')
        || t.starts_with("{{")
        || t.to_ascii_uppercase().starts_with("[REDACTED")
    {
        return true;
    }
    let wrapped = |open: char, close: char| t.starts_with(open) && t.ends_with(close);
    if wrapped('<', '>') || wrapped('{', '}') || wrapped('[', ']') || wrapped('(', ')') {
        return true;
    }
    if t.chars().all(|c| {
        matches!(
            c,
            '*' | 'x' | 'X' | '.' | '…' | '•' | '●' | '#' | '-' | '_' | '?'
        )
    }) {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("your") || lower.starts_with("<your") || lower.starts_with("my-") {
        return true;
    }
    matches!(
        lower.as_str(),
        "password"
            | "passwd"
            | "pass"
            | "secret"
            | "token"
            | "changeme"
            | "change_me"
            | "change-me"
            | "redacted"
            | "hidden"
            | "masked"
            | "example"
            | "placeholder"
            | "none"
            | "null"
            | "nil"
            | "undefined"
            | "true"
            | "false"
            | "yes"
            | "no"
            | "on"
            | "off"
            | "todo"
            | "tbd"
            | "replace_me"
            | "replaceme"
            | "dummy"
            | "required"
            | "optional"
            | "string"
            | "str"
    )
}

/// A bare value that is code rather than a literal: a call, a generic or path type, a
/// reference, an attribute chain, or a primitive type name.
fn is_code_like(value: &str) -> bool {
    static CHAIN: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*(?:\.[A-Za-z_][A-Za-z0-9_]*)+$").ok());
    static PRIMITIVE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^(?:[iu](?:8|16|32|64|128|size)|f(?:32|64))$").ok());
    let t = value.trim();
    t.contains(['(', ')', '<', '>', '[', ']', '{', '}'])
        || t.contains("::")
        || t.starts_with('&')
        || t.starts_with('*')
        || CHAIN.as_ref().is_some_and(|re| re.is_match(t))
        || PRIMITIVE.as_ref().is_some_and(|re| re.is_match(t))
}

/// Long enough and unusual enough to remove wherever it appears.
fn propagates(value: &str) -> bool {
    let count = value.chars().count();
    count >= MIN_PROPAGATED_CHARS
        && !is_placeholder(value)
        && (count >= 10 || value.chars().any(|c| !c.is_alphabetic()))
}

fn sk_key_shape(caps: &Captures<'_>) -> bool {
    caps.name("s").is_some_and(|m| {
        let body = m.as_str().trim_start_matches("sk-");
        body.chars().any(|c| c.is_ascii_digit()) && body.chars().any(|c| c.is_ascii_alphabetic())
    })
}

fn bearer_shape(caps: &Captures<'_>) -> bool {
    caps.name("s").is_some_and(|m| {
        let token = m.as_str();
        token.chars().any(|c| c.is_ascii_digit()) || token.len() >= 32
    })
}

fn not_code_secret(caps: &Captures<'_>) -> bool {
    caps.name("s").is_some_and(|m| !is_code_like(m.as_str()))
}

/// A CLI flag's value that is not the next flag and, unquoted, not a plain word.
fn flag_value(caps: &Captures<'_>) -> bool {
    if caps.name("dq").is_some() || caps.name("sq").is_some() {
        return true;
    }
    caps.name("bare").is_some_and(|m| {
        let v = m.as_str();
        !v.starts_with('-')
            && !v.starts_with('@')
            && (v.chars().count() >= 8 || v.chars().any(|c| !c.is_alphabetic()))
    })
}

fn secret_env_name(caps: &Captures<'_>) -> bool {
    caps.name("name")
        .is_some_and(|name| is_secret_name(name.as_str()))
}

fn secret_setting_key(caps: &Captures<'_>) -> bool {
    caps.name("key").is_some_and(|key| {
        let lower = key.as_str().to_ascii_lowercase();
        !["max", "min", "num", "count"]
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    })
}

/// An upper-case variable named for a credential: `DB_PASSWORD`, `PGPASSWORD`, `MYSQL_PWD`,
/// `GITHUB_TOKEN`, `AWS_SECRET_ACCESS_KEY`, `REDISCLI_AUTH`. `PWD`, `OLDPWD`, `TOKEN_BUDGET` and
/// `MAX_TOKENS` are not.
#[must_use]
pub fn is_secret_name(name: &str) -> bool {
    let base = name.trim_end_matches(|c: char| c.is_ascii_digit());
    let base = base.strip_suffix('_').unwrap_or(base);
    if ["MAX_", "MIN_", "NUM_"].iter().any(|p| base.starts_with(p))
        || ["_MAX_", "_MIN_", "_NUM_"].iter().any(|p| base.contains(p))
    {
        return false;
    }
    base == "PASS"
        || base == "SECRET"
        || base == "TOKEN"
        || base == "AUTH"
        || [
            "PASSWORD",
            "PASSWD",
            "_PASS",
            "_PWD",
            "SECRET",
            "_TOKEN",
            "API_KEY",
            "APIKEY",
            "ACCESS_KEY",
            "SECRET_KEY",
            "PRIVATE_KEY",
            "SIGNING_KEY",
            "ENCRYPTION_KEY",
            "MASTER_KEY",
            "_AUTH",
            "CREDENTIALS",
            "CREDENTIAL",
        ]
        .iter()
        .any(|suffix| base.ends_with(suffix))
}

/// A JSON key whose string value is a credential as a whole: `password`, `api_key`,
/// `clientSecret`, `DB_PASSWORD`. `password_hash`, `max_tokens` and `token_count` are not.
#[must_use]
pub fn is_secret_key(key: &str) -> bool {
    if key.chars().any(|c| c.is_ascii_lowercase()) {
        let squashed: String = key
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if ["max", "min", "num", "count"]
            .iter()
            .any(|p| squashed.starts_with(p))
        {
            return false;
        }
        [
            "password",
            "passwd",
            "passphrase",
            "secret",
            "token",
            "apikey",
            "accesskey",
            "privatekey",
            "clientsecret",
            "credential",
            "credentials",
        ]
        .iter()
        .any(|suffix| squashed.ends_with(suffix))
    } else {
        is_secret_name(key)
    }
}

/// Removes a set of values from texts.
#[derive(Debug, Clone)]
struct Finder {
    /// `None` when it would not fit in memory, which takes gigabytes of values.
    values: Option<AhoCorasick>,
    /// The kind of each value, in the order of the automaton's patterns.
    kinds: Vec<&'static str>,
}

impl Finder {
    fn new(values: &BTreeMap<String, &'static str>) -> Self {
        Self {
            values: AhoCorasick::new(values.keys()).ok(),
            kinds: values.values().copied().collect(),
        }
    }

    /// `text` without the values. Where some of them overlap, all of them go, under the kind of
    /// the longest, so that no part of one is left. The label in a marker is no value.
    fn remove_from<'a>(&self, text: Cow<'a, str>, mut tally: Option<&mut Tally>) -> Cow<'a, str> {
        if self.kinds.is_empty() {
            return text;
        }
        let Some(values) = &self.values else {
            return Cow::Borrowed(REDACTED);
        };
        // What to replace, in text order, with the length and the kind of the longest value in it.
        let mut ranges: Vec<(Range<usize>, usize, &'static str)> = Vec::new();
        // The matches come in the order of their ends, so none ends before an earlier one.
        for found in values.find_overlapping_iter(text.as_ref()) {
            let mut range = found.range();
            if marker_around(&text, range.start).is_some_and(|marker| range.end <= marker.end) {
                continue;
            }
            let (mut longest, mut kind) = (range.len(), self.kinds[found.pattern().as_usize()]);
            while let Some((earlier, len, its_kind)) =
                ranges.pop_if(|(earlier, ..)| earlier.end > range.start)
            {
                range.start = range.start.min(earlier.start);
                if len > longest {
                    (longest, kind) = (len, its_kind);
                }
            }
            ranges.push((range, longest, kind));
        }
        if ranges.is_empty() {
            return text;
        }
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        for (range, _, kind) in ranges {
            let label = format!("[REDACTED:{kind}]");
            out.push_str(&text[copied..range.start]);
            out.push_str(&label);
            copied = range.end;
            if let Some(tally) = tally.as_deref_mut() {
                tally.replaced(range, &label, kind);
            }
        }
        out.push_str(&text[copied..]);
        if let Some(tally) = tally {
            tally.end_pass();
        }
        Cow::Owned(out)
    }
}

/// PEM private-key blocks, whole or cut off: a `-----BEGIN … PRIVATE KEY-----` marker followed
/// by key material. A marker without key material (code that looks for one) stays.
fn redact_private_keys<'a>(text: &'a str, mut tally: Option<&mut Tally>) -> Cow<'a, str> {
    const MARKER: &str = "[REDACTED:private-key]";
    static BEGIN: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----").ok());
    static END: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----").ok());
    let (Some(begin_re), Some(end_re)) = (BEGIN.as_ref(), END.as_ref()) else {
        return Cow::Borrowed(text);
    };
    if !text.contains("PRIVATE KEY") {
        return Cow::Borrowed(text);
    }
    let mut out = String::new();
    let mut cursor = 0;
    let mut changed = false;
    let mut search_from = 0;
    while let Some(begin) = begin_re.find_at(text, search_from) {
        let after = begin.end();
        let window_end = (after + 64 * 1024).min(text.len());
        let window_end = floor_char_boundary(text, window_end);
        let (body_end, block_end) = if let Some(end) = end_re.find_at(&text[..window_end], after) {
            (end.start(), end.end())
        } else {
            let run = pem_run_end(text, after);
            (run, run)
        };
        let material = text[after..body_end]
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
            .count();
        if material >= 40 {
            out.push_str(&text[cursor..begin.start()]);
            out.push_str(MARKER);
            if let Some(tally) = tally.as_deref_mut() {
                tally.replaced(begin.start()..block_end, MARKER, "private-key");
            }
            cursor = block_end;
            changed = true;
        }
        search_from = block_end.max(after);
    }
    if let Some(tally) = tally {
        tally.end_pass();
    }
    if changed {
        out.push_str(&text[cursor..]);
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// Where the material of a key block cut off before its END marker stops: whitespace-separated
/// runs of base64 (with `\n` escapes when the key sits in a JSON string) and the legacy
/// `Proc-Type:`/`DEK-Info:` headers. A short word or a character PEM text cannot hold ends
/// it, so whatever follows the key stays.
fn pem_run_end(text: &str, start: usize) -> usize {
    const MIN_LINE: usize = 16;
    let mut end = start;
    let mut offset = start;
    let mut header_value = false;
    for piece in text[start..].split(|c: char| c.is_ascii_whitespace()) {
        let piece_start = offset;
        // Each separator is one ASCII byte.
        offset += piece.len() + 1;
        if piece.is_empty() {
            continue;
        }
        if header_value || piece == "Proc-Type:" || piece == "DEK-Info:" {
            header_value = !header_value;
            end = piece_start + piece.len();
            continue;
        }
        let pem_len = piece
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'\\'))
            .count();
        if pem_len < MIN_LINE {
            break;
        }
        end = piece_start + pem_len;
        if pem_len < piece.len() {
            break;
        }
    }
    end
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn redactor() -> Redactor {
        Redactor::rules_only()
    }

    fn clean(text: &str) -> String {
        counted_by(&redactor(), text).0
    }

    /// What `redact_counted` gives after learning from the text, as a capture does.
    fn counted(text: &str) -> (String, Vec<(&'static str, usize)>) {
        let mut r = redactor();
        r.learn(text);
        counted_by(&r, text)
    }

    /// What `redact_counted` gives. Every text these tests redact also checks that counting
    /// changes nothing, and that each marker the result gained is counted where it is.
    fn counted_by(r: &Redactor, text: &str) -> (String, Vec<(&'static str, usize)>) {
        let (out, counts) = r.redact_counted(text);
        assert_eq!(out, r.redact(text), "counting changed the result");
        let mut tally = Tally::default();
        let _ = r.redact_with(text, Some(&mut tally));
        let markers: Vec<usize> = out.match_indices("[REDACTED").map(|(at, _)| at).collect();
        let marks: Vec<usize> = tally.marks.iter().map(|(start, _)| *start).collect();
        assert!(
            marks.iter().all(|mark| markers.contains(mark)),
            "{marks:?} are not the markers in {out:?}"
        );
        assert_eq!(
            marks.len(),
            markers.len() - text.matches("[REDACTED").count(),
            "{counts:?} for {out:?}"
        );
        (out.into_owned(), counts)
    }

    #[track_caller]
    fn assert_redacted(text: &str, secret: &str) {
        let out = clean(text);
        assert!(
            !out.contains(secret),
            "{secret:?} survived in {out:?} (from {text:?})"
        );
        assert!(
            out.contains("[REDACTED"),
            "no marker in {out:?} (from {text:?})"
        );
    }

    #[track_caller]
    fn assert_untouched(text: &str) {
        assert_eq!(clean(text), text, "changed: {text:?}");
    }

    #[test]
    fn every_rule_compiles() {
        assert_eq!(RULES.len(), 33, "a rule failed to compile");
    }

    #[test]
    fn command_line_passwords() {
        assert_redacted("mysql -uroot -pS3cret!x db", "S3cret!x");
        assert_redacted("mysqldump -u root -p'S3cret x' app > dump.sql", "S3cret x");
        assert_redacted("mysql --password=S3cret!x -e 'select 1'", "S3cret!x");
        assert_redacted("psql --password 'Tr0ub4dor&3'", "Tr0ub4dor&3");
        assert_redacted("sshpass -p 'Abc123xyz' ssh root@10.0.0.5", "Abc123xyz");
        assert_redacted("sshpass -pAbc123xyz ssh root@10.0.0.5", "Abc123xyz");
        assert_redacted("redis-cli -h 10.0.0.5 -a S3cretRedis9 ping", "S3cretRedis9");
        assert_redacted("curl -u admin:S3cret9 https://api.example.com", "S3cret9");
        assert_redacted(
            "docker login -u bot -p S3cret9xyz registry.example.com",
            "S3cret9xyz",
        );
        assert_redacted(
            "openssl rsa -in k.pem -passin pass:S3cret9xyz",
            "S3cret9xyz",
        );
        assert_redacted("gh auth login --token abcdefgh12345678", "abcdefgh12345678");
        assert_redacted("keytool -list -storepass S3cret9xyz", "S3cret9xyz");
    }

    #[test]
    fn root_and_ssh_password_interactions() {
        assert_redacted("echo 'S3cret9xyz' | sudo -S apt-get update", "S3cret9xyz");
        assert_redacted("echo \"root:S3cret9xyz\" | chpasswd", "S3cret9xyz");
        assert_redacted("printf 'S3cret9xyz\\n' | su - root -c whoami", "S3cret9xyz");
        assert_redacted("sudo -S whoami <<< 'S3cret9xyz'", "S3cret9xyz");
        assert_redacted(
            "spawn ssh root@10.0.0.5\nexpect \"*assword:\"\nsend \"S3cret9xyz\\r\"",
            "S3cret9xyz",
        );
        assert_redacted(
            "spawn su -; expect \"Password:\"; send \"S3cret9xyz\\r\"",
            "S3cret9xyz",
        );
        assert_redacted(
            "child.expect('Password:')\nchild.sendline('S3cret9xyz')",
            "S3cret9xyz",
        );
        assert_redacted(
            "晚上八点测试 10.0.0.5 使用 su - 切换至 root 测试，密码是 Abc123xyz",
            "Abc123xyz",
        );
        assert_redacted("root 密码：hunter22，登录后检查", "hunter22");
        assert_redacted("账号 root 密码 Abc12345 端口 22", "Abc12345");
        assert_redacted("the root password for 10.0.0.5 is Abc123!x", "Abc123!x");
        assert_redacted("my password is \"correct horse\"", "correct horse");
    }

    #[test]
    fn environment_assignments() {
        assert_redacted("export DB_PASSWORD=S3cret9xyz", "S3cret9xyz");
        assert_redacted("PGPASSWORD=abc123xyz psql -h db", "abc123xyz");
        assert_redacted("MYSQL_PWD='S3cret9' mysql", "S3cret9");
        assert_redacted(
            "services:\n  db:\n    environment:\n      MYSQL_ROOT_PASSWORD: example9",
            "example9",
        );
        assert_redacted("      - POSTGRES_PASSWORD=s3cret", "s3cret");
        assert_redacted("ENV GITHUB_TOKEN=abc123def456", "abc123def456");
        assert_redacted(r#"{"OPENAI_API_KEY": "abcd1234efgh"}"#, "abcd1234efgh");
        assert_redacted("$env:AZURE_CLIENT_SECRET = \"S3cret9xyz\"", "S3cret9xyz");
        assert_redacted(
            "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY",
            "wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLEKEY",
        );
        assert_redacted("REDISCLI_AUTH=S3cret9xyz redis-cli", "S3cret9xyz");
    }

    #[test]
    fn connection_strings() {
        assert_redacted("postgres://admin:S3cret!x@db.internal:5432/app", "S3cret!x");
        assert_redacted("redis://:S3cret9@localhost:6379/0", "S3cret9");
        assert_redacted(
            "mongodb+srv://bot:p%40ss9word@cluster0.example.net/db",
            "p%40ss9word",
        );
        assert_redacted(
            "git clone https://jam:abcdef123456@git.example.com/x.git",
            "abcdef123456",
        );
        assert_redacted("proxy=admin:S3cret9@192.168.1.10:3128", "S3cret9");
        let out = clean("postgres://admin:S3cret!x@db.internal:5432/app");
        assert_eq!(out, "postgres://admin:[REDACTED]@db.internal:5432/app");
    }

    #[test]
    fn headers_and_tokens() {
        assert_redacted(
            "Authorization: Bearer abcdef0123456789xyz",
            "abcdef0123456789xyz",
        );
        assert_redacted(
            r#"curl -H "Authorization: Basic YWRtaW46czNjcmV0""#,
            "YWRtaW46czNjcmV0",
        );
        assert_redacted(r#"-H "X-API-Key: abcd1234efgh5678""#, "abcd1234efgh5678");
        assert_redacted(
            r#"{"headers": {"x-api-key": "abcd1234efgh5678"}}"#,
            "abcd1234efgh5678",
        );
        assert_redacted(
            "token = Bearer 0123456789abcdefABCDEF",
            "0123456789abcdefABCDEF",
        );
        let ghp = format!(
            "ghp_{}",
            "a1B2c3D4e5".repeat(4).chars().take(36).collect::<String>()
        );
        assert_redacted(&format!("remote token {ghp} expired"), &ghp);
        // Token-shaped fixtures are split in the source so secret scanners do not flag them.
        let anthropic = concat!("sk-", "ant-api03-abcDEF123456ghiJKL789mnoPQR");
        assert_redacted(&format!("key {anthropic}"), anthropic);
        let openai = concat!("sk-", "proj-Ab12Cd34Ef56Gh78Ij90Kl12");
        assert_redacted(&format!("OPENAI {openai}"), openai);
        let aws = concat!("AKIA", "IOSFODNN7EXAMPLE");
        assert_redacted(&format!("id {aws} in use"), aws);
        let google = concat!("AI", "zaSyA1234567890abcdefghijklmnopqrstuv");
        assert_redacted(google, google);
        let slack = concat!("xo", "xb-1234567890-abcdefghij");
        assert_redacted(&format!("slack {slack}"), slack);
        let gitlab = concat!("gl", "pat-abcdefghij1234567890");
        assert_redacted(gitlab, gitlab);
        assert_redacted(
            concat!(
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.",
                "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
            ),
            "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
        );
        assert_eq!(clean(&format!("id {aws}")), "id [REDACTED:aws-access-key]");
    }

    #[test]
    fn private_key_blocks() {
        let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7\nabcDEF0123456789+/abcDEF0123456789+/==";
        let pem =
            format!("key:\n-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----\ndone");
        assert_eq!(clean(&pem), "key:\n[REDACTED:private-key]\ndone");
        let rsa = format!("-----BEGIN RSA PRIVATE KEY-----\n{body}");
        assert_eq!(clean(&rsa), "[REDACTED:private-key]");
        let escaped = format!(
            r#"{{"private_key": "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n"}}"#,
            body.replace('\n', "\\n")
        );
        assert!(!clean(&escaped).contains("MIIEvQ"));
        // Cut off before END: the key goes, and what follows it stays.
        let head = format!(
            "$ head -3 id_rsa\n-----BEGIN RSA PRIVATE KEY-----\n{body}\n$ ls\nREADME.md src"
        );
        assert_eq!(
            clean(&head),
            "$ head -3 id_rsa\n[REDACTED:private-key]\n$ ls\nREADME.md src"
        );
        let cut_json = format!(
            r#"{{"private_key": "-----BEGIN PRIVATE KEY-----\n{}", "user": "deploy"}}"#,
            body.replace('\n', "\\n")
        );
        assert_eq!(
            clean(&cut_json),
            r#"{"private_key": "[REDACTED:private-key]", "user": "deploy"}"#
        );
        let encrypted = format!(
            "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,3F17E0A3B2C1D0E9\n\n{body}"
        );
        assert_eq!(clean(&encrypted), "[REDACTED:private-key]");
        assert_untouched(r#"if line.starts_with("-----BEGIN PRIVATE KEY-----") { found = true; }"#);
        assert_untouched("-----BEGIN PRIVATE KEY-----\nthe file is empty");
    }

    #[test]
    fn code_and_ordinary_output_stay() {
        for text in [
            "fn password(&self) -> &str { &self.password }",
            "let password = read_password()?;",
            "pub api_key: Option<String>,",
            "password: String,",
            "    token: u64,",
            "password: str",
            "self.password = password",
            "connect(user=user, password=password)",
            "PASSWORD_MIN_LENGTH = 8",
            "OPENVIKING_SKILL_CATALOG_TOKEN_BUDGET=1200",
            "MAX_TOKENS=4096",
            "token_count: 3479",
            r#"{"max_tokens": 1600, "tokens": 1200}"#,
            "PWD=/Users/jam/project",
            "OLDPWD=/tmp",
            "export PATH=/usr/local/bin:$PATH",
            "password=$DB_PASSWORD",
            "--password \"$DB_PASSWORD\"",
            "password: ${{ secrets.DB_PASSWORD }}",
            "DB_PASSWORD=${DB_PASSWORD:-}",
            "Password: ********",
            "password = <password>",
            "docker login --password-stdin",
            "pg_dump --password-file /run/secrets/db",
            "mysql -u root -p app",
            "ssh -p 22 root@10.0.0.5",
            "docker run -p 8080:80 nginx",
            "mkdir -p /tmp/x && cp -p a b",
            "git@github.com:org/repo.git",
            "nginx:1.25@sha256:0d17b565c37bcbd895e9d92315a05c1c3c9a29f762b011a10c54a66cd53c9b31",
            "postgres://user@localhost/db",
            "postgres://user:password@localhost/db",
            "sha256: 3a7bd3e2360a3d29eea436fcfb7e44c735d117c42d1c1835420b6b9942dd4f1b",
            "uuid 123e4567-e89b-12d3-a456-426614174000",
            "test result: ok. 22 passed; 0 failed; 0 ignored",
            "The password is required.",
            "the password is incorrect, try again",
            "密码是必填项",
            "密码为空时提示错误",
            "a Bearer token is sent with each request",
            "sk-learn-compatible-estimator-api",
            "Use --token to pass it",
            "user@example.com wrote",
            "if password == \"\" { return Err(Empty) }",
            "REQUIRE_PASSWORD=true",
            "secret: false",
            "api_key = os.environ[\"OPENVIKING_API_KEY\"]",
            "let token = generate_token(&cfg);",
            "commit 473126e docs: correct the agy version",
        ] {
            assert_untouched(text);
        }
    }

    #[test]
    fn learned_secrets_vanish_everywhere_in_the_batch() {
        let mut r = redactor();
        r.learn("使用 su - 切换至 root，密码是 Abc123xyz");
        let out = r.redact("Abc123xyz\n");
        assert_eq!(out, "[REDACTED:password]\n");
        assert_eq!(
            r.redact_value(&json!({"Action": "send_input", "Input": "Abc123xyz\n"})),
            json!({"Action": "send_input", "Input": "[REDACTED:password]\n"})
        );
        // Within one text, the stated password also goes where it is repeated.
        assert_eq!(
            redactor().redact("password: hunter22, then log in with hunter22"),
            "password: [REDACTED], then log in with [REDACTED:password]"
        );
        // Short and word-like values stay where they are not stated.
        let mut r = redactor();
        r.learn("root 密码：admin");
        assert_eq!(r.redact("the admin panel"), "the admin panel");
        assert_eq!(
            redactor().redact("root 密码：admin, for the admin panel"),
            "root 密码：[REDACTED], for the admin panel"
        );
    }

    /// A credential can start, end or overlap with another one, and no part of it may stay,
    /// also where nothing was learned before.
    #[test]
    fn a_credential_that_holds_another_one_goes_whole() {
        // The rule for the URL runs before the one for the variable.
        let stated = "redis://:Abc123xyz@localhost\nDEPLOY_TOKEN=Abc123xyz-prod-77\n";
        for (text, expected) in [
            ("Abc123xyz-prod-77", "[REDACTED:token]"),
            ("Abc123xyz", "[REDACTED:password]"),
            (
                "Abc123xyz Abc123xyz-prod-77.",
                "[REDACTED:password] [REDACTED:token].",
            ),
            // Two in a row are two.
            (
                "Abc123xyzAbc123xyz",
                "[REDACTED:password][REDACTED:password]",
            ),
        ] {
            assert_eq!(
                clean(&format!("{stated}{text}")),
                format!("redis://:[REDACTED]@localhost\nDEPLOY_TOKEN=[REDACTED]\n{expected}"),
                "{text}"
            );
            let mut learned = redactor();
            learned.learn(stated);
            assert_eq!(learned.redact(text), expected, "{text}");
        }

        let mut r = redactor();
        r.learn("password: tail-77zz\nDEPLOY_TOKEN=Abc123xyz-tail\nAPI_KEY=k9.k9.k9");
        assert_eq!(r.redact("Abc123xyz-tail-77zz"), "[REDACTED:token]");
        assert_eq!(r.redact("k9.k9.k9.k9"), "[REDACTED:api-key]");
        r.learn("password: \"xyz-ta\"");
        assert_eq!(r.redact("Abc123xyz-tail"), "[REDACTED:token]");
        assert_eq!(r.redact("xyz-ta"), "[REDACTED:password]", "learned last");
    }

    /// The colon in a marker is not the one between a user and a password.
    #[test]
    fn a_marker_is_no_user_and_password() {
        let github = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        let token = "[REDACTED:github-token]";
        for (text, expected) in [
            (
                format!("git clone https://{github}@git.example.com/x.git"),
                format!("git clone https://{token}@git.example.com/x.git"),
            ),
            (
                format!("curl -u {github} https://git.example.com"),
                format!("curl -u {token} https://git.example.com"),
            ),
            (
                format!("curl -u '{github}:' https://git.example.com"),
                format!("curl -u '{token}:' https://git.example.com"),
            ),
            // A password behind the marker is one.
            (
                format!("https://{github}:hunter2pw@git.example.com and hunter2pw"),
                format!("https://{token}:[REDACTED]@git.example.com and [REDACTED:password]"),
            ),
            (
                format!("https://x-{github}-y:hunter2pw@git.example.com"),
                format!("https://x-{token}-y:[REDACTED]@git.example.com"),
            ),
            (
                format!("curl -u {github}:hunter2pw https://git.example.com"),
                format!("curl -u {token}:[REDACTED] https://git.example.com"),
            ),
        ] {
            let (out, _) = counted(&text);
            assert_eq!(out, expected, "{text}");
            assert_eq!(counted(&out).0, expected, "again");
        }
    }

    /// A value can hold a marker of an earlier rule or read like the label in one.
    #[test]
    fn markers_stay_whole() {
        let github = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        let (out, counts) = counted(&format!("DEPLOY_TOKEN=prefix-{github}\n"));
        assert_eq!(out, "DEPLOY_TOKEN=[REDACTED]\n");
        assert_eq!(counts, [("token", 1)]);
        let (out, _) = counted(&format!("tool --token github-token; echo {github}"));
        assert_eq!(out, "tool --token [REDACTED]; echo [REDACTED:github-token]");
        assert_eq!(
            counted("tool --token github-token; cat github-token").0,
            "tool --token [REDACTED]; cat [REDACTED:password]"
        );
    }

    #[test]
    fn counts_every_replaced_value_by_kind() {
        let github = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
        let bearer = "a1B2c3D4e5".repeat(2);
        let key = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----",
            "MIIEvQIBADANBgkq".repeat(4)
        );
        let (out, counts) = counted(&format!(
            "export DB_PASSWORD=S3cret9xyz\n\
             mysql -u root -pS3cret9xyz app\n\
             curl -H 'Authorization: Bearer {bearer}' https://api.example.com\n\
             {key}\n\
             git remote add ci https://bot:{github}@git.example.com/app.git\n\
             push with {github}\n\
             then log in with S3cret9xyz, yes, S3cret9xyz"
        ));
        assert_eq!(
            out,
            "export DB_PASSWORD=[REDACTED]\n\
             mysql -u root -p[REDACTED] app\n\
             curl -H 'Authorization: Bearer [REDACTED]' https://api.example.com\n\
             [REDACTED:private-key]\n\
             git remote add ci https://bot:[REDACTED:github-token]@git.example.com/app.git\n\
             push with [REDACTED:github-token]\n\
             then log in with [REDACTED:password], yes, [REDACTED:password]"
        );
        assert_eq!(
            counts,
            [
                ("password", 4),
                ("github-token", 2),
                ("private-key", 1),
                ("token", 1)
            ]
        );
        assert_eq!(counted("nothing to see here").1, []);
        // What an earlier run replaced is not replaced again.
        assert_eq!(counted(&out).1, []);
    }

    /// A later rule can replace a value that holds an earlier marker, which then no longer counts.
    /// No password here is as long as its marker, so the other markers move in every pass.
    #[test]
    fn a_value_replaced_twice_counts_once() {
        let (out, counts) = counted(
            "password: hunter22x9yz\n\
             APP_SECRET=postgres://app:S3cret9@db/app\n\
             Authorization: Bearer abcdef0123456789xyz\n\
             retry postgres://app:S3cret9@db/app\n\
             and postgres://ops:0therS3cret@db/ops",
        );
        assert_eq!(
            out,
            "password: [REDACTED]\n\
             APP_SECRET=[REDACTED]\n\
             Authorization: Bearer [REDACTED]\n\
             retry [REDACTED:secret]\n\
             and postgres://ops:[REDACTED]@db/ops"
        );
        assert_eq!(counts, [("password", 2), ("secret", 2), ("token", 1)]);
        let (out, counts) = counted(r#"{"token": "Bearer abcdef0123456789xyz"}"#);
        assert_eq!(out, r#"{"token": "[REDACTED]"}"#);
        assert_eq!(counts, [("token", 1)]);
    }

    /// Queued parts are redacted like a capture: what one of them reveals goes from the others,
    /// and what was typed at a password prompt goes whatever it looks like.
    #[test]
    fn queued_parts_are_one_batch() {
        let tool = |name: &str, input: Value, output: &str| OvMessagePart::Tool {
            tool_id: None,
            tool_name: name.to_string(),
            tool_status: "completed".to_string(),
            tool_input: Some(input),
            tool_output: Some(output.to_string()),
        };
        let typed = json!({"Action": "send_input", "Input": "admin\n"});
        let mut parts = [
            OvMessagePart::new_text("The password is From-Text1".to_string()),
            tool(
                "run_command",
                json!({"CommandLine": "sshpass -p From-Input2 ssh root@10.0.0.5"}),
                "root@10.0.0.5's password: ",
            ),
            tool("manage_task", typed.clone(), "DB_PASSWORD=From-Output3"),
            tool("manage_task", typed.clone(), "ok"),
            OvMessagePart::new_text("From-Text1 From-Input2 From-Output3 admin".to_string()),
        ];
        let mut r = redactor();
        r.learn_parts(&parts, &mut false);
        r.redact_parts(&mut parts, &mut false);
        let expected = [
            OvMessagePart::new_text("The password is [REDACTED]".to_string()),
            tool(
                "run_command",
                json!({"CommandLine": "sshpass -p [REDACTED] ssh root@10.0.0.5"}),
                "root@10.0.0.5's password: ",
            ),
            tool(
                "manage_task",
                json!({"Action": "send_input", "Input": "[REDACTED]"}),
                "DB_PASSWORD=[REDACTED]",
            ),
            tool("manage_task", typed, "ok"),
            OvMessagePart::new_text(
                "[REDACTED:password] [REDACTED:password] [REDACTED:password] admin".to_string(),
            ),
        ];
        assert_eq!(parts, expected);
    }

    #[test]
    fn json_values_lose_secret_keys_whole() {
        let r = redactor();
        let input = json!({
            "CommandLine": "PGPASSWORD=abc123xyz psql",
            "Arguments": {"password": "hunter", "user": "root", "max_tokens": "800"},
            "headers": [{"Authorization": "Bearer abcdef0123456789xyz"}],
            "count": 3,
        });
        let out = r.redact_value(&input);
        assert_eq!(out["CommandLine"], "PGPASSWORD=[REDACTED] psql");
        assert_eq!(out["Arguments"]["password"], "[REDACTED]");
        assert_eq!(out["Arguments"]["user"], "root");
        assert_eq!(out["Arguments"]["max_tokens"], "800");
        assert_eq!(out["headers"][0]["Authorization"], "Bearer [REDACTED]");
        assert_eq!(out["count"], 3);
    }

    #[test]
    fn configured_credentials_go_by_exact_match() {
        let mut cfg = test_config();
        cfg.api_key = "ov-user-key-0123456789abcdef".to_string();
        cfg.extra_headers = vec![
            (
                "CF-Access-Client-Secret".to_string(),
                "cf-secret-value-123".to_string(),
            ),
            ("X-Tenant".to_string(), "acme-team-one".to_string()),
        ];
        let r = Redactor::new(&cfg);
        assert_eq!(
            r.redact("key ov-user-key-0123456789abcdef in use, tenant acme-team-one, cf cf-secret-value-123"),
            "key [REDACTED:openviking-api-key] in use, tenant acme-team-one, cf [REDACTED:header]"
        );
        cfg.redact_secrets = false;
        let off = Redactor::new(&cfg);
        assert_eq!(off.redact("PGPASSWORD=abc123xyz"), "PGPASSWORD=abc123xyz");
    }

    #[test]
    fn password_prompts_and_typed_input() {
        assert!(ends_with_password_prompt(
            "Connecting...\nroot@10.0.0.5's password: "
        ));
        assert!(ends_with_password_prompt("[sudo] password for jam:"));
        assert!(ends_with_password_prompt("Password:\n"));
        assert!(ends_with_password_prompt(
            "Enter passphrase for key '/root/.ssh/id_ed25519':"
        ));
        assert!(ends_with_password_prompt("请输入密码："));
        assert!(!ends_with_password_prompt(
            "Password changed successfully.\n$ "
        ));
        assert!(!ends_with_password_prompt("Updated password policy docs"));
        let call = json!({"Action": "send_input", "TaskId": "t1", "Input": "S3cret\n"});
        assert_eq!(typed_input("manage_task", &call), Some("S3cret\n"));
        assert_eq!(
            typed_input("manage_task", &json!({"Action": "status"})),
            None
        );
        assert_eq!(typed_input("run_command", &call), None);
        assert_eq!(
            redact_typed_input(&call),
            json!({"Action": "send_input", "TaskId": "t1", "Input": "[REDACTED]"})
        );
    }

    #[test]
    fn redaction_is_idempotent_and_keeps_markers() {
        let once = clean("export DB_PASSWORD=S3cret9xyz; mysql -pS3cret9xyz");
        assert_eq!(clean(&once), once);
        assert!(!once.contains("S3cret9xyz"));
    }

    #[test]
    fn variable_names() {
        for name in [
            "DB_PASSWORD",
            "PGPASSWORD",
            "MYSQL_PWD",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "REDISCLI_AUTH",
            "RABBITMQ_DEFAULT_PASS",
            "OPENVIKING_API_KEY",
            "TOKEN",
            "DB_PASSWORD_2",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in [
            "PWD",
            "OLDPWD",
            "TOKEN_BUDGET",
            "MAX_TOKENS",
            "MAX_TOKEN",
            "PASSWORD_MIN_LENGTH",
            "OPENVIKING_BYPASS",
            "BYPASS",
            "TOKENIZERS_PARALLELISM",
            "PASSWORD_FILE",
            "OPENVIKING_AUTH_MODE",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
        for key in [
            "password",
            "api_key",
            "apiKey",
            "clientSecret",
            "access_token",
            "DB_PASSWORD",
            "privateKey",
        ] {
            assert!(is_secret_key(key), "{key}");
        }
        for key in [
            "password_hash",
            "max_tokens",
            "token_count",
            "tokens",
            "passwordPolicy",
            "PWD",
            "user",
        ] {
            assert!(!is_secret_key(key), "{key}");
        }
    }

    fn test_config() -> ResolvedConfig {
        let env = std::collections::HashMap::from([
            ("HOME".to_string(), "/nonexistent-home".to_string()),
            (
                "OPENVIKING_CREDENTIAL_SOURCE".to_string(),
                "env".to_string(),
            ),
        ]);
        let mut cfg =
            ResolvedConfig::load_with_env(Some(std::path::Path::new("/nonexistent-home")), &env);
        cfg.redact_secrets = true;
        cfg
    }
}
