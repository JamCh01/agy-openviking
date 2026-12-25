//! `ov-agy status`: one screen of what the plugin does right now, like the Claude Code
//! plugin's `/ov` command: server, identity, toggles, and the last injection, recall and capture.

use std::fs;
use std::io::{self, Write as _};
use std::time::{Duration, UNIX_EPOCH};

use serde::Serialize;

use crate::cli::{HostArg, StatusArgs};
use crate::client::OvClient;
use crate::config::{self, ResolvedConfig};
use crate::data_dirs::{self, Host};
use crate::doctor::describe_age;
use crate::update;
use crate::wal::WalStore;
use crate::wire::{LastCaptureSnapshot, LastRecallSnapshot, UpdateReport};

/// Short enough to answer at once when the server is down.
const STATUS_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Default, Serialize)]
struct ServerStatus {
    url: String,
    checked: bool,
    reachable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct LastInject {
    at_ms: u64,
    bytes: u64,
    source: String,
    path: String,
}

#[derive(Debug, Serialize)]
struct StatusReport {
    version: String,
    enabled: bool,
    enabled_reason: String,
    bypassed: bool,
    server: ServerStatus,
    peer: String,
    peer_source: String,
    auto_recall: bool,
    recall_limit: usize,
    /// The deadline that a short prompt has now.
    recall_timeout_ms: u64,
    /// The deadline of every prompt in words, e.g. `3800–15000 ms by prompt length`.
    recall_deadline: String,
    recall_on_error: bool,
    resource_index: bool,
    skill_experience: bool,
    auto_capture: bool,
    capture_tool_calls: bool,
    redact_secrets: bool,
    private_marker: Option<String>,
    /// With `{branch}` resolved for this directory.
    event_tags: Vec<String>,
    commit_token_threshold: u64,
    /// The commit rule in words, e.g. `server commits at 100000 tokens / 1800 s idle`.
    commit_rule: String,
    usage_view: String,
    usage_output: String,
    auto_commit_on_compact: bool,
    idle_sweep: bool,
    pending_wal_entries: usize,
    data_dir: String,
    /// The agy product `data_dir` belongs to: `cli`, `desktop` or `ide`.
    host: Option<&'static str>,
    last_inject: Option<LastInject>,
    last_recall: Option<LastRecallSnapshot>,
    last_capture: Option<LastCaptureSnapshot>,
    updates: UpdateReport,
}

/// What `--host all --json` prints.
#[derive(Debug, Serialize)]
struct AllHosts {
    hosts: Vec<StatusReport>,
}

/// Prints the status and returns the exit code: 2 when `--host` names a product that has no
/// plugin data, else 0 (`doctor` is the pass/fail check).
pub async fn run(args: StatusArgs) -> i32 {
    let cwd = args.cwd.clone().or_else(|| std::env::current_dir().ok());
    let mut cfg = ResolvedConfig::load(cwd.as_deref());
    let dirs = match data_dirs::choose(&cfg, args.host) {
        Ok(dirs) => dirs,
        Err(message) => {
            let _ = writeln!(io::stderr(), "ov-agy status: {message}");
            return 2;
        }
    };
    let mut server = ServerStatus {
        url: cfg.base_url.clone(),
        ..ServerStatus::default()
    };
    if !args.offline && cfg.enabled {
        probe(&cfg, &mut server).await;
    }
    let bypassed = cfg.is_bypassed(None, cwd.as_deref().and_then(|p| p.to_str()));
    let mut hosts = Vec::new();
    for dir in dirs {
        cfg.state_dir = dir.path;
        hosts.push(build_report(&cfg, dir.host, bypassed, server.clone()));
    }
    let text = if !args.json {
        Some(hosts.iter().map(render).collect::<Vec<_>>().join("\n\n"))
    } else if args.host == Some(HostArg::All) {
        serde_json::to_string_pretty(&AllHosts { hosts }).ok()
    } else {
        let report = hosts.first();
        report.and_then(|report| serde_json::to_string_pretty(report).ok())
    };
    if let Some(text) = text {
        crate::write_stdout_raw_line(&text);
    }
    0
}

/// The report about `cfg.state_dir`, which belongs to `host`.
fn build_report(
    cfg: &ResolvedConfig,
    host: Option<Host>,
    bypassed: bool,
    server: ServerStatus,
) -> StatusReport {
    let timed_out = cfg.recent_recall_timeout().is_some();
    StatusReport {
        version: env!("CARGO_PKG_VERSION").to_string(),
        enabled: cfg.enabled,
        enabled_reason: cfg.enabled_reason.clone(),
        bypassed,
        server,
        peer: cfg.peer_id.clone(),
        peer_source: cfg.peer_origin.clone(),
        auto_recall: cfg.auto_recall,
        recall_limit: cfg.recall_limit,
        recall_timeout_ms: cfg.short_recall_deadline_ms(timed_out),
        recall_deadline: cfg.recall_deadline_summary(timed_out),
        recall_on_error: cfg.recall_on_error,
        resource_index: cfg.resource_index,
        skill_experience: cfg.skill_experience,
        auto_capture: cfg.auto_capture,
        capture_tool_calls: cfg.capture_tool_calls,
        redact_secrets: cfg.redact_secrets,
        private_marker: cfg.private_marker.clone(),
        event_tags: cfg.event_tags.clone(),
        commit_token_threshold: cfg.commit_token_threshold,
        commit_rule: crate::doctor::commit_rule(cfg),
        usage_view: cfg.usage_view.clone(),
        usage_output: cfg.usage_output.clone(),
        auto_commit_on_compact: cfg.auto_commit_on_compact,
        idle_sweep: cfg.idle_sweep,
        pending_wal_entries: WalStore::new(cfg).stats().entry_count,
        data_dir: cfg.state_dir.display().to_string(),
        host: host.map(Host::label),
        last_inject: last_inject(cfg),
        last_recall: config::read_json_optional(&cfg.last_recall_path()),
        last_capture: config::read_json_optional(&cfg.last_capture_path()),
        updates: update::report(cfg),
    }
}

async fn probe(cfg: &ResolvedConfig, server: &mut ServerStatus) {
    server.checked = true;
    let Ok(client) = OvClient::try_new(cfg.clone()) else {
        return;
    };
    match client.health(STATUS_PROBE_TIMEOUT).await {
        Ok(health) => {
            server.reachable = true;
            server.latency_ms = Some(health.latency_ms);
            server.version = health.response.version;
            server.account = health.response.account_id;
            server.user = health.response.user_id;
            server.role = health.response.role;
        }
        Err(err) => server.error = Some(err.to_string()),
    }
}

/// `last-inject.md` starts with `<!-- source=<startup|compaction> at=<ms> -->`.
fn last_inject(cfg: &ResolvedConfig) -> Option<LastInject> {
    let path = cfg.state_dir.join("last-inject.md");
    let meta = fs::metadata(&path).ok()?;
    let head = fs::read_to_string(&path).ok()?;
    let first = head.lines().next().unwrap_or_default();
    let field = |key: &str| {
        first
            .split_whitespace()
            .find_map(|part| part.strip_prefix(key))
            .map(str::to_string)
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
    Some(LastInject {
        at_ms: field("at=")
            .and_then(|v| v.parse().ok())
            .unwrap_or(modified),
        bytes: meta.len(),
        source: field("source=").unwrap_or_else(|| "startup".to_string()),
        path: path.display().to_string(),
    })
}

fn on_off(flag: bool) -> &'static str {
    if flag {
        "on"
    } else {
        "off"
    }
}

fn render(r: &StatusReport) -> String {
    let mut lines = vec![format!(
        "OpenViking for agy v{}: {} ({}){}",
        r.version,
        if r.enabled { "enabled" } else { "DISABLED" },
        r.enabled_reason,
        if r.bypassed {
            ", bypassed in this directory"
        } else {
            ""
        }
    )];
    let s = &r.server;
    let server = if !s.checked {
        format!("{} (not checked)", s.url)
    } else if s.reachable {
        format!(
            "{} · reachable · v{} · {} ms",
            s.url,
            s.version
                .as_deref()
                .map_or("?", |v| v.trim_start_matches('v')),
            s.latency_ms.unwrap_or(0)
        )
    } else {
        format!(
            "{} · UNREACHABLE: {}",
            s.url,
            s.error.as_deref().unwrap_or("no answer")
        )
    };
    lines.push(format!("  server    {server}"));
    let identity = match (&s.user, &s.account) {
        (Some(user), Some(account)) => format!(
            "user={user} account={account}{}",
            s.role
                .as_deref()
                .map_or_else(String::new, |role| format!(" role={role}"))
        ),
        _ => "unknown (server not checked)".to_string(),
    };
    let peer = if r.peer.is_empty() { "none" } else { &r.peer };
    lines.push(format!(
        "  identity  {identity} · peer {peer} ({})",
        r.peer_source
    ));

    let recall = r.last_recall.as_ref().map_or_else(
        || "never".to_string(),
        |last| {
            format!(
                "{} {}, {} chars, {} ms{}{}",
                if last.outcome.is_empty() {
                    "recorded"
                } else {
                    &last.outcome
                },
                describe_age(last.timestamp_ms),
                last.injected_chars,
                last.latency_ms,
                last.deadline_ms
                    .map_or_else(String::new, |ms| format!(" of {ms}")),
                last.via
                    .as_deref()
                    .filter(|via| *via != "context")
                    .map_or_else(String::new, |via| format!(", via {via}"))
            )
        },
    );
    lines.push(format!(
        "  recall    {} · limit {} · {} · failed-command recall {} · skill experiences {} · last: {recall}",
        on_off(r.auto_recall),
        r.recall_limit,
        r.recall_deadline,
        on_off(r.recall_on_error),
        on_off(r.skill_experience)
    ));
    let capture = r.last_capture.as_ref().map_or_else(
        || "never".to_string(),
        |last| {
            format!(
                "{} captured, {} queued, {} rejected, commit {}{}{} {}",
                last.turns_captured,
                last.turns_queued,
                last.turns_failed,
                last.commit,
                last.pending_tokens
                    .map_or_else(String::new, |p| format!(" ({p}/{})", last.commit_threshold)),
                last.commit_policy
                    .as_deref()
                    .map_or_else(String::new, |p| format!(", policy {p}")),
                describe_age(last.timestamp_ms)
            )
        },
    );
    lines.push(format!(
        "  capture   {} · tool calls {} · secret redaction {} · {} · last: {capture}",
        on_off(r.auto_capture),
        on_off(r.capture_tool_calls),
        on_off(r.redact_secrets),
        r.commit_rule
    ));
    if !r.event_tags.is_empty() {
        lines.push(format!("  tags      {}", r.event_tags.join(", ")));
    }
    let inject = r.last_inject.as_ref().map_or_else(
        || "never".to_string(),
        |last| {
            format!(
                "{} context {}, {} bytes ({})",
                last.source,
                describe_age(last.at_ms),
                last.bytes,
                last.path
            )
        },
    );
    lines.push(format!("  inject    {inject}"));
    lines.push(format!(
        "  queue     {} pending · data {}{}",
        r.pending_wal_entries,
        r.data_dir,
        r.host.map_or_else(String::new, |host| format!(" ({host})"))
    ));
    lines.push(format!(
        "  toggles   usage {}/{} · resource index {} · commit on compaction {} · idle sweep {} · private marker {}",
        r.usage_view,
        r.usage_output,
        on_off(r.resource_index),
        on_off(r.auto_commit_on_compact),
        on_off(r.idle_sweep),
        r.private_marker.as_deref().unwrap_or("off")
    ));
    lines.push(format!(
        "  updates   {} · {}",
        r.updates.mode, r.updates.summary
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn renders_the_last_activity_lines() {
        let report = StatusReport {
            version: "0.0.0".into(),
            enabled: true,
            enabled_reason: "file:ovcli.conf".into(),
            bypassed: false,
            server: ServerStatus {
                url: "http://127.0.0.1:1933".into(),
                checked: true,
                reachable: false,
                error: Some("connection refused".into()),
                ..ServerStatus::default()
            },
            peer: String::new(),
            peer_source: "none".into(),
            auto_recall: true,
            recall_limit: 6,
            recall_timeout_ms: 3800,
            recall_deadline: "3800–15000 ms by prompt length".into(),
            recall_on_error: false,
            resource_index: false,
            skill_experience: false,
            auto_capture: true,
            capture_tool_calls: true,
            redact_secrets: false,
            private_marker: Some("#nomem".into()),
            event_tags: Vec::new(),
            commit_token_threshold: 20_000,
            commit_rule: "server commits at 20000 tokens / 1800 s idle".into(),
            usage_view: "summary".into(),
            usage_output: "notice".into(),
            auto_commit_on_compact: true,
            idle_sweep: true,
            pending_wal_entries: 2,
            data_dir: "/tmp/data".into(),
            host: Some("cli"),
            last_inject: None,
            last_recall: Some(LastRecallSnapshot {
                timestamp_ms: config::now_epoch_ms(),
                conversation_id: "c".into(),
                ov_session_id: "agy-c".into(),
                peer_id: String::new(),
                outcome: "failed".into(),
                latency_ms: 3801,
                query_chars: 9000,
                injected_chars: 0,
                error: Some("timed out".into()),
                via: None,
                deadline_ms: Some(3800),
                timed_out_at_ms: None,
            }),
            last_capture: Some(LastCaptureSnapshot {
                timestamp_ms: config::now_epoch_ms(),
                conversation_id: "c".into(),
                ov_session_id: "agy-c".into(),
                finalize: false,
                turns_captured: 3,
                turns_queued: 0,
                turns_failed: 0,
                batches: 1,
                pending_tokens: Some(4210),
                commit_threshold: 20_000,
                commit: "pending".into(),
                commit_policy: Some("kept".into()),
                error: None,
            }),
            updates: UpdateReport {
                mode: "notify".into(),
                summary: "not checked yet".into(),
                ..UpdateReport::default()
            },
        };
        let text = render(&report);
        assert!(text.contains("UNREACHABLE: connection refused"), "{text}");
        assert!(text.contains(
            "3 captured, 0 queued, 0 rejected, commit pending (4210/20000), policy kept"
        ));
        assert!(
            text.contains("queue     2 pending · data /tmp/data (cli)\n"),
            "{text}"
        );
        assert!(
            text.contains("recall    on · limit 6 · 3800–15000 ms by prompt length"),
            "{text}"
        );
        assert!(
            text.contains("tool calls on · secret redaction off"),
            "{text}"
        );
        assert!(
            text.contains("last: failed 0s ago, 0 chars, 3801 ms of 3800"),
            "{text}"
        );
        assert!(
            text.ends_with("\n  updates   notify · not checked yet"),
            "{text}"
        );
        let _: Value = serde_json::to_value(&report).unwrap();
    }
}
