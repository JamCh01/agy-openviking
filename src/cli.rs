//! Command-line argument definitions for the `ov-agy` binary.

use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Top-level CLI entrypoint for `ov-agy`.
#[derive(Parser, Debug)]
#[command(
    name = "ov-agy",
    version,
    about = "OpenViking context, memory, and MCP bridge plugin for Google Antigravity CLI (agy)"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

/// Supported `ov-agy` subcommands.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Executes an Antigravity CLI lifecycle hook (`stdin` JSON -> `stdout` JSON).
    Hook {
        #[command(subcommand)]
        event: HookEvent,
    },
    /// Runs the stdio <-> Streamable HTTP (`/mcp`) JSON-RPC bridge.
    #[command(name = "mcp-proxy")]
    McpProxy,
    /// Runs the detached background worker for turn capture, sanitization, and WAL replay.
    Worker(WorkerArgs),
    /// Commits idle conversations and retires old state; started detached by `SessionStart`,
    /// because agy has no `SessionEnd` hook.
    Sweep(SweepArgs),
    /// Diagnoses the install, configuration, credentials, server, MCP endpoint and recent
    /// activity. Exits 1 when a check fails (`--json` always exits 0 and reports `ok`).
    Doctor(DoctorArgs),
    /// Shows what the plugin does right now: server, identity, toggles, and the last
    /// injection, recall and capture.
    Status(StatusArgs),
    /// Writes the server url and api key to `ovcli.conf` (merged, backed up, mode 0600)
    /// after checking them against the server.
    Setup(SetupArgs),
    /// Prints the compiled team Rules that apply to a task, from `POST /api/v1/rules/search`.
    /// Exits 1 when the search did not run and 2 for input the server would refuse.
    #[command(name = "rule-search")]
    RuleSearch(RuleSearchArgs),
    /// Prints one line for the status bar of agy's CLI: whether the conversation is captured,
    /// its last recall and the offline queue. Reads agy's JSON on stdin and local files only.
    Statusline,
    /// Prints a text without the credentials `redactSecrets` removes from a captured message,
    /// and counts them by kind on stderr. Works while the setting is off. Exits 2 when the input
    /// cannot be read, is not UTF-8 or is larger than 16 MiB.
    Redact(RedactArgs),
    /// Shows what `OpenViking` keeps of one conversation; with `--yes` deletes it and stops
    /// capturing the conversation. Exits 1 when a step failed and 2 for a wrong id.
    Forget(ForgetArgs),
    /// Runs the recall for a message by hand and explains it: what is sent, how the hits score
    /// and what the hook would inject. Names no conversation and writes nothing. Exits 1 when
    /// the search failed and 2 without a question.
    Recall(RecallArgs),
    /// Shows what each commit of one conversation did to the memories: added, changed, deleted,
    /// nothing, or that its extraction failed or still runs. Changes nothing. Exits 1 when the
    /// server does not answer or has nothing of the conversation, and 2 for a wrong id.
    Learned(LearnedArgs),
    /// Lists the commits whose extraction failed; with `--yes` the server tries them again, one
    /// after the other. Exits 1 when one failed again or it had to stop, and 2 for wrong
    /// arguments.
    Retry(RetryArgs),
    /// Shows which conversations of agy the plugin never captured, such as those from before it
    /// was installed; with `--yes` captures them, the oldest first. Exits 1 when a step failed
    /// and 2 for a wrong id or folder.
    Import(ImportArgs),
    /// Installs the newest release of the plugin in the place of this one. Exits 1 when it cannot
    /// look for one, or when there is one that it cannot install.
    Update(UpdateArgs),
}

/// Lifecycle hook events invoked by `agy`.
#[derive(Subcommand, Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEvent {
    #[command(name = "session-start")]
    SessionStart,
    #[command(name = "pre-invocation")]
    PreInvocation,
    #[command(name = "post-invocation")]
    PostInvocation,
    #[command(name = "pre-tool")]
    PreTool,
    #[command(name = "stop")]
    Stop,
}

/// Arguments for `ov-agy worker`.
#[derive(Args, Debug, Clone, Default)]
pub struct WorkerArgs {
    /// Antigravity conversation identifier.
    #[arg(long = "conversation-id")]
    pub conversation_id: String,

    /// Path to the Antigravity `transcript.jsonl` file.
    #[arg(long = "transcript-path")]
    pub transcript_path: Option<PathBuf>,

    /// Workspace directory path used for configuration and Git `peer` derivation.
    #[arg(long = "cwd")]
    pub cwd: Option<PathBuf>,

    /// Commits whatever is uncommitted, regardless of the token threshold. Used by the sweep
    /// for conversations that went idle, and after a compaction.
    #[arg(long)]
    pub finalize: bool,

    /// Set by the in-process idle sweep, which skips a conversation whose lock is held instead
    /// of waiting for it; not a command-line flag.
    #[arg(skip)]
    pub from_sweep: bool,

    /// The top-level conversation when this one is an agy subagent.
    #[arg(long = "root-conversation-id")]
    pub root_conversation_id: Option<String>,

    /// Asks the server for a summary with the commit, for the model calls after a compaction.
    #[arg(long = "with-summary", hide = true)]
    pub with_summary: bool,
}

/// Arguments for `ov-agy sweep`.
#[derive(Args, Debug, Clone, Default)]
pub struct SweepArgs {
    /// Conversation that is starting now; it is never swept.
    #[arg(long = "exclude")]
    pub exclude: Option<String>,

    /// Workspace of the starting session, used for its own offline-queue replay.
    #[arg(long = "cwd")]
    pub cwd: Option<PathBuf>,
}

/// Arguments for `ov-agy doctor`.
#[derive(Args, Debug, Clone, Default)]
pub struct DoctorArgs {
    /// Emits machine-readable JSON diagnostics.
    #[arg(long)]
    pub json: bool,

    /// Skips live HTTP `/health` and `/mcp` network probes.
    #[arg(long)]
    pub offline: bool,

    /// Per-probe HTTP timeout in milliseconds.
    #[arg(long = "timeout-ms", default_value_t = 3000)]
    pub timeout_ms: u64,

    /// Workspace directory to evaluate (defaults to the current working directory).
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// The agy product whose data directory to read, or `all`. By default the directory an
    /// environment variable names, else the one with this conversation, else that of the product
    /// that was active last.
    #[arg(long, value_enum)]
    pub host: Option<HostArg>,
}

/// Arguments for `ov-agy status`.
#[derive(Args, Debug, Clone, Default)]
pub struct StatusArgs {
    /// Emits machine-readable JSON.
    #[arg(long)]
    pub json: bool,

    /// Skips the `/health` probe.
    #[arg(long)]
    pub offline: bool,

    /// Workspace directory to evaluate (defaults to the current working directory).
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// The agy product whose data directory to read, or `all`. By default the directory an
    /// environment variable names, else the one with this conversation, else that of the product
    /// that was active last.
    #[arg(long, value_enum)]
    pub host: Option<HostArg>,
}

/// Arguments for `ov-agy setup`. Without flags on a terminal it asks for each value.
#[derive(Args, Debug, Clone, Default)]
pub struct SetupArgs {
    /// Server root URL, e.g. `http://127.0.0.1:1933`.
    #[arg(long)]
    pub url: Option<String>,

    /// Reads the api key from the first line of stdin (keeps it out of shell history).
    #[arg(long = "api-key-stdin", conflicts_with = "api_key_env")]
    pub api_key_stdin: bool,

    /// Reads the api key from this environment variable.
    #[arg(long = "api-key-env", value_name = "VAR")]
    pub api_key_env: Option<String>,

    /// Account for servers in trusted mode.
    #[arg(long)]
    pub account: Option<String>,

    /// User for servers in trusted mode.
    #[arg(long)]
    pub user: Option<String>,

    /// Writes without checking the values against the server.
    #[arg(long = "no-verify")]
    pub no_verify: bool,

    /// Never prompts; missing values keep what `ovcli.conf` already has.
    #[arg(long, short = 'y')]
    pub yes: bool,

    /// Shows the merged file (key masked) without writing it.
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

/// Arguments for `ov-agy rule-search`.
#[derive(Args, Debug, Clone, Default)]
pub struct RuleSearchArgs {
    /// The task to check: goal, target scope, planned actions, known facts and open unknowns.
    /// Read from stdin when left out.
    #[arg(long = "task-context", value_name = "TEXT")]
    pub task_context: Option<String>,

    /// How likely a Rule must be to apply, from 0 to 1 (the server uses 0.65 when left out).
    #[arg(long, value_name = "PROBABILITY")]
    pub threshold: Option<f64>,

    /// Prints the server's whole result as JSON.
    #[arg(long)]
    pub json: bool,

    /// Workspace directory to evaluate (defaults to the current working directory).
    #[arg(long)]
    pub cwd: Option<PathBuf>,
}

/// Whose data directory `status` and `doctor` read.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostArg {
    Cli,
    Desktop,
    Ide,
    /// Every product's.
    All,
}

/// Arguments for `ov-agy redact`.
#[derive(Args, Debug, Clone, Default)]
pub struct RedactArgs {
    /// The text file to redact, or `-` for stdin.
    #[arg(value_name = "FILE")]
    pub file: PathBuf,
}

/// Arguments for `ov-agy forget`. Without an id it takes the conversation agy runs the command
/// in, and outside agy it lists the recent ones.
#[derive(Args, Debug, Clone, Default)]
pub struct ForgetArgs {
    /// The conversation, as agy's id or as its session id `agy-<id>`.
    #[arg(value_name = "CONVERSATION_ID")]
    pub conversation_id: Option<String>,

    /// Deletes. Needs the id on the command line; without this flag nothing is changed.
    #[arg(long)]
    pub yes: bool,

    /// Also deletes the memories the conversation created and nobody changed since.
    #[arg(long)]
    pub memories: bool,
}

/// Arguments for `ov-agy recall`.
#[derive(Args, Debug, Clone, Default)]
pub struct RecallArgs {
    /// The message to recall for, as it would be typed in agy. Read from stdin when left out.
    #[arg(value_name = "QUESTION")]
    pub question: Option<String>,

    /// Also prints the text the hook would inject.
    #[arg(long)]
    pub show: bool,

    /// Prints one JSON object instead.
    #[arg(long)]
    pub json: bool,

    /// Workspace directory to evaluate (defaults to the current working directory).
    #[arg(long)]
    pub cwd: Option<PathBuf>,
}

/// Arguments for `ov-agy learned`. Without an id it takes the conversation agy runs the command
/// in, and outside agy it lists the recent ones.
#[derive(Args, Debug, Clone, Default)]
pub struct LearnedArgs {
    /// The conversation, as agy's id or as its session id `agy-<id>`.
    #[arg(value_name = "CONVERSATION_ID")]
    pub conversation_id: Option<String>,

    /// Also shows the lines each commit added to a memory and removed from it.
    #[arg(long)]
    pub diff: bool,
}

/// Arguments for `ov-agy retry`. Without an id it takes the conversations of every agy product on
/// this machine.
#[derive(Args, Debug, Clone, Default)]
pub struct RetryArgs {
    /// Only this conversation and its subagents, as agy's id or as its session id `agy-<id>`.
    #[arg(value_name = "CONVERSATION_ID")]
    pub conversation_id: Option<String>,

    /// How many days to look back without an id, 7 when not given.
    #[arg(long, value_name = "N", conflicts_with = "conversation_id",
          value_parser = clap::value_parser!(u64).range(1..=365))]
    pub days: Option<u64>,

    /// Retries at most N of them, the oldest first.
    #[arg(long, value_name = "N")]
    pub limit: Option<NonZeroUsize>,

    /// Tries them again. Without it the command only lists them.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments for `ov-agy import`.
#[derive(Args, Debug, Clone, Default)]
pub struct ImportArgs {
    /// Only these conversations, as agy's ids.
    #[arg(value_name = "CONVERSATION_ID")]
    pub conversation_ids: Vec<String>,

    /// Only the conversations that ran in this folder or below it.
    #[arg(long, value_name = "DIR")]
    pub folder: Option<PathBuf>,

    /// Imports at most N of them in one run, 5 when not given.
    #[arg(long, value_name = "N", conflicts_with = "conversation_ids")]
    pub limit: Option<NonZeroUsize>,

    /// Imports them. Without this flag nothing is sent.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments for `ov-agy update`.
#[derive(Args, Debug, Clone, Default)]
pub struct UpdateArgs {
    /// Only says whether there is a newer version.
    #[arg(long)]
    pub check: bool,

    /// Started by `SessionStart`: prints nothing, and installs only with `updates: auto`.
    #[arg(long, hide = true, conflicts_with = "check")]
    pub background: bool,
}
