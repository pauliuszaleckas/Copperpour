//! `list_net_lengths`: KiCad's routed length of named nets and KiCad 11 net
//! chains, the skew of each differential pair among them and the spread of
//! named groups.
//!
//! KiCad offers a net's or net chain's length through no API command and no
//! kicad-cli export. Its DRC measures one for every net a `length` rule covers
//! and every chain a `net_chain_length` rule covers, and prints it only when
//! it fails the rule (KiCad 10.0.8
//! `pcbnew/drc/drc_test_provider_matched_length.cpp:86-128`).
//! So the tool runs kicad-cli's DRC on a copy of the saved board under one
//! rule per net and chain asking a length none reaches, and reads each length
//! from its violation. The figure is KiCad's own: tracks and arcs, vias over
//! the stackup height they span, pad-to-die lengths, and (for chains) spans
//! through series parts, with KiCad's clipping inside pads and vias, under the
//! options DRC sets (KiCad 10.0.8, same file, `:413-418`).
//!
//! A chain's figure is the sum over its nets and series parts, stubs included.
//! Only where KiCad resolves the chain's two terminal pads and a path between
//! them is it that path alone (KiCad 11.0.0-rc1, same file, `:597-634`).

use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::board_source;
use crate::tools::cli::DrcReport;
use crate::tools::cli_refusal::CliInput;
use crate::tools::pcb_components::escape_sexp_string;
use crate::tools::pcb_routing::wildcard_matches;
use crate::tools::{ToolContext, ToolDef, get_path, invalid_arg, opt_str_list};
use anyhow::Context;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// KiCad keeps at most 199 violations of one kind in a run
/// (`pcbnew/drc/drc_engine.cpp:61,931-936,2283-2286`), and each net or net
/// chain here is one `length_out_of_range` violation.
const MAX_NETS: usize = 199;

/// The minimum each rule asks, in mm: every net or chain the rule covers that
/// is shorter fails it.
const UNREACHABLE_MM: f64 = 2000.0;

/// Each net rule's name, before its index.
const RULE_PREFIX: &str = "copperpour_net_length_";

/// Each net chain rule's name, before its index.
const CHAIN_RULE_PREFIX: &str = "copperpour_net_chain_length_";

pub(super) fn tool() -> ToolDef {
    tool!(
        "list_net_lengths",
        "Report the routed length of named `nets` (as KiCad's DRC measures it for a \
         `length` rule: tracks, arcs, vias over the stackup height they span, pad-to-die \
         lengths) and/or KiCad 11 `net_chains` (for a `net_chain_length` rule using \
         `A.inNetChain('<name>')`, including spans through series parts; stubs count, \
         unless KiCad resolves both of the chain's terminal pads, when it measures only \
         the path between them), the skew of \
         each differential pair among them (`pairs`, `net_chain_pairs`; +/- or P/N, \
         positive less negative) and the spread of named groups (`groups`, \
         `net_chain_groups`; longest less shortest). Pass at least one of `nets` or \
         `net_chains`, with at most 199 combined (KiCad's limit for \
         `length_out_of_range`). Runs kicad-cli's DRC on a copy of the saved board under \
         the project's settings and one temporary rule per net and chain; changes \
         nothing. Refuses a net or chain a KiCad rule condition cannot name alone: \
         `A.NetName` compares without case while `A.inNetChain` is case-sensitive, both \
         read * and ? as wildcards and expand ${...}, and neither can quote a trailing \
         backslash.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                "nets": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "minItems": 1,
                    "maxItems": MAX_NETS,
                    "uniqueItems": true,
                    "description": "Exact net names, as the board spells them; combined with `net_chains`, at most 199 (the violations KiCad keeps of one kind)"
                },
                "net_chains": {
                    "type": "array",
                    "items": { "type": "string", "minLength": 1 },
                    "minItems": 1,
                    "maxItems": MAX_NETS,
                    "uniqueItems": true,
                    "description": "Exact KiCad 11 net chain names, as the board spells them; combined with `nets`, at most 199 (the violations KiCad keeps of one kind)"
                },
                "net_groups": {
                    "type": "object",
                    "description": "Optional group name to the names of two or more of its nets, each also in `nets`, e.g. {\"byte0\": [\"/DQ0\", \"/DQ1\"]}",
                    "additionalProperties": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 2,
                        "uniqueItems": true
                    }
                },
                "net_chain_groups": {
                    "type": "object",
                    "description": "Optional group name to the names of two or more of its net chains, each also in `net_chains`, e.g. {\"bus0\": [\"CHAIN_1\", \"CHAIN_2\"]}",
                    "additionalProperties": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 2,
                        "uniqueItems": true
                    }
                }
            },
            "required": ["board"]
        }),
        |args, ctx| async move { handle_list_net_lengths(args, ctx).await }
    )
    .with_board_access(crate::tools::BoardAccess::CliSaved)
}

async fn handle_list_net_lengths(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let nets = match opt_str_list(args, "nets") {
        Ok(Some(nets)) => nets,
        Ok(None) => Vec::new(),
        Err(refusal) => return Ok(refusal),
    };
    let net_chains = match opt_str_list(args, "net_chains") {
        Ok(Some(chains)) => chains,
        Ok(None) => Vec::new(),
        Err(refusal) => return Ok(refusal),
    };
    if nets.is_empty() && net_chains.is_empty() {
        return Ok(invalid_arg(
            "nets",
            "provide at least one of `nets` or `net_chains`",
        ));
    }
    let total = nets.len() + net_chains.len();
    if total > MAX_NETS {
        return Ok(invalid_arg(
            "net_chains",
            format!(
                "`nets` and `net_chains` together have {total} items, exceeding KiCad's \
                 {MAX_NETS}-violation limit for `length_out_of_range`"
            ),
        ));
    }
    let groups = match named_groups(args, "net_groups", &nets, "nets", "nets") {
        Ok(groups) => groups,
        Err(refusal) => return Ok(refusal),
    };
    let chain_groups = match named_groups(
        args,
        "net_chain_groups",
        &net_chains,
        "net chains",
        "net_chains",
    ) {
        Ok(groups) => groups,
        Err(refusal) => return Ok(refusal),
    };

    let board = CliInput {
        path: &board_path,
        field: "board",
        operation: "list_net_lengths",
    };
    let text = match super::read_file_or_refusal(&board_path, "Board file", "Cannot read board") {
        Ok(Ok(text)) => text,
        Ok(Err(refusal)) => return Ok(refusal),
        Err(error) => return board.open_refusal().ok().flatten().ok_or(error),
    };
    let tree = match copperpour_sexp::parse_sexp(&text) {
        Ok(tree) => tree,
        Err(error) => {
            return Ok(super::malformed_file_refusal(
                &board_path,
                "Cannot read board",
                format!("malformed_sexp: {error}"),
            ));
        }
    };
    if !nets.is_empty() {
        let names = copperpour_sexp::net::collect_net_keys(&tree);
        let faults: Vec<String> = nets
            .iter()
            .filter_map(|net| condition_fault(net, &names))
            .collect();
        if !faults.is_empty() {
            return Ok(invalid_arg("nets", faults.join("; ")));
        }
        let unknown: Vec<&str> = nets
            .iter()
            .filter(|net| !names.contains(*net))
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            return Ok(invalid_arg(
                "nets",
                format!("the board has no net named {}", quoted(&unknown)),
            ));
        }
    }
    if !net_chains.is_empty() {
        let parsed_chains = match copperpour_sexp::net_chains::parse_board_net_chains(&tree) {
            Ok(chains) => chains,
            Err(error) => {
                return Ok(super::malformed_file_refusal(
                    &board_path,
                    "Cannot read board",
                    format!("malformed_net_chains: {error}"),
                ));
            }
        };
        let chain_names: HashSet<String> = parsed_chains.into_iter().map(|c| c.name).collect();
        let chain_faults: Vec<String> = net_chains
            .iter()
            .filter_map(|chain| chain_condition_fault(chain, &chain_names))
            .collect();
        if !chain_faults.is_empty() {
            return Ok(invalid_arg("net_chains", chain_faults.join("; ")));
        }
        let unknown_chains: Vec<&str> = net_chains
            .iter()
            .filter(|chain| !chain_names.contains(*chain))
            .map(String::as_str)
            .collect();
        if !unknown_chains.is_empty() {
            return Ok(invalid_arg(
                "net_chains",
                format!(
                    "the board has no net chain named {}",
                    quoted(&unknown_chains)
                ),
            ));
        }
    }
    let project_path = board_path.with_extension("kicad_pro");
    let project =
        match super::read_optional_file_or_refusal(&project_path, "Cannot read project file")? {
            Ok(None) => None,
            Ok(Some(text)) => match length_check_on(&text) {
                Ok(text) => Some(text),
                Err(error) => {
                    return Ok(super::malformed_file_refusal(
                        &project_path,
                        "Cannot read project file",
                        format!("malformed_json: {error}"),
                    ));
                }
            },
            Err(refusal) => return Ok(refusal),
        };

    let kicad_cli = &ctx.config.kicad_cli;
    let run = run_lengths(
        kicad_cli,
        &board_path,
        &text,
        project.as_deref(),
        &nets,
        &net_chains,
    )
    .await;
    let report = match run {
        Ok(report) => report,
        Err(error) => {
            return board.cli_refusal(error.as_ref(), kicad_cli).ok_or(error);
        }
    };
    let measured = figures(&report, nets.len(), net_chains.len())?;
    let lengths = measured.nets;
    let chain_lengths = measured.net_chains;
    let missing: Vec<&str> = nets
        .iter()
        .zip(&lengths)
        .filter(|(_, length)| length.is_none())
        .map(|(net, _)| net.as_str())
        .collect();
    if !missing.is_empty() {
        return Ok(invalid_arg(
            "nets",
            format!(
                "KiCad's DRC gave no length for {}: it gives none for a net with no track, \
                 arc, via or pad, nor for one of 2000 mm or more",
                quoted(&missing)
            ),
        ));
    }
    let missing_chains: Vec<&str> = net_chains
        .iter()
        .zip(&chain_lengths)
        .filter(|(_, length)| length.is_none())
        .map(|(chain, _)| chain.as_str())
        .collect();
    if !missing_chains.is_empty() {
        return Ok(invalid_arg(
            "net_chains",
            format!(
                "KiCad's DRC gave no length for {}: it gives none for a net chain with no track, \
                 arc, via or pad, nor for one of 2000 mm or more",
                quoted(&missing_chains)
            ),
        ));
    }
    let length_of: HashMap<&str, f64> = nets
        .iter()
        .map(String::as_str)
        .zip(lengths.into_iter().flatten())
        .collect();
    let chain_length_of: HashMap<&str, f64> = net_chains
        .iter()
        .map(String::as_str)
        .zip(chain_lengths.into_iter().flatten())
        .collect();

    let mut body = json!({
        "count": total,
        "nets": nets
            .iter()
            .map(|net| json!({ "net": net, "length_mm": length_of[net.as_str()] }))
            .collect::<Vec<_>>(),
        "net_chains": net_chains
            .iter()
            .map(|chain| json!({ "net_chain": chain, "length_mm": chain_length_of[chain.as_str()] }))
            .collect::<Vec<_>>(),
        "pairs": pairs(&nets, &length_of),
        "net_chain_pairs": pairs(&net_chains, &chain_length_of),
        "groups": groups
            .iter()
            .map(|(name, members)| spread(name, members, &length_of))
            .collect::<Vec<_>>(),
        "net_chain_groups": chain_groups
            .iter()
            .map(|(name, members)| spread(name, members, &chain_length_of))
            .collect::<Vec<_>>(),
    });
    board_source::provenance(
        &mut body,
        json!({
            "board": board_source::FROM_SAVED_BOARD,
            "lengths": board_source::FROM_KICAD_CLI,
        }),
        board_source::saved_snapshot_evidence(ctx, &board_path),
    );
    Ok(CallToolResult::json(&body))
}

/// Caller-named groups from `field`, each of whose members must also be in
/// `allowed` (reported under `allowed_field` with noun `item_label`).
fn named_groups(
    args: &Value,
    field: &str,
    allowed: &[String],
    item_label: &str,
    allowed_field: &str,
) -> Result<Vec<(String, Vec<String>)>, CallToolResult> {
    let mut groups = Vec::new();
    for (name, members) in args[field].as_object().into_iter().flatten() {
        let members: Vec<String> = serde_json::from_value(members.clone())
            .map_err(|error| invalid_arg(&format!("{field}.{name}"), error.to_string()))?;
        let outside: Vec<&str> = members
            .iter()
            .filter(|member| !allowed.contains(*member))
            .map(String::as_str)
            .collect();
        if !outside.is_empty() {
            return Err(invalid_arg(
                field,
                format!(
                    "group '{name}' names {item_label} not in `{allowed_field}`: {}",
                    quoted(&outside)
                ),
            ));
        }
        groups.push((name.clone(), members));
    }
    Ok(groups)
}

/// Why KiCad's condition `A.NetName == '<net>'` would not cover `net` alone on
/// a board whose nets are `names`, or `None` when it would. KiCad 10.0.8
/// expands text variables in each line of a rules file before it parses it
/// (`pcbnew/drc/drc_engine.cpp:692-694`). It compares two strings without
/// case (`IsSameAs(…, false)`), and as a wildcard when the quoted one holds
/// `*` or `?` (`common/libeval_compiler/libeval_compiler.cpp:134-139,1081`),
/// upper-casing both (`common/string_utils.cpp:909-930`). Inside the quotes a
/// backslash escapes the quote after it, so a name that ends in one cannot be
/// written (`common/libeval_compiler/libeval_compiler.cpp:224-232`).
fn condition_fault(net: &str, names: &HashSet<String>) -> Option<String> {
    if let Some(fault) = shared_condition_fault(net) {
        return Some(fault);
    }
    let pattern = net.to_uppercase();
    let wildcard = pattern.contains(['*', '?']);
    let mut also: Vec<&str> = names
        .iter()
        .filter(|name| name.as_str() != net)
        .filter(|name| {
            let name = name.to_uppercase();
            if wildcard {
                wildcard_matches(&pattern, &name)
            } else {
                pattern == name
            }
        })
        .map(String::as_str)
        .collect();
    if also.is_empty() {
        return None;
    }
    also.sort_unstable();
    Some(format!(
        "a KiCad rule condition naming '{net}' also covers {}",
        quoted(&also)
    ))
}

/// Why KiCad 11's condition `A.inNetChain('<chain>')` would not cover `chain`
/// alone on a board whose net chains are `names`, or `None` when it would.
/// Verified against KiCad 11.0.0-rc1: `inNetChain` matches case-sensitively
/// while still treating `*` and `?` as wildcards, expands `${...}` before
/// parsing, and cannot quote a trailing backslash.
fn chain_condition_fault(chain: &str, names: &HashSet<String>) -> Option<String> {
    if let Some(fault) = shared_condition_fault(chain) {
        return Some(fault);
    }
    if !chain.contains(['*', '?']) {
        return None;
    }
    let mut also: Vec<&str> = names
        .iter()
        .filter(|name| name.as_str() != chain && wildcard_matches(chain, name))
        .map(String::as_str)
        .collect();
    if also.is_empty() {
        return None;
    }
    also.sort_unstable();
    Some(format!(
        "a KiCad rule condition naming '{chain}' also covers {}",
        quoted(&also)
    ))
}

fn shared_condition_fault(name: &str) -> Option<String> {
    if name.contains("${") {
        return Some(format!(
            "'{name}' holds '${{', which KiCad expands as a text variable in a rule"
        ));
    }
    if name.ends_with('\\') {
        return Some(format!(
            "'{name}' ends in a backslash, which a KiCad rule condition cannot quote"
        ));
    }
    None
}

/// kicad-cli's DRC on a copy of the board `text` read from `board_path`, beside
/// `project`, if the board has one, and under [`length_rules`].
async fn run_lengths(
    cli: &str,
    board_path: &Path,
    text: &str,
    project: Option<&str>,
    nets: &[String],
    net_chains: &[String],
) -> anyhow::Result<DrcReport> {
    let dir = tempfile::tempdir()?;
    let copy = dir.path().join(
        board_path
            .file_name()
            .context("the board path names no file")?,
    );
    tokio::fs::write(&copy, text).await?;
    if let Some(project) = project {
        tokio::fs::write(copy.with_extension("kicad_pro"), project).await?;
    }
    tokio::fs::write(
        copy.with_extension("kicad_dru"),
        length_rules(nets, net_chains),
    )
    .await?;
    crate::tools::cli::run_drc(cli, &copy, false).await
}

/// The project file with `length_out_of_range` at error and all else as it
/// was. The copy keeps the project's settings, among them whether a via counts
/// its stackup height (`pcbnew/board_design_settings.cpp:266-267`,
/// `pcbnew/length_delay_calculation/length_delay_calculation.cpp:281`); a check
/// the project ignores reports nothing (`pcbnew/drc/drc_engine.cpp:931-936,2283-2286`).
/// A file that names no severities leaves every check at KiCad's default,
/// error (`pcbnew/board_design_settings.cpp:168-169`).
fn length_check_on(project: &str) -> serde_json::Result<String> {
    let mut settings: Value = serde_json::from_str(project)?;
    if let Some(severities) = settings
        .pointer_mut("/board/design_settings/rule_severities")
        .and_then(Value::as_object_mut)
    {
        severities.insert("length_out_of_range".into(), json!("error"));
    }
    serde_json::to_string_pretty(&settings)
}

/// One rule per net and net chain, covering it alone and asking a length it
/// does not reach.
fn length_rules(nets: &[String], net_chains: &[String]) -> String {
    let mut text = String::from("(version 1)\n");
    for (index, net) in nets.iter().enumerate() {
        let condition = format!("A.NetName == '{}'", net.replace('\'', "\\'"));
        text += &format!(
            "\n(rule \"{RULE_PREFIX}{index}\"\n  (condition \"{}\")\n  (constraint length (min {UNREACHABLE_MM}mm)))\n",
            escape_sexp_string(&condition)
        );
    }
    for (index, chain) in net_chains.iter().enumerate() {
        let condition = format!("A.inNetChain('{}')", chain.replace('\'', "\\'"));
        text += &format!(
            "\n(rule \"{CHAIN_RULE_PREFIX}{index}\"\n  (condition \"{}\")\n  (constraint net_chain_length (min {UNREACHABLE_MM}mm)))\n",
            escape_sexp_string(&condition)
        );
    }
    text
}

#[derive(Debug)]
struct MeasuredLengths {
    nets: Vec<Option<f64>>,
    net_chains: Vec<Option<f64>>,
}

/// Each net's and net chain's length, in the order of [`length_rules`], from
/// the report of a run under them. A `length_out_of_range` violation names the
/// rule it broke; its length is the one number after that name below the rule's
/// minimum, in mm, kicad-cli's default unit. KiCad translates the text and
/// writes numbers as its language does, some with a decimal comma. A violation
/// that names a rule and holds no such number, or a second violation for the
/// same rule, is an error.
fn figures(
    report: &DrcReport,
    net_count: usize,
    chain_count: usize,
) -> anyhow::Result<MeasuredLengths> {
    let mut lengths = vec![None; net_count];
    let mut chain_lengths = vec![None; chain_count];
    for violation in &report.violations {
        if violation.rule != "length_out_of_range" {
            continue;
        }
        let (target, prefix, index, rest) =
            if let Some((index, rest)) = rule_of(&violation.description, RULE_PREFIX, net_count) {
                (&mut lengths, RULE_PREFIX, index, rest)
            } else if let Some((index, rest)) =
                rule_of(&violation.description, CHAIN_RULE_PREFIX, chain_count)
            {
                (&mut chain_lengths, CHAIN_RULE_PREFIX, index, rest)
            } else {
                continue;
            };
        let below: Vec<f64> = rest
            .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))
            .filter_map(|token| token.replace(',', ".").parse::<f64>().ok())
            .filter(|mm| *mm < UNREACHABLE_MM)
            .collect();
        let [mm] = below.as_slice() else {
            anyhow::bail!(
                "KiCad's DRC names rule '{prefix}{index}' in a violation that holds no \
                 single length below its minimum: '{}'",
                violation.description
            );
        };
        if target[index].is_some() {
            anyhow::bail!(
                "KiCad's DRC reported more than one length for rule '{prefix}{index}': '{}'",
                violation.description
            );
        }
        target[index] = Some(*mm);
    }
    Ok(MeasuredLengths {
        nets: lengths,
        net_chains: chain_lengths,
    })
}

/// The index of the rule with `prefix` that `description` names, below `count`,
/// and the text after its name.
fn rule_of<'a>(description: &'a str, prefix: &str, count: usize) -> Option<(usize, &'a str)> {
    let (_, rest) = description.split_once(prefix)?;
    let digits = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let index: usize = rest[..digits].parse().ok()?;
    (index < count).then_some((index, &rest[digits..]))
}

/// Each pair of `nets` KiCad couples by name, as `BOARD::DpCoupledNet` reads
/// them (`pcbnew/board.cpp:2729-2789`), with the positive net's length less the
/// negative's.
fn pairs(nets: &[String], length_of: &HashMap<&str, f64>) -> Vec<Value> {
    nets.iter()
        .filter_map(
            |net| match super::netclass_pattern::pcb_diff_pair_peer(net) {
                Some((true, peer)) => length_of.get(peer.as_str()).map(|negative| {
                    json!({
                        "positive": net,
                        "negative": peer,
                        "skew_mm": round(length_of[net.as_str()] - negative),
                    })
                }),
                _ => None,
            },
        )
        .collect()
}

/// A group's longest and shortest net, the first of equals, and the difference.
fn spread(name: &str, members: &[String], length_of: &HashMap<&str, f64>) -> Value {
    let length = |net: &&String| length_of[net.as_str()];
    let longest = members
        .iter()
        .reduce(|a, b| if length(&b) > length(&a) { b } else { a });
    let shortest = members
        .iter()
        .reduce(|a, b| if length(&b) < length(&a) { b } else { a });
    json!({
        "name": name,
        "longest": longest,
        "shortest": shortest,
        "spread_mm": longest
            .zip(shortest)
            .map(|(longest, shortest)| round(length(&longest) - length(&shortest))),
    })
}

/// To KiCad's 0.0001 mm, so a difference carries no float residue.
fn round(mm: f64) -> f64 {
    (mm * 1e4).round() / 1e4
}

pub(super) fn quoted(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::tools::ServerConfig;

    use copperpour_tool_api::test_support::fixture_path as fixture;

    /// The fixture board, built by pcbnew 10.0.8 (see its README), in a
    /// directory of its own.
    fn board() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        std::fs::copy(
            fixture("pcb_item_transform_kicad10/pcb_item_transform_kicad10.kicad_pcb"),
            &board,
        )
        .unwrap();
        (dir, board)
    }

    /// KiCad's project file, with `length_out_of_range` at ignore as
    /// `set_drc_severity` writes it.
    fn project_ignoring_lengths() -> Value {
        let text =
            std::fs::read_to_string(fixture("netclass_diff_pair_kicad10.kicad_pro")).unwrap();
        let mut project: Value = serde_json::from_str(&text).unwrap();
        project["board"]["design_settings"]["rule_severities"]["length_out_of_range"] =
            json!("ignore");
        project
    }

    fn names(nets: &[&str]) -> Vec<String> {
        nets.iter().map(|net| net.to_string()).collect()
    }

    /// A kicad-cli that keeps the rules file and the project file beside the
    /// board it is given, the last argument, as `rules` and `project` in
    /// `seen`, and writes kicad-cli 10.0.8's report for the fixture board under
    /// `net_lengths_kicad10.kicad_dru` to its `--output` path, `$4` in
    /// `drc_args`.
    fn fake_kicad_cli(dir: &Path, seen: &Path) -> std::path::PathBuf {
        fake_kicad_cli_writing("net_lengths_kicad10.drc.json", dir, seen)
    }

    /// [`fake_kicad_cli`], writing the fixture `report`.
    fn fake_kicad_cli_writing(report: &str, dir: &Path, seen: &Path) -> std::path::PathBuf {
        let report = fixture(report);
        let (rules, project) = (seen.join("rules"), seen.join("project"));
        crate::tools::cli::test_support::write_script(
            dir,
            "kicad-cli",
            &format!(
                "#!/bin/sh\nfor board; do :; done\nstem=\"${{board%.kicad_pcb}}\"\n\
                 cp \"$stem.kicad_dru\" \"{}\" || exit 1\n\
                 if [ -f \"$stem.kicad_pro\" ]; then cp \"$stem.kicad_pro\" \"{}\" || exit 1; fi\n\
                 cp \"{}\" \"$4\" || exit 1\nexit 0\n",
                rules.display(),
                project.display(),
                report.display()
            ),
            &format!(
                "@echo off\r\ncopy /y \"%~dpn8.kicad_dru\" \"{}\" >nul || exit /b 1\r\n\
                 if exist \"%~dpn8.kicad_pro\" copy /y \"%~dpn8.kicad_pro\" \"{}\" >nul || exit /b 1\r\n\
                 copy /y \"{}\" \"%~4\" >nul || exit /b 1\r\nexit /b 0\r\n",
                rules.display(),
                project.display(),
                report.display()
            ),
        )
    }

    async fn call(kicad_cli: &str, arguments: Value) -> Value {
        let handler = crate::test_handler(ServerConfig {
            eager_toolsets: true,
            kicad_cli: kicad_cli.to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        let response = handler
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": "list_net_lengths", "arguments": arguments}
            }))
            .await
            .unwrap()
            .result
            .unwrap();
        let mut body: Value =
            serde_json::from_str(response["content"][0]["text"].as_str().unwrap()).unwrap();
        body["is_error"] = response["isError"].clone();
        body
    }

    /// The rules run are the first three of those kicad-cli ran for the
    /// fixture report, which holds a fourth net's rule.
    #[tokio::test]
    async fn each_length_is_read_from_its_nets_rule() {
        let (dir, board) = board();
        let seen = tempfile::tempdir().unwrap();
        let cli = fake_kicad_cli(dir.path(), seen.path());
        let body = call(
            &cli.display().to_string(),
            json!({"board": board, "nets": ["ARCS", "R1_PAD1", "THREE"]}),
        )
        .await;
        assert_ne!(body["is_error"], true, "{body}");
        assert_eq!(body["count"], 3, "{body}");
        assert_eq!(
            body["nets"],
            json!([
                {"net": "ARCS", "length_mm": 17.9333},
                {"net": "R1_PAD1", "length_mm": 1.5},
                {"net": "THREE", "length_mm": 7.0}
            ])
        );
        assert_eq!(body["sources"]["lengths"], "kicad_cli", "{body}");
        assert_eq!(
            body["source_evidence"]["reason"], "saved_snapshot_only",
            "{body}"
        );
        let rules = std::fs::read_to_string(seen.path().join("rules")).unwrap();
        assert!(
            std::fs::read_to_string(fixture("net_lengths_kicad10.kicad_dru"))
                .unwrap()
                .starts_with(&rules),
            "{rules}"
        );
    }

    /// kicad-cli's own report in German: `tatsächlich: 17,9333 mm`.
    #[tokio::test]
    async fn a_length_with_a_decimal_comma_is_read() {
        let (dir, board) = board();
        let seen = tempfile::tempdir().unwrap();
        let cli =
            fake_kicad_cli_writing("net_lengths_kicad10_de.drc.json", dir.path(), seen.path());
        let body = call(
            &cli.display().to_string(),
            json!({"board": board, "nets": ["ARCS", "R1_PAD1", "THREE"]}),
        )
        .await;
        assert_ne!(body["is_error"], true, "{body}");
        assert_eq!(
            body["nets"],
            json!([
                {"net": "ARCS", "length_mm": 17.9333},
                {"net": "R1_PAD1", "length_mm": 1.5},
                {"net": "THREE", "length_mm": 7.0}
            ])
        );
    }

    #[tokio::test]
    async fn a_net_kicad_reports_no_length_for_is_refused() {
        let (dir, board) = board();
        let seen = tempfile::tempdir().unwrap();
        let cli = fake_kicad_cli(dir.path(), seen.path());
        let body = call(
            &cli.display().to_string(),
            json!({"board": board, "nets": ["ARCS", "R1_PAD1", "THREE", "COPPER_GRAPHIC"]}),
        )
        .await;
        assert_eq!(body["is_error"], true, "{body}");
        assert_eq!(body["error"]["kind"], "invalid_argument", "{body}");
        assert_eq!(body["error"]["field"], "nets", "{body}");
        assert!(
            body.to_string()
                .contains("KiCad's DRC gave no length for 'COPPER_GRAPHIC'"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_group_spread_is_its_longest_length_less_its_shortest() {
        let (dir, board) = board();
        let seen = tempfile::tempdir().unwrap();
        let cli = fake_kicad_cli(dir.path(), seen.path());
        let body = call(
            &cli.display().to_string(),
            json!({"board": board, "nets": ["ARCS", "R1_PAD1", "THREE"],
                   "net_groups": {"all": ["THREE", "ARCS", "R1_PAD1"]}}),
        )
        .await;
        assert_ne!(body["is_error"], true, "{body}");
        assert_eq!(
            body["groups"],
            json!([{"name": "all", "longest": "ARCS", "shortest": "R1_PAD1", "spread_mm": 16.4333}])
        );
    }

    #[tokio::test]
    async fn the_copy_reports_lengths_a_project_ignores() {
        let (dir, board) = board();
        let mut project = project_ignoring_lengths();
        std::fs::write(board.with_extension("kicad_pro"), project.to_string()).unwrap();
        let seen = tempfile::tempdir().unwrap();
        let cli = fake_kicad_cli(dir.path(), seen.path());
        let body = call(
            &cli.display().to_string(),
            json!({"board": board, "nets": ["ARCS"]}),
        )
        .await;
        assert_ne!(body["is_error"], true, "{body}");
        let run: Value =
            serde_json::from_str(&std::fs::read_to_string(seen.path().join("project")).unwrap())
                .unwrap();
        project["board"]["design_settings"]["rule_severities"]["length_out_of_range"] =
            json!("error");
        assert_eq!(run, project);
    }

    /// Net names no KiCad file of ours carries: the quoting is the tool's.
    #[test]
    fn a_quote_in_a_net_name_is_escaped_for_the_condition_and_the_file() {
        assert_eq!(
            length_rules(&names(&["it's", "a\"b"]), &[]),
            "(version 1)\n\
             \n(rule \"copperpour_net_length_0\"\n  (condition \"A.NetName == 'it\\\\'s'\")\n  \
             (constraint length (min 2000mm)))\n\
             \n(rule \"copperpour_net_length_1\"\n  (condition \"A.NetName == 'a\\\"b'\")\n  \
             (constraint length (min 2000mm)))\n"
        );
    }

    fn report(description: &str) -> DrcReport {
        serde_json::from_value(json!({"violations": [{
            "severity": "error", "rule": "length_out_of_range", "items": [],
            "description": description,
        }]}))
        .unwrap()
    }

    /// A description KiCad would write for a thirteenth rule, whose index
    /// begins as the second's does.
    #[test]
    fn a_violation_is_its_rules_by_the_whole_index() {
        let measured = figures(
            &report("Track length out of range (rule 'copperpour_net_length_12' min length 2000.0000 mm; actual 3.2500 mm)"),
            13,
            0,
        )
        .unwrap();
        assert_eq!((measured.nets[1], measured.nets[12]), (None, Some(3.25)));
        assert!(measured.net_chains.is_empty());
    }

    /// The detail text of some of KiCad 10.0.9's translations
    /// (`translation/pofiles/*.po`), with the number format of each language:
    /// commas of the text itself are not part of a number.
    #[test]
    fn a_length_is_read_in_each_language() {
        for description in [
            "(rule 'copperpour_net_length_0' min length 2000.0000 mm; actual 3.0500 mm)",
            "(Regel \"copperpour_net_length_0\" Mindestlänge: 2000,0000 mm; tatsächlich: 3,0500 mm)",
            "(règle 'copperpour_net_length_0' longueur min: 2000,0000 mm; réelle: 3,0500 mm)",
            "(reguła 'copperpour_net_length_0' minimalna długość 2000,0000 mm; obecnie 3,0500 mm)",
            "(约束条件 规则 'copperpour_net_length_0' 中, 最小长度 2000.0000 mm; 实际 3.0500 mm)",
        ] {
            let measured = figures(&report(description), 1, 0).unwrap();
            assert_eq!(measured.nets, [Some(3.05)], "{description}");
        }
    }

    /// A description KiCad never writes: the minimum alone.
    #[test]
    fn a_violation_naming_a_rule_with_no_length_is_an_error() {
        let error = figures(
            &report("Track length out of range (rule 'copperpour_net_length_0' min length 2000.0000 mm)"),
            1,
            0,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("holds no single length"),
            "{error}"
        );
    }

    fn chain_board() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        std::fs::copy(fixture("net_chains_kicad11.kicad_pcb"), &board).unwrap();
        (dir, board)
    }

    fn fake_kicad_cli_writing_path(
        report_path: &Path,
        dir: &Path,
        seen: &Path,
    ) -> std::path::PathBuf {
        let (rules, project) = (seen.join("rules"), seen.join("project"));
        crate::tools::cli::test_support::write_script(
            dir,
            "kicad-cli",
            &format!(
                "#!/bin/sh\nfor board; do :; done\nstem=\"${{board%.kicad_pcb}}\"\n\
                 cp \"$stem.kicad_dru\" \"{}\" || exit 1\n\
                 if [ -f \"$stem.kicad_pro\" ]; then cp \"$stem.kicad_pro\" \"{}\" || exit 1; fi\n\
                 cp \"{}\" \"$4\" || exit 1\nexit 0\n",
                rules.display(),
                project.display(),
                report_path.display()
            ),
            &format!(
                "@echo off\r\ncopy /y \"%~dpn8.kicad_dru\" \"{}\" >nul || exit /b 1\r\n\
                 if exist \"%~dpn8.kicad_pro\" copy /y \"%~dpn8.kicad_pro\" \"{}\" >nul || exit /b 1\r\n\
                 copy /y \"{}\" \"%~4\" >nul || exit /b 1\r\nexit /b 0\r\n",
                rules.display(),
                project.display(),
                report_path.display()
            ),
        )
    }

    #[tokio::test]
    async fn each_net_chain_length_is_read_from_its_chains_rule() {
        let (dir, board) = chain_board();
        let seen = tempfile::tempdir().unwrap();
        let cli = fake_kicad_cli_writing(
            "net_chain_lengths_kicad11.drc.json",
            dir.path(),
            seen.path(),
        );

        let body = call(
            &cli.display().to_string(),
            json!({"board": board, "net_chains": ["CHAIN_1", "CHAIN_2"]}),
        )
        .await;
        assert_ne!(body["is_error"], true, "{body}");
        assert_eq!(body["count"], 2, "{body}");
        assert_eq!(body["nets"], json!([]));
        assert_eq!(
            body["net_chains"],
            json!([
                {"net_chain": "CHAIN_1", "length_mm": 15.5},
                {"net_chain": "CHAIN_2", "length_mm": 15.5}
            ])
        );
        assert_eq!(body["net_chain_pairs"], json!([]));
        assert_eq!(body["net_chain_groups"], json!([]));
        assert_eq!(body["sources"]["board"], "saved_board", "{body}");
        assert_eq!(body["sources"]["lengths"], "kicad_cli", "{body}");
        assert_eq!(
            body["source_evidence"]["reason"], "saved_snapshot_only",
            "{body}"
        );

        let mixed = call(
            &cli.display().to_string(),
            json!({
                "board": board,
                "nets": ["Net-(R1-Pad1)"],
                "net_chains": ["CHAIN_1", "CHAIN_2"]
            }),
        )
        .await;
        assert_ne!(mixed["is_error"], true, "{mixed}");
        assert_eq!(mixed["count"], 3, "{mixed}");
        assert_eq!(
            mixed["nets"],
            json!([{"net": "Net-(R1-Pad1)", "length_mm": 5.325}])
        );
        assert_eq!(
            mixed["net_chains"],
            json!([
                {"net_chain": "CHAIN_1", "length_mm": 15.5},
                {"net_chain": "CHAIN_2", "length_mm": 15.5}
            ])
        );
        let rules = std::fs::read_to_string(seen.path().join("rules")).unwrap();
        assert_eq!(
            rules,
            std::fs::read_to_string(fixture("net_chain_lengths_kicad11.kicad_dru")).unwrap()
        );
    }

    #[tokio::test]
    async fn net_chain_groups_and_pairs_report_spread_and_skew() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        let text = std::fs::read_to_string(fixture("net_chains_kicad11.kicad_pcb"))
            .unwrap()
            .replacen("(name \"CHAIN_1\")", "(name \"CLK+\")", 1)
            .replacen("(name \"CHAIN_2\")", "(name \"CLK-\")", 1);
        std::fs::write(&board, text).unwrap();

        let report_path = dir.path().join("report.json");
        let mut report_json: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture("net_chain_lengths_kicad11.drc.json")).unwrap(),
        )
        .unwrap();
        for violation in report_json["violations"].as_array_mut().unwrap() {
            if let Some(desc) = violation["description"].as_str()
                && desc.contains("copperpour_net_chain_length_1")
            {
                violation["description"] =
                    json!(desc.replace("actual 15.5000 mm", "actual 12.2500 mm"));
            }
        }
        std::fs::write(&report_path, report_json.to_string()).unwrap();

        let seen = tempfile::tempdir().unwrap();
        let cli = fake_kicad_cli_writing_path(&report_path, dir.path(), seen.path());
        let body = call(
            &cli.display().to_string(),
            json!({
                "board": board,
                "net_chains": ["CLK+", "CLK-"],
                "net_chain_groups": {"clk": ["CLK-", "CLK+"]}
            }),
        )
        .await;
        assert_ne!(body["is_error"], true, "{body}");
        assert_eq!(
            body["net_chain_pairs"],
            json!([{"positive": "CLK+", "negative": "CLK-", "skew_mm": 3.25}])
        );
        assert_eq!(
            body["net_chain_groups"],
            json!([{"name": "clk", "longest": "CLK+", "shortest": "CLK-", "spread_mm": 3.25}])
        );
    }

    #[tokio::test]
    async fn a_net_chain_kicad_reports_no_length_for_is_refused() {
        let (dir, board) = chain_board();
        let report_path = dir.path().join("report.json");
        let mut report_json: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture("net_chain_lengths_kicad11.drc.json")).unwrap(),
        )
        .unwrap();
        report_json["violations"]
            .as_array_mut()
            .unwrap()
            .retain(|v| {
                !v["description"]
                    .as_str()
                    .unwrap_or("")
                    .contains("copperpour_net_chain_length_1")
            });
        std::fs::write(&report_path, report_json.to_string()).unwrap();

        let seen = tempfile::tempdir().unwrap();
        let cli = fake_kicad_cli_writing_path(&report_path, dir.path(), seen.path());
        let body = call(
            &cli.display().to_string(),
            json!({"board": board, "net_chains": ["CHAIN_1", "CHAIN_2"]}),
        )
        .await;
        assert_eq!(body["is_error"], true, "{body}");
        assert_eq!(body["error"]["kind"], "invalid_argument", "{body}");
        assert_eq!(body["error"]["field"], "net_chains", "{body}");
        assert!(
            body.to_string()
                .contains("KiCad's DRC gave no length for 'CHAIN_2'"),
            "{body}"
        );
    }

    /// Reports no run is known to give, derived from KiCad's: a chain's length
    /// is an error, never a guess, when its rule has two or its violation none.
    #[tokio::test]
    async fn an_unreadable_net_chain_violation_is_a_served_error() {
        let report: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture("net_chain_lengths_kicad11.drc.json")).unwrap(),
        )
        .unwrap();
        let of_chain = |v: &Value| {
            v["description"]
                .as_str()
                .is_some_and(|text| text.contains("copperpour_net_chain_length_0"))
        };
        let mut twice = report.clone();
        let violations = twice["violations"].as_array_mut().unwrap();
        let again = violations.iter().find(|v| of_chain(v)).unwrap().clone();
        violations.push(again);
        let mut no_length = report;
        let violation = no_length["violations"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|v| of_chain(v))
            .unwrap();
        let text = violation["description"].as_str().unwrap();
        violation["description"] = json!(text.replace("15.5000 mm", "unknown"));

        for (report, reason) in [
            (
                twice,
                "more than one length for rule 'copperpour_net_chain_length_0'",
            ),
            (no_length, "holds no single length below its minimum"),
        ] {
            let (dir, board) = chain_board();
            let report_path = dir.path().join("report.json");
            std::fs::write(&report_path, report.to_string()).unwrap();
            let seen = tempfile::tempdir().unwrap();
            let cli = fake_kicad_cli_writing_path(&report_path, dir.path(), seen.path());
            let body = call(
                &cli.display().to_string(),
                json!({"board": board, "net_chains": ["CHAIN_1", "CHAIN_2"]}),
            )
            .await;
            assert_eq!(body["is_error"], true, "{body}");
            assert_eq!(body["error"]["kind"], "handler_error", "{body}");
            assert!(body.to_string().contains(reason), "{body}");
        }
    }

    #[tokio::test]
    async fn refuses_invalid_net_chain_inputs_and_malformed_net_chains() {
        let (dir, board_path) = chain_board();
        let (_k10_dir, k10_board) = board();
        let seen = tempfile::tempdir().unwrap();
        let cli = fake_kicad_cli_writing(
            "net_chain_lengths_kicad11.drc.json",
            dir.path(),
            seen.path(),
        );
        let cli_str = cli.display().to_string();

        // Neither nets nor net_chains.
        let body = call(&cli_str, json!({"board": board_path})).await;
        assert_eq!(body["is_error"], true, "{body}");
        assert_eq!(body["error"]["kind"], "invalid_argument", "{body}");
        assert_eq!(body["error"]["field"], "nets", "{body}");

        // Combined nets + net_chains > 199.
        let hundred_nets: Vec<String> = (0..100).map(|i| format!("N{i}")).collect();
        let hundred_chains: Vec<String> = (0..100).map(|i| format!("C{i}")).collect();
        let body = call(
            &cli_str,
            json!({"board": board_path, "nets": hundred_nets, "net_chains": hundred_chains}),
        )
        .await;
        assert_eq!(body["is_error"], true, "{body}");
        assert_eq!(body["error"]["kind"], "invalid_argument", "{body}");
        assert_eq!(body["error"]["field"], "net_chains", "{body}");

        // Unknown chain on KiCad 11 board and on KiCad 10 board.
        for target in [&board_path, &k10_board] {
            let body = call(&cli_str, json!({"board": target, "net_chains": ["NOPE"]})).await;
            assert_eq!(body["is_error"], true, "{body}");
            assert_eq!(body["error"]["kind"], "invalid_argument", "{body}");
            assert_eq!(body["error"]["field"], "net_chains", "{body}");
            assert!(
                body["error"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("the board has no net chain named 'NOPE'"),
                "{body}"
            );
        }

        // net_groups with nets omitted.
        let body = call(
            &cli_str,
            json!({
                "board": board_path,
                "net_chains": ["CHAIN_1"],
                "net_groups": {"lane": ["A", "B"]}
            }),
        )
        .await;
        assert_eq!(body["is_error"], true, "{body}");
        assert_eq!(body["error"]["kind"], "invalid_argument", "{body}");
        assert_eq!(body["error"]["field"], "net_groups", "{body}");

        // net_chain_groups referencing a chain not in net_chains, < 2 items, or duplicates.
        let body = call(
            &cli_str,
            json!({
                "board": board_path,
                "net_chains": ["CHAIN_1"],
                "net_chain_groups": {"bus": ["CHAIN_1", "CHAIN_2"]}
            }),
        )
        .await;
        assert_eq!(body["is_error"], true, "{body}");
        assert_eq!(body["error"]["kind"], "invalid_argument", "{body}");
        assert_eq!(body["error"]["field"], "net_chain_groups", "{body}");

        for (members, expected_field) in [
            (json!(["CHAIN_1"]), "net_chain_groups.bus"),
            (json!(["CHAIN_1", "CHAIN_1"]), "net_chain_groups.bus"),
        ] {
            let body = call(
                &cli_str,
                json!({
                    "board": board_path,
                    "net_chains": ["CHAIN_1", "CHAIN_2"],
                    "net_chain_groups": {"bus": members}
                }),
            )
            .await;
            assert_eq!(body["is_error"], true, "{body}");
            assert_eq!(body["error"]["kind"], "invalid_argument", "{body}");
            assert_eq!(body["error"]["field"], expected_field, "{body}");
        }

        // chain_condition_fault cases on derived copies of the real fixture.
        let base_text = std::fs::read_to_string(fixture("net_chains_kicad11.kicad_pcb")).unwrap();
        for (label, renamed, expected_substr) in [
            ("var", "C_${VAR}", "text variable"),
            ("trailing backslash", "CHAIN\\\\", "backslash"),
            ("star wildcard", "CHAIN_*", "also covers 'CHAIN_2'"),
            ("question wildcard", "CHAIN_?", "also covers 'CHAIN_2'"),
        ] {
            let derived = dir
                .path()
                .join(format!("{}.kicad_pcb", label.replace(' ', "_")));
            std::fs::write(
                &derived,
                base_text.replacen("(name \"CHAIN_1\")", &format!("(name \"{renamed}\")"), 1),
            )
            .unwrap();
            let queried = if renamed == "CHAIN\\\\" {
                "CHAIN\\"
            } else {
                renamed
            };
            let body = call(&cli_str, json!({"board": derived, "net_chains": [queried]})).await;
            assert_eq!(body["is_error"], true, "{label}: {body}");
            assert_eq!(body["error"]["kind"], "invalid_argument", "{label}: {body}");
            assert_eq!(body["error"]["field"], "net_chains", "{label}: {body}");
            assert!(
                body["error"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains(expected_substr),
                "{label}: {body}"
            );
        }

        // Malformed (net_chains ...) on board copy.
        let malformed = dir.path().join("malformed_chains.kicad_pcb");
        std::fs::write(&malformed, base_text.replacen("(name \"CHAIN_1\")", "", 1)).unwrap();
        let body = call(
            &cli_str,
            json!({"board": malformed, "net_chains": ["CHAIN_1"]}),
        )
        .await;
        assert_eq!(body["is_error"], true, "{body}");
        assert_eq!(body["error"]["kind"], "malformed_file", "{body}");
        assert!(
            body["error"]["reason"]
                .as_str()
                .unwrap()
                .contains("malformed_net_chains"),
            "{body}"
        );

        // A call for nets alone does not read that section.
        let body = call(
            &cli_str,
            json!({"board": malformed, "nets": ["Net-(R1-Pad1)"]}),
        )
        .await;
        assert_ne!(body["is_error"], true, "{body}");
        assert_eq!(
            body["nets"],
            json!([{"net": "Net-(R1-Pad1)", "length_mm": 5.325}])
        );
    }

    #[test]
    fn chain_condition_fault_is_case_sensitive_with_wildcards() {
        let both: HashSet<String> = ["CHAIN_1", "CHAIN_2"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(chain_condition_fault("chain_1", &both), None);
        assert_eq!(chain_condition_fault("chain_*", &both), None);
        assert_eq!(chain_condition_fault("CHAIN_1", &both), None);

        let only_star: HashSet<String> = ["CHAIN_*"].into_iter().map(String::from).collect();
        assert_eq!(chain_condition_fault("CHAIN_*", &only_star), None);

        let star_and_two: HashSet<String> = ["CHAIN_*", "CHAIN_2"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(
            chain_condition_fault("CHAIN_*", &star_and_two)
                .unwrap()
                .contains("'CHAIN_2'")
        );
        let q_and_two: HashSet<String> = ["CHAIN_?", "CHAIN_2"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(
            chain_condition_fault("CHAIN_?", &q_and_two)
                .unwrap()
                .contains("'CHAIN_2'")
        );
        assert!(
            chain_condition_fault("C_${VAR}", &both)
                .unwrap()
                .contains("'${'")
        );
        assert!(
            chain_condition_fault("CHAIN\\", &both)
                .unwrap()
                .contains("backslash")
        );
    }

    #[test]
    fn length_rules_escapes_quotes_in_net_chain_names() {
        assert_eq!(
            length_rules(&[], &names(&["it's", "a\"b"])),
            "(version 1)\n\
             \n(rule \"copperpour_net_chain_length_0\"\n  (condition \"A.inNetChain('it\\\\'s')\")\n  \
             (constraint net_chain_length (min 2000mm)))\n\
             \n(rule \"copperpour_net_chain_length_1\"\n  (condition \"A.inNetChain('a\\\"b')\")\n  \
             (constraint net_chain_length (min 2000mm)))\n"
        );
    }

    #[test]
    fn figures_handles_chain_indices_decimal_commas_and_rejects_duplicates() {
        let measured = figures(
            &report("Track length out of range (rule 'copperpour_net_chain_length_12' min length 2000,0000 mm; actual 15,5000 mm)"),
            0,
            13,
        )
        .unwrap();
        assert!(measured.nets.is_empty());
        assert_eq!(
            (measured.net_chains[1], measured.net_chains[12]),
            (None, Some(15.5))
        );

        let dup_net: DrcReport = serde_json::from_value(json!({"violations": [
            {"severity": "error", "rule": "length_out_of_range", "items": [],
             "description": "(rule 'copperpour_net_length_0' min length 2000.0000 mm; actual 3.0000 mm)"},
            {"severity": "error", "rule": "length_out_of_range", "items": [],
             "description": "(rule 'copperpour_net_length_0' min length 2000.0000 mm; actual 4.0000 mm)"}
        ]}))
        .unwrap();
        let err = figures(&dup_net, 1, 0).unwrap_err();
        assert!(
            err.to_string()
                .contains("more than one length for rule 'copperpour_net_length_0'"),
            "{err}"
        );

        let dup_chain: DrcReport = serde_json::from_value(json!({"violations": [
            {"severity": "error", "rule": "length_out_of_range", "items": [],
             "description": "(rule 'copperpour_net_chain_length_0' min length 2000.0000 mm; actual 15.5000 mm)"},
            {"severity": "error", "rule": "length_out_of_range", "items": [],
             "description": "(rule 'copperpour_net_chain_length_0' min length 2000.0000 mm; actual 16.0000 mm)"}
        ]}))
        .unwrap();
        let err = figures(&dup_chain, 0, 1).unwrap_err();
        assert!(
            err.to_string()
                .contains("more than one length for rule 'copperpour_net_chain_length_0'"),
            "{err}"
        );
    }

    /// Lengths of the caller's choosing: the skew is the tool's arithmetic.
    #[test]
    fn a_pair_skew_is_the_positive_length_less_the_negative() {
        let nets = names(&["/DQS0_N", "/DQS0_P", "/CLK+", "/CLK-", "/DQ0"]);
        let length_of: HashMap<&str, f64> = nets
            .iter()
            .map(String::as_str)
            .zip([22.4429, 18.96, 12.8938, 21.3215, 30.0])
            .collect();
        assert_eq!(
            pairs(&nets, &length_of),
            vec![
                json!({"positive": "/DQS0_P", "negative": "/DQS0_N", "skew_mm": -3.4829}),
                json!({"positive": "/CLK+", "negative": "/CLK-", "skew_mm": -8.4277}),
            ]
        );
    }

    fn live_cli() -> String {
        std::env::var("KICAD_CLI").unwrap_or_else(|_| "kicad-cli".to_string())
    }

    /// Live, against a real KiCad 11 kicad-cli on `net_chains_kicad11.kicad_pcb`,
    /// both bare and beside a project ignoring `length_out_of_range`.
    ///
    ///     KICAD_CLI=<KiCad 11 kicad-cli> \
    ///     cargo test -p copperpour-tools-pcb --lib net_lengths::tests::live_kicad_11 -- --ignored
    #[tokio::test]
    #[ignore = "needs a real KiCad 11 kicad-cli"]
    async fn live_kicad_11_cli_gives_net_chain_lengths() {
        let (dir, board) = chain_board();
        let settings_dir = dir.path().join("settings");
        std::fs::create_dir_all(&settings_dir).unwrap();
        let settings = settings_dir.display().to_string();
        let cli_bin = live_cli();
        let sh_quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let cmd_escape = |s: &str| s.replace('%', "%%").replace('"', "\"\"");
        let cli = crate::tools::cli::test_support::write_script(
            dir.path(),
            "isolated-kicad-11-cli",
            &format!(
                "#!/bin/sh\nexport KICAD_CONFIG_HOME={}\nexec {} \"$@\"\n",
                sh_quote(&settings),
                sh_quote(&cli_bin)
            ),
            &format!(
                "@set \"KICAD_CONFIG_HOME={}\"\r\n@\"{}\" %*\r\n",
                cmd_escape(&settings),
                cmd_escape(&cli_bin)
            ),
        );
        let cli = cli.to_str().unwrap();

        let body = call(
            cli,
            json!({
                "board": board,
                "nets": ["Net-(R1-Pad1)"],
                "net_chains": ["CHAIN_1", "CHAIN_2"]
            }),
        )
        .await;
        assert_ne!(body["is_error"], true, "{body}");
        assert_eq!(body["count"], 3, "{body}");
        assert_eq!(
            body["nets"],
            json!([{"net": "Net-(R1-Pad1)", "length_mm": 5.325}])
        );
        assert_eq!(
            body["net_chains"],
            json!([
                {"net_chain": "CHAIN_1", "length_mm": 15.5},
                {"net_chain": "CHAIN_2", "length_mm": 15.5}
            ])
        );

        std::fs::write(
            board.with_extension("kicad_pro"),
            project_ignoring_lengths().to_string(),
        )
        .unwrap();
        let ignored = call(
            cli,
            json!({"board": board, "net_chains": ["CHAIN_1", "CHAIN_2"]}),
        )
        .await;
        assert_ne!(ignored["is_error"], true, "{ignored}");
        assert_eq!(
            ignored["net_chains"],
            json!([
                {"net_chain": "CHAIN_1", "length_mm": 15.5},
                {"net_chain": "CHAIN_2", "length_mm": 15.5}
            ])
        );
    }

    /// Live, against a real kicad-cli on the fixture board: each net's length
    /// as KiCad 10.0.8's DRC prints it.
    ///
    ///     KICAD_CLI=/usr/bin/kicad-cli \
    ///     cargo test -p copperpour-tools-pcb --lib net_lengths::tests::live -- --ignored
    #[tokio::test]
    #[ignore = "needs a real kicad-cli"]
    async fn live_kicad_cli_gives_each_nets_length() {
        let (_dir, board) = board();
        let body = call(
            &live_cli(),
            json!({"board": board,
                   "nets": ["ARCS", "R1_PAD1", "THREE", "FLAT", "U1_PAD2"]}),
        )
        .await;
        assert_ne!(body["is_error"], true, "{body}");
        assert_eq!(
            body["nets"],
            json!([
                {"net": "ARCS", "length_mm": 17.9333},
                {"net": "R1_PAD1", "length_mm": 1.5},
                {"net": "THREE", "length_mm": 7.0},
                {"net": "FLAT", "length_mm": 4.0},
                {"net": "U1_PAD2", "length_mm": 0.0}
            ])
        );
    }

    /// Live, as above, beside a project that ignores `length_out_of_range`.
    #[tokio::test]
    #[ignore = "needs a real kicad-cli"]
    async fn live_kicad_cli_gives_lengths_a_project_ignores() {
        let (_dir, board) = board();
        std::fs::write(
            board.with_extension("kicad_pro"),
            project_ignoring_lengths().to_string(),
        )
        .unwrap();
        let body = call(&live_cli(), json!({"board": board, "nets": ["ARCS"]})).await;
        assert_ne!(body["is_error"], true, "{body}");
        assert_eq!(body["nets"], json!([{"net": "ARCS", "length_mm": 17.9333}]));
    }
}
