//! `SessionStart` hook injecting `<openviking-session>` status and the startup context
//! (profiles, memory index, skills catalog). It tells the user when memory does not work, and
//! when there is a newer version of the plugin.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::json;

use crate::client::{ClientError, OvClient};
use crate::config::{self, ResolvedConfig};
use crate::startup;
use crate::update;
use crate::wire::{CommonHookInput, InjectOutput};

/// Executes `SessionStart` within `sessionStartTimeoutMs` (default 10 s, below the 30 s hook
/// timeout); the reads run in parallel, each given the budget less half a second.
pub async fn run(raw_stdin: &str) -> InjectOutput {
    let parsed: CommonHookInput = serde_json::from_str(raw_stdin).unwrap_or_default();
    let cfg = ResolvedConfig::load(parsed.effective_workspace().map(Path::new));
    let budget = Duration::from_millis(cfg.session_start_timeout_ms);
    match tokio::time::timeout(budget, Box::pin(run_inner(parsed, cfg))).await {
        Ok(output) => output,
        Err(_) => InjectOutput::empty(),
    }
}

async fn run_inner(parsed: CommonHookInput, cfg: ResolvedConfig) -> InjectOutput {
    let request_timeout =
        Duration::from_millis(cfg.session_start_timeout_ms.saturating_sub(500).max(500));

    if !cfg.enabled {
        cfg.log_debug(
            "hook.session_start",
            "disabled",
            json!({ "reason": cfg.enabled_reason }),
        );
        return InjectOutput::empty();
    }

    // agy runs SessionStart for every subagent too. A subagent works from its parent's task;
    // the startup block would cost each one several thousand tokens of context.
    if parsed.is_subagent() {
        cfg.log_debug("hook.session_start", "subagent_skip", json!({}));
        return InjectOutput::empty();
    }
    start_idle_sweep(
        &cfg,
        parsed.conversation_id.as_deref(),
        parsed.effective_workspace(),
    );
    if cfg.is_bypassed(
        parsed.conversation_id.as_deref(),
        parsed.effective_workspace(),
    ) {
        cfg.log_debug("hook.session_start", "bypassed", json!({}));
        return InjectOutput::empty();
    }
    update::start_check(&cfg);

    let Ok(client) = OvClient::try_new(cfg.clone()) else {
        return InjectOutput::empty();
    };

    let workspace = parsed.effective_workspace().map(Path::new);
    let probes = async {
        let (health, status) = tokio::join!(
            client.health(request_timeout),
            client.system_status(request_timeout),
        );
        let health = health.map_err(|error| error.status_code());
        let status = status.map_err(|error| error.status_code());
        if health.is_ok() {
            Ok((health, status))
        } else {
            Err((health, status))
        }
    };
    let reads = async {
        let block = startup::build(&client, &cfg, workspace, request_timeout);
        Ok(Box::pin(block).await)
    };
    // When `/health` fails, nothing that the reads bring is used, so nobody waits for them.
    let ((health_res, status_res), startup) =
        tokio::try_join!(probes, reads).unwrap_or_else(|probes| (probes, None));
    let line = notice(&cfg, &health_res, &status_res).followed_by(update::notice(&cfg));

    let mut root_key_403 = cfg.root_key_warning.clone();
    if root_key_403.is_none() && matches!(status_res, Err(Some(403))) {
        root_key_403 = Some(
            "OpenViking returned HTTP 403 Forbidden (likely `server.root_api_key` used as client key). Configure a User/Admin Key via `ov config` in `~/.openviking/ovcli.conf`.".to_string(),
        );
    }

    let Ok(health_probe) = health_res else {
        if let Some(warning) = root_key_403 {
            return line.followed_by(InjectOutput::new_system(format!(
                "<openviking-session>\nstatus: warning\nwarning: {warning}\n</openviking-session>"
            )));
        }
        return line;
    };

    let resolved_user = status_res
        .ok()
        .and_then(|s| s.user)
        .or(health_probe.response.user_id)
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| {
            if cfg.user.is_empty() {
                "authenticated".to_string()
            } else {
                cfg.user.clone()
            }
        });
    let server_ver = health_probe
        .response
        .version
        .unwrap_or_else(|| "unknown".to_string());
    let peer_label = if cfg.peer_id.is_empty() {
        "none"
    } else {
        cfg.peer_id.as_str()
    };

    let mut session_lines = vec![
        "<openviking-session>".to_string(),
        format!(
            "status: connected (url={}, version={}, latency={}ms)",
            cfg.base_url, server_ver, health_probe.latency_ms
        ),
        format!("identity: user={resolved_user}, peer={peer_label}"),
    ];
    if let Some(conv_id) = parsed
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        session_lines.push(format!("session_id: agy-{conv_id}"));
    }
    if let Some(warning) = root_key_403 {
        session_lines.push(format!("warning: {warning}"));
    }
    session_lines.push("</openviking-session>".to_string());

    let mut sections = vec![session_lines.join("\n")];
    let mut stats = json!({});
    if let Some(block) = startup {
        sections.push(startup::wrap("startup", &block.text));
        stats = block.stats;
    }
    let message = sections.join("\n\n");
    record_injection(&cfg, "startup", &message);
    cfg.log_debug(
        "hook.session_start",
        "injected",
        json!({ "chars": message.chars().count(), "peer": cfg.peer_id, "startup": stats }),
    );
    line.followed_by(InjectOutput::new_system(message))
}

/// The line that tells the user why memory does not work, in a step the model does not get, and
/// no step when it works. `/health` decides, but older servers answer it without looking at the
/// key, so a refusal by `/api/v1/system/status` counts as well.
fn notice<H, S>(
    cfg: &ResolvedConfig,
    health: &Result<H, Option<u16>>,
    status: &Result<S, Option<u16>>,
) -> InjectOutput {
    let (reason, kept) = match (health, status) {
        (Err(Some(code @ (401 | 403))), _) | (_, Err(Some(code @ (401 | 403)))) => {
            let refusal = if cfg.api_key.is_empty() {
                "asks for an API key"
            } else {
                "refuses the API key"
            };
            (format!("the server {refusal} ({code})"), true)
        }
        (Err(Some(code)), _) => (
            format!("the server answers with an error ({code})"),
            is_queued(*code),
        ),
        (Err(None), _) => ("the server does not answer".to_string(), true),
        (Ok(_), _) => return InjectOutput::empty(),
    };
    cfg.log_debug("hook.session_start", "notice", json!({ "reason": reason }));
    let mut line = format!("OpenViking: {reason}, so this conversation starts without memories.");
    if cfg.auto_capture && kept {
        line.push_str(" Messages are kept and sent later.");
    }
    line.push_str(" Run /ov-doctor to find out why.");
    InjectOutput::user_notice(line)
}

/// Whether the offline queue keeps a message that the server turns down with this HTTP status.
fn is_queued(status: u16) -> bool {
    let error = ClientError::HttpStatus {
        status,
        code: None,
        message: String::new(),
        retryable: false,
    };
    error.should_queue_to_wal()
}

/// Keeps a copy of the last injected context for `ov-agy status` and audits, like the Claude
/// Code plugin's `last_inject.md`.
pub(crate) fn record_injection(cfg: &ResolvedConfig, source: &str, message: &str) {
    let body = format!(
        "<!-- source={source} at={} -->\n{message}\n",
        config::now_epoch_ms()
    );
    let path = cfg.state_dir.join("last-inject.md");
    if config::ensure_private_dir(&cfg.state_dir).is_ok() {
        if let Ok(mut file) =
            config::open_private_file(&path, config::PrivateOpenMode::TruncateWrite)
        {
            let _ = std::io::Write::write_all(&mut file, body.as_bytes());
        }
    }
}

/// agy has no `SessionEnd`: a new session is the moment to commit conversations that went
/// idle. The sweep runs detached so it never delays the session that is starting.
fn start_idle_sweep(cfg: &ResolvedConfig, conversation_id: Option<&str>, workspace: Option<&str>) {
    if !cfg.auto_capture || !cfg.idle_sweep || !crate::sweep::claim_sweep_slot(cfg) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("sweep");
    if let Some(id) = conversation_id.map(str::trim).filter(|id| !id.is_empty()) {
        cmd.arg("--exclude").arg(id);
    }
    if let Some(ws) = workspace {
        cmd.arg("--cwd").arg(ws);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    super::stop::detach_from_hook_process_group(&mut cmd);
    let spawned = cmd.spawn().map(|child| child.id());
    cfg.log_debug(
        "hook.session_start",
        "sweep_spawned",
        json!({ "pid": spawned.as_ref().ok(), "error": spawned.err().map(|e| e.to_string()) }),
    );
}
