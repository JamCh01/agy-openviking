//! Binary entrypoint for `ov-agy` implementing the two-tier synchronous/async runtime split.

mod agy_index;
mod archives;
mod cli;
mod client;
mod config;
mod data_dirs;
mod doctor;
mod forget;
mod git_peer;
mod hooks;
mod import;
mod learned;
mod mcp_proxy;
mod output;
mod recall_preview;
mod redact;
mod redact_preview;
mod retry;
mod rule_search;
mod setup;
mod startup;
mod status;
mod statusline;
mod sweep;
mod tls;
mod update;
mod wal;
mod wire;
mod worker;

use std::future::Future;
use std::io::{self, Read, Write};

use clap::Parser;
use serde::Serialize;
use serde_json::json;
use tokio::runtime::{Builder, Runtime};

use crate::cli::{Cli, Command, HookEvent};
use crate::wire::InjectOutput;

/// Entrypoint intentionally omits `#[tokio::main]`:
/// - `hook pre-tool` and `hook stop` run on a zero-Tokio synchronous fast path (`< 1ms`);
///   `statusline` needs no runtime either.
/// - Async subcommands construct a single-threaded `new_current_thread` Tokio runtime.
fn main() {
    let cli = match Cli::try_parse() {
        Ok(parsed) => parsed,
        Err(err) => {
            let _ = err.print();
            std::process::exit(err.exit_code());
        }
    };

    match cli.command {
        Command::Hook { event } => run_hook_fail_open(event),
        Command::McpProxy => {
            if let Ok(runtime) = build_single_thread_runtime() {
                if let Err(err) = runtime.block_on(mcp_proxy::run()) {
                    config::debug_log_from_env(
                        "mcp_proxy",
                        "fatal_error",
                        json!({ "error": err.to_string() }),
                    );
                }
            }
        }
        Command::Worker(args) => {
            if let Ok(runtime) = build_single_thread_runtime() {
                if let Err(err) = runtime.block_on(worker::run(args)) {
                    config::debug_log_from_env(
                        "worker",
                        "fatal_error",
                        json!({ "error": err.to_string() }),
                    );
                }
            }
        }
        Command::Sweep(args) => {
            if let Ok(runtime) = build_single_thread_runtime() {
                if let Err(err) = runtime.block_on(sweep::run(args)) {
                    config::debug_log_from_env(
                        "sweep",
                        "fatal_error",
                        json!({ "error": err.to_string() }),
                    );
                }
            }
        }
        Command::Doctor(args) => exit_with("doctor", doctor::run(args)),
        Command::Status(args) => exit_with("status", status::run(args)),
        Command::Setup(args) => exit_with("setup", setup::run(args)),
        Command::RuleSearch(args) => exit_with("rule-search", rule_search::run(args)),
        Command::Statusline => statusline::run(),
        Command::Redact(args) => std::process::exit(redact_preview::run(&args)),
        Command::Forget(args) => exit_with("forget", forget::run(args)),
        Command::Recall(args) => exit_with("recall", recall_preview::run(args)),
        Command::Learned(args) => exit_with("learned", learned::run(args)),
        Command::Retry(args) => exit_with("retry", retry::run(args)),
        Command::Import(args) => exit_with("import", import::run(args)),
        Command::Update(args) => exit_with("update", update::run(args)),
    }
}

/// Runs a command that returns its own exit code and exits with it; a runtime that cannot start
/// is exit 1. The process exits while the runtime is alive, so nothing waits for blocking work.
fn exit_with<F: Future<Output = i32>>(command: &str, run: F) -> ! {
    match build_single_thread_runtime() {
        Ok(runtime) => std::process::exit(runtime.block_on(run)),
        Err(err) => {
            let _ = writeln!(
                io::stderr(),
                "ov-agy {command}: cannot start the async runtime: {err}"
            );
            std::process::exit(1);
        }
    }
}

const MAX_HOOK_STDIN_BYTES: u64 = 16 * 1024 * 1024;

fn build_single_thread_runtime() -> io::Result<Runtime> {
    Builder::new_current_thread().enable_all().build()
}

/// Runs an async hook on a fresh runtime and returns its output without waiting for blocking
/// work left behind. The system resolver runs `getaddrinfo` on the runtime's blocking pool: a
/// request deadline gives up on the lookup but cannot stop that thread, and dropping the
/// runtime waits for it. A DNS server that stopped answering would then hold the hook until
/// agy killed it at the hook timeout, long after the hook's own deadline.
fn block_on_hook<F: Future>(future: F) -> io::Result<F::Output> {
    let runtime = build_single_thread_runtime()?;
    let output = runtime.block_on(future);
    runtime.shutdown_background();
    Ok(output)
}

fn read_stdin_string() -> String {
    let mut buf = Vec::new();
    let _ = io::stdin().take(MAX_HOOK_STDIN_BYTES).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Executes lifecycle hooks with fallible error recovery and safe JSON fallbacks (`exit 0`),
/// without relying on `panic::catch_unwind` (compatible with `panic = "abort"`).
fn run_hook_fail_open(event: HookEvent) {
    let raw_stdin = read_stdin_string();

    match event {
        HookEvent::PreTool => {
            let output = hooks::pre_tool::run_sync(&raw_stdin);
            write_stdout_json(&output, "{\"decision\":\"ask\"}");
        }
        HookEvent::PostInvocation => {
            let output = hooks::post_invocation::run_sync(&raw_stdin);
            write_stdout_json(&output, "{}");
        }
        HookEvent::Stop => {
            let out_str = hooks::stop::run_sync(&raw_stdin);
            write_stdout_raw_line(out_str);
        }
        HookEvent::SessionStart => {
            let output = match block_on_hook(hooks::session_start::run(&raw_stdin)) {
                Ok(output) => output,
                Err(err) => {
                    config::debug_log_from_env(
                        "hook.session_start",
                        "runtime_init_error",
                        json!({ "error": err.to_string() }),
                    );
                    InjectOutput::empty()
                }
            };
            write_stdout_json(&output, "{}");
        }
        HookEvent::PreInvocation => {
            let output = match block_on_hook(hooks::pre_invocation::run(&raw_stdin)) {
                Ok(output) => output,
                Err(err) => {
                    config::debug_log_from_env(
                        "hook.pre_invocation",
                        "runtime_init_error",
                        json!({ "error": err.to_string() }),
                    );
                    InjectOutput::empty()
                }
            };
            write_stdout_json(&output, "{}");
        }
    }
}

fn write_stdout_json<T: Serialize>(value: &T, fallback: &str) {
    let serialized = serde_json::to_string(value).unwrap_or_else(|_| fallback.to_string());
    write_stdout_raw_line(&serialized);
}

fn write_stdout_raw_line(line: &str) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::block_on_hook;

    #[test]
    fn hook_output_does_not_wait_for_abandoned_blocking_work() {
        let (release, released) = mpsc::channel::<()>();
        let (report, reported) = mpsc::channel::<bool>();
        let output = block_on_hook(async move {
            // Stands in for a `getaddrinfo` call that a request deadline gave up on. It holds its
            // thread until the test releases it, which happens only after `block_on_hook` has
            // returned. The timeout only turns a regression into a failure instead of a hang.
            drop(tokio::task::spawn_blocking(move || {
                let was_released = released.recv_timeout(Duration::from_secs(30)).is_ok();
                let _ = report.send(was_released);
            }));
            "answered"
        })
        .expect("a current-thread runtime must build");
        let _ = release.send(());
        assert_eq!(output, "answered");
        assert!(
            reported.recv().expect("the blocking task reports back"),
            "the hook waited for the blocking pool until the task gave up"
        );
    }
}
