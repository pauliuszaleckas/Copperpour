//! Local Freerouting MCP orchestration.
//!
//! Copperpour deliberately does not reimplement the router. It starts the local
//! Freerouting JAR in its documented headless stdio MCP mode, follows the
//! server's routing state machine, and returns only compact job evidence.

use crate::mcp::error::ToolErrorKind;
use crate::tools::{cli_refusal::prepare_output_folder, extension_is};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Map, Number, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout};

#[cfg(test)]
use std::sync::atomic::{AtomicU32, Ordering};

#[cfg(test)]
static LAST_CHILD_PID: AtomicU32 = AtomicU32::new(0);

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
pub(super) const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

#[cfg(all(test, unix))]
#[derive(Clone, Copy, Default)]
pub(super) struct TestTimings {
    pub(super) poll_interval: Option<Duration>,
    pub(super) overall_timeout: Option<Duration>,
    pub(super) shutdown_timeout: Option<Duration>,
}

#[cfg(all(test, unix))]
tokio::task_local! {
    static TEST_TIMINGS: TestTimings;
}

#[cfg(all(test, unix))]
pub(super) async fn with_test_timings<T>(
    timings: TestTimings,
    future: impl std::future::Future<Output = T>,
) -> T {
    TEST_TIMINGS.scope(timings, future).await
}

fn effective_poll_interval(configured: Duration) -> Duration {
    #[cfg(all(test, unix))]
    if let Ok(Some(override_duration)) = TEST_TIMINGS.try_with(|t| t.poll_interval) {
        return override_duration;
    }
    configured
}

fn effective_overall_timeout(configured: Duration) -> Duration {
    #[cfg(all(test, unix))]
    if let Ok(Some(override_duration)) = TEST_TIMINGS.try_with(|t| t.overall_timeout) {
        return override_duration;
    }
    configured
}

fn effective_shutdown_timeout() -> Duration {
    #[cfg(all(test, unix))]
    if let Ok(Some(override_duration)) = TEST_TIMINGS.try_with(|t| t.shutdown_timeout) {
        return override_duration;
    }
    SHUTDOWN_TIMEOUT
}

/// Polls in a row that may go unanswered before the job is given up. A busy
/// JVM (garbage collection, a starved CPU) can stop answering for minutes in
/// the middle of a long route; the overall timeout still bounds the wait.
const MAX_MISSED_POLLS: u32 = 10;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_SES_BYTES: u64 = 512 * 1024 * 1024;

/// JVM flag keeping Freerouting off the macOS window server (no Dock icon).
/// `--gui.enabled=false` alone does not prevent AWT from registering.
pub(crate) const JAVA_HEADLESS_ARG: &str = "-Djava.awt.headless=true";

/// The loopback ports one Freerouting listens on. Its stdio transport calls
/// its own HTTP servers, so on ports shared with another Freerouting it fails
/// to start, or its job runs in the other process and dies with it (#2023).
#[derive(Debug, Clone, Copy)]
struct ServerPorts {
    api: u16,
    mcp: u16,
}

impl ServerPorts {
    /// Two ports free now, both held until both are known so they differ.
    /// Freerouting binds them itself, so another program can still take one
    /// first; the launch then fails as it does for any port in use.
    fn free() -> Result<Self> {
        let reserve = || {
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                .context("find a free loopback port for Freerouting")
        };
        let (api, mcp) = (reserve()?, reserve()?);
        Ok(Self {
            api: api.local_addr()?.port(),
            mcp: mcp.local_addr()?.port(),
        })
    }
}

fn server_arguments(ports: ServerPorts) -> [String; 8] {
    [
        "--api_server.enabled=true".to_string(),
        "--api_server.authentication.enabled=false".to_string(),
        format!("--api_server-endpoints=http://127.0.0.1:{}", ports.api),
        "--mcp_server.enabled=true".to_string(),
        "--mcp_server.authentication.enabled=false".to_string(),
        format!("--mcp_server-endpoints=http://127.0.0.1:{}", ports.mcp),
        "--mcp_server.stdio=true".to_string(),
        "--gui.enabled=false".to_string(),
    ]
}

const REQUIRED_TOOLS: &[&str] = &[
    "create_session",
    "enqueue_job",
    "upload_job_input_from_local_file",
    "start_job",
    "get_job_details",
    "download_job_output_to_local_file",
];

#[derive(Debug, Clone)]
pub struct RouteSettings {
    pub max_passes: Option<u32>,
    pub optimizer_enabled: Option<bool>,
    pub job_timeout_seconds: Option<u64>,
    /// Once routing is complete and the optimizer has started, how long to let
    /// it run before taking the best board so far and stopping the job.
    pub optimize_seconds: Option<u64>,
    /// Freerouting's `optimizer.max_passes` (its default is 100).
    pub optimizer_max_passes: Option<u32>,
    /// Freerouting's `optimizer.improvement_threshold`, in percent: the
    /// optimizer stops after a pass that improves less (its default is 2.5).
    pub optimizer_improvement_threshold: Option<f64>,
    /// Freerouting's `plane_nets`: nets to mark as power-plane nets (plane
    /// routing mode, cheaper vias to the plane). A `(plane ...)` declared in
    /// the DSN already sets the same flag on its net.
    pub plane_nets: Option<Vec<String>>,
    /// Freerouting's `plane_as_obstacle`: whether copper pours block foreign
    /// traces (its default is false).
    pub plane_as_obstacle: Option<bool>,
    /// Any of Freerouting's router settings, in its JSON shape
    /// (`get_effective_settings`), passed through as given. The named fields
    /// above are merged on top and win.
    pub router_settings: Option<Map<String, Value>>,
    pub poll_interval: Duration,
    pub overall_timeout: Duration,
}

#[derive(Debug, Clone, Serialize)]
pub struct RouteEvidence {
    pub session_id: String,
    pub job_id: String,
    pub final_state: String,
    pub poll_count: u32,
    pub elapsed_seconds: f64,
    pub ses_bytes: u64,
    pub server_protocol_version: String,
    pub diagnostics_path: Option<String>,
    /// Why Freerouting's stderr could not be saved at `diagnostics_path`,
    /// e.g. a file of that name appeared during the run. The routed board is
    /// delivered all the same.
    pub diagnostics_error: Option<String>,
    /// Last activity read from Freerouting's log, e.g.
    /// "fanout pass 1: 354 fanned out, 8 not routed" or
    /// "pass 17: 0 unrouted, 218 violations".
    pub last_activity: Option<String>,
    /// Whether the sent settings were read back from
    /// `get_effective_settings`. When false, nothing was compared, so a
    /// setting that did not take went unnoticed.
    pub settings_checked: bool,
    /// Connections still unrouted when the job ended (or, for
    /// `OVERALL_TIMEOUT`, when its board was taken), from the last count in
    /// Freerouting's log, which can differ from the SES; None when the log
    /// could not be read.
    pub unrouted: Option<u64>,
    /// Freerouting's log file the count was looked for in; None when no
    /// location could be worked out.
    pub freerouting_log: Option<String>,
    /// Project design rules sent but not applied, e.g. a key an older JAR
    /// does not have (`hole_to_hole_um` in 2.5.0), or a pad-only custom
    /// rules file it cannot take, as "path: reason".
    pub project_rules_not_applied: Vec<String>,
    /// Freerouting's own `validation_warnings` for the effective settings.
    pub settings_warnings: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct BridgeProbe {
    pub native_mcp_available: bool,
    pub bridge_available: bool,
    pub server_protocol_version: Option<String>,
    pub tool_count: usize,
    pub diagnostics: Option<String>,
    pub error: Option<String>,
}

pub(super) async fn probe_local(jar: &Path, java: &Path) -> BridgeProbe {
    let mut client = match LocalMcpClient::start(jar, java).await {
        Ok(client) => client,
        Err(error) => {
            return BridgeProbe {
                native_mcp_available: false,
                bridge_available: false,
                server_protocol_version: None,
                tool_count: 0,
                diagnostics: None,
                error: Some(format!("{error:#}")),
            };
        }
    };
    let server_protocol_version = Some(client.server_protocol_version.clone());
    let contract = async {
        let tools = client.list_tools().await?;
        validate_tool_contracts(&tools)?;
        let missing = REQUIRED_TOOLS
            .iter()
            .filter(|name| !tools.contains_key(**name))
            .copied()
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            bail!(
                "Freerouting MCP is missing required tool(s): {}",
                missing.join(", ")
            );
        }
        Ok::<usize, anyhow::Error>(tools.len())
    }
    .await;
    let diagnostics = client.close().await;
    match contract {
        Ok(tool_count) => BridgeProbe {
            native_mcp_available: true,
            bridge_available: true,
            server_protocol_version,
            tool_count,
            diagnostics: (!diagnostics.is_empty()).then_some(diagnostics),
            error: None,
        },
        Err(error) => BridgeProbe {
            native_mcp_available: true,
            bridge_available: false,
            server_protocol_version,
            tool_count: 0,
            diagnostics: (!diagnostics.is_empty()).then_some(diagnostics),
            error: Some(format!("{error:#}")),
        },
    }
}

/// The KiCad project's custom rules file (`.kicad_dru`), handed to
/// Freerouting unchanged with the DSN, which does not carry its rules.
#[derive(Debug, Clone)]
pub struct CustomRulesFile {
    pub path: PathBuf,
    /// Why a route could break one of its rules; None when every rule binds
    /// only pads, which routing never creates or changes.
    pub breakable: Option<String>,
}

/// Route `dsn` with the caller's `settings`. `project_rules` are the
/// Freerouting settings read from the KiCad project's design rules
/// ([`project_route_rules`]), sent under `settings`. A project rule the JAR
/// does not apply is reported, not refused: the caller did not ask for it.
/// `custom_rules` goes to a JAR that lists `upload_job_kicad_file`; a JAR
/// that does not is refused it unless no route can break its rules.
pub async fn route_local(
    jar: &Path,
    dsn: &Path,
    ses_output: &Path,
    settings: &RouteSettings,
    project_rules: &Map<String, Value>,
    custom_rules: Option<&CustomRulesFile>,
) -> Result<RouteEvidence> {
    validate_inputs(jar, dsn, ses_output, settings)?;
    let java = crate::java_runtime::java_executable();
    check_route_java(jar, &java).await?;
    // The routed board would be lost if the folder took no file (#2040).
    prepare_output_folder(ses_output).map_err(|error| {
        ses_directory_error(copperpour_sexp::writer::parent_directory(ses_output), error)
    })?;
    let temporary = temporary_output_path(ses_output)?;
    if temporary.exists() {
        bail!(
            "temporary SES output already exists: {}",
            temporary.display()
        );
    }

    let held = held_board_path(&temporary);
    // Dropped after the client (declared before it): the client's drop kills
    // the child without waiting for it, so a call cancelled mid-run leaves no
    // scratch file but for a write the child had already issued.
    let mut scratch = Scratch {
        temporary: temporary.clone(),
        held: held.clone(),
        keep_temporary: false,
        keep_held: false,
    };
    let mut client = LocalMcpClient::start(jar, &java).await?;
    let started = Instant::now();
    let mut board_taken = HeldBoard::default();
    let outcome = timeout(
        effective_overall_timeout(settings.overall_timeout),
        run_state_machine(
            &mut client,
            dsn,
            &temporary,
            settings,
            project_rules,
            custom_rules,
            started,
            &mut board_taken,
        ),
    )
    .await;
    let elapsed = started.elapsed();
    // Closed before the held board is moved: a download cut off by the
    // overall timeout may still be writing `temporary` until the child is gone,
    // which `close` waits for up to `SHUTDOWN_TIMEOUT`.
    let diagnostics = client.close().await;
    let route_result = match outcome {
        Ok(result) => result,
        Err(_) => {
            board_at_overall_timeout(board_taken, &mut scratch, elapsed, settings.overall_timeout)
        }
    };
    // The routing decides the call, not the log: a log that appeared during
    // the run is reported, and the board is still delivered (or, on a failed
    // run, the temporary SES still removed). A refusal of the caller's
    // settings or input writes none: the answer does not name one, and the
    // corrected call would be refused for the file it left.
    let refused = route_result.as_ref().err().is_some_and(|error| {
        SettingsNotApplied::in_error(error).is_some() || InputRefused::in_error(error).is_some()
    });
    let (diagnostics_path, diagnostics_error) = if refused {
        (None, None)
    } else {
        match write_diagnostics(ses_output, &diagnostics).await {
            Ok(path) => (path, None),
            Err(error) => (None, Some(format!("{error:#}"))),
        }
    };

    // with_stderr_tail rebuilds the error as text. A refusal of the caller's
    // settings or of its custom rules file keeps its type for the handler,
    // which answers it as invalid_argument or plan_blocked; Freerouting's
    // stderr, or why it was not saved, has nothing to add to it.
    let result = route_result.map_err(|error| {
        if SettingsNotApplied::in_error(&error).is_some()
            || InputRefused::in_error(&error).is_some()
        {
            return error;
        }
        // A timeout still needs the diagnostic tail, unlike a settings refusal.
        let no_board = error.is::<NoBoardAtTimeout>();
        let error = match &diagnostics_error {
            Some(reason) => anyhow::anyhow!("{error:#} (Freerouting stderr not saved: {reason})"),
            None => error,
        };
        let error = with_stderr_tail(error, &diagnostics, diagnostics_path.as_deref());
        if no_board {
            NoBoardAtTimeout(error.to_string()).into()
        } else {
            error
        }
    });
    let evidence = match result {
        Ok(evidence) => evidence,
        Err(error) => {
            let _ = tokio::fs::remove_file(&temporary).await;
            return Err(error);
        }
    };

    let ses_bytes = deliver_routed_board(&mut scratch, &temporary, ses_output).await?;
    Ok(RouteEvidence {
        ses_bytes,
        diagnostics_path,
        diagnostics_error,
        ..evidence
    })
}

/// A folder the caller's `ses_output_path` cannot have or write to is theirs
/// to correct; any other failure stays unexpected.
fn ses_directory_error(directory: &Path, error: std::io::Error) -> anyhow::Error {
    use std::io::ErrorKind;
    let message = format!(
        "cannot write to SES output directory {}: {error}",
        directory.display()
    );
    match error.kind() {
        ErrorKind::PermissionDenied
        | ErrorKind::ReadOnlyFilesystem
        | ErrorKind::NotADirectory
        | ErrorKind::AlreadyExists => InputRefused::invalid("ses_output_path", message).into(),
        _ => anyhow::anyhow!(message),
    }
}

/// The board in the temporary SES, checked, parsed and written to
/// `ses_output`, and the temporary SES removed. A failure to read, parse or
/// write the board leaves the temporary SES in place, the only copy of the
/// board, and its error names it; a call dropped inside this function removes
/// it with the other scratch files. Returns the size of the board.
async fn deliver_routed_board(
    scratch: &mut Scratch,
    temporary: &Path,
    ses_output: &Path,
) -> Result<u64> {
    let metadata = tokio::fs::metadata(temporary)
        .await
        .with_context(|| format!("Freerouting did not create {}", temporary.display()))?;
    if metadata.len() == 0 || metadata.len() > MAX_SES_BYTES {
        let _ = tokio::fs::remove_file(temporary).await;
        bail!(
            "Freerouting SES size {} is outside the supported range 1..={MAX_SES_BYTES}",
            metadata.len()
        );
    }
    let ses_source = tokio::fs::read_to_string(temporary)
        .await
        .with_context(|| format!("read Freerouting SES {}", temporary.display()))
        .inspect_err(|_| scratch.keep_temporary = true)?;
    let tree = copperpour_sexp::parse_sexp(&ses_source)
        .with_context(|| format!("parse Freerouting SES output {}", temporary.display()))
        .inspect_err(|_| scratch.keep_temporary = true)?;
    if tree.head() != Some("session") {
        let _ = tokio::fs::remove_file(temporary).await;
        bail!("Freerouting output is not a Specctra SES session");
    }
    copperpour_sexp::write_new_atomic(ses_output, &ses_source)
        .with_context(|| {
            format!(
                "create SES output {} (the routed board is in {})",
                ses_output.display(),
                temporary.display()
            )
        })
        .inspect_err(|_| scratch.keep_temporary = true)?;
    tokio::fs::remove_file(temporary)
        .await
        .with_context(|| format!("remove temporary SES {}", temporary.display()))?;
    Ok(metadata.len())
}

/// What the poll loop keeps for the overall timeout.
#[derive(Default)]
struct HeldBoard {
    /// The evidence taken with the last board held, if one was.
    evidence: Option<RouteEvidence>,
    /// Whether that board is the one downloaded at the optimizer bound, left
    /// in `temporary` while `cancel_job` is awaited, not in `held`.
    in_temporary: bool,
    /// Why the last attempt to take a board failed, for the error of a call
    /// that never held one.
    failure: Option<String>,
    /// The job at the last answered poll ([`JobProgress::describe`]), for the
    /// same error.
    last_seen: Option<String>,
}

/// The scratch files of a call, removed when it ends or is dropped, but for the
/// copy of a routed board that could not be delivered: `keep_temporary` (the
/// board read from the job's output) and `keep_held` (the board held, which
/// could not be moved) leave that file, as the only copy of the board.
struct Scratch {
    temporary: PathBuf,
    held: PathBuf,
    keep_temporary: bool,
    keep_held: bool,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if !self.keep_held {
            let _ = std::fs::remove_file(&self.held);
        }
        if !self.keep_temporary {
            let _ = std::fs::remove_file(&self.temporary);
        }
    }
}

/// Only a timeout without a board (the call's or the job's own), never a
/// failure to deliver one.
#[derive(Debug)]
pub(super) struct NoBoardAtTimeout(String);

impl std::fmt::Display for NoBoardAtTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoBoardAtTimeout {}

/// The answer at the overall timeout when the call did not get the job's final
/// output: the last board taken, moved from `scratch.held` to
/// `scratch.temporary` for the checks a finished job's output goes through
/// (the optimizer bound's board is there already), else the overall timeout's
/// error, with why no board was held when a download said so and where the job
/// stood at the last answered poll. `held` is only ever replaced by a whole
/// board, so it is never half written, and a download cut off by the timeout
/// leaves it as it was. The evidence is the one taken with the board, with the
/// time the call had run for when the timeout fired. A board that cannot be
/// moved stays in `held`, and the error names it.
fn board_at_overall_timeout(
    board_taken: HeldBoard,
    scratch: &mut Scratch,
    elapsed: Duration,
    overall: Duration,
) -> Result<RouteEvidence> {
    let mut message = format!(
        "Freerouting MCP job exceeded the overall timeout of {} seconds",
        overall.as_secs()
    );
    if let Some(evidence) = board_taken.evidence {
        let moved = if board_taken.in_temporary {
            Ok(())
        } else {
            std::fs::rename(&scratch.held, &scratch.temporary)
        };
        match moved {
            Ok(()) => {
                return Ok(RouteEvidence {
                    elapsed_seconds: elapsed.as_secs_f64(),
                    ..evidence
                });
            }
            Err(error) => {
                scratch.keep_held = true;
                bail!(
                    "{message} and the board held could not be moved to {}: {error}; it stays in {}",
                    scratch.temporary.display(),
                    scratch.held.display()
                );
            }
        }
    }
    message.push_str(" and no board was held");
    if let Some(reason) = board_taken.failure {
        message.push_str(&format!(": {reason}"));
    }
    if let Some(last_seen) = board_taken.last_seen {
        message.push_str(&format!("; the job was last seen {last_seen}"));
    }
    Err(NoBoardAtTimeout(message).into())
}

/// `error` first, then the end of Freerouting's stderr: its banner and
/// warnings run to thousands of characters, with the cause at the end. `full`
/// names the file that holds all of it. Without such a file, the header lines
/// of the last stack trace go in front of the tail when the tail leaves them
/// out (see [`stderr_header`]).
fn with_stderr_tail(error: anyhow::Error, diagnostics: &str, full: Option<&str>) -> anyhow::Error {
    if diagnostics.is_empty() {
        return error;
    }
    let header = match full {
        Some(_) => String::new(),
        None => stderr_header(diagnostics)
            .map(|header| format!("{header}\n...\n"))
            .unwrap_or_default(),
    };
    let full = full
        .map(|path| format!(", all of it in {path}"))
        .unwrap_or_default();
    anyhow::anyhow!(
        "{error:#}\nFreerouting stderr, last lines{full}:\n{header}{}",
        stderr_tail(diagnostics)
    )
}

/// The header of the last stack trace that [`stderr_tail`] leaves out: the
/// last line before the tail that names an error, with the line just before
/// it when that one names an error too (Freerouting logs `ERROR  <what>`, then
/// the exception line). Indented lines (frames, `... N more`) and `Caused by:`
/// never count.
/// Each line is cut to 500 characters. `None` when the tail holds every line
/// or no left-out line names an error.
fn stderr_header(diagnostics: &str) -> Option<String> {
    const LINE_CHARS: usize = 500;
    fn names_error(line: &str) -> bool {
        !line.starts_with(char::is_whitespace)
            && !line.starts_with("Caused by:")
            && (line.contains("ERROR") || line.contains("Exception") || line.contains("Error"))
    }
    let lines: Vec<&str> = diagnostics.lines().collect();
    let dropped = &lines[..lines.len().saturating_sub(STDERR_TAIL_LINES)];
    let last = dropped.iter().rposition(|line| names_error(line))?;
    let first = match last.checked_sub(1) {
        Some(previous) if names_error(dropped[previous]) => previous,
        _ => last,
    };
    Some(
        dropped[first..=last]
            .iter()
            .map(|line| line.chars().take(LINE_CHARS).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// How many lines of Freerouting's stderr an error ends with.
const STDERR_TAIL_LINES: usize = 12;

/// The last 12 lines of `diagnostics`, cut to their last 2000 characters.
fn stderr_tail(diagnostics: &str) -> String {
    const CHARS: usize = 2000;
    let lines: Vec<&str> = diagnostics.lines().collect();
    let tail = lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..].join("\n");
    match tail.char_indices().rev().nth(CHARS - 1) {
        Some((start, _)) => format!("...{}", &tail[start..]),
        None => tail,
    }
}

fn diagnostics_path(ses_output: &Path) -> PathBuf {
    ses_output.with_extension("freerouting.log")
}

async fn write_diagnostics(output: &Path, diagnostics: &str) -> Result<Option<String>> {
    if diagnostics.is_empty() {
        return Ok(None);
    }
    let path = diagnostics_path(output);
    if path.exists() {
        bail!(
            "Freerouting diagnostics output already exists: {}",
            path.display()
        );
    }
    copperpour_sexp::write_new_atomic(&path, diagnostics)
        .with_context(|| format!("create Freerouting diagnostics {}", path.display()))?;
    Ok(Some(path.display().to_string()))
}

fn validate_inputs(
    jar: &Path,
    dsn: &Path,
    ses_output: &Path,
    settings: &RouteSettings,
) -> Result<()> {
    if !jar.is_file() {
        bail!("Freerouting JAR does not exist: {}", jar.display());
    }
    let dsn_refusal = || format!("DSN input must be an existing .dsn file: {}", dsn.display());
    if !dsn.is_file() {
        return Err(InputRefused::new(ToolErrorKind::file_not_found(dsn), dsn_refusal()).into());
    }
    if !extension_is(dsn, "dsn") {
        return Err(InputRefused::invalid("dsn_path", dsn_refusal()).into());
    }
    if !extension_is(ses_output, "ses") {
        return Err(InputRefused::invalid(
            "ses_output_path",
            "SES output must have the .ses extension".to_string(),
        )
        .into());
    }
    if ses_output.exists() {
        return Err(InputRefused::existing(
            ses_output,
            format!("SES output already exists: {}", ses_output.display()),
        )
        .into());
    }
    // write_diagnostics refuses to replace this file, but only once routing is
    // over: refuse now rather than after a run that can take many minutes.
    let diagnostics = diagnostics_path(ses_output);
    if diagnostics.exists() {
        return Err(InputRefused::existing(
            &diagnostics,
            format!(
                "Freerouting diagnostics output already exists: {}",
                diagnostics.display()
            ),
        )
        .into());
    }
    if let Some(max_passes) = settings.max_passes
        && !(1..=100).contains(&max_passes)
    {
        bail!("max_passes must be between 1 and 100");
    }
    if settings.poll_interval < Duration::from_secs(2)
        || settings.poll_interval > Duration::from_secs(5)
    {
        bail!("poll interval must be between 2 and 5 seconds");
    }
    let minimum_overall_timeout = if cfg!(test) {
        Duration::from_millis(1)
    } else {
        Duration::from_secs(10)
    };
    if settings.overall_timeout < minimum_overall_timeout
        || settings.overall_timeout > Duration::from_secs(86_400)
    {
        bail!("overall timeout must be between 10 and 86400 seconds");
    }
    if settings
        .job_timeout_seconds
        .is_some_and(|seconds| seconds == 0 || seconds > 86_400)
    {
        bail!("job_timeout_seconds must be between 1 and 86400");
    }
    if settings
        .optimize_seconds
        .is_some_and(|seconds| seconds > MAX_OPTIMIZE_SECONDS)
    {
        bail!("optimize_seconds must be between 0 and {MAX_OPTIMIZE_SECONDS}");
    }
    if let Some(message) = settings.optimize_seconds.and_then(|optimize| {
        overall_timeout_too_short(settings.overall_timeout.as_secs(), optimize)
    }) {
        bail!("{message}");
    }
    if settings
        .optimizer_max_passes
        .is_some_and(|passes| !(1..=100).contains(&passes))
    {
        bail!("optimizer_max_passes must be between 1 and 100");
    }
    if settings
        .optimizer_improvement_threshold
        .is_some_and(|percent| !(0.0..=100.0).contains(&percent))
    {
        bail!("optimizer_improvement_threshold must be between 0 and 100 (percent)");
    }
    if settings
        .optimizer_improvement_threshold
        .is_some_and(threshold_read_as_fraction)
    {
        bail!("optimizer_improvement_threshold {THRESHOLD_READ_AS_FRACTION}");
    }
    if settings.optimizer_improvement_threshold.is_none()
        && settings
            .router_settings
            .as_ref()
            .and_then(router_settings_threshold)
            .is_some_and(threshold_read_as_fraction)
    {
        bail!("{ROUTER_SETTINGS_THRESHOLD} {THRESHOLD_READ_AS_FRACTION}");
    }
    let negative = negative_settings_sent(settings);
    if !negative.is_empty() {
        bail!("{}", negative_settings_message(&negative));
    }
    Ok(())
}

async fn check_route_java(jar: &Path, java: &Path) -> Result<()> {
    // Use the temporary directory for possible JVM crash reports. The
    // prerequisite check must not create even the Freerouting state directory.
    let mut command = routing_java_command(java, None);
    let found = match super::java_version(&mut command).await {
        Ok(output) if output.status.success() => {
            crate::java_runtime::java_release(&super::command_output(&output))
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Err(InputRefused::java_prerequisite(format!(
                "Could not launch Java at {}. Install a JDK, or point JAVA_HOME at one.",
                java.display()
            ))
            .into());
        }
        // An inconclusive probe does not establish a missing prerequisite.
        // Let the real Freerouting launch report its own failure, if any.
        _ => None,
    };
    if let Some(found) = found
        && let Some(required) =
            crate::java_runtime::required_java_release(jar).filter(|required| found < *required)
    {
        return Err(InputRefused::java_prerequisite(super::old_java_message(
            java, found, required,
        ))
        .into());
    }
    Ok(())
}

/// Why a negative `router_settings` number is refused.
pub(crate) const NEGATIVE_SETTING: &str = "must not be negative: Freerouting takes a negative cost, count or distance without a \
     warning and routes with it, and none of its settings has a meaning below zero";

/// Every number below zero that `router_settings` would send, as its path
/// (`router_settings.scoring.via_costs`) and value. A value that a named
/// argument replaces is not sent, so it is not reported.
pub(crate) fn negative_settings_sent(settings: &RouteSettings) -> Vec<(String, Number)> {
    // Mirrors merge_into: an object over an object merges key by key, and
    // anything else in the named settings replaces the whole router_settings
    // value at that path.
    fn walk(value: &Value, named: Option<&Value>, path: &str, out: &mut Vec<(String, Number)>) {
        if let Some(named) = named
            && !(named.is_object() && value.is_object())
        {
            return;
        }
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    let named = named.and_then(|named| named.get(key));
                    walk(value, named, &format!("{path}.{key}"), out);
                }
            }
            Value::Array(items) => {
                for (index, value) in items.iter().enumerate() {
                    walk(value, None, &format!("{path}[{index}]"), out);
                }
            }
            Value::Number(number) if number.as_f64().is_some_and(|n| n < 0.0) => {
                out.push((path.to_string(), number.clone()))
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Some(router_settings) = &settings.router_settings {
        let named = Value::Object(named_settings(settings));
        walk(
            &Value::Object(router_settings.clone()),
            Some(&named),
            "router_settings",
            &mut out,
        );
    }
    out
}

/// The refusal for what [`negative_settings_sent`] found, naming each path.
pub(crate) fn negative_settings_message(negative: &[(String, Number)]) -> String {
    let listed: Vec<String> = negative
        .iter()
        .map(|(path, value)| format!("{path} is {value}"))
        .collect();
    format!(
        "{}. A router setting {NEGATIVE_SETTING}. Nothing was routed.",
        listed.join("; ")
    )
}

/// Where `router_settings` carries the optimizer's improvement threshold.
pub(crate) const ROUTER_SETTINGS_THRESHOLD: &str =
    "router_settings.optimizer.improvement_threshold";

/// The improvement threshold `router_settings` would send, if it sets one.
/// It is sent only when `optimizer_improvement_threshold` is not given.
pub(crate) fn router_settings_threshold(router_settings: &Map<String, Value>) -> Option<f64> {
    router_settings
        .get("optimizer")?
        .get("improvement_threshold")?
        .as_f64()
}

/// The settings Freerouting did not apply, each as `"path: not a Freerouting
/// setting"` or `"path: sent X, effective Y"`. Carried in the error of a run
/// refused before `start_job`, so the handler can report `invalid_argument`
/// on `router_settings` by downcasting rather than by reading the message.
#[derive(Debug)]
pub(crate) struct SettingsNotApplied(pub(crate) Vec<String>);

impl std::fmt::Display for SettingsNotApplied {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Freerouting did not apply these settings, nothing was routed: {}",
            self.0.join("; ")
        )
    }
}

impl std::error::Error for SettingsNotApplied {}

impl SettingsNotApplied {
    /// The [`SettingsNotApplied`] `error` carries, context added or not.
    pub(crate) fn in_error(error: &anyhow::Error) -> Option<&Self> {
        error.downcast_ref::<Self>()
    }
}

/// A path or prerequisite the caller can correct before starting Freerouting,
/// with the kind the handler reports it as.
#[derive(Debug)]
pub(crate) struct InputRefused {
    pub(crate) kind: ToolErrorKind,
    message: String,
}

impl InputRefused {
    fn new(kind: ToolErrorKind, message: String) -> Self {
        Self { kind, message }
    }

    fn invalid(field: &str, message: String) -> Self {
        let kind = ToolErrorKind::InvalidArgument {
            field: field.to_string(),
            reason: message.clone(),
        };
        Self::new(kind, message)
    }

    fn java_prerequisite(message: String) -> Self {
        let detail = message.trim_end_matches('.').to_string();
        let kind = ToolErrorKind::PlanBlocked {
            operation: "route_specctra_dsn".to_string(),
            reasons: vec![message],
        };
        Self::new(kind, detail)
    }

    /// An output path that already exists, which a run never replaces.
    fn existing(path: &Path, message: String) -> Self {
        let paths = vec![copperpour_sexp::paths::display_path(path)];
        Self::new(ToolErrorKind::Conflict { paths }, message)
    }

    /// The [`InputRefused`] `error` carries.
    pub(crate) fn in_error(error: &anyhow::Error) -> Option<&Self> {
        error.downcast_ref::<Self>()
    }
}

impl std::fmt::Display for InputRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for InputRefused {}

/// Freerouting 2.5's `BatchOptimizer` reads an improvement threshold above 0
/// and below 0.1 as a fraction and multiplies it by 100, so such a value never
/// runs as given. 0 runs as given.
pub(crate) fn threshold_read_as_fraction(percent: f64) -> bool {
    percent > 0.0 && percent < 0.1
}

/// Why a threshold for which [`threshold_read_as_fraction`] holds is refused.
pub(crate) const THRESHOLD_READ_AS_FRACTION: &str = "above 0 and below 0.1 is refused: Freerouting reads such a value as a fraction and \
     multiplies it by 100, so 0.05 would run as 5%. Pass 0, or a percentage of at least 0.1";

/// The overall timeout for routing alone, when `optimize_seconds` is not given.
pub(crate) const DEFAULT_OVERALL_TIMEOUT_SECONDS: u64 = 900;
/// The longest overall timeout, explicit or by default.
pub(crate) const MAX_OVERALL_TIMEOUT_SECONDS: u64 = 86_400;
/// `final_state` of a call that returned the last board it took, because the
/// overall timeout was reached before the job's final output.
pub(crate) const OVERALL_TIMEOUT: &str = "OVERALL_TIMEOUT";
/// The longest optimizer window: the overall timeout is at most
/// [`MAX_OVERALL_TIMEOUT_SECONDS`] and must exceed it. The schema's maximum.
pub(crate) const MAX_OPTIMIZE_SECONDS: u64 = MAX_OVERALL_TIMEOUT_SECONDS - 1;

/// The overall timeout of a call without `overall_timeout_seconds`: 900 s for
/// routing, then the optimizer window, which opens only once routing is done.
/// A flat 900 s killed a run whose optimizer was still inside the
/// `optimize_seconds` it had been given.
pub(crate) fn default_overall_timeout_seconds(optimize_seconds: Option<u64>) -> u64 {
    DEFAULT_OVERALL_TIMEOUT_SECONDS
        .saturating_add(optimize_seconds.unwrap_or(0))
        .min(MAX_OVERALL_TIMEOUT_SECONDS)
}

/// Why an overall timeout of `overall` seconds leaves no room for the
/// optimizer window of `optimize` seconds, or `None` when it does.
pub(crate) fn overall_timeout_too_short(overall: u64, optimize: u64) -> Option<String> {
    (overall <= optimize).then(|| {
        format!(
            "overall_timeout_seconds ({overall}) must exceed optimize_seconds ({optimize}): \
             routing comes first, and the optimizer window opens only once it is done"
        )
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_state_machine(
    client: &mut LocalMcpClient,
    dsn: &Path,
    temporary: &Path,
    settings: &RouteSettings,
    project_rules: &Map<String, Value>,
    custom_rules: Option<&CustomRulesFile>,
    started: Instant,
    board_taken: &mut HeldBoard,
) -> Result<RouteEvidence> {
    let tools = client.list_tools().await?;
    validate_tool_contracts(&tools)?;
    let missing = REQUIRED_TOOLS
        .iter()
        .filter(|name| !tools.contains_key(**name))
        .copied()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        bail!(
            "Freerouting MCP is missing required tool(s): {}",
            missing.join(", ")
        );
    }
    // A JAR that lists upload_job_kicad_file takes the rules file as the
    // job's rules. One that does not would route blind to it: refused, unless
    // no route can break its rules.
    let mut rules_not_sent = None;
    let rules_to_send = match custom_rules {
        Some(rules) if tools.contains_key("upload_job_kicad_file") => Some(&rules.path),
        Some(rules) => match &rules.breakable {
            None => {
                rules_not_sent = Some(format!(
                    "{}: not sent, this Freerouting has no upload_job_kicad_file; its rules \
                     bind only pads, which routing cannot break",
                    rules.path.display()
                ));
                None
            }
            Some(reason) => {
                let reason = format!(
                    "this Freerouting cannot take the custom rules file {} (it has no \
                     upload_job_kicad_file, nor has Freerouting 2.6.0 or earlier), and {reason}. \
                     Route with a Freerouting that has it, or route in KiCad",
                    rules.path.display()
                );
                return Err(InputRefused::new(
                    ToolErrorKind::PlanBlocked {
                        operation: "route_specctra_dsn".to_string(),
                        reasons: vec![reason.clone()],
                    },
                    reason,
                )
                .into());
            }
        },
        None => None,
    };
    refuse_routing_left_out_nets_on_old_releases(client.server_version.as_deref(), settings)?;

    let session = client.call_tool("create_session", json!({})).await?;
    let session_id = required_string(&session, &["sessionId", "session_id", "id"], "session id")?;
    let job = client
        .call_tool(
            "enqueue_job",
            json!({ "body": { "session_id": session_id } }),
        )
        .await?;
    let job_id = required_string(&job, &["jobId", "job_id", "id"], "job id")?;
    client
        .call_tool(
            "upload_job_input_from_local_file",
            json!({ "jobId": job_id, "filePath": absolute_utf8(dsn)? }),
        )
        .await?;
    if let Some(rules) = rules_to_send {
        // Given a .kicad_dru path, this tool uploads it as upload_job_kicad_file
        // does: as the job's rules, read on upload, not as its design.
        client
            .call_tool(
                "upload_job_input_from_local_file",
                json!({ "jobId": job_id, "filePath": absolute_utf8(rules)? }),
            )
            .await?;
    }

    // The project rules go under what the caller asked for, which wins.
    let requested = job_settings_body(settings);
    let project_only = project_only_settings(project_rules, &requested);
    let mut job_settings = project_only.clone();
    job_settings.extend(requested.clone());
    let mut settings_checked = false;
    let mut settings_warnings = Vec::new();
    let mut project_rules_not_applied = Vec::new();
    if !job_settings.is_empty() && !tools.contains_key("update_job_settings") {
        if !requested.is_empty() {
            bail!("Freerouting MCP does not expose update_job_settings");
        }
        // Only project rules to send: a JAR that cannot take them still
        // routes, as it did before they were sent, and says what it skipped.
        project_rules_not_applied = project_only
            .keys()
            .map(|key| format!("{key}: not sent, this Freerouting has no update_job_settings"))
            .collect();
    } else if !job_settings.is_empty() {
        client
            .call_tool(
                "update_job_settings",
                json!({ "path": { "jobId": job_id }, "body": job_settings }),
            )
            .await?;
        // Freerouting accepts unknown keys and drops them without a word:
        // read the settings back, and refuse before start_job a run that
        // would ignore part of what was asked.
        if tools.contains_key("get_effective_settings") {
            // Before the job starts, Freerouting 2.6.0 reads the whole board
            // to answer this, which a large board can take longer than a
            // request's timeout to do: the overall timeout bounds it instead.
            let effective = client
                .call_tool_within(
                    "get_effective_settings",
                    json!({ "path": { "jobId": job_id } }),
                    settings.overall_timeout,
                )
                .await?;
            if let Some(effective) = effective_settings(&effective) {
                settings_checked = true;
                // What the caller asked for is checked strictly; a project
                // rule it did not override is only reported.
                project_rules_not_applied = settings_mismatches(&project_only, effective);
                let not_applied = settings_mismatches(&requested, effective);
                if !not_applied.is_empty() {
                    return Err(anyhow::Error::new(SettingsNotApplied(not_applied)));
                }
                settings_warnings = effective
                    .get("validation_warnings")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
        }
    }
    project_rules_not_applied.extend(rules_not_sent);
    client
        .call_tool("start_job", json!({ "path": { "jobId": job_id } }))
        .await?;

    let mut poll_count = 0u32;
    let mut progress = JobProgress::new(&job_id);
    let mut optimizer_bound = OptimizerBound::new(settings.optimize_seconds);
    let mut output_downloaded = false;
    let mut missed_polls = 0u32;
    let held = held_board_path(temporary);
    // What every answer carries, whatever ended the job.
    let evidence = RouteEvidence {
        session_id,
        job_id: job_id.clone(),
        final_state: String::new(),
        poll_count: 0,
        elapsed_seconds: 0.0,
        ses_bytes: 0,
        server_protocol_version: client.server_protocol_version.clone(),
        diagnostics_path: None,
        diagnostics_error: None,
        unrouted: None,
        freerouting_log: progress.log.as_deref().map(|log| log.display().to_string()),
        last_activity: None,
        settings_checked,
        project_rules_not_applied,
        settings_warnings,
    };
    let final_state = loop {
        let details = match client
            .call_tool("get_job_details", json!({ "path": { "jobId": job_id } }))
            .await
        {
            Ok(details) => details,
            // The request already waited its own timeout: poll again at once.
            Err(error) if is_request_timeout(&error) && missed_polls < MAX_MISSED_POLLS => {
                missed_polls += 1;
                progress.report_missed_poll(missed_polls, started);
                continue;
            }
            Err(error) => return Err(error),
        };
        missed_polls = 0;
        poll_count = poll_count.saturating_add(1);
        let state = required_string(&details, &["state", "status"], "job state")?;
        let job = job_in(&details);
        progress.report(&state, job, started);
        board_taken.last_seen = Some(progress.describe(&state, job));
        match JobState::of(&state) {
            JobState::Completed => break "COMPLETED".to_string(),
            JobState::Ended => bail!("Freerouting job {job_id} ended in state {state}"),
            JobState::EndedWithoutOutput => {
                let message = format!(
                    "Freerouting job {job_id} ended in state {state}, which has no downloadable \
                     output; to bound the optimizer, use optimize_seconds rather than \
                     job_timeout_seconds"
                );
                // The job's own time limit is the caller's to raise.
                if state.eq_ignore_ascii_case("TIMED_OUT") {
                    return Err(NoBoardAtTimeout(message).into());
                }
                bail!(message);
            }
            JobState::Running => {}
        }

        // One download a poll. At the optimizer bound a failed download ends
        // the call and a published board stops the job; until Freerouting has
        // published an output, keep polling and retry.
        let optimizer_bound_reached =
            optimizer_bound.reached(progress.is_optimizing(), Instant::now());
        let downloaded = match download_running_output(client, &job_id, temporary).await {
            Err(error) if optimizer_bound_reached => return Err(error),
            downloaded => downloaded,
        };
        // The evidence of a board taken at this poll, for the overall timeout.
        let taken_now = || RouteEvidence {
            final_state: OVERALL_TIMEOUT.to_string(),
            poll_count,
            elapsed_seconds: started.elapsed().as_secs_f64(),
            unrouted: progress.unrouted,
            last_activity: progress.activity.clone(),
            ..evidence.clone()
        };
        if optimizer_bound_reached && matches!(downloaded, Ok(true)) {
            // The snapshot is in hand, so stopping the job is a courtesy:
            // close() reaps the child whatever cancel_job answers. Taken
            // before it is awaited, with no await between: should the overall
            // timeout fire inside that wait, this board is its answer.
            board_taken.evidence = Some(taken_now());
            board_taken.in_temporary = true;
            let _ = client
                .call_tool("cancel_job", json!({ "path": { "jobId": job_id } }))
                .await;
            output_downloaded = true;
            break "OPTIMIZATION_STOPPED".to_string();
        }
        // The board taken at every poll is held, and the call polls on. If
        // the job ends first, the call returns as it always did; if the
        // overall timeout comes first, the last board taken is the answer.
        // If the download fails, or Freerouting has published nothing, the
        // board taken before stands and the next poll tries again.
        let taken = match downloaded {
            // Renamed over `held` whole, so the overall timeout never finds
            // it half written, and the job's own download can use `temporary`.
            // No await from here to the evidence, so the timeout cannot pair
            // the new board with the old evidence.
            Ok(true) => std::fs::rename(temporary, &held)
                .map_err(|error| format!("the downloaded board could not be held: {error}")),
            Ok(false) => Err("Freerouting had published no board".to_string()),
            Err(error) => Err(format!("{error:#}")),
        };
        match taken {
            Ok(()) => board_taken.evidence = Some(taken_now()),
            Err(reason) => {
                tracing::debug!(
                    target: "copperpour_core::autorouting::freerouting::mcp",
                    reason = %reason,
                    "the running job's board could not be taken; polling on"
                );
                board_taken.failure = Some(reason);
            }
        }
        tokio::time::sleep(effective_poll_interval(settings.poll_interval)).await;
    };

    if !output_downloaded {
        // A whole board of the running job can be left in `temporary` (a
        // rename that failed, a download that wrote late): the completed
        // job's own output replaces it or is missing, never mistaken for it.
        let _ = std::fs::remove_file(temporary);
        client
            .call_tool(
                "download_job_output_to_local_file",
                json!({ "jobId": job_id, "filePath": absolute_utf8(temporary)? }),
            )
            .await?;
    }
    Ok(RouteEvidence {
        final_state,
        poll_count,
        elapsed_seconds: started.elapsed().as_secs_f64(),
        unrouted: progress.read_unrouted(),
        last_activity: progress.activity,
        ..evidence
    })
}

/// What a `get_job_details` state means for the poll loop.
#[derive(Debug, PartialEq, Eq)]
enum JobState {
    Completed,
    /// Failed or cancelled.
    Ended,
    /// Terminal too, and Freerouting refuses the output of these states:
    /// polling on would only wait for the overall timeout.
    EndedWithoutOutput,
    /// Anything else: a job still queued or running, or a state this code does not
    /// know yet. The overall timeout still bounds it.
    Running,
}

impl JobState {
    fn of(state: &str) -> Self {
        match state.to_ascii_uppercase().as_str() {
            "COMPLETED" => Self::Completed,
            "FAILED" | "CANCELLED" | "CANCELED" => Self::Ended,
            "TIMED_OUT" | "TERMINATED" | "INVALID" => Self::EndedWithoutOutput,
            _ => Self::Running,
        }
    }
}

/// `optimize_seconds`, counted from the first poll that sees the optimizer.
struct OptimizerBound {
    limit: Option<Duration>,
    since: Option<Instant>,
}

impl OptimizerBound {
    fn new(optimize_seconds: Option<u64>) -> Self {
        Self {
            limit: optimize_seconds.map(Duration::from_secs),
            since: None,
        }
    }

    /// Whether the optimizer has now run for the whole limit. `optimizing` is
    /// what this poll saw; once seen, the clock keeps running even if a later
    /// poll cannot read the log. Without a limit, never.
    fn reached(&mut self, optimizing: bool, now: Instant) -> bool {
        let Some(limit) = self.limit else {
            return false;
        };
        if self.since.is_none() && optimizing {
            self.since = Some(now);
        }
        self.since
            .is_some_and(|since| now.duration_since(since) >= limit)
    }
}

/// The job in a `get_job_details` answer, which Freerouting wraps as
/// `{status, contentType, body}` in its text content.
fn job_in(answer: &Value) -> &Value {
    answer
        .pointer("/parsedTextContent/0/body")
        .unwrap_or(answer)
}

/// Save the output of a job that is still running.
///
/// Freerouting publishes the job's board at the start and end of every
/// routing pass, while a pass routes (at most four times a second), and at the
/// start and end of every optimizer pass. The snapshot is the board Freerouting
/// last published, not necessarily the latest pass: when the router restores an
/// earlier board (every fourth pass from the eighth, or on a rejection under
/// `strict_drc`) it replaces its board with a new object, and the job's board
/// follows it only when that pass loop ends, so the published board stops
/// advancing at the first restore until then. After a loop that stopped
/// incomplete, Freerouting's fallback strategies (on by default) run attempts
/// that start again from the input board, and the published board is then an
/// early board of the attempt, which can be worse than one published before.
/// During optimization it is the best board so far, as the optimizer works
/// candidates on copies. It is complete only if the router finished;
/// `last_activity` carries the unrouted count Freerouting's log gave, which
/// can differ from this board. Returns
/// false while no output has been published yet; Freerouting 2.5.0 answers
/// that with an empty file and 2.6.0 with no file, and the non-empty check
/// covers both. A download reads the bytes the job last published and does not
/// make Freerouting export the board, but it does take Freerouting a checksum,
/// a scan of the text and an encoding of it, and it writes the whole file; its
/// stdio bridge answers one request at a time, so a download that does not
/// return makes every later poll a missed one.
async fn download_running_output(
    client: &mut LocalMcpClient,
    job_id: &str,
    temporary: &Path,
) -> Result<bool> {
    // Synchronous, as the rename that takes the board is: a remove left to the
    // blocking pool could outlive a dropped call and delete a board moved later.
    let _ = std::fs::remove_file(temporary);
    client
        .call_tool(
            "download_job_output_to_local_file",
            json!({ "jobId": job_id, "filePath": absolute_utf8(temporary)? }),
        )
        .await?;
    // Synchronous too: no await lies between the download's answer and the
    // take, so the overall timeout cannot discard a board that was written.
    Ok(std::fs::metadata(temporary).is_ok_and(|metadata| metadata.len() > 0))
}

/// How often an unchanged job still sends a progress notification, so the
/// client's idle timeout keeps being reset during long optimizer stretches.
const PROGRESS_HEARTBEAT: Duration = Duration::from_secs(60);
/// The first read of Freerouting's log starts this far from its end: the file
/// grows to tens of megabytes over a day of routing, and the job has only just
/// started. Later reads take what the log gained since.
const LOG_TAIL_BYTES: u64 = 256 * 1024;

/// Turns job polls into `notifications/progress` for the current tool call.
///
/// `get_job_details` only says which stage and pass is running, and its
/// `ROUTING` stage covers the fanout too. How far the routing actually got
/// (fanout, unrouted connections, violations, optimizer stage) is in
/// Freerouting's own log, where each line of a job carries the first six hex
/// digits of its id, upper-cased: `[A3AA32] Auto-routing pass #8 ... (4
/// unrouted and 218 violations)`.
///
/// The log is read incrementally: an optimizer pass writes over a megabyte of
/// DEBUG lines between two of the lines that matter, so any fixed tail of the
/// file can hold none of them.
struct JobProgress {
    tag: String,
    log: Option<PathBuf>,
    /// How far the log has been read; `None` before the first read.
    offset: Option<u64>,
    /// The bytes after the last newline read: a line cut by the read, kept
    /// until it is complete.
    partial: Vec<u8>,
    activity: Option<String>,
    unrouted: Option<u64>,
    last_message: String,
    last_sent: Option<Instant>,
    sent: u32,
}

impl JobProgress {
    fn new(job_id: &str) -> Self {
        Self {
            tag: format!(
                "[{}]",
                job_id.get(..6).unwrap_or(job_id).to_ascii_uppercase()
            ),
            log: freerouting_log_path(),
            offset: None,
            partial: Vec::new(),
            activity: None,
            unrouted: None,
            last_message: String::new(),
            last_sent: None,
            sent: 0,
        }
    }

    fn report(&mut self, state: &str, details: &Value, started: Instant) {
        self.read_log();
        if let Some(message) = self.next_message(state, details, started, Instant::now()) {
            crate::progress::report(f64::from(self.sent), None, &message);
        }
    }

    /// A poll Freerouting left unanswered: always said, since the silence is
    /// what the caller needs to see.
    fn report_missed_poll(&mut self, missed: u32, started: Instant) {
        let message = self.missed_poll_message(missed, started, Instant::now());
        crate::progress::report(f64::from(self.sent), None, &message);
    }

    fn missed_poll_message(&mut self, missed: u32, started: Instant, now: Instant) -> String {
        self.sent += 1;
        self.last_sent = Some(now);
        // The next answered poll is reported even if the job looks the same.
        self.last_message.clear();
        let elapsed = now.duration_since(started).as_secs();
        format!(
            "Freerouting not answering, {missed}/{MAX_MISSED_POLLS} polls missed in a row \
             ({}m{:02}s)",
            elapsed / 60,
            elapsed % 60
        )
    }

    /// The notification to send for this poll, or `None` when the job looks
    /// the same as last time and the heartbeat is not due. `now` is a
    /// parameter so that deduplication and the heartbeat can be tested.
    fn next_message(
        &mut self,
        state: &str,
        details: &Value,
        started: Instant,
        now: Instant,
    ) -> Option<String> {
        let message = self.describe(state, details);
        let due = self
            .last_sent
            .is_none_or(|sent| now.duration_since(sent) >= PROGRESS_HEARTBEAT);
        if message == self.last_message && !due {
            return None;
        }
        self.sent += 1;
        self.last_sent = Some(now);
        let elapsed = now.duration_since(started).as_secs();
        let text = format!(
            "Freerouting {message} ({}m{:02}s)",
            elapsed / 60,
            elapsed % 60
        );
        self.last_message = message;
        Some(text)
    }

    /// The job at one poll: its state, then the activity its log gave, or the
    /// stage and pass of `get_job_details` when the log gave none.
    fn describe(&self, state: &str, details: &Value) -> String {
        let mut message = state.to_ascii_lowercase();
        if let Some(activity) = &self.activity {
            return format!("{message}, {activity}");
        }
        if let Some(stage) = details.get("stage").and_then(Value::as_str) {
            message = format!("{message}, stage {}", stage.to_ascii_lowercase());
        }
        if let Some(pass) = details.get("current_pass").and_then(Value::as_u64) {
            message = format!("{message}, pass {pass}");
        }
        message
    }

    /// Whether the job's log has reached the optimizer stage.
    fn is_optimizing(&self) -> bool {
        self.activity
            .as_deref()
            .is_some_and(|activity| activity.starts_with("optimiz"))
    }

    /// The last unrouted count of the job, after reading what the log gained.
    fn read_unrouted(&mut self) -> Option<u64> {
        self.read_log();
        self.unrouted
    }

    /// Reads the lines the log gained since the last call and keeps the latest
    /// activity and unrouted count found in them; a read that finds neither
    /// leaves the previous ones in place.
    fn read_log(&mut self) {
        use std::io::{Read, Seek, SeekFrom};
        let Some(path) = self.log.as_deref() else {
            return;
        };
        let Ok(mut file) = std::fs::File::open(path) else {
            return;
        };
        let Ok(len) = file.metadata().map(|metadata| metadata.len()) else {
            return;
        };
        let start = match self.offset {
            Some(offset) if offset <= len => offset,
            // First read, or the log is shorter than what was read: it was
            // replaced or truncated, so what was kept belongs to another file.
            _ => {
                self.partial.clear();
                len.saturating_sub(LOG_TAIL_BYTES)
            }
        };
        let mut gained = Vec::new();
        if file.seek(SeekFrom::Start(start)).is_err()
            || file.take(len - start).read_to_end(&mut gained).is_err()
        {
            return;
        }
        self.offset = Some(len);
        let mut buffer = std::mem::take(&mut self.partial);
        buffer.append(&mut gained);
        // A newline byte is never inside a UTF-8 character, so cutting there
        // keeps every complete line intact.
        let Some(end) = buffer.iter().rposition(|&byte| byte == b'\n') else {
            self.partial = buffer;
            return;
        };
        self.partial = buffer.split_off(end + 1);
        let complete = String::from_utf8_lossy(&buffer);
        if let Some(activity) = latest_activity(&complete, &self.tag) {
            self.activity = Some(activity);
        }
        if let Some(unrouted) = latest_unrouted(&complete, &self.tag) {
            self.unrouted = Some(unrouted);
        }
    }
}

/// Freerouting's log file: `FREEROUTING_LOG`, else `freerouting.log` where
/// Freerouting writes it on this platform. The default is under the account's
/// home, as Freerouting's is (Java's `user.home`): `COPPERPOUR_HOME` never
/// reaches Freerouting, so it does not move the log.
fn freerouting_log_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("FREEROUTING_LOG") {
        return Some(PathBuf::from(path));
    }
    Some(
        freerouting_log_dir(
            std::env::consts::OS,
            crate::app_dirs::account_home_dir(),
            |name| std::env::var_os(name),
        )?
        .join("freerouting.log"),
    )
}

/// The directory Freerouting 2.5 and 2.6 write their log to, as their
/// `AppPaths.resolveLogDirectory` picks it: `%LOCALAPPDATA%\freerouting\logs`
/// on Windows, `~/Library/Logs/freerouting` on macOS, and
/// `$XDG_STATE_HOME/freerouting/logs` (else `~/.local/state/freerouting/logs`)
/// elsewhere. A blank variable counts as unset, as it does there.
fn freerouting_log_dir(
    os: &str,
    home: Option<PathBuf>,
    variable: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let variable =
        |name: &str| variable(name).filter(|value| !value.to_string_lossy().trim().is_empty());
    match os {
        "windows" => Some(
            variable("LOCALAPPDATA")
                .map(PathBuf::from)
                .or_else(|| Some(home?.join("AppData").join("Local")))?
                .join("freerouting")
                .join("logs"),
        ),
        "macos" => Some(home?.join("Library").join("Logs").join("freerouting")),
        _ => Some(
            variable("XDG_STATE_HOME")
                .map(PathBuf::from)
                .or_else(|| Some(home?.join(".local").join("state")))?
                .join("freerouting")
                .join("logs"),
        ),
    }
}

/// `$XDG_STATE_HOME/freerouting`, else `~/.local/state/freerouting`: where
/// Freerouting keeps its logs on Linux, and where Copperpour sends its JVM
/// crash reports on every platform.
fn freerouting_state_dir() -> Option<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
        })?;
    Some(state.join("freerouting"))
}

/// HotSpot writes a crash report (`hs_err_pid*.log`) and possibly a core dump
/// into its working directory, which it inherits from Copperpour and is
/// usually the KiCad project: a G1 crash once left its report at the root of a
/// project repository. Send the report to the state directory
/// (`freerouting_state_dir`; the temporary directory when there is none) and never dump
/// core. A relative state directory would resolve against that same working
/// directory, so it is not used.
fn jvm_crash_arguments(state_dir: Option<&Path>) -> Vec<std::ffi::OsString> {
    let directory = state_dir
        .filter(|directory| directory.is_absolute())
        .filter(|directory| std::fs::create_dir_all(directory).is_ok())
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    let mut error_file = std::ffi::OsString::from("-XX:ErrorFile=");
    error_file.push(directory.join("hs_err_pid%p.log"));
    vec![error_file, "-XX:-CreateCoredumpOnCrash".into()]
}

fn routing_java_command(java: &Path, crash_dir: Option<&Path>) -> Command {
    let mut command = Command::new(java);
    command.args(jvm_crash_arguments(crash_dir));
    command
}

/// The last unrouted-connection count logged for the job tagged `tag`: a pass
/// line's "(N unrouted and ...)" or an optimizer line's "incomplete
/// connections: N".
fn latest_unrouted(log: &str, tag: &str) -> Option<u64> {
    log.lines()
        .rev()
        .filter(|line| line.contains(tag))
        .find_map(|line| {
            let count = |marker: &str, before: bool| -> Option<u64> {
                if before {
                    let head = line.split_once(marker)?.0;
                    head.rsplit(['(', ' ']).next()?.parse().ok()
                } else {
                    let tail = line.split_once(marker)?.1;
                    tail.split([',', '.', ' ']).next()?.parse().ok()
                }
            };
            count(" unrouted and ", true).or_else(|| count("incomplete connections: ", false))
        })
}

/// The most recent fanout, routing or optimizer line of the job tagged `tag`.
fn latest_activity(log: &str, tag: &str) -> Option<String> {
    log.lines()
        .rev()
        .filter(|line| line.contains(tag))
        .find_map(|line| {
            let text = &line[line.find(tag)? + tag.len()..];
            if let Some(rest) = text.trim_start().strip_prefix("Fanout stage started ") {
                // "... on board '9f0c' with 2307 of 2969 SMD pins needing fanout (...)."
                let pins = rest.split_once(" with ")?.1.split_whitespace().next()?;
                Some(format!("fanout started, {pins} to fan out"))
            } else if let Some(rest) = text.trim_start().strip_prefix("Fanout pass #") {
                // "Fanout pass #1 on board '001c' completed in 4520.19 seconds with
                // 354 SMD pins fanouted, 8 not routed, ..."
                let (pass, rest) = rest.split_once(' ')?;
                // Pass 0 is the escape of one BGA, logged before the first
                // pass: the stage has only just started.
                if pass == "0" {
                    return None;
                }
                let (routed, rest) = rest.split_once(" seconds with ")?.1.split_once(' ')?;
                let failed = rest
                    .split_once(" fanouted, ")?
                    .1
                    .split_whitespace()
                    .next()?;
                Some(format!(
                    "fanout pass {pass}: {routed} fanned out, {failed} not routed"
                ))
            } else if text.trim_start().starts_with("Auto-routing stage started ") {
                // Any fanout is over: a pass's own line comes only at its end.
                Some("routing started".to_string())
            } else if let Some(rest) = text.trim_start().strip_prefix("Auto-routing pass #") {
                let pass = rest.split_whitespace().next()?;
                let counts = rest.rsplit_once(" (")?.1;
                let (unrouted, rest) = counts.split_once(" unrouted and ")?;
                // "218 violations", or "1 violation".
                let violations = rest.split_once(')')?.0;
                Some(format!("pass {pass}: {unrouted} unrouted, {violations}"))
            } else if let Some(rest) = text.trim_start().strip_prefix("Optimizer pass #") {
                // "Optimizer pass #2: optimizer score 73.70 -> 84.26 (IMPROVED, 14.3%), ..."
                // The other "Optimizer pass #2 on board ..." line carries no score delta.
                let (pass, rest) = rest.split_once(": optimizer score ")?;
                let (scores, rest) = rest.split_once(" (")?;
                let verdict = rest.split([',', ')']).next()?.to_ascii_lowercase();
                Some(format!("optimizer pass {pass}: score {scores} ({verdict})"))
            } else if text.contains("Optimization stage started") {
                let field = |name: &str| {
                    text.split_once(name)
                        .and_then(|(_, rest)| rest.split([',', '.']).next())
                };
                Some(
                    match (
                        field("incomplete connections: "),
                        field("clearance violations: "),
                    ) {
                        (Some(unrouted), Some(violations)) => {
                            format!("optimizing, {unrouted} unrouted, {violations} violations")
                        }
                        (None, Some(violations)) => format!("optimizing, {violations} violations"),
                        _ => "optimizing".to_string(),
                    },
                )
            } else {
                None
            }
        })
}

fn validate_tool_contracts(tools: &BTreeMap<String, Value>) -> Result<()> {
    for (tool, paths) in [
        ("enqueue_job", &[(&["body", "session_id"][..], false)][..]),
        (
            "upload_job_input_from_local_file",
            &[(&["jobId"][..], true), (&["filePath"][..], true)][..],
        ),
        ("start_job", &[(&["path", "jobId"][..], true)][..]),
        ("get_job_details", &[(&["path", "jobId"][..], true)][..]),
        (
            "download_job_output_to_local_file",
            &[(&["jobId"][..], true), (&["filePath"][..], true)][..],
        ),
    ] {
        let schema = tools
            .get(tool)
            .with_context(|| format!("Freerouting MCP is missing required tool '{tool}'"))?;
        for (path, leaf_must_be_required) in paths {
            require_schema_path(tool, schema, path, *leaf_must_be_required)?;
        }
    }
    Ok(())
}

fn require_schema_path(
    tool: &str,
    schema: &Value,
    path: &[&str],
    leaf_must_be_required: bool,
) -> Result<()> {
    let mut current = schema;
    for (index, key) in path.iter().enumerate() {
        if current.get("type").and_then(Value::as_str) != Some("object") {
            bail!(
                "Freerouting MCP tool '{tool}' has an incompatible input schema at '{}'",
                path.join(".")
            );
        }
        let required = current
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|values| values.iter().any(|value| value.as_str() == Some(key)));
        if !required && (index + 1 < path.len() || leaf_must_be_required) {
            bail!(
                "Freerouting MCP tool '{tool}' does not require argument '{}'",
                path.join(".")
            );
        }
        current = current
            .get("properties")
            .and_then(|properties| properties.get(*key))
            .with_context(|| {
                format!(
                    "Freerouting MCP tool '{tool}' has no argument '{}'",
                    path.join(".")
                )
            })?;
    }
    Ok(())
}

struct LocalMcpClient {
    child: Option<Child>,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    stderr_task: Option<JoinHandle<String>>,
    next_id: u64,
    server_protocol_version: String,
    /// Freerouting's release, as its `initialize` answer gives it.
    server_version: Option<String>,
    /// Whether `call_tool` gives up on this call to the named tool after
    /// `GIVEN_UP_AFTER`. Asked once a call, so a test shortens only the waits
    /// its scripted server leaves unanswered, and a slow machine cannot time
    /// out the others.
    #[cfg(test)]
    gives_up_on: Option<GivesUpOn>,
}

#[cfg(test)]
type GivesUpOn = Box<dyn FnMut(&str) -> bool + Send>;

#[cfg(test)]
const GIVEN_UP_AFTER: Duration = Duration::from_millis(100);

impl LocalMcpClient {
    async fn start(jar: &Path, java: &Path) -> Result<Self> {
        let mut client =
            Self::spawn_command(Self::server_command(jar, java, ServerPorts::free()?))?;
        if let Err(error) = client.initialize().await {
            let diagnostics = client.close().await;
            return Err(with_stderr_tail(error, &diagnostics, None));
        }
        Ok(client)
    }

    fn server_command(jar: &Path, java: &Path, ports: ServerPorts) -> Command {
        let mut command = routing_java_command(java, freerouting_state_dir().as_deref());
        command
            .arg(JAVA_HEADLESS_ARG)
            .arg("-jar")
            .arg(jar)
            .args(server_arguments(ports))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    /// Starts `command` as the MCP server; it must have piped stdin, stdout
    /// and stderr. Split from [`Self::start`] so tests can drive `request()`
    /// against a scripted server instead of the Freerouting JAR.
    fn spawn_command(mut command: Command) -> Result<Self> {
        let mut child = command
            .spawn()
            .context("start local Freerouting MCP server")?;
        #[cfg(test)]
        if let Some(pid) = child.id() {
            LAST_CHILD_PID.store(pid, Ordering::SeqCst);
        }
        let stdin = child.stdin.take().context("Freerouting MCP has no stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("Freerouting MCP has no stdout")?;
        let stderr = child
            .stderr
            .take()
            .context("Freerouting MCP has no stderr")?;
        let stderr_task = tokio::spawn(async move {
            let reader = BufReader::new(stderr);
            let mut bytes = Vec::new();
            let _ = reader
                .take(MAX_STDERR_BYTES as u64)
                .read_to_end(&mut bytes)
                .await;
            String::from_utf8_lossy(&bytes).trim().to_string()
        });
        Ok(Self {
            child: Some(child),
            stdin,
            stdout: BufReader::new(stdout).lines(),
            stderr_task: Some(stderr_task),
            next_id: 1,
            server_protocol_version: String::new(),
            server_version: None,
            #[cfg(test)]
            gives_up_on: None,
        })
    }

    async fn initialize(&mut self) -> Result<()> {
        let initialize = timeout(
            STARTUP_TIMEOUT,
            self.request(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "Copperpour", "version": env!("CARGO_PKG_VERSION") }
                }),
                STARTUP_TIMEOUT,
            ),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Freerouting MCP initialization timed out"))??;
        self.server_protocol_version = find_string(&initialize, &["protocolVersion"])
            .unwrap_or_else(|| MCP_PROTOCOL_VERSION.to_string());
        self.server_version = server_version(&initialize);
        self.notify("notifications/initialized", json!({})).await?;
        Ok(())
    }

    async fn list_tools(&mut self) -> Result<BTreeMap<String, Value>> {
        let result = self
            .request("tools/list", json!({}), REQUEST_TIMEOUT)
            .await?;
        let tools = result
            .get("tools")
            .and_then(Value::as_array)
            .context("Freerouting tools/list returned no tools array")?;
        tools
            .iter()
            .map(|tool| {
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .context("Freerouting tools/list contains an unnamed tool")?;
                let schema = tool
                    .get("inputSchema")
                    .cloned()
                    .context("Freerouting tools/list contains a tool without inputSchema")?;
                Ok((name, schema))
            })
            .collect()
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let limit = REQUEST_TIMEOUT;
        #[cfg(test)]
        let given_up = self
            .gives_up_on
            .as_mut()
            .is_some_and(|gives_up| gives_up(name));
        #[cfg(test)]
        let limit = if given_up { GIVEN_UP_AFTER } else { limit };
        self.call_tool_within(name, arguments, limit).await
    }

    /// [`Self::call_tool`], waiting up to `limit` for the answer.
    async fn call_tool_within(
        &mut self,
        name: &str,
        arguments: Value,
        limit: Duration,
    ) -> Result<Value> {
        let result = self
            .request(
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
                limit,
            )
            .await
            .with_context(|| format!("call Freerouting MCP tool '{name}'"))?;
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            bail!(
                "Freerouting MCP tool '{name}' returned an error: {}",
                compact(&result)
            );
        }
        Ok(expand_text_content(result))
    }

    async fn request(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .await?;
        let deadline = Instant::now() + limit;
        let timed_out = || RequestTimedOut {
            method: method.to_string(),
        };
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(timed_out().into());
            }
            let line = timeout(remaining, self.stdout.next_line())
                .await
                .map_err(|_| timed_out())??
                .context("Freerouting MCP closed stdout before responding")?;
            let Some(response) = json_rpc_message(&line) else {
                if !line.trim().is_empty() {
                    tracing::debug!(
                        target: "copperpour_core::autorouting::freerouting::mcp",
                        method,
                        line = %line,
                        "skipped a Freerouting MCP stdout line that is not a JSON-RPC message"
                    );
                }
                continue;
            };
            if response.get("id") != Some(&json!(id)) {
                // A notification, or the late answer to a request that timed
                // out and was given up.
                if response.get("method").is_some() || is_stale_response(&response, id) {
                    continue;
                }
                bail!("Freerouting MCP returned an unexpected response id");
            }
            if let Some(error) = response.get("error") {
                bail!(
                    "Freerouting MCP request '{method}' failed: {}",
                    compact(error)
                );
            }
            return response
                .get("result")
                .cloned()
                .context("Freerouting MCP response has no result");
        }
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.write_json(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
            .await
    }

    async fn write_json(&mut self, value: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(value)?;
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .context("write Freerouting MCP stdin")?;
        self.stdin
            .flush()
            .await
            .context("flush Freerouting MCP stdin")
    }

    async fn close(mut self) -> String {
        let _ = self.stdin.shutdown().await;
        if let Some(mut child) = self.child.take()
            && timeout(effective_shutdown_timeout(), child.wait())
                .await
                .is_err()
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        match self.stderr_task.take() {
            Some(task) => task.await.unwrap_or_default(),
            None => String::new(),
        }
    }
}

impl Drop for LocalMcpClient {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = child.wait().await;
                });
            }
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

/// A stdout line that is a JSON-RPC message, or `None` for anything else.
///
/// Freerouting 2.5 prints its routing progress bar (`#`, one line per tick)
/// on the same stdout as the MCP stdio transport. Failing on such a line used
/// to abort every routing job long enough to show progress, so non-message
/// lines are skipped; a server that never answers still hits the request
/// timeout.
fn json_rpc_message(line: &str) -> Option<Value> {
    let line = line.trim();
    if !line.starts_with('{') {
        return None;
    }
    // A JSON value that starts with `{` can only be an object.
    serde_json::from_str::<Value>(line).ok()
}

fn expand_text_content(mut result: Value) -> Value {
    let parsed = result
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .collect::<Vec<_>>();
    if let Some(object) = result.as_object_mut() {
        object.insert("parsedTextContent".to_string(), Value::Array(parsed));
    }
    result
}

fn required_string(value: &Value, keys: &[&str], label: &str) -> Result<String> {
    find_string(value, keys).with_context(|| {
        format!(
            "Freerouting MCP response has no {label}: {}",
            compact(value)
        )
    })
}

/// Freerouting's release from its `initialize` answer: `serverInfo.version`,
/// else the `serverVersion` it also sends.
fn server_version(initialize: &Value) -> Option<String> {
    let named = [
        initialize.pointer("/serverInfo/version"),
        initialize.get("serverVersion"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .collect::<Vec<_>>();
    // A field that names no release does not hide one that does.
    named
        .iter()
        .find(|version| release_number(version).is_some())
        .or(named.first())
        .map(|version| version.to_string())
}

/// The release `version` names (`2.5.0`, `v2.6.0`, `2.6.0-SNAPSHOT`) as
/// major, minor and patch, or `None` for a version that names none.
pub(super) fn release_number(version: &str) -> Option<[u64; 3]> {
    let digits = version.trim().trim_start_matches(['v', 'V']);
    let end = digits
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(digits.len());
    let mut parts = digits[..end].split('.').map(str::parse::<u64>);
    let major = parts.next()?.ok()?;
    let minor = parts.next()?.ok()?;
    let patch = parts.next().map_or(Some(0), Result::ok)?;
    Some([major, minor, patch])
}

/// Freerouting before 2.6.0 skips an ignored net class only in its routing
/// passes: its fanout and optimizer stages still put copper on those nets
/// (freerouting/freerouting#952, fixed in 2.6.0), and it accepts the setting
/// all the same. So a run that ignores the classes `export_specctra_dsn` left
/// out of routing is refused on a release known to be older, before a job is
/// created. A release that names no version is routed: the SES import still
/// refuses copper on a left-out net (#1654).
fn refuse_routing_left_out_nets_on_old_releases(
    version: Option<&str>,
    settings: &RouteSettings,
) -> Result<()> {
    let left_out = settings
        .router_settings
        .as_ref()
        .and_then(|settings| settings.get("autorouter"))
        .and_then(|autorouter| autorouter.get("ignore_net_classes"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|class| crate::specctra::names_unrouted_class(class))
        .collect::<Vec<_>>();
    let Some(version) =
        version.filter(|version| release_number(version).is_some_and(|number| number < [2, 6, 0]))
    else {
        return Ok(());
    };
    if left_out.is_empty() {
        return Ok(());
    }
    let reason = format!(
        "Freerouting {version} still routes ignored net classes in its fanout and optimizer \
         stages (fixed in 2.6.0), so the nets export_specctra_dsn left out of routing ({}) \
         would get copper. Route with Freerouting 2.6.0 or later, or export without \
         nets_to_route and nets_not_to_route",
        left_out.join(", ")
    );
    Err(InputRefused::new(
        ToolErrorKind::PlanBlocked {
            operation: "route_specctra_dsn".to_string(),
            reasons: vec![reason.clone()],
        },
        reason,
    )
    .into())
}

fn find_string(value: &Value, keys: &[&str]) -> Option<String> {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                if keys
                    .iter()
                    .any(|candidate| key.eq_ignore_ascii_case(candidate))
                    && let Some(value) = value.as_str()
                {
                    return Some(value.to_string());
                }
            }
            object.values().find_map(|value| find_string(value, keys))
        }
        Value::Array(values) => values.iter().find_map(|value| find_string(value, keys)),
        _ => None,
    }
}

fn absolute_utf8(path: &Path) -> Result<String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    absolute
        .to_str()
        .map(str::to_string)
        .with_context(|| format!("path is not UTF-8: {}", absolute.display()))
}

fn temporary_output_path(output: &Path) -> Result<PathBuf> {
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let name = output
        .file_name()
        .and_then(|name| name.to_str())
        .context("SES output has no UTF-8 filename")?;
    Ok(parent.join(format!(
        ".{name}.copperpour-{}.tmp.ses",
        uuid::Uuid::new_v4()
    )))
}

/// Where the last board taken from the running job waits, beside `temporary`
/// (which the job's own download may be writing meanwhile). Named after the
/// unique part of `temporary`'s name, `copperpour-<uuid>`, without the SES
/// name before it, so the name is shorter than `temporary`'s for any SES name:
/// a board the download could write can be held. Named inside the scratch
/// pattern `*.tmp.ses`, so it is found where `temporary` is.
fn held_board_path(temporary: &Path) -> PathBuf {
    let name = temporary
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let unique = name.rfind("copperpour-").map_or(&*name, |at| &name[at..]);
    let unique = unique.strip_suffix(".tmp.ses").unwrap_or(unique);
    temporary.with_file_name(format!(".{unique}.held.tmp.ses"))
}

/// The `update_job_settings` body, in the keys Freerouting 2.5 deserializes
/// (its `RouterSettings` JSON names, read back through
/// `get_effective_settings`). The camelCase `maxPasses` and `jobTimeoutString`
/// sent before were accepted and silently ignored: routing passes stayed
/// unlimited and the job limit at 12 hours.
fn job_settings_body(settings: &RouteSettings) -> Map<String, Value> {
    let mut body = settings.router_settings.clone().unwrap_or_default();
    merge_into(&mut body, named_settings(settings));
    body
}

/// The project rules the caller did not override, so the ones sent as read
/// from the project. Project rules are top-level numbers, so a top-level key
/// in `requested` overrides one.
fn project_only_settings(
    project_rules: &Map<String, Value>,
    requested: &Map<String, Value>,
) -> Map<String, Value> {
    project_rules
        .iter()
        .filter(|(key, _)| !requested.contains_key(*key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// KiCad design rules (`board.design_settings.rules` in a `.kicad_pro`, in
/// mm) and the Freerouting setting (in um) each one is sent as.
pub(crate) const PROJECT_RULES: [(&str, &str); 3] = [
    ("min_copper_edge_clearance", "copper_to_edge_clearance_um"),
    ("min_hole_to_hole", "hole_to_hole_um"),
    ("min_hole_clearance", "hole_clearance_um"),
];

/// Freerouting settings from a KiCad project's design rules. Freerouting does
/// not get these from the DSN: KiCad leaves the board edge clearance out of
/// it, and the hole rules have no Specctra form. Without them, its job API
/// routes with none at all. A rule that is absent, not a number, or not above
/// 0 is not sent, so Freerouting keeps its own default for it.
pub(crate) fn project_route_rules(project: &Value) -> Map<String, Value> {
    PROJECT_RULES
        .iter()
        .filter_map(|(kicad, freerouting)| {
            let um = project_rule_um(project, kicad)?;
            Some((freerouting.to_string(), json!(um)))
        })
        .collect()
}

/// The project's `min_track_width`, in um, that `neck_to_min_track_width`
/// sends as Freerouting's `neck_width_um`. It is not a project rule sent by
/// default: Freerouting narrows the whole connection, on any net, power nets
/// included, and KiCad's DRC does not flag a track narrower than its net
/// class. None when absent, not a number, or not above 0.
pub(crate) fn project_min_track_width_um(project: &Value) -> Option<f64> {
    project_rule_um(project, "min_track_width")
}

/// A KiCad design rule (mm) in whole um, when it is a number above 0.
fn project_rule_um(project: &Value, kicad: &str) -> Option<f64> {
    let mm = project["board"]["design_settings"]["rules"][kicad]
        .as_f64()
        .filter(|mm| *mm > 0.0)?;
    Some((mm * 1000.0).round())
}

/// The settings that have their own route_specctra_dsn argument.
fn named_settings(settings: &RouteSettings) -> Map<String, Value> {
    let mut body = Map::new();
    if let Some(max_passes) = settings.max_passes {
        body.insert(
            "autorouter".to_string(),
            json!({ "max_passes": max_passes }),
        );
    }
    let mut optimizer = Map::new();
    if let Some(enabled) = settings.optimizer_enabled {
        optimizer.insert("enabled".to_string(), json!(enabled));
    }
    if let Some(passes) = settings.optimizer_max_passes {
        optimizer.insert("max_passes".to_string(), json!(passes));
    }
    if let Some(percent) = settings.optimizer_improvement_threshold {
        optimizer.insert("improvement_threshold".to_string(), json!(percent));
    }
    if !optimizer.is_empty() {
        body.insert("optimizer".to_string(), Value::Object(optimizer));
    }
    if let Some(nets) = &settings.plane_nets {
        body.insert("plane_nets".to_string(), json!(nets));
    }
    if let Some(obstacle) = settings.plane_as_obstacle {
        body.insert("plane_as_obstacle".to_string(), json!(obstacle));
    }
    if let Some(seconds) = settings.job_timeout_seconds {
        body.insert(
            "job_timeout".to_string(),
            Value::String(duration_string(seconds)),
        );
    }
    body
}

/// Deep-merge `overlay` into `base`: objects merge key by key, anything else
/// in `overlay` replaces what `base` had.
fn merge_into(base: &mut Map<String, Value>, overlay: Map<String, Value>) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(Value::Object(existing)), Value::Object(incoming)) => {
                merge_into(existing, incoming)
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// The settings object inside a `get_effective_settings` result, which wraps
/// it as `{status, contentType, body}` in its text content.
fn effective_settings(result: &Value) -> Option<&Map<String, Value>> {
    let parsed = result.get("parsedTextContent")?.as_array()?.first()?;
    parsed.get("body").unwrap_or(parsed).as_object()
}

/// Every leaf of `sent` whose value is not found at the same path in
/// `effective`, as "path: sent X, effective Y" (or "not a setting").
///
/// Objects and arrays are walked, arrays element by element (`layers[0]`):
/// Freerouting fills in what an element leaves out with its defaults, and
/// keeps elements nobody sent (the other layers), so neither is a mismatch.
/// A sent element with no counterpart in the effective array is one.
fn settings_mismatches(sent: &Map<String, Value>, effective: &Map<String, Value>) -> Vec<String> {
    fn walk(sent: &Value, effective: &Value, path: &str, out: &mut Vec<String>) {
        match (sent, effective) {
            (Value::Object(sent), Value::Object(effective)) => {
                for (key, value) in sent {
                    let here = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    match effective.get(key) {
                        None => out.push(format!("{here}: not a Freerouting setting")),
                        Some(effective) => walk(value, effective, &here, out),
                    }
                }
            }
            (Value::Array(sent), Value::Array(effective)) => {
                for (index, value) in sent.iter().enumerate() {
                    let here = format!("{path}[{index}]");
                    match effective.get(index) {
                        None => out.push(format!(
                            "{here}: sent {value}, not in the effective settings"
                        )),
                        Some(effective) => walk(value, effective, &here, out),
                    }
                }
            }
            (sent, effective) if !same_value(sent, effective) => {
                out.push(format!("{path}: sent {sent}, effective {effective}"))
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(
        &Value::Object(sent.clone()),
        &Value::Object(effective.clone()),
        "",
        &mut out,
    );
    out
}

/// Equality that lets 3 match 3.0: Freerouting echoes some integers as floats.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() <= 1e-9 * x.abs().max(1.0),
        _ => a == b,
    }
}

/// A request Freerouting did not answer in time, told apart from other errors
/// so a missed poll can be retried.
#[derive(Debug)]
struct RequestTimedOut {
    method: String,
}

impl std::fmt::Display for RequestTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Freerouting MCP request '{}' timed out", self.method)
    }
}

impl std::error::Error for RequestTimedOut {}

fn is_request_timeout(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<RequestTimedOut>().is_some())
}

/// Whether `response` answers a request sent before the one awaited as `id`.
fn is_stale_response(response: &Value, id: u64) -> bool {
    response
        .get("id")
        .and_then(Value::as_u64)
        .is_some_and(|earlier| earlier < id)
}

fn duration_string(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let seconds = seconds % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

fn compact(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 2_000 {
        let truncated: String = text.chars().take(2_000).collect();
        format!("{truncated}...")
    } else {
        text
    }
}

#[cfg(test)]
pub(crate) mod tests;
