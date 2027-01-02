//! Freerouting: finding the JAR and its Java runtime, and routing a Specctra
//! DSN through the JAR's headless MCP server ([`mcp`]).
//!
//! The `check_freerouting` and `route_specctra_dsn` tools are registered in
//! the `autorouting` toolset.

pub mod mcp;

use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tools::{BoundedList, extension_is, get_path, response_limit};
use anyhow::Context;
use serde_json::json;
use std::path::{Path, PathBuf};

fn is_freerouting_jar(path: &Path) -> bool {
    path.is_file()
        && extension_is(path, "jar")
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().contains("freerouting"))
}

// The macOS package uses an unversioned main JAR. jpackage puts the
// --app-version passed by Freerouting's release script in the launcher config.
fn macos_bundle_version(path: &Path) -> Option<String> {
    if !path.ends_with("freerouting.app/Contents/app/freerouting-executable.jar") {
        return None;
    }
    let config = std::fs::read_to_string(path.with_file_name("freerouting.cfg")).ok()?;
    config
        .lines()
        .find_map(|line| line.strip_prefix("java-options=-Djpackage.app-version="))
        .map(String::from)
}

/// Freerouting introduced stdio MCP in 2.3.0. An unversioned executable
/// might support it, so prefer that to a known pre-MCP release.
fn freerouting_jar_rank(path: &Path) -> (bool, Vec<u64>, bool) {
    let bundle_version = macos_bundle_version(path);
    let stem = bundle_version
        .as_deref()
        .or_else(|| path.file_stem()?.to_str())
        .unwrap_or_default();
    let Some(start) = stem.find(|c: char| c.is_ascii_digit()) else {
        return (true, Vec::new(), false);
    };
    let rest = &stem[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    let version: Vec<u64> = rest[..end]
        .split('.')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().unwrap_or(u64::MAX))
        .collect();
    (version.as_slice() >= &[2, 3], version, end == rest.len())
}

fn best_jar(jars: impl Iterator<Item = PathBuf>) -> Option<PathBuf> {
    // Keep the first search root (or first name) on equal versions.
    jars.min_by_key(|path| std::cmp::Reverse(freerouting_jar_rank(path)))
}

fn find_freerouting_jar_below(root: &Path, remaining_depth: usize) -> Option<PathBuf> {
    if is_freerouting_jar(root) {
        return Some(root.to_path_buf());
    }
    if remaining_depth == 0 || !root.is_dir() {
        return None;
    }

    let mut entries = std::fs::read_dir(root).ok()?.flatten().collect::<Vec<_>>();
    entries.sort_by_cached_key(|entry| entry.file_name());

    best_jar(entries.into_iter().filter_map(|entry| {
        let path = entry.path();
        if entry.file_type().ok()?.is_dir() {
            return find_freerouting_jar_below(&path, remaining_depth - 1);
        }
        is_freerouting_jar(&path).then_some(path)
    }))
}

/// Where Freerouting discovery looks when the caller passes no `jar_path`, in
/// the order it looks. The concrete places come from the tables below, and
/// both the search and the `jar_path` description are built from those tables,
/// so what the schema says and what the search does cannot drift apart. There
/// is no configuration setting: the schema once said "uses config default" for
/// one that never existed (#787).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum FreeroutingLocation {
    KicadThirdPartyVariable,
    KicadPluginFolder,
    WorkingDirectory,
    SystemDirectory,
    PathDirectory,
}

/// Keep reporting these standard locations even before KiCad creates them.
const FREEROUTING_KICAD_VERSIONS: [&str; 3] = ["10.0", "9.0", "8.0"];

/// Plugin folders below a home directory: the variable naming the home, the
/// folder below it (`<version>` stands for each version), and whether it is
/// searched on Windows only. A home that is not absolute is skipped.
const FREEROUTING_PLUGIN_FOLDERS: [(&str, &str, bool); 3] = [
    ("HOME", "Documents/KiCad/<version>/3rdparty/plugins", false),
    (
        "HOME",
        ".local/share/kicad/<version>/3rdparty/plugins",
        false,
    ),
    (
        "USERPROFILE",
        "Documents/KiCad/<version>/3rdparty/plugins",
        true,
    ),
];

/// The JAR looked for in the server's working directory.
const FREEROUTING_WORKING_DIRECTORY_JAR: &str = "freerouting.jar";

/// System install directories.
fn system_directories(macos: bool) -> impl Iterator<Item = &'static str> {
    ["/usr/local/lib/freerouting", "/opt/freerouting"]
        .into_iter()
        .chain(macos.then_some("/Applications/freerouting.app/Contents/app"))
}

/// The variable whose directories are searched last.
const FREEROUTING_PATH_VARIABLE: &str = "PATH";

impl FreeroutingLocation {
    /// Every location, in search order.
    const ALL: [Self; 5] = [
        Self::KicadThirdPartyVariable,
        Self::KicadPluginFolder,
        Self::WorkingDirectory,
        Self::SystemDirectory,
        Self::PathDirectory,
    ];

    fn kind(self) -> &'static str {
        match self {
            Self::KicadThirdPartyVariable => "kicad_3rd_party_variable",
            Self::KicadPluginFolder => "kicad_plugin_folder",
            Self::WorkingDirectory => "working_directory",
            Self::SystemDirectory => "system_directory",
            Self::PathDirectory => "path_directory",
        }
    }

    /// How many directory levels below one of these roots are searched.
    fn depth(self) -> usize {
        match self {
            Self::KicadThirdPartyVariable | Self::KicadPluginFolder => 5,
            Self::WorkingDirectory => 0,
            Self::SystemDirectory => 3,
            Self::PathDirectory => 1,
        }
    }

    fn description(self) -> String {
        match self {
            Self::KicadThirdPartyVariable => {
                "every KICAD<N>_3RD_PARTY directory (N is a KiCad major version)".into()
            }
            Self::KicadPluginFolder => format!(
                "KiCad plugin folders for {} and every other installed major.minor version: {}",
                english_list(FREEROUTING_KICAD_VERSIONS.iter().map(|v| v.to_string())),
                english_list(FREEROUTING_PLUGIN_FOLDERS.iter().map(
                    |(home, folder, windows_only)| {
                        let place = format!("${home}/{folder}");
                        if *windows_only {
                            format!("{place} (Windows only)")
                        } else {
                            place
                        }
                    }
                ))
            ),
            Self::WorkingDirectory => {
                format!("{FREEROUTING_WORKING_DIRECTORY_JAR} in the server's working directory")
            }
            Self::SystemDirectory => {
                english_list(system_directories(cfg!(target_os = "macos")).map(String::from))
            }
            Self::PathDirectory => format!("every directory on {FREEROUTING_PATH_VARIABLE}"),
        }
    }
}

/// `a`, `a and b`, or `a, b and c`.
fn english_list(items: impl Iterator<Item = String>) -> String {
    let items: Vec<String> = items.collect();
    match items.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

pub fn freerouting_jar_path_description() -> String {
    let locations = FreeroutingLocation::ALL
        .iter()
        .map(|location| location.description())
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "Path to a Freerouting JAR (optional). When omitted, Copperpour searches, in order: \
         {locations}. Across all locations the highest version (file name or macOS \
         launcher config) from 2.3.0 \
         (stdio MCP) wins, then an unversioned JAR, then the newest older version. \
         Relative paths are taken from the server's \
         working directory. \
         There is no configuration setting for it."
    )
}

/// One place discovery looked, and how many directory levels below it.
#[derive(Debug, Clone, PartialEq)]
struct FreeroutingSearchRoot {
    location: FreeroutingLocation,
    /// Always absolute: a relative `KICAD*_3RD_PARTY` or `PATH` entry is taken
    /// from the server's working directory, which is where the search reads
    /// it. A relative home is skipped instead (#179).
    path: PathBuf,
    depth: usize,
}

impl FreeroutingSearchRoot {
    fn evidence(&self) -> serde_json::Value {
        json!({
            "kind": self.location.kind(),
            "location_path": self.path,
            "max_depth": self.depth,
            "exists": self.path.exists(),
        })
    }
}

fn freerouting_search_roots() -> Vec<FreeroutingSearchRoot> {
    freerouting_search_roots_from(
        std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()),
        // On Unix, `HOME` as everywhere else: the account's home when unset.
        |name| match name {
            "HOME" if cfg!(unix) => crate::app_dirs::home_dir().map(Into::into),
            _ => std::env::var_os(name),
        },
        &std::env::current_dir().unwrap_or_default(),
        cfg!(target_os = "macos"),
    )
}

/// The search roots for a given environment, so a test can supply one without
/// touching the process's own.
fn freerouting_search_roots_from(
    names: impl Iterator<Item = String>,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
    working_directory: &Path,
    macos: bool,
) -> Vec<FreeroutingSearchRoot> {
    let mut roots: Vec<FreeroutingSearchRoot> = Vec::new();
    let mut push = |location: FreeroutingLocation, path: PathBuf| {
        let path = if path.is_absolute() {
            path
        } else {
            working_directory.join(path)
        };
        // `HOME` and `USERPROFILE` are often the same directory (Git Bash on
        // Windows sets both), and searching a root twice only repeats it in
        // the evidence.
        if !roots.iter().any(|root| root.path == path) {
            roots.push(FreeroutingSearchRoot {
                location,
                depth: location.depth(),
                path,
            })
        }
    };
    let below = |base: PathBuf, folder: &str| folder.split('/').fold(base, |p, part| p.join(part));

    let mut variables = names
        .filter_map(|name| {
            let key = if cfg!(windows) {
                name.to_ascii_uppercase()
            } else {
                name.clone()
            };
            let major = key.strip_prefix("KICAD")?.strip_suffix("_3RD_PARTY")?;
            Some((major.parse::<u32>().ok()?, name))
        })
        .collect::<Vec<_>>();
    variables.sort_by(|a, b| b.cmp(a));
    for (_, variable) in variables {
        if let Some(path) = var(&variable) {
            push(
                FreeroutingLocation::KicadThirdPartyVariable,
                PathBuf::from(path),
            );
        }
    }

    let mut homes: Vec<&str> = FREEROUTING_PLUGIN_FOLDERS
        .iter()
        .map(|(home, _, _)| *home)
        .collect();
    homes.dedup();
    for home_variable in homes {
        // A relative home is no home, not a folder below the cwd (#179).
        let Some(home) = var(home_variable)
            .map(PathBuf::from)
            .filter(|home| home.is_absolute())
        else {
            continue;
        };
        for (variable, folder, windows_only) in FREEROUTING_PLUGIN_FOLDERS {
            if variable != home_variable || (windows_only && !cfg!(target_os = "windows")) {
                continue;
            }
            let (base, suffix) = folder.split_once("<version>/").unwrap();
            let base = below(home.clone(), base);
            let installed = std::fs::read_dir(&base)
                .into_iter()
                .flatten()
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok());
            let mut versions = installed
                .chain(FREEROUTING_KICAD_VERSIONS.map(String::from))
                .filter_map(|name| {
                    let (major, minor) = name.split_once('.')?;
                    Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?, name))
                })
                .collect::<Vec<_>>();
            versions.sort_unstable();
            versions.dedup();
            for (_, _, version) in versions.into_iter().rev() {
                push(
                    FreeroutingLocation::KicadPluginFolder,
                    below(base.join(version), suffix),
                );
            }
        }
    }

    push(
        FreeroutingLocation::WorkingDirectory,
        PathBuf::from(FREEROUTING_WORKING_DIRECTORY_JAR),
    );
    for directory in system_directories(macos) {
        push(
            FreeroutingLocation::SystemDirectory,
            PathBuf::from(directory),
        );
    }
    if let Some(path) = var(FREEROUTING_PATH_VARIABLE) {
        for directory in std::env::split_paths(&path) {
            push(FreeroutingLocation::PathDirectory, directory);
        }
    }
    roots
}

/// What looking for the Freerouting JAR found.
#[derive(Debug, PartialEq)]
enum FreeroutingJar {
    Found(PathBuf),
    /// The caller passed `jar_path`, and it is not a file.
    SuppliedPathIsNotAFile(PathBuf),
    /// Discovery searched every root and found no JAR.
    NotFound(Vec<FreeroutingSearchRoot>),
}

fn resolve_freerouting_jar(args: &serde_json::Value) -> FreeroutingJar {
    resolve_jar_from(args, freerouting_search_roots)
}

fn resolve_jar_from(
    args: &serde_json::Value,
    search: impl FnOnce() -> Vec<FreeroutingSearchRoot>,
) -> FreeroutingJar {
    if let Some(path) = args["jar_path"].as_str() {
        let path = PathBuf::from(path);
        return if path.is_file() {
            FreeroutingJar::Found(path)
        } else {
            FreeroutingJar::SuppliedPathIsNotAFile(path)
        };
    }

    let roots = search();
    match best_jar(
        roots
            .iter()
            .filter_map(|root| find_freerouting_jar_below(&root.path, root.depth)),
    ) {
        Some(jar) => FreeroutingJar::Found(jar),
        None => FreeroutingJar::NotFound(roots),
    }
}

fn command_output(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    [stdout.trim(), stderr.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Budget for `java -version`, which starts the JVM without loading a JAR.
const JAVA_VERSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Budget for `check_freerouting`'s `-help` JAR probe. Booting the full
/// Freerouting fat JAR needs the same startup budget as the MCP server
/// itself, not the short `java -version` budget (#1622).
const FREEROUTING_PROBE_TIMEOUT: std::time::Duration = mcp::STARTUP_TIMEOUT;

async fn run_java_command(
    command: &mut tokio::process::Command,
    timeout: std::time::Duration,
) -> anyhow::Result<std::process::Output> {
    command.kill_on_drop(true);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| {
            anyhow::anyhow!("Java command timed out after {} seconds", timeout.as_secs())
        })??;
    Ok(output)
}

async fn java_version(
    command: &mut tokio::process::Command,
) -> anyhow::Result<std::process::Output> {
    run_java_command(command.arg("-version"), JAVA_VERSION_TIMEOUT).await
}

fn old_java_message(java: &Path, found: u32, required: u32) -> String {
    format!(
        "This Freerouting JAR needs Java {required} or later, but {} is Java {found}. \
         Install a newer JDK, or point JAVA_HOME at one.",
        java.display()
    )
}

/// Build the Freerouting MCP tools (`check_freerouting` and `route_specctra_dsn`).
pub fn tools() -> Vec<copperpour_tool_api::tools::ToolDef> {
    vec![
        copperpour_tool_api::tool!(
            "check_freerouting",
            "Locate a Freerouting installation, including KiCad PCM plugin directories, and verify that its Java runtime is available.",
            json!({
                "type": "object",
                "properties": {
                    "jar_path": { "type": "string", "description": freerouting_jar_path_description() }
                },
                "required": []
            }),
            |args, ctx| async move { check_freerouting(args, ctx).await }
        ),
        copperpour_tool_api::tool!(
            "route_specctra_dsn",
            "Route an existing Specctra DSN through the local Freerouting JAR's native headless MCP server and create a new SES file. Requires a compatible Java runtime. A missing executable or a confirmed older Java release returns plan_blocked before routing. Uses the documented session/job state machine, never sends board data to a cloud service, and never replaces an existing output. Nets that export_specctra_dsn left out of routing (its copperpour_unrouted_* classes) are added to autorouter.ignore_net_classes, before any the caller lists, and named in ignored_net_classes; a DSN that names such classes but does not parse, is not UTF-8 and declares one, or writes one outside its network classes, is refused. A Freerouting older than 2.6.0 still routes ignored classes in its fanout and optimizer, so such a DSN is refused there (plan_blocked) before a job is created. When overall_timeout_seconds is reached (final_state OVERALL_TIMEOUT), open_nets names the nets the SES leaves open, worked out from the DSN and the SES.",
            json!({
                "type": "object",
                "properties": {
                    "dsn_path": { "type": "string", "description": "Existing Specctra .dsn input" },
                    "ses_output_path": { "type": "string", "description": "New .ses output path; existing files are never replaced" },
                    "jar_path": { "type": "string", "description": freerouting_jar_path_description() },
                    "max_passes": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Routing passes (Freerouting's autorouter.max_passes). Unlimited by default: the router stops once every connection is routed or no pass makes progress." },
                    "optimizer_enabled": { "type": "boolean" },
                    "optimizer_max_passes": { "type": "integer", "minimum": 1, "maximum": 100, "description": "At most this many optimizer passes (Freerouting's optimizer.max_passes, default 100). Each pass can take minutes on a dense board." },
                    "optimizer_improvement_threshold": { "type": "number", "minimum": 0, "maximum": 100, "description": "Stop optimizing after a pass that improves the optimizer score by less than this many percent (Freerouting's default 2.5). Lower it to keep optimizing for smaller gains, down to 0.1 (0 is sent as given). Values above 0 and below 0.1 are refused: Freerouting reads them as fractions and multiplies them by 100." },
                    "plane_nets": { "type": "array", "items": { "type": "string" }, "description": "Net names Freerouting treats as power-plane nets (its plane_nets): plane routing mode and cheaper vias to the plane. A (plane ...) declared in the DSN already marks its net the same way." },
                    "plane_as_obstacle": { "type": "boolean", "description": "Whether copper pours block foreign traces (Freerouting's plane_as_obstacle, default false)." },
                    "project_path": { "type": "string", "description": "KiCad .kicad_pro whose design rules apply. By default, the only .kicad_pro next to the DSN, else the only one in its parent folder; with several, none is guessed. Its min_copper_edge_clearance, min_hole_to_hole and min_hole_clearance (mm) are sent as Freerouting's copper_to_edge_clearance_um, hole_to_hole_um and hole_clearance_um, which the DSN does not carry; a rule at 0 is left to Freerouting's default. router_settings and the named arguments win over them. A project that is named or found but cannot be read is refused before routing. A rule the JAR does not apply is listed in project_rules.not_applied, not refused. Its .kicad_dru, named like it, is uploaded unchanged when the JAR lists upload_job_kicad_file; without that tool, a file with a rule a route could break is refused (plan_blocked) and a pad-only one is listed in project_rules.not_applied. A .kicad_dru that does not parse is refused." },
                    "neck_to_min_track_width": { "type": "boolean", "description": "Also send the project's min_track_width as Freerouting's neck_width_um (default false), so a connection that fails at its net class width is retried at the minimum track width. The DSN only carries net class widths. Freerouting narrows the whole connection, on any net, power and mains classes included, and KiCad's DRC does not flag a track narrower than its net class: check power net widths after routing. Sent as if set in router_settings, so refused when Freerouting does not apply it; refused before routing when no project is read or its min_track_width is not above 0. An explicit router_settings.neck_width_um wins. The value sent is reported in project_rules.neck_width_um." },
                    "router_settings": { "type": "object", "additionalProperties": true, "description": "\
                        Any Freerouting router setting, in its JSON shape, passed through as given; the named arguments above are merged on top and win. \
                        Groups: autorouter.{max_passes, max_threads, max_items, ignore_net_classes}, fanout.{enabled, max_passes, ripup_allowed, min_escape_length_mm, max_escape_length_mm, start_via_diameter_mm, end_via_diameter_mm, pin_sorting_order, fallback_to_board_vias}, optimizer.{enabled, max_passes, max_threads, improvement_threshold, enable_preflight_guards, max_consecutive_failures, max_autoroute_passes, trace_ripup_cost_factor}, scoring.{via_costs, plane_via_costs, start_ripup_costs, default_preferred_direction_trace_cost, default_undesired_direction_trace_cost, bend_penalty}, router_scoring.*, optimizer_scoring.*, and top level copper_to_edge_clearance_um, hole_clearance_um, clearance_tolerance_um, neck_width_um, automatic_neckdown, strict_drc, trace_pull_tight_accuracy, allowed_via_types, plane_nets, plane_as_obstacle, max_threads, layers. \
                        A negative number that would be sent is refused before routing starts, and named in the error: no Freerouting setting means anything below zero. \
                        Its optimizer.improvement_threshold is refused above 0 and below 0.1, as optimizer_improvement_threshold is. \
                        A setting Freerouting does not apply (unknown key, typo, value it replaced) is refused before routing starts, and named in the error, arrays compared element by element (layers[0].bend_cost). \
                        settings_checked is false when the settings could not be read back from Freerouting (no get_effective_settings): the routing then runs unchecked." },
                    "job_timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 86400, "description": "Freerouting's own job limit. A job that reaches it ends TIMED_OUT and Freerouting refuses its output: the routing is lost. To bound the optimizer, use optimize_seconds." },
                    "optimize_seconds": { "type": "integer", "minimum": 0, "maximum": 86399, "description": "Once routing is complete and the optimizer has started (optimizer_enabled), let it run this many seconds, then keep the best board found so far and stop the job (final_state OPTIMIZATION_STOPPED). Detection reads Freerouting's log; without it the optimizer runs to its end. overall_timeout_seconds still bounds the whole call (see there); its default leaves 900 s for routing on top of optimize_seconds. At most 86399: overall_timeout_seconds is at most 86400 and must exceed it." },
                    "overall_timeout_seconds": { "type": "integer", "minimum": 10, "maximum": 86400, "description": "Hard limit on the whole call, routing and optimizer together. At every poll while the job runs, the call takes the board Freerouting has last published. A job that ends before the limit is returned as usual; if the limit is reached first, the call returns the last board taken, written to ses_output_path, and the job is killed: success false, final_state OVERALL_TIMEOUT, since the call did not get the job's final output. That board can be older than the router's latest pass: when Freerouting restores an earlier board while routing (every fourth pass from the eighth, or on a strict_drc rejection), the published board stops advancing until that pass loop ends; and when a loop stops incomplete, Freerouting's fallback attempts (on by default; router_settings autorouter.fallback_strategies \"none\" turns them off) start again from the input, so the last board taken can be an early board of an attempt, worse than one taken before. unrouted_connections and last_activity come from Freerouting's log when the board was taken and can differ from it; poll_count is the poll that took it, elapsed_seconds the time at the limit. If no board was held at the limit, the call returns plan_blocked with no SES. Default 900, plus optimize_seconds when that is given, at most 86400. With optimize_seconds, it must exceed optimize_seconds, whether or not the optimizer runs (optimizer_enabled), since the optimizer window opens only once routing is done; a call that breaks this is refused before Java starts." },
                    "limit": { "type": "integer", "minimum": 0, "description": "Most nets listed in open_nets and in its undecided (default 200, 0 for counts only). open_nets is in an OVERALL_TIMEOUT answer: count and nets are the nets whose pads and routing are still in separate parts, for export_specctra_dsn's nets_to_route; undecided lists, each with its reason, the nets the DSN and SES do not settle, such as one joined only through a copper zone, whose fill neither file has. Nets in classes left out of routing, by the export or by ignore_net_classes, are in neither. When the files cannot be compared, count is null and reason says why." }
                },
                "required": ["dsn_path", "ses_output_path"]
            }),
            |args, ctx| async move { route_specctra_dsn(args, ctx).await }
        ),
    ]
}

/// The `check_freerouting` tool.
pub async fn check_freerouting(
    args: &serde_json::Value,
    _ctx: &copperpour_tool_api::tools::ToolContext,
) -> anyhow::Result<CallToolResult> {
    check_freerouting_with_probe_timeout(args, FREEROUTING_PROBE_TIMEOUT).await
}

async fn check_freerouting_with_probe_timeout(
    args: &serde_json::Value,
    probe_timeout: std::time::Duration,
) -> anyhow::Result<CallToolResult> {
    match resolve_freerouting_jar(args) {
        FreeroutingJar::SuppliedPathIsNotAFile(path) => Ok(CallToolResult::json(&json!({
            "available": false,
            "engine_found": false,
            "native_mcp_available": false,
            "bridge_available": false,
            "checked_path": path,
            "note": format!("jar_path is not a file: {}", path.display())
        }))),
        FreeroutingJar::NotFound(roots) => Ok(CallToolResult::json(&json!({
            "available": false,
            "engine_found": false,
            "native_mcp_available": false,
            "bridge_available": false,
            "searched_locations": roots.iter().map(FreeroutingSearchRoot::evidence).collect::<Vec<_>>(),
            "note": "No Freerouting JAR was found in any searched location. Install Freerouting \
                     (KiCad's Plugin and Content Manager, or \
                     https://github.com/freerouting/freerouting/releases), or pass jar_path."
        }))),
        FreeroutingJar::Found(jar_path) => {
            let java_path = crate::java_runtime::java_executable();
            let mut java_command = tokio::process::Command::new(&java_path);
            let java = match java_version(&mut java_command).await {
                Ok(output) => output,
                Err(error) => {
                    return Ok(CallToolResult::json(&json!({
                        "available": false,
                        "engine_found": true,
                        "native_mcp_available": false,
                        "bridge_available": false,
                        "jar_path": jar_path,
                        "java_path": java_path,
                        "java_available": false,
                        "note": error.to_string()
                    })));
                }
            };
            if !java.status.success() {
                return Ok(CallToolResult::json(&json!({
                    "available": false,
                    "engine_found": true,
                    "native_mcp_available": false,
                    "bridge_available": false,
                    "jar_path": jar_path,
                    "java_path": java_path,
                    "java_available": false,
                    "java_output": command_output(&java),
                    "note": "Freerouting was found, but Java did not start successfully"
                })));
            }

            // An older Java only fails once the JAR is loaded, with
            // UnsupportedClassVersionError: say so before anything else runs.
            let java_release = crate::java_runtime::java_release(&command_output(&java));
            let required_release = crate::java_runtime::required_java_release(&jar_path);
            if let (Some(found), Some(required)) = (java_release, required_release)
                && found < required
            {
                return Ok(CallToolResult::json(&json!({
                    "available": false,
                    "engine_found": true,
                    "native_mcp_available": false,
                    "bridge_available": false,
                    "jar_path": jar_path,
                    "java_path": java_path,
                    "java_available": true,
                    "java_release": found,
                    "required_java_release": required,
                    "note": old_java_message(&java_path, found, required)
                })));
            }

            let mut freerouting_command = tokio::process::Command::new(&java_path);
            freerouting_command.args([
                mcp::JAVA_HEADLESS_ARG,
                "-jar",
                jar_path.to_str().unwrap_or(""),
                // Freerouting has no `--version`: it rejects the argument and
                // exits 1. `-help` exits 0 on every release since 1.9 and
                // logs the version first.
                FREEROUTING_PROBE_ARG,
            ]);
            let freerouting = run_java_command(&mut freerouting_command, probe_timeout).await;
            let (version_checked, version_output) = match freerouting {
                Ok(output) => (output.status.success(), command_output(&output)),
                Err(error) => (false, error.to_string()),
            };
            let freerouting_version = freerouting_version(&version_output);

            let bridge = mcp::probe_local(&jar_path, &java_path).await;
            // Available means the JAR actually ran here, not merely that a JAR
            // and some `java` exist.
            let note = (!version_checked).then(|| {
                format!(
                    "Java started, but the Freerouting JAR did not run with {} (`{}` \
                     failed): see version_output",
                    java_path.display(),
                    FREEROUTING_PROBE_ARG
                )
            });
            let mut body = json!({
                "available": version_checked,
                "engine_found": true,
                "native_mcp_available": bridge.native_mcp_available,
                "bridge_available": bridge.bridge_available,
                "jar_path": jar_path,
                "java_path": java_path,
                "java_available": true,
                "java_release": java_release,
                "required_java_release": required_release,
                "java_output": command_output(&java),
                "version_checked": version_checked,
                "version_output": version_output,
                "freerouting_version": freerouting_version,
                "server_protocol_version": bridge.server_protocol_version,
                "native_mcp_tool_count": bridge.tool_count,
                "native_mcp_diagnostics": bridge.diagnostics,
                "bridge_error": bridge.error
            });
            // The key stays absent when the JAR ran, as before this change.
            if let Some(note) = note {
                body["note"] = json!(note);
            }
            Ok(CallToolResult::json(&body))
        }
    }
}

/// The argument `check_freerouting` runs the JAR with to prove it starts.
const FREEROUTING_PROBE_ARG: &str = "-help";

/// The version Freerouting logs when it starts (`Freerouting v2.6.0
/// (build-date: ...)`), if the output has it.
fn freerouting_version(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let rest = &line[line.find("Freerouting v")? + "Freerouting v".len()..];
        let version: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
            .collect();
        version
            .starts_with(|c: char| c.is_ascii_digit())
            .then_some(version)
    })
}

/// The KiCad project whose design rules `route_specctra_dsn` sends, and why
/// it is that one, or why there is none.
#[derive(Debug, PartialEq, Eq)]
enum RouteProject {
    /// `project_path`, as given.
    Given(PathBuf),
    /// The only `.kicad_pro` in the DSN's folder, else in its parent.
    Found(PathBuf),
    /// No `.kicad_pro` in either folder.
    NoneFound,
    /// Several `.kicad_pro` in this folder: none is guessed.
    Several(PathBuf),
}

/// The `.kicad_pro` files directly in `dir`.
fn kicad_projects_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut projects: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file() && extension_is(path, "kicad_pro"))
        .collect();
    projects.sort();
    projects
}

/// Which project's rules apply to `dsn`: `project_path` when given, else the
/// only `.kicad_pro` in the DSN's folder, else the only one in its parent (a
/// `route/` subfolder is common). Several in the first folder that has any:
/// none is guessed, and the parent is not searched.
fn route_project(project_path: Option<PathBuf>, dsn: &Path) -> RouteProject {
    if let Some(project) = project_path {
        return RouteProject::Given(project);
    }
    let folder = match dsn.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    for dir in [Some(folder), folder.parent()].into_iter().flatten() {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        let mut projects = kicad_projects_in(dir);
        match projects.len() {
            0 => continue,
            1 => return RouteProject::Found(projects.remove(0)),
            _ => return RouteProject::Several(dir.to_path_buf()),
        }
    }
    RouteProject::NoneFound
}

/// What `route_specctra_dsn` read from the KiCad project, reported under
/// `project_rules` in its answer.
#[derive(Debug, Default)]
struct ProjectRules {
    project_path: Option<PathBuf>,
    /// The Freerouting settings read from it, before the caller's own.
    sent: serde_json::Map<String, serde_json::Value>,
    /// Why no project rules were sent, when none were.
    note: Option<String>,
    /// The project's `min_track_width`, in um, read whether or not it is sent.
    min_track_width_um: Option<f64>,
    /// `neck_width_um` sent from `min_track_width`, at the caller's request
    /// (`neck_to_min_track_width`).
    neck_width_um: Option<f64>,
    /// The project's custom rules file, `<project>.kicad_dru`, when it has one.
    custom_rules: Option<mcp::CustomRulesFile>,
}

/// With `neck_to_min_track_width`, the `neck_width_um` to send: the project's
/// `min_track_width`. An explicit `router_settings.neck_width_um` wins, and
/// then nothing is taken from the project. Asked for without a project, or
/// with a project that has no `min_track_width` above 0, the call is refused:
/// routing at the class widths only is what the caller asked to avoid.
fn neck_from_project(
    requested: bool,
    router_settings: Option<&serde_json::Map<String, serde_json::Value>>,
    project: &ProjectRules,
) -> Result<Option<f64>, CallToolResult> {
    if !requested || router_settings.is_some_and(|settings| settings.contains_key("neck_width_um"))
    {
        return Ok(None);
    }
    if let Some(um) = project.min_track_width_um {
        return Ok(Some(um));
    }
    let reason = match &project.project_path {
        Some(path) => format!(
            "neck_to_min_track_width needs a min_track_width above 0, and the KiCad project \
             {} has none",
            path.display()
        ),
        None => format!(
            "neck_to_min_track_width needs the KiCad project's min_track_width: {}",
            project.note.as_deref().unwrap_or("no project read")
        ),
    };
    Err(CallToolResult::error_kind(
        ToolErrorKind::InvalidArgument {
            field: "neck_to_min_track_width".to_string(),
            reason: reason.clone(),
        },
        format!("{reason}. Nothing was routed."),
    ))
}

/// Read the design rules of `project`. A project that is named or found but
/// cannot be read is refused: routing without its rules is what this call
/// would otherwise do in silence.
fn read_project_rules(project: RouteProject) -> Result<ProjectRules, CallToolResult> {
    let (path, how) = match project {
        RouteProject::Given(path) => (path, "project_path"),
        RouteProject::Found(path) => (path, "found next to the DSN"),
        RouteProject::NoneFound => {
            return Ok(ProjectRules {
                note: Some(
                    "no .kicad_pro next to the DSN or in its parent folder: no project rules \
                     sent; pass project_path to send them"
                        .to_string(),
                ),
                ..ProjectRules::default()
            });
        }
        RouteProject::Several(dir) => {
            return Ok(ProjectRules {
                note: Some(format!(
                    "several .kicad_pro in {}: no project rules sent; pass project_path to \
                     choose one",
                    dir.display()
                )),
                ..ProjectRules::default()
            });
        }
    };
    if !path.is_file() {
        return Err(CallToolResult::error_kind(
            ToolErrorKind::file_not_found(&path),
            format!(
                "project_path is not a file: {}. Nothing was routed.",
                path.display()
            ),
        ));
    }
    let refuse = |reason: String| {
        Err(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: "project_path".to_string(),
                reason: reason.clone(),
            },
            format!("{reason}. Nothing was routed."),
        ))
    };
    if !extension_is(&path, "kicad_pro") {
        return refuse(format!(
            "project_path must be a KiCad .kicad_pro file: {}",
            path.display()
        ));
    }
    let parsed = std::fs::read_to_string(&path)
        .map_err(|error| error.to_string())
        .and_then(|content| {
            serde_json::from_str::<serde_json::Value>(&content).map_err(|error| error.to_string())
        });
    match parsed {
        Ok(project) => Ok(ProjectRules {
            sent: mcp::project_route_rules(&project),
            min_track_width_um: mcp::project_min_track_width_um(&project),
            project_path: Some(path),
            ..ProjectRules::default()
        }),
        Err(error) => refuse(format!(
            "cannot read the KiCad project {} ({how}): {error}; pass project_path to name \
             a readable one",
            path.display()
        )),
    }
}

/// The custom rules file KiCad keeps beside `project`, named like it, and
/// why a route could break one of its rules, if one could. KiCad names the
/// file after the board (`PCB_BASE_EDIT_FRAME::GetDesignRulesPath`), and a
/// project's board is named like the project. A file that cannot be read or
/// does not parse against the board's layer names is refused, as
/// `export_specctra_dsn` refuses it.
fn custom_rules_beside(
    project: &Path,
) -> anyhow::Result<Result<Option<mcp::CustomRulesFile>, CallToolResult>> {
    use anyhow::Context as _;
    let path = project.with_extension("kicad_dru");
    if !path.is_file() {
        return Ok(Ok(None));
    }
    let text = match copperpour_tool_api::tools::classify_required_file_read(
        std::fs::read_to_string(&path).map_err(copperpour_sexp::SexpError::Io),
        &path,
        "Custom rules file",
        "Save the custom rules as UTF-8 before routing",
    )
    .with_context(|| format!("read {}", path.display()))?
    {
        Ok(text) => text,
        Err(refusal) => return Ok(Err(refusal)),
    };
    // A layer clause may name a layer by the name the board gives it.
    let board = project.with_extension("kicad_pcb");
    let rules_board = if board.is_file() {
        match copperpour_tool_api::tools::rules_board(&board)? {
            Ok(rules_board) => rules_board,
            Err(refusal) => return Ok(Err(refusal)),
        }
    } else {
        Default::default()
    };
    let checked = copperpour_tool_api::tools::dru_rules::check_rules(&text, &rules_board);
    if let Some(fault) = checked.faults.first() {
        let reason = format!(
            "the custom rules file {} does not parse: {fault}",
            path.display()
        );
        return Ok(Err(CallToolResult::error_kind(
            ToolErrorKind::PlanBlocked {
                operation: "route_specctra_dsn".to_string(),
                reasons: vec![reason.clone()],
            },
            format!("{reason}. Fix any parse errors first. Nothing was routed."),
        )));
    }
    Ok(Ok(Some(mcp::CustomRulesFile {
        breakable: copperpour_tool_api::tools::dru_rules::router_invariant_rules(&text).err(),
        path,
    })))
}

/// `router_settings` with the `neck_width_um` taken from the project, sent
/// as if the caller had set it: it asked for it, so Freerouting not applying
/// it refuses the run, unlike a project rule.
fn router_settings_with_neck(
    router_settings: Option<serde_json::Map<String, serde_json::Value>>,
    neck_width_um: Option<f64>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let Some(neck) = neck_width_um else {
        return router_settings;
    };
    let mut settings = router_settings.unwrap_or_default();
    settings.insert("neck_width_um".to_string(), json!(neck));
    Some(settings)
}

/// The DSN's classes that hold nets the export left out of routing, or why
/// they cannot be told: a DSN that names the prefix (in any case) but does
/// not parse, one that is not UTF-8 and declares such a class, or one that
/// writes such a class where the scan finds none: commented out, outside
/// `network`, or where Freerouting may read it and the scan does not. A DSN
/// that is not UTF-8 is read with its bad bytes replaced; one that declares no
/// such class goes on as before.
fn unrouted_classes(dsn: &[u8]) -> Result<Vec<String>, String> {
    let (text, utf8_error) = match std::str::from_utf8(dsn) {
        Ok(text) => (std::borrow::Cow::Borrowed(text), None),
        Err(error) => (String::from_utf8_lossy(dsn), Some(error)),
    };
    match crate::specctra::unrouted_classes_in_dsn(&text) {
        Ok(classes) => {
            let mut missed = crate::specctra::unrouted_classes_written_in(&text);
            missed.retain(|name| !classes.contains(name));
            match utf8_error {
                Some(error) if !classes.is_empty() => Err(format!("is not UTF-8: {error}")),
                _ if !missed.is_empty() => Err(format!(
                    "also writes {} where Copperpour cannot tell whether Freerouting reads a \
                     class: outside the network list, or in a comment, a string or a list it does \
                     not know. Remove that text or export the DSN again",
                    missed.into_iter().collect::<Vec<_>>().join(", ")
                )),
                _ => Ok(classes),
            }
        }
        Err(error) if crate::specctra::mentions_unrouted_class(&text) => {
            Err(format!("does not parse: {error:#}"))
        }
        Err(_) => Ok(Vec::new()),
    }
}

/// `router_settings` with `classes` added to `autorouter.ignore_net_classes`,
/// before any the caller listed there. Sent as if the caller had set them, so
/// a Freerouting that does not apply the setting refuses the run rather than
/// routing nets the export left out. A caller's `autorouter` that is not an
/// object, or `ignore_net_classes` that is not an array of names, is
/// refused: the export's classes could not be added to it.
fn router_settings_ignoring(
    router_settings: Option<serde_json::Map<String, serde_json::Value>>,
    classes: &[String],
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, String> {
    if classes.is_empty() {
        return Ok(router_settings);
    }
    let mut settings = router_settings.unwrap_or_default();
    let autorouter = settings
        .entry("autorouter")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("router_settings.autorouter must be an object")?;
    let mut names = match autorouter.get("ignore_net_classes") {
        None => Vec::new(),
        Some(serde_json::Value::Array(names)) => names
            .iter()
            .map(|name| name.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or("router_settings.autorouter.ignore_net_classes must hold class names")?,
        Some(_) => {
            return Err(
                "router_settings.autorouter.ignore_net_classes must be an array of class names"
                    .to_string(),
            );
        }
    };
    // The DSN's classes go first. Freerouting joins a name that matches no
    // class with the names after it until the joined name matches one (a
    // KiCad composite class, `A,B`), so a caller's name listed before them
    // could take one of them into such a class and leave its nets routed.
    names.retain(|name| !classes.contains(name));
    let names = classes.iter().cloned().chain(names).collect::<Vec<_>>();
    autorouter.insert("ignore_net_classes".to_string(), json!(names));
    Ok(Some(settings))
}

/// Names the classes Freerouting was told to ignore in the response. Its
/// unrouted count is the board's and includes those nets' open connections,
/// which it counts but does not route (#1654), so `success` still means the
/// board is complete; the message says where the count may come from.
fn note_ignored_classes(body: &mut serde_json::Value, ignored_net_classes: &[String]) {
    body["ignored_net_classes"] = json!(ignored_net_classes);
    if ignored_net_classes.is_empty() || body["unrouted_connections"].as_u64().unwrap_or(0) == 0 {
        return;
    }
    if let Some(message) = body["message"].as_str() {
        body["message"] = json!(format!(
            "{message}. The count includes any open connections on the nets left out of \
             routing ({}): Freerouting counts them but does not route them",
            ignored_net_classes.join(", ")
        ));
    }
}

/// Name in `body` the nets the board taken at the overall timeout leaves open,
/// without those in the classes `router_settings` told Freerouting to ignore. The
/// routing is delivered either way, so files that cannot be compared give the reason.
fn note_open_nets(
    body: &mut serde_json::Value,
    dsn: &[u8],
    ses: &Path,
    router_settings: Option<&serde_json::Map<String, serde_json::Value>>,
    limit: usize,
) {
    if body["final_state"] != mcp::OVERALL_TIMEOUT {
        return;
    }
    let ignored = router_settings
        .and_then(|settings| settings.get("autorouter")?["ignore_net_classes"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|class| class.as_str().map(str::to_string))
        .collect::<Vec<_>>();
    let compare = || {
        let dsn = std::str::from_utf8(dsn).context("read the DSN")?;
        let ses = std::fs::read_to_string(ses).context("read the SES")?;
        crate::specctra::open_nets(dsn, &ses, &ignored)
    };
    let found = match compare() {
        Ok(found) => found,
        Err(error) => {
            body["open_nets"] = json!({ "count": null, "reason": format!("{error:#}") });
            return;
        }
    };
    let open = BoundedList::new(&found.open, limit);
    let undecided = BoundedList::new(&found.undecided, limit);
    let reasons = undecided.items.iter();
    let reasons = reasons.map(|(net, reason)| json!({ "net": net, "reason": reason }));
    body["open_nets"] = json!({
        "count": open.count,
        "truncated": open.truncated,
        "nets": open.items,
        "undecided": {
            "count": undecided.count,
            "truncated": undecided.truncated,
            "nets": reasons.collect::<Vec<_>>()
        }
    });
}

/// The `route_specctra_dsn` tool.
pub async fn route_specctra_dsn(
    args: &serde_json::Value,
    _ctx: &copperpour_tool_api::tools::ToolContext,
) -> anyhow::Result<CallToolResult> {
    let dsn = get_path(args, "dsn_path")?;
    // Freerouting does not find these rules in the DSN. The project is found
    // from the DSN's folder, so it is read as soon as the DSN is known: a
    // project that cannot be read is refused before any other check, and
    // before Java starts.
    let project_path = match args.get("project_path") {
        Some(value) if !value.is_null() => Some(get_path(args, "project_path")?),
        _ => None,
    };
    let mut project = match read_project_rules(route_project(project_path, &dsn)) {
        Ok(project) => project,
        Err(refusal) => return Ok(refusal),
    };
    if let Some(path) = &project.project_path {
        project.custom_rules = match custom_rules_beside(path)? {
            Ok(custom_rules) => custom_rules,
            Err(refusal) => return Ok(refusal),
        };
    }
    project.neck_width_um = match neck_from_project(
        args["neck_to_min_track_width"].as_bool().unwrap_or(false),
        args["router_settings"].as_object(),
        &project,
    ) {
        Ok(neck) => neck,
        Err(refusal) => return Ok(refusal),
    };
    let ses_output = get_path(args, "ses_output_path")?;
    let limit = match response_limit(args, 200) {
        Ok(limit) => limit,
        Err(refusal) => return Ok(refusal),
    };
    let overall_timeout_seconds = args["overall_timeout_seconds"]
        .as_u64()
        .unwrap_or_else(|| mcp::default_overall_timeout_seconds(args["optimize_seconds"].as_u64()));
    // Refused before the JAR lookup, as the threshold below is: the optimizer window opens only once
    // routing is done, so an overall timeout within it ends the call before the
    // optimizer can run. Only an explicit overall_timeout_seconds can fall within it:
    // optimize_seconds is at most 86399, and the default, at most 86400,
    // exceeds it.
    if let Some(optimize) = args["optimize_seconds"].as_u64()
        && let Some(reason) = mcp::overall_timeout_too_short(overall_timeout_seconds, optimize)
    {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: "overall_timeout_seconds".to_string(),
                reason: reason.clone(),
            },
            format!("{reason}. Nothing was routed."),
        ));
    }
    // The schema bounds the threshold to 0..=100 but cannot express this gap,
    // so it is refused here, before the JAR is even looked up. The threshold
    // checked is the one sent: the named argument wins over router_settings.
    let threshold_sent = match args["optimizer_improvement_threshold"].as_f64() {
        Some(threshold) => Some(("optimizer_improvement_threshold", threshold)),
        None => args["router_settings"]
            .as_object()
            .and_then(mcp::router_settings_threshold)
            .map(|threshold| (mcp::ROUTER_SETTINGS_THRESHOLD, threshold)),
    };
    if let Some((field, threshold)) =
        threshold_sent.filter(|(_, threshold)| mcp::threshold_read_as_fraction(*threshold))
    {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: field.to_string(),
                reason: mcp::THRESHOLD_READ_AS_FRACTION.to_string(),
            },
            format!(
                "{field} is {threshold}: a value {}. Nothing was routed.",
                mcp::THRESHOLD_READ_AS_FRACTION
            ),
        ));
    }
    let max_passes = args["max_passes"]
        .as_u64()
        .map(u32::try_from)
        .transpose()
        .map_err(|_| anyhow::anyhow!("max_passes is too large"))?;
    let job_timeout_seconds = args["job_timeout_seconds"].as_u64();
    // Nets the export left out of routing sit in classes Freerouting is told
    // to ignore; their pins stay, so their locked copper stays joined (#1654).
    // A path that is not a regular file is not read (a pipe would block),
    // and route_local refuses it, as before.
    let dsn_bytes = match std::fs::metadata(&dsn) {
        Ok(metadata) if metadata.is_file() => match std::fs::read(&dsn) {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                let error = anyhow::Error::new(copperpour_sexp::SexpError::Io(error));
                return match copperpour_tool_api::tools::sexp_read_refusal_in_chain(
                    &error,
                    &dsn,
                    "DSN",
                    "Export the DSN again before routing",
                ) {
                    Some(refusal) => Ok(refusal),
                    None => Err(error.context(format!("read DSN {}", dsn.display()))),
                };
            }
        },
        _ => None,
    };
    let ignored_net_classes = match dsn_bytes.as_deref().map(unrouted_classes) {
        None => Vec::new(),
        Some(Ok(classes)) => classes,
        Some(Err(problem)) => {
            let reason = format!(
                "the DSN names {}* classes, which hold nets left out of routing, but {problem}",
                crate::specctra::UNROUTED_CLASS_PREFIX
            );
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::InvalidArgument {
                    field: "dsn_path".to_string(),
                    reason: reason.clone(),
                },
                format!("{reason}. Nothing was routed."),
            ));
        }
    };
    let router_settings = match router_settings_ignoring(
        router_settings_with_neck(
            args["router_settings"].as_object().cloned(),
            project.neck_width_um,
        ),
        &ignored_net_classes,
    ) {
        Ok(settings) => settings,
        Err(reason) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::InvalidArgument {
                    field: "router_settings".to_string(),
                    reason: reason.clone(),
                },
                format!(
                    "{reason}: the DSN leaves nets out of routing in {}, which are added to it. \
                     Nothing was routed.",
                    ignored_net_classes.join(", ")
                ),
            ));
        }
    };
    let settings = mcp::RouteSettings {
        max_passes,
        optimizer_enabled: args["optimizer_enabled"].as_bool(),
        job_timeout_seconds,
        optimize_seconds: args["optimize_seconds"].as_u64(),
        optimizer_max_passes: args["optimizer_max_passes"]
            .as_u64()
            .map(u32::try_from)
            .transpose()
            .map_err(|_| anyhow::anyhow!("optimizer_max_passes is too large"))?,
        optimizer_improvement_threshold: args["optimizer_improvement_threshold"].as_f64(),
        plane_nets: args["plane_nets"].as_array().map(|nets| {
            nets.iter()
                .filter_map(|net| net.as_str())
                .map(str::to_string)
                .collect()
        }),
        plane_as_obstacle: args["plane_as_obstacle"].as_bool(),
        router_settings,
        poll_interval: std::time::Duration::from_secs(3),
        overall_timeout: std::time::Duration::from_secs(overall_timeout_seconds),
    };
    // Like the threshold above, refused before the JAR lookup; the values
    // checked are the ones sent, so a named argument that replaces a negative
    // router_settings value clears it.
    let negative = mcp::negative_settings_sent(&settings);
    if let Some((field, _)) = negative.first() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: field.clone(),
                reason: mcp::NEGATIVE_SETTING.to_string(),
            },
            mcp::negative_settings_message(&negative),
        ));
    }
    let jar = match resolve_freerouting_jar(args) {
        FreeroutingJar::Found(jar) => jar,
        FreeroutingJar::SuppliedPathIsNotAFile(path) => {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::file_not_found(&path),
                format!("jar_path is not a file: {}", path.display()),
            ));
        }
        FreeroutingJar::NotFound(roots) => {
            let reason = format!(
                "Freerouting JAR not found in {} searched locations; install Freerouting or \
                 pass jar_path. check_freerouting lists every location searched.",
                roots.len()
            );
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::PlanBlocked {
                    operation: "route_specctra_dsn".to_string(),
                    reasons: vec![reason.clone()],
                },
                reason,
            ));
        }
    };
    match mcp::route_local(
        &jar,
        &dsn,
        &ses_output,
        &settings,
        &project.sent,
        project.custom_rules.as_ref(),
    )
    .await
    {
        Ok(evidence) => {
            let mut body = route_response(&evidence, &project, &jar, &dsn, &ses_output);
            note_ignored_classes(&mut body, &ignored_net_classes);
            let dsn = dsn_bytes.unwrap_or_default();
            let router_settings = settings.router_settings.as_ref();
            note_open_nets(&mut body, &dsn, &ses_output, router_settings, limit);
            Ok(CallToolResult::json(&body))
        }
        Err(error) => routing_failed(error),
    }
}

/// The `route_specctra_dsn` answer for a run that failed.
///
/// Settings Freerouting did not apply are the caller's to fix, so they come
/// back as `invalid_argument` on `router_settings`, found by downcasting. So
/// do refused DSN and SES paths and confirmed Java prerequisite failures.
/// A timeout without a board, the call's or the job's own, is retryable. Unexpected startup and
/// job failures stay reportable.
fn routing_failed(error: anyhow::Error) -> anyhow::Result<CallToolResult> {
    if let Some(timeout) = error.downcast_ref::<mcp::NoBoardAtTimeout>() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::PlanBlocked {
                operation: "route_specctra_dsn".to_string(),
                reasons: vec![timeout.to_string()],
            },
            format!(
                "{timeout}\nNo SES was delivered. Check the diagnostics and retry with a new \
                 ses_output_path. If the job needs more time, increase job_timeout_seconds (when \
                 set) and overall_timeout_seconds, each up to 86400."
            ),
        ));
    }
    if let Some(refused) = mcp::InputRefused::in_error(&error) {
        return Ok(CallToolResult::error_kind(
            refused.kind.clone(),
            format!("{refused}. Nothing was routed."),
        ));
    }
    if let Some(not_applied) = mcp::SettingsNotApplied::in_error(&error) {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::InvalidArgument {
                field: "router_settings".to_string(),
                reason: not_applied.0.join("; "),
            },
            format!("router_settings: {not_applied}. Fix them and call again."),
        ));
    }
    Err(anyhow::anyhow!("Freerouting MCP routing failed: {error:#}"))
}

/// The `route_specctra_dsn` answer for a finished job.
///
/// A board with unrouted connections is not a routed board, even though
/// Freerouting ends the job COMPLETED (max_passes reached, or no progress):
/// `success` is false, `message` says how many are left, and the SES is still
/// written, for inspection. An unknown count (log not readable) is not turned
/// into a failure, but `message` says it was not checked: "routed" and "not
/// counted" must not give the same answer. A job cut off at the overall
/// timeout (`OVERALL_TIMEOUT`) is `success: false` whatever the count: the call
/// did not get its final output, and its SES is the last board the call took
/// from Freerouting. The count comes from the job's log when that board was
/// taken, not from the board.
fn route_response(
    evidence: &mcp::RouteEvidence,
    project: &ProjectRules,
    jar: &Path,
    dsn: &Path,
    ses_output: &Path,
) -> serde_json::Value {
    // At the overall timeout the call did not get the job's final output: its
    // board is the last one the call took, whatever the log counted.
    let timed_out = evidence.final_state == mcp::OVERALL_TIMEOUT;
    let fully_routed = !timed_out && evidence.unrouted.is_none_or(|unrouted| unrouted == 0);
    let message = match evidence.unrouted {
        _ if timed_out => Some(format!(
            "The overall timeout was reached before the call had the job's final output; the SES \
             at {} is the last board the call took from Freerouting ({})",
            ses_output.display(),
            match (evidence.unrouted, &evidence.last_activity) {
                (Some(unrouted), _) => format!(
                    "its log counted {unrouted} unrouted when that board was taken, a count \
                     that can differ from the board"
                ),
                (None, Some(activity)) => format!(
                    "its log showed no finished routing pass when that board was taken; its last \
                     activity was \"{activity}\""
                ),
                (None, None) => format!(
                    "the unrouted count could not be read from its log ({})",
                    evidence.freerouting_log.as_deref().unwrap_or("no log")
                ),
            }
        )),
        Some(0) => None,
        Some(unrouted) => Some(format!(
            "Freerouting left {unrouted} connection(s) unrouted; the SES at {} is incomplete",
            ses_output.display()
        )),
        None => Some(format!(
            "the unrouted count could not be read from Freerouting's log ({}); the SES at {} \
             was not checked for completeness",
            evidence.freerouting_log.as_deref().unwrap_or("no log"),
            ses_output.display()
        )),
    };
    json!({
        "success": fully_routed,
        "message": message,
        "unrouted_connections": evidence.unrouted,
        "method": "local_freerouting_native_mcp",
        "engine": {
            "name": "Freerouting",
            "jar_path": jar,
            "execution": "local"
        },
        "native_mcp": {
            "used": true,
            "server_protocol_version": evidence.server_protocol_version
        },
        "bridge": {
            "mode": "dsn_ses_file_round_trip",
            "cloud_used": false
        },
        "artifacts": {
            "dsn_path": dsn,
            "ses_output_path": ses_output,
            "diagnostics_path": evidence.diagnostics_path,
            "diagnostics_error": evidence.diagnostics_error
        },
        "session_id": evidence.session_id,
        "job_id": evidence.job_id,
        "final_state": evidence.final_state,
        "poll_count": evidence.poll_count,
        "elapsed_seconds": evidence.elapsed_seconds,
        "ses_bytes": evidence.ses_bytes,
        "last_activity": evidence.last_activity,
        "settings_checked": evidence.settings_checked,
        // Kept for callers that read it: a setting Freerouting did not apply
        // now fails the call before routing, so a routed board has none.
        "settings_not_applied": [],
        "settings_warnings": evidence.settings_warnings,
        "project_rules": {
            "project_path": project.project_path,
            "sent": project.sent,
            "not_applied": evidence.project_rules_not_applied,
            "note": project.note,
            "neck_width_um": project.neck_width_um,
            "custom_rules_path": project.custom_rules.as_ref().map(|rules| &rules.path)
        }
    })
}

/// A JAR whose main class is built for Java 25 (class-file major 69), as
/// Freerouting 2.5.0's is. Exposed under `test-support` for downstream
/// pending-report deduplication tests.
#[cfg(all(any(test, feature = "test-support"), unix))]
pub fn test_java_25_jar(dir: &Path) -> PathBuf {
    use std::io::Write;
    let jar = dir.join("freerouting-2.5.0.jar");
    let mut zip = zip::ZipWriter::new(std::fs::File::create(&jar).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("META-INF/MANIFEST.MF", options).unwrap();
    zip.write_all(b"Manifest-Version: 1.0\r\nMain-Class: app.freerouting.Freerouting\r\n")
        .unwrap();
    zip.start_file("app/freerouting/Freerouting.class", options)
        .unwrap();
    zip.write_all(&[0xCA, 0xFE, 0xBA, 0xBE, 0, 0, 0, 69])
        .unwrap();
    zip.finish().unwrap();
    jar
}

#[cfg(test)]
mod freerouting_tests;
