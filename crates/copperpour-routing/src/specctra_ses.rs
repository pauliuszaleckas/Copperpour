//! Strict, provenance-bound Specctra SES import planning.
//!
//! This module performs no KiCad mutation. It fully validates the reverse
//! manifest, the Freerouting session, placement invariance, net/layer names,
//! via geometry, and every route primitive before returning an apply plan.

use crate::hex::sha256_hex;
use crate::specctra::{UNUSED_VIA, kicad_text, point_text};
use anyhow::{Context, Result, bail};
use copperpour_ipc::builders::{mm_to_nm, nm_to_mm};
use copperpour_sexp::geometry::point_segment_distance;
use copperpour_sexp::{SexpNode, parse_sexp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const UM_PER_MM: f64 = 1_000.0;

/// Why the Specctra round trip refuses a project's custom rules, on export and
/// on import. Freerouting routes only to what the DSN carries, whichever
/// exporter wrote it.
pub const CUSTOM_RULES_NOT_CARRIED: &str = "custom DRC rules are not carried to the \
     router, so Copperpour cannot vouch for routes against them";

/// A refusal of what [`parse_import_plan`] was given, as opposed to a failure
/// to read the live board: the input at fault, and why. The tools find it by
/// type, never by its text (#1621).
#[derive(Debug)]
pub struct SesImportRefusal {
    pub input: SesImportInput,
    pub reason: String,
}

/// The input a [`SesImportRefusal`] is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SesImportInput {
    /// The reverse manifest is malformed, or is not one this import can use.
    Manifest,
    /// The session is malformed, or does not fit its manifest.
    Session,
    /// The manifest no longer matches the live board or its project.
    Board,
}

impl std::fmt::Display for SesImportRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

impl std::error::Error for SesImportRefusal {}

/// `bail!` for a refusal of one input.
macro_rules! refuse {
    ($input:ident, $($message:tt)+) => {
        return Err(SesImportRefusal {
            input: SesImportInput::$input,
            reason: format!($($message)+),
        }
        .into())
    };
}

/// Makes a failure of a step that reads only `input` a refusal of it, unless
/// the failure already names its own input.
fn refusal_of(input: SesImportInput) -> impl FnOnce(anyhow::Error) -> anyhow::Error {
    move |error| {
        if error.is::<SesImportRefusal>() {
            return error;
        }
        SesImportRefusal {
            input,
            reason: format!("{error:#}"),
        }
        .into()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SesImportPlan {
    pub board_path: String,
    pub source_sha256: String,
    pub session_id: String,
    pub locked_track_count: usize,
    pub locked_via_count: usize,
    /// Copper zones per layer and net, as the manifest and the live board
    /// both record them. The import never touches a zone, so their fills
    /// predate the imported routing.
    pub zones: Vec<crate::specctra::ManifestZoneCount>,
    pub tracks: Vec<SesTrack>,
    /// Segments left out of `tracks` because the DSN writes both their ends as
    /// one point, so the export would refuse them once locked. Freerouting
    /// 2.6.0 writes such corners. No other point moves: what met at either end
    /// still overlaps, and meets at one point in the next DSN (#2115).
    pub dropped_tracks: Vec<SesTrack>,
    pub arcs: Vec<SesArc>,
    pub vias: Vec<SesVia>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SesTrack {
    pub net_name: String,
    pub layer: String,
    pub width_mm: f64,
    pub x1_mm: f64,
    pub y1_mm: f64,
    pub x2_mm: f64,
    pub y2_mm: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SesArc {
    pub net_name: String,
    pub layer: String,
    pub width_mm: f64,
    pub start_x_mm: f64,
    pub start_y_mm: f64,
    pub mid_x_mm: f64,
    pub mid_y_mm: f64,
    pub end_x_mm: f64,
    pub end_y_mm: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SesVia {
    pub net_name: String,
    pub padstack_name: String,
    pub x_mm: f64,
    pub y_mm: f64,
    pub drill_mm: f64,
    pub size_mm: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema_version: u32,
    board_path: String,
    source_sha256: String,
    coordinate_unit: String,
    resolution: u32,
    supported_profile: SupportedProfile,
    layers: Vec<ManifestLayer>,
    components: Vec<ManifestComponent>,
    nets: Vec<ManifestNet>,
    padstacks: Vec<ManifestPadstack>,
    /// Required with copper zones, from schema 3 (#430).
    #[serde(default)]
    zones: Vec<crate::specctra::ManifestZoneCount>,
    /// Required with rule areas, from schema 5 (#81).
    #[serde(default)]
    rule_areas: Vec<crate::specctra::ManifestRuleArea>,
    /// The project's custom rules the export accepted because routing cannot
    /// break them, and the rules file's hash; from schema 7.
    #[serde(default)]
    router_invariant_rules: Option<RecordedRules>,
    /// The project's other custom rules, which `route_specctra_dsn` hands to
    /// Freerouting, and the rules file's hash; from schema 10.
    #[serde(default)]
    custom_rules_for_router: Option<RecordedRules>,
    /// `kicad` when an adopted native DSN named a repeated pad number's pins;
    /// from schema 8 (#386).
    #[serde(default)]
    dsn_pin_names: crate::specctra::DsnPinNames,
    /// Nets the export left out of routing; a session may not route one.
    /// From schema 11 (#1654); absent, not empty, before it.
    #[serde(default)]
    unrouted_nets: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordedRules {
    rules_sha256: String,
    rules: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SupportedProfile {
    copper_layers: u32,
    component_side: String,
    pad_shapes: Vec<String>,
    existing_routing: bool,
    #[serde(default)]
    locked_track_count: usize,
    #[serde(default)]
    locked_via_count: usize,
    copper_zones: bool,
    #[serde(default)]
    rule_areas: bool,
    custom_rules: bool,
    outline: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestLayer {
    kicad_name: String,
    dsn_name: String,
    index: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestComponent {
    reference: String,
    kiid: String,
    image_name: String,
    x_um: i64,
    y_um: i64,
    rotation_degrees: f64,
    side: String,
    pads: Vec<ManifestPin>,
    /// Pads on no copper layer, recorded but not routed; from schema 4 (#458).
    #[serde(default)]
    non_copper_pads: Vec<ManifestNonCopperPad>,
    /// Non-plated holes, exported as image keep-outs; from schema 6.
    #[serde(default)]
    holes: Vec<ManifestHole>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestNonCopperPad {
    pad_number: String,
    pad_uuid: String,
    layers: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestHole {
    pad_number: String,
    pad_uuid: String,
    x_nm: i64,
    y_nm: i64,
    drill_um: i64,
    /// A slot's length; absent for a round hole. From schema 9.
    #[serde(default)]
    drill_length_um: Option<i64>,
    /// A slot's direction in degrees from 0 up to 180. From schema 9.
    #[serde(default)]
    drill_direction_degrees: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestPin {
    pad_number: String,
    /// Required from schema 2, absent in schema 1 (#338).
    #[serde(default)]
    pad_uuid: Option<String>,
    dsn_pin: String,
    net: Option<String>,
    padstack_name: String,
    /// A through-hole pad's drill, from schema 9; routing does not use it.
    #[serde(default, rename = "drill_um")]
    _drill_um: Option<serde::de::IgnoredAny>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestNet {
    name: String,
    pins: Vec<String>,
    class_name: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestPadstack {
    name: String,
    purpose: String,
    shape: String,
    layers: Vec<String>,
    size_x_um: i64,
    size_y_um: i64,
    #[serde(default, rename = "corner_radius_um")]
    _corner_radius_um: Option<serde::de::IgnoredAny>,
    /// The copper's offset from the pad, from schema 9; routing does not use it.
    #[serde(default, rename = "offset_x_nm")]
    _offset_x_nm: Option<serde::de::IgnoredAny>,
    #[serde(default, rename = "offset_y_nm")]
    _offset_y_nm: Option<serde::de::IgnoredAny>,
    drill_um: Option<i64>,
    /// A via's diameter and drill to the nanometre, from schema 13 (#1935).
    #[serde(default)]
    size_nm: Option<i64>,
    #[serde(default)]
    drill_nm: Option<i64>,
}

impl ManifestPadstack {
    /// The via's diameter in millimetres, to the nanometre when the manifest has it.
    fn via_size_mm(&self) -> f64 {
        self.size_nm
            .map_or(self.size_x_um as f64 / UM_PER_MM, nm_to_mm)
    }

    /// The via's drill in millimetres, likewise; none for an unused via.
    fn via_drill_mm(&self) -> Option<f64> {
        self.drill_nm
            .map(nm_to_mm)
            .or_else(|| self.drill_um.map(|um| um as f64 / UM_PER_MM))
    }
}

pub fn parse_import_plan(
    board_path: &Path,
    board_source: &str,
    manifest_source: &str,
    ses_source: &str,
) -> Result<SesImportPlan> {
    let manifest: Manifest = serde_json::from_str(manifest_source)
        .context("parse Specctra reverse manifest")
        .map_err(refusal_of(SesImportInput::Manifest))?;
    validate_manifest(board_path, board_source, &manifest)?;
    let expected_base = board_path
        .file_stem()
        .and_then(|value| value.to_str())
        .context("board path has no UTF-8 file stem")?;
    plan_session(expected_base, manifest, ses_source).map_err(refusal_of(SesImportInput::Session))
}

/// The plan `ses_source` gives, read against its validated manifest: every
/// failure is a refusal of the session unless it names the manifest.
fn plan_session(
    expected_base: &str,
    manifest: Manifest,
    ses_source: &str,
) -> Result<SesImportPlan> {
    let root = parse_sexp(ses_source).context("parse Specctra SES")?;
    require_head(&root, "session")?;
    require_direct_shape(&root, 1, &["base_design", "placement", "was_is", "routes"])?;
    let session_id = atom(&root, 1, "session id")?.to_string();

    let base_design = one_child(&root, "base_design")?;
    require_direct_shape(base_design, 1, &[])?;
    let actual_base = atom(base_design, 1, "base_design name")?;
    // Freerouting's native MCP stores the uploaded DSN under its generated job
    // id and writes that id as both the session name and base_design. The exact
    // target board remains bound by the manifest path and snapshot hash below;
    // accept only that self-consistent transport alias, never an unrelated
    // design name.
    if actual_base != expected_base && actual_base != session_id {
        bail!(
            "SES base_design '{actual_base}' matches neither board '{expected_base}' nor session '{session_id}'"
        );
    }

    let was_is = one_child(&root, "was_is")?;
    require_direct_shape(was_is, 0, &[])?;
    validate_placement(one_child(&root, "placement")?, &manifest)?;

    let routes = one_child(&root, "routes")?;
    require_direct_shape(
        routes,
        0,
        &["resolution", "parser", "library_out", "network_out"],
    )?;
    let route_resolution = parse_resolution(one_child(routes, "resolution")?)?;
    if let Some(parser) = optional_child(routes, "parser")? {
        validate_parser(parser)?;
    }
    validate_library(
        one_child(routes, "library_out")?,
        route_resolution,
        &manifest,
    )?;
    let (tracks, dropped_tracks, arcs, vias) = parse_network(
        one_child(routes, "network_out")?,
        route_resolution,
        &manifest,
    )?;
    if tracks.is_empty() && arcs.is_empty() && vias.is_empty() {
        bail!("SES contains no route primitives");
    }
    validate_routes_against_rule_areas(&tracks, &arcs, &vias, &manifest.rule_areas)?;

    Ok(SesImportPlan {
        board_path: manifest.board_path,
        source_sha256: manifest.source_sha256,
        session_id,
        locked_track_count: manifest.supported_profile.locked_track_count,
        locked_via_count: manifest.supported_profile.locked_via_count,
        zones: manifest.zones,
        tracks,
        dropped_tracks,
        arcs,
        vias,
    })
}

fn validate_manifest(board_path: &Path, board_source: &str, manifest: &Manifest) -> Result<()> {
    // Schema 1 predates pad UUIDs; it never had a repeated pad number, so its
    // pins are still checked, by number (#338).
    if !(1..=crate::specctra::MANIFEST_SCHEMA_VERSION).contains(&manifest.schema_version) {
        refuse!(
            Manifest,
            "unsupported Specctra manifest schema {}",
            manifest.schema_version
        );
    }
    if manifest.dsn_pin_names == crate::specctra::DsnPinNames::Kicad && manifest.schema_version < 8
    {
        refuse!(
            Manifest,
            "manifest records KiCad's DSN pin names under schema {}, before 8",
            manifest.schema_version
        );
    }
    if manifest.coordinate_unit != "um" || manifest.resolution != 10 {
        refuse!(
            Manifest,
            "unsupported manifest coordinate system: {} resolution {}",
            manifest.coordinate_unit,
            manifest.resolution
        );
    }
    if manifest.supported_profile.custom_rules {
        refuse!(
            Manifest,
            "{CUSTOM_RULES_NOT_CARRIED}: the manifest records custom rules"
        );
    }
    // Rules the export accepted hold only for the file it read: the
    // project's rules file must still have its hash.
    let rules_path = board_path.with_extension("kicad_dru");
    let rules_changed = |recorded: &RecordedRules| {
        std::fs::read(&rules_path)
            .map(|bytes| sha256_hex(&bytes))
            .ok()
            .as_deref()
            != Some(recorded.rules_sha256.as_str())
    };
    if let Some(recorded) = &manifest.router_invariant_rules {
        if manifest.schema_version < 7 {
            refuse!(
                Manifest,
                "manifest records custom rules under schema {}, before 7",
                manifest.schema_version
            );
        }
        if rules_changed(recorded) {
            refuse!(
                Board,
                "{CUSTOM_RULES_NOT_CARRIED}: the custom rules file {} changed or is gone since \
                 the export, which accepted only rules [{}]",
                rules_path.display(),
                recorded.rules.join(", ")
            );
        }
    }
    if let Some(recorded) = &manifest.custom_rules_for_router {
        if manifest.schema_version < 10 {
            refuse!(
                Manifest,
                "manifest records custom rules for the router under schema {}, before 10",
                manifest.schema_version
            );
        }
        if rules_changed(recorded) {
            refuse!(
                Board,
                "the custom rules file {} changed or is gone since the export, which bound its \
                 rules [{}] for the router",
                rules_path.display(),
                recorded.rules.join(", ")
            );
        }
    }
    if copperpour_sexp::layers::CopperStack::new(manifest.supported_profile.copper_layers).is_err()
        || !matches!(
            manifest.supported_profile.component_side.as_str(),
            "front" | "back" | "both"
        )
        || manifest.supported_profile.outline.is_empty()
        || manifest.supported_profile.pad_shapes.is_empty()
    {
        refuse!(
            Manifest,
            "manifest does not describe the supported first routing profile"
        );
    }
    let (locked_track_count, locked_via_count) = locked_routing_counts(board_source)?;
    let has_locked_routing = locked_track_count > 0 || locked_via_count > 0;
    if manifest.supported_profile.existing_routing != has_locked_routing
        || manifest.supported_profile.locked_track_count != locked_track_count
        || manifest.supported_profile.locked_via_count != locked_via_count
    {
        refuse!(
            Board,
            "manifest locked-routing inventory does not match the live board snapshot"
        );
    }
    // Schemas 1 and 2 had no zones; from 3 the inventory is the live board's.
    if manifest.supported_profile.copper_zones == manifest.zones.is_empty()
        || (manifest.schema_version < 3 && !manifest.zones.is_empty())
    {
        refuse!(
            Manifest,
            "manifest copper-zone flag does not match its zone inventory"
        );
    }
    // The export reads the zones and rule areas the same way, and the board
    // parsed above, so what these readers refuse the board has gained since.
    if crate::specctra::board_zone_inventory(board_source)
        .map_err(refusal_of(SesImportInput::Board))?
        != manifest.zones
    {
        refuse!(
            Board,
            "manifest copper-zone inventory does not match the live board snapshot"
        );
    }
    // Schemas 1 to 4 had no rule areas; from 5 the inventory is the live board's.
    if manifest.supported_profile.rule_areas == manifest.rule_areas.is_empty()
        || (manifest.schema_version < 5 && !manifest.rule_areas.is_empty())
    {
        refuse!(
            Manifest,
            "manifest rule-area flag does not match its rule-area inventory"
        );
    }
    if crate::specctra::board_rule_area_inventory(board_source)
        .map_err(refusal_of(SesImportInput::Board))?
        != manifest.rule_areas
    {
        refuse!(
            Board,
            "manifest rule-area inventory does not match the live board snapshot"
        );
    }
    let requested = canonical_existing(board_path)?;
    let recorded = canonical_existing(Path::new(&manifest.board_path))
        .map_err(refusal_of(SesImportInput::Board))?;
    if requested != recorded {
        refuse!(
            Board,
            "manifest board '{}' does not match requested board '{}'",
            recorded.display(),
            requested.display()
        );
    }
    let actual_hash = sha256_hex(board_source.as_bytes());
    if actual_hash != manifest.source_sha256 {
        refuse!(
            Board,
            "live board revision does not match routing manifest (expected {}, got {})",
            manifest.source_sha256,
            actual_hash
        );
    }
    validate_manifest_relations(manifest).map_err(refusal_of(SesImportInput::Manifest))?;
    // The board is now the revision the export read, so where its pads and the
    // manifest differ, the manifest is at fault.
    validate_pins_against_board(board_source, manifest)
}

/// Each manifest pin is one pad of the live board: the same UUID (from
/// schema 2), number and net, under the DSN name the export gives it. A
/// stale, missing, ambiguous or edited mapping is refused here, before any
/// routing is planned (#338).
///
/// Names KiCad's native DSN gave a repeated pad number's pins follow its
/// in-memory pad order, which the board file does not record; adoption
/// matched them to the pads by position (#386). Each such pin is then checked
/// by its pad's UUID, number and net, and each number's pins by their names
/// together: the same `<number>`, `<number>@1`, … the board gives that
/// number. Routing never uses a pin's name.
fn validate_pins_against_board(board_source: &str, manifest: &Manifest) -> Result<()> {
    let board = crate::specctra::board_pin_identities(board_source)
        .context("read the live board's pads")?;
    let with_uuids = manifest.schema_version >= 2;
    let kicad_names = manifest.dsn_pin_names == crate::specctra::DsnPinNames::Kicad;
    let key = |pin: &crate::specctra::PinIdentity| {
        (
            (!kicad_names).then(|| pin.dsn_pin.clone()),
            pin.pad_number.clone(),
            with_uuids.then(|| pin.pad_uuid.clone()),
            pin.net.clone(),
        )
    };
    if board.len() != manifest.components.len() {
        refuse!(
            Manifest,
            "routing manifest pins do not match the live board's footprints"
        );
    }
    for component in &manifest.components {
        let Some(live) = board.get(&component.kiid) else {
            refuse!(
                Manifest,
                "routing manifest component {} is not on the live board",
                component.reference
            );
        };
        // The side is an import-owned check: the SES placement is compared
        // with the manifest, and the manifest with the board, in every mode.
        if component.side != live.side {
            refuse!(
                Manifest,
                "routing manifest places {} on the {} side, the live board on the {} side",
                component.reference,
                component.side,
                live.side
            );
        }
        let mut expected = live.pins.iter().map(key).collect::<Vec<_>>();
        let mut recorded = component
            .pads
            .iter()
            .map(|pin| {
                (
                    (!kicad_names).then(|| pin.dsn_pin.clone()),
                    pin.pad_number.clone(),
                    pin.pad_uuid.clone(),
                    pin.net.clone(),
                )
            })
            .collect::<Vec<_>>();
        expected.sort();
        recorded.sort();
        let names_match = !kicad_names
            || numbered_names(live.pins.iter().map(|pin| (&pin.pad_number, &pin.dsn_pin)))
                == numbered_names(
                    component
                        .pads
                        .iter()
                        .map(|pin| (&pin.pad_number, &pin.dsn_pin)),
                );
        if expected != recorded || !names_match {
            refuse!(
                Manifest,
                "routing manifest pins of {} do not match its pads on the live board",
                component.reference
            );
        }
        // Pads on no copper layer are not routed, but the board they were
        // exported from must still have them, unchanged (#458).
        let mut recorded = component
            .non_copper_pads
            .iter()
            .map(|pad| crate::specctra::NonCopperPadIdentity {
                pad_number: pad.pad_number.clone(),
                pad_uuid: pad.pad_uuid.clone(),
                layers: pad.layers.clone(),
            })
            .collect::<Vec<_>>();
        recorded.sort();
        if live.non_copper_pads != recorded {
            refuse!(
                Manifest,
                "routing manifest pads on no copper layer of {} do not match the live board",
                component.reference
            );
        }
        // Non-plated holes were keep-outs to the router: the board must
        // still have each one, where and as large as it was exported.
        let mut recorded = component
            .holes
            .iter()
            .map(|hole| crate::specctra::HoleIdentity {
                pad_number: hole.pad_number.clone(),
                pad_uuid: hole.pad_uuid.clone(),
                x_nm: hole.x_nm,
                y_nm: hole.y_nm,
                drill_um: hole.drill_um,
                drill_length_um: hole.drill_length_um,
                drill_direction_mdeg: hole
                    .drill_direction_degrees
                    .map(|degrees| (degrees * 1_000.0).round() as i64),
            })
            .collect::<Vec<_>>();
        recorded.sort();
        if live.holes != recorded {
            refuse!(
                Manifest,
                "routing manifest non-plated holes of {} do not match the live board",
                component.reference
            );
        }
    }
    Ok(())
}

/// `(pad number, DSN pin)` pairs, sorted: which names each number's pins have.
fn numbered_names<'a>(
    pins: impl Iterator<Item = (&'a String, &'a String)>,
) -> Vec<(&'a String, &'a String)> {
    let mut names = pins.collect::<Vec<_>>();
    names.sort();
    names
}

fn locked_routing_counts(board_source: &str) -> Result<(usize, usize)> {
    let tree =
        parse_sexp(board_source).context("parse KiCad board for locked-routing inventory")?;
    // The export refuses each of these, so the board has changed since.
    if !tree.find_all("arc").is_empty() {
        refuse!(Board, "live board contains an unsupported routed arc");
    }
    let tracks = tree.find_all("segment");
    if tracks
        .iter()
        .any(|track| track.find_str("locked") != Some("yes"))
    {
        refuse!(
            Board,
            "live board contains an existing track segment that is not locked"
        );
    }
    let vias = tree.find_all("via");
    if vias.iter().any(|via| via.find_str("locked") != Some("yes")) {
        refuse!(
            Board,
            "live board contains an existing via that is not locked"
        );
    }
    Ok((tracks.len(), vias.len()))
}

fn validate_manifest_relations(manifest: &Manifest) -> Result<()> {
    let mut layer_names = BTreeSet::new();
    let mut layer_indices = BTreeSet::new();
    for layer in &manifest.layers {
        if layer.kicad_name.is_empty()
            || layer.dsn_name.is_empty()
            || !layer_names.insert(layer.dsn_name.as_str())
            || !layer_indices.insert(layer.index)
        {
            bail!("manifest contains an invalid or duplicate layer mapping");
        }
    }
    // One mapping per copper layer, indexed top to bottom as the export
    // writes them; a SES path on any other layer is refused when it is read.
    let mut by_index = manifest.layers.iter().collect::<Vec<_>>();
    by_index.sort_by_key(|layer| layer.index);
    let stack = crate::specctra::stack_layer_names(manifest.supported_profile.copper_layers);
    if by_index.len() != stack.len()
        || by_index
            .iter()
            .zip(&stack)
            .enumerate()
            .any(|(index, (layer, name))| layer.index != index || &layer.kicad_name != name)
    {
        bail!(
            "manifest layer mappings do not match its {} copper layers",
            manifest.supported_profile.copper_layers
        );
    }

    let net_names = manifest
        .nets
        .iter()
        .map(|net| net.name.as_str())
        .collect::<BTreeSet<_>>();
    if net_names.len() != manifest.nets.len() || net_names.contains("") {
        bail!("manifest contains an empty or duplicate net name");
    }
    // Before schema 11 every net was routed, and the list is absent. From
    // 11, each unrouted net is one of the manifest's, named once, and at least
    // one net is left to route, as the export requires (#1654). The list is
    // exactly the nets in an unrouted class: one that leaves a net of such a
    // class out would let the session route it.
    let listed = manifest.unrouted_nets.as_deref().unwrap_or_default();
    let unrouted = listed.iter().map(String::as_str).collect::<BTreeSet<_>>();
    let in_unrouted_classes = manifest
        .nets
        .iter()
        .filter(|net| crate::specctra::names_unrouted_class(&net.class_name))
        .map(|net| net.name.as_str())
        .collect::<BTreeSet<_>>();
    if (manifest.schema_version < 11 && manifest.unrouted_nets.is_some())
        || unrouted.len() != listed.len()
        || !unrouted.is_subset(&net_names)
        || (!unrouted.is_empty() && unrouted.len() == net_names.len())
        || unrouted != in_unrouted_classes
    {
        bail!("manifest unrouted-net list is invalid");
    }
    let padstack_names = manifest
        .padstacks
        .iter()
        .map(|padstack| padstack.name.as_str())
        .collect::<BTreeSet<_>>();
    if padstack_names.len() != manifest.padstacks.len() || padstack_names.contains("") {
        bail!("manifest contains an empty or duplicate padstack name");
    }
    if manifest.schema_version < 12
        && let Some(via) = manifest.padstacks.iter().find(|p| p.purpose == UNUSED_VIA)
    {
        bail!(
            "manifest records unused via '{}' under schema {}, before 12",
            via.name,
            manifest.schema_version
        );
    }
    let with_uuids = manifest.schema_version >= 2;
    let mut references = BTreeSet::new();
    let mut dsn_pins = BTreeSet::new();
    let mut pad_uuids = BTreeSet::new();
    for component in &manifest.components {
        if component.reference.is_empty()
            || component.kiid.is_empty()
            || component.image_name.is_empty()
            || !matches!(component.side.as_str(), "front" | "back")
            || !references.insert(component.reference.as_str())
        {
            bail!("manifest contains invalid component placement metadata");
        }
        for pin in &component.pads {
            let plain = format!("{}-{}", component.reference, pin.pad_number);
            // From schema 2 a repeated number is `<number>@<k>` (#338).
            let named = pin.dsn_pin == plain
                || (with_uuids
                    && pin
                        .dsn_pin
                        .strip_prefix(&plain)
                        .and_then(|suffix| suffix.strip_prefix('@'))
                        .is_some_and(|k| {
                            !k.is_empty()
                                && !k.starts_with('0')
                                && k.bytes().all(|b| b.is_ascii_digit())
                        }));
            let uuid_ok = match &pin.pad_uuid {
                Some(uuid) => with_uuids && !uuid.is_empty() && pad_uuids.insert(uuid.as_str()),
                None => !with_uuids,
            };
            if pin.pad_number.is_empty()
                || !named
                || !uuid_ok
                || !dsn_pins.insert(pin.dsn_pin.as_str())
                || !padstack_names.contains(pin.padstack_name.as_str())
                || pin
                    .net
                    .as_deref()
                    .is_some_and(|net| !net_names.contains(net))
            {
                bail!(
                    "manifest contains invalid pin mapping for {}",
                    component.reference
                );
            }
        }
        // A pad on no copper layer has a UUID of its own and only technical
        // layers; schemas before 4 never recorded one (#458).
        for pad in &component.non_copper_pads {
            if manifest.schema_version < 4
                || pad.pad_uuid.is_empty()
                || !pad_uuids.insert(pad.pad_uuid.as_str())
                || pad.layers.is_empty()
                || pad.layers.iter().any(|layer| layer.ends_with(".Cu"))
            {
                bail!(
                    "manifest contains an invalid pad on no copper layer for {}",
                    component.reference
                );
            }
        }
        // A non-plated hole has a UUID of its own and a drill; schemas
        // before 6 never recorded one.
        for hole in &component.holes {
            if manifest.schema_version < 6
                || hole.pad_uuid.is_empty()
                || !pad_uuids.insert(hole.pad_uuid.as_str())
                || hole.drill_um <= 0
            {
                bail!(
                    "manifest contains an invalid non-plated hole for {}",
                    component.reference
                );
            }
        }
    }
    // A padstack's copper offset, a through-hole pad's drill and a hole's slot are
    // schema 9's keys; earlier schemas never recorded them.
    if manifest.schema_version < 9 {
        if manifest
            .padstacks
            .iter()
            .any(|padstack| padstack._offset_x_nm.is_some() || padstack._offset_y_nm.is_some())
        {
            bail!(
                "manifest records padstack offsets under schema {}, before 9",
                manifest.schema_version
            );
        }
        if manifest
            .components
            .iter()
            .any(|component| component.pads.iter().any(|pin| pin._drill_um.is_some()))
        {
            bail!(
                "manifest records pad drills under schema {}, before 9",
                manifest.schema_version
            );
        }
        if manifest.components.iter().any(|component| {
            component.holes.iter().any(|hole| {
                hole.drill_length_um.is_some() || hole.drill_direction_degrees.is_some()
            })
        }) {
            bail!(
                "manifest records slots under schema {}, before 9",
                manifest.schema_version
            );
        }
    }
    // The profile's side is the components' sides, as the export derives it.
    let front = manifest.components.iter().any(|c| c.side == "front");
    let back = manifest.components.iter().any(|c| c.side == "back");
    let derived = match (front, back) {
        (true, true) => "both",
        (false, true) => "back",
        _ => "front",
    };
    if manifest.supported_profile.component_side != derived {
        bail!(
            "manifest profile side '{}' does not match its components ({derived})",
            manifest.supported_profile.component_side
        );
    }
    for net in &manifest.nets {
        if net.class_name.is_empty() || net.pins.is_empty() {
            bail!("manifest net '{}' is incomplete", net.name);
        }
    }
    // A via's size to the nanometre is schema 13's (#1935). It is what the import places.
    for padstack in &manifest.padstacks {
        let name = &padstack.name;
        if manifest.schema_version < 13
            && (padstack.size_nm.is_some() || padstack.drill_nm.is_some())
        {
            bail!(
                "manifest records size_nm or drill_nm of padstack '{name}' under schema {}, \
                 before 13",
                manifest.schema_version
            );
        }
        if let Some(size_nm) = padstack.size_nm.filter(|size_nm| *size_nm <= 0) {
            bail!("manifest padstack '{name}' has an invalid size_nm {size_nm}");
        }
        let size_nm = padstack
            .size_nm
            .unwrap_or(padstack.size_x_um.saturating_mul(1_000));
        if let Some(drill_nm) = padstack
            .drill_nm
            .filter(|drill_nm| !(1..size_nm).contains(drill_nm))
        {
            bail!("manifest padstack '{name}' has an invalid drill_nm {drill_nm}");
        }
    }
    Ok(())
}

fn validate_placement(node: &SexpNode, manifest: &Manifest) -> Result<()> {
    require_direct_shape(node, 0, &["resolution", "component"])?;
    let resolution = parse_resolution(one_child(node, "resolution")?)?;
    let expected = manifest
        .components
        .iter()
        .map(|component| (component.reference.as_str(), component))
        .collect::<BTreeMap<_, _>>();
    let mut observed = BTreeSet::new();
    for component_node in node.find_all("component") {
        require_direct_shape(component_node, 1, &["place"])?;
        let image_name = atom(component_node, 1, "placement component image")?;
        for place in component_node.find_all("place") {
            require_direct_shape(place, 5, &[])?;
            let reference = atom(place, 1, "place reference")?;
            let component = expected.get(reference).with_context(|| {
                format!("SES placement contains unknown component '{reference}'")
            })?;
            if image_name != component.image_name {
                bail!(
                    "SES image for '{reference}' changed from '{}' to '{image_name}'",
                    component.image_name
                );
            }
            if !observed.insert(reference.to_string()) {
                bail!("SES placement repeats component '{reference}'");
            }
            let x_um = scaled_i64(number(place, 2, "place x")?, resolution, "place x")?;
            let y_um = scaled_i64(number(place, 3, "place y")?, resolution, "place y")?;
            let side = atom(place, 4, "place side")?;
            let rotation = number(place, 5, "place rotation")?;
            if x_um != component.x_um
                || y_um != component.y_um
                || side != component.side
                || !same_angle(rotation, component.rotation_degrees)
            {
                bail!("SES changes placement of component '{reference}'");
            }
        }
    }
    if observed.len() != expected.len() {
        let missing = expected
            .keys()
            .filter(|reference| !observed.contains(**reference))
            .copied()
            .collect::<Vec<_>>();
        bail!("SES placement omits component(s): {}", missing.join(", "));
    }
    Ok(())
}

/// Freerouting before 2.6.0 rounds a session's placement angles to three decimals: half of
/// the last one, and float noise.
const ANGLE_TOLERANCE_DEGREES: f64 = 0.000_500_001;

/// Whether two placement angles name the same direction. KiCad writes a
/// footprint's angle in (-180, 180] and Freerouting returns it in [0, 360):
/// KiCad's -90 comes back as 270.
fn same_angle(a: f64, b: f64) -> bool {
    crate::specctra::same_direction(a, b, ANGLE_TOLERANCE_DEGREES)
}

fn validate_parser(node: &SexpNode) -> Result<()> {
    require_direct_shape(
        node,
        0,
        &[
            "string_quote",
            "space_in_quoted_tokens",
            "host_cad",
            "host_version",
        ],
    )?;
    for child in node.children().unwrap_or(&[]).iter().skip(1) {
        require_direct_shape(child, 1, &[])?;
    }
    Ok(())
}

fn validate_library(node: &SexpNode, resolution: f64, manifest: &Manifest) -> Result<()> {
    require_direct_shape(node, 0, &["padstack"])?;
    let vias = manifest
        .padstacks
        .iter()
        .filter(|padstack| matches!(padstack.purpose.as_str(), "via" | UNUSED_VIA))
        .map(|padstack| (padstack.name.as_str(), padstack))
        .collect::<BTreeMap<_, _>>();
    let mut observed = BTreeSet::new();
    for padstack in node.find_all("padstack") {
        require_direct_shape(padstack, 1, &["shape", "attach"])?;
        let name = atom(padstack, 1, "library_out padstack name")?;
        let expected = vias
            .get(name)
            .with_context(|| format!("SES library contains unknown via padstack '{name}'"))?;
        if expected.shape != "circle"
            || expected.size_x_um != expected.size_y_um
            || (expected.purpose == "via" && expected.drill_um.is_none())
        {
            refuse!(
                Manifest,
                "manifest via padstack '{name}' is not a supported round through via"
            );
        }
        if !observed.insert(name.to_string()) {
            bail!("SES library repeats padstack '{name}'");
        }
        let mut shape_layers = BTreeSet::new();
        for shape in padstack.find_all("shape") {
            require_direct_shape(shape, 0, &["circle"])?;
            let circle = one_child(shape, "circle")?;
            require_direct_shape(circle, 4, &[])?;
            let layer = atom(circle, 1, "via circle layer")?;
            if !expected.layers.iter().any(|candidate| candidate == layer) {
                bail!("SES via padstack '{name}' has unexpected layer '{layer}'");
            }
            if !shape_layers.insert(layer) {
                bail!("SES via padstack '{name}' repeats layer '{layer}'");
            }
            let diameter = number(circle, 2, "via diameter")?;
            let diameter_matches = match expected.size_nm {
                Some(size_nm) => is_session_diameter(diameter, size_nm, resolution),
                None => scaled_i64(diameter, resolution, "via diameter")? == expected.size_x_um,
            };
            let x_offset = scaled_i64(
                number(circle, 3, "via x offset")?,
                resolution,
                "via x offset",
            )?;
            let y_offset = scaled_i64(
                number(circle, 4, "via y offset")?,
                resolution,
                "via y offset",
            )?;
            if !diameter_matches || x_offset != 0 || y_offset != 0 {
                bail!("SES via padstack '{name}' geometry differs from the manifest");
            }
        }
        if shape_layers.len() != expected.layers.len() {
            bail!("SES via padstack '{name}' does not cover every expected copper layer");
        }
        if let Some(attach) = optional_child(padstack, "attach")? {
            require_direct_shape(attach, 1, &[])?;
            if atom(attach, 1, "attach value")? != "off" {
                bail!("SES via padstack '{name}' has unsupported attach mode");
            }
        }
    }
    Ok(())
}

/// Whether a session's via diameter, in steps of its resolution, is the one Freerouting
/// writes for a via of `size_nm`. It rounds the *radius* the DSN has to a whole step, half
/// a step up, so a 0.8005 mm via comes back as 8006 tenths of a micrometre. KiCad 11's DSN
/// has the exact size, and the Rust writer's and KiCad 10's have six figures of it.
fn is_session_diameter(steps: f64, size_nm: i64, resolution: f64) -> bool {
    // Float noise, which must not decide a tie.
    const NOISE_STEPS: f64 = 1e-6;
    let size_um = nm_to_mm(size_nm) * UM_PER_MM;
    [size_um, kicad_text(size_um)].into_iter().any(|printed| {
        let radius = (printed * resolution / 2.0 + NOISE_STEPS).round();
        steps == 2.0 * radius
    })
}

/// Tracks, dropped tracks, arcs and vias.
type SesNetwork = (Vec<SesTrack>, Vec<SesTrack>, Vec<SesArc>, Vec<SesVia>);

fn parse_network(node: &SexpNode, resolution: f64, manifest: &Manifest) -> Result<SesNetwork> {
    require_direct_shape(node, 0, &["net"])?;
    let nets = manifest
        .nets
        .iter()
        .map(|net| net.name.as_str())
        .collect::<BTreeSet<_>>();
    let layers = manifest
        .layers
        .iter()
        .map(|layer| (layer.dsn_name.as_str(), layer.kicad_name.as_str()))
        .collect::<BTreeMap<_, _>>();
    let vias_by_name = manifest
        .padstacks
        .iter()
        .filter(|padstack| matches!(padstack.purpose.as_str(), "via" | UNUSED_VIA))
        .map(|padstack| (padstack.name.as_str(), padstack))
        .collect::<BTreeMap<_, _>>();
    let mut tracks = Vec::new();
    let mut dropped_tracks = Vec::new();
    let mut arcs = Vec::new();
    let mut vias = Vec::new();
    let mut seen_tracks = BTreeSet::new();
    let mut seen_arcs = BTreeSet::new();
    let mut seen_vias = BTreeSet::new();

    for net_node in node.find_all("net") {
        require_direct_shape(net_node, 1, &["wire", "via"])?;
        let net_name = atom(net_node, 1, "network_out net name")?;
        if !nets.contains(net_name) {
            bail!("SES route refers to unknown net '{net_name}'");
        }
        // A net the export left out of routing gets no copper from the router
        // (#1654); an entry for it without wires or vias adds nothing.
        if manifest
            .unrouted_nets
            .iter()
            .flatten()
            .any(|net| net == net_name)
            && !(net_node.find_all("wire").is_empty() && net_node.find_all("via").is_empty())
        {
            bail!("SES routes net '{net_name}', which the export left out of routing");
        }
        for wire in net_node.find_all("wire") {
            if let Some(outline) = wire.find("polygon") {
                require_board_zone(wire, outline, net_name, &layers, &manifest.zones)?;
                continue;
            }
            require_direct_shape(wire, 0, &["path", "qarc", "type"])?;
            require_protect_type(wire, "wire", net_name)?;
            let path = optional_child(wire, "path")?;
            let qarc = optional_child(wire, "qarc")?;
            match (path, qarc) {
                (Some(path), None) => {
                    let data = atom_values(path)?;
                    if data.len() < 6 || (data.len() - 2) % 2 != 0 {
                        bail!(
                            "SES path for net '{net_name}' does not contain complete point pairs"
                        );
                    }
                    let layer = layers
                        .get(data[0])
                        .with_context(|| format!("SES path uses unknown layer '{}'", data[0]))?;
                    let width_um = scaled_positive(
                        number_text(data[1], "path width")?,
                        resolution,
                        "path width",
                    )?;
                    let width_mm = width_um / UM_PER_MM;
                    let points = data[2..]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|pair| {
                            let x_um =
                                scaled(number_text(pair[0], "path x")?, resolution, "path x")?;
                            let y_um =
                                scaled(number_text(pair[1], "path y")?, resolution, "path y")?;
                            Ok((x_um / UM_PER_MM, -y_um / UM_PER_MM))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    for pair in points.windows(2) {
                        let (x1_mm, y1_mm) = pair[0];
                        let (x2_mm, y2_mm) = pair[1];
                        let track = SesTrack {
                            net_name: net_name.to_string(),
                            layer: (*layer).to_string(),
                            width_mm,
                            x1_mm,
                            y1_mm,
                            x2_mm,
                            y2_mm,
                        };
                        if dsn_point(x1_mm, y1_mm) == dsn_point(x2_mm, y2_mm) {
                            dropped_tracks.push(track);
                            continue;
                        }
                        let mut endpoints = [
                            (ordered_f64(x1_mm), ordered_f64(y1_mm)),
                            (ordered_f64(x2_mm), ordered_f64(y2_mm)),
                        ];
                        endpoints.sort();
                        let key = (
                            net_name.to_string(),
                            (*layer).to_string(),
                            ordered_f64(width_mm),
                            endpoints,
                        );
                        if !seen_tracks.insert(key) {
                            bail!("SES repeats a route segment on net '{net_name}'");
                        }
                        tracks.push(track);
                    }
                }
                (None, Some(qarc)) => {
                    let data = atom_values(qarc)?;
                    if data.len() != 8 {
                        bail!(
                            "SES qarc for net '{net_name}' must contain layer, width, start, end, and center"
                        );
                    }
                    let layer = layers
                        .get(data[0])
                        .with_context(|| format!("SES qarc uses unknown layer '{}'", data[0]))?;
                    let width_mm = scaled_positive(
                        number_text(data[1], "qarc width")?,
                        resolution,
                        "qarc width",
                    )? / UM_PER_MM;
                    let point = |x: &str, y: &str, label: &str| -> Result<(f64, f64)> {
                        Ok((
                            scaled(number_text(x, &format!("{label} x"))?, resolution, label)?
                                / UM_PER_MM,
                            -scaled(number_text(y, &format!("{label} y"))?, resolution, label)?
                                / UM_PER_MM,
                        ))
                    };
                    let start = point(data[2], data[3], "qarc start")?;
                    let end = point(data[4], data[5], "qarc end")?;
                    let center = point(data[6], data[7], "qarc center")?;
                    let start_vector = (start.0 - center.0, start.1 - center.1);
                    let end_vector = (end.0 - center.0, end.1 - center.1);
                    let start_radius = start_vector.0.hypot(start_vector.1);
                    let end_radius = end_vector.0.hypot(end_vector.1);
                    let scale = start_radius.max(end_radius).max(1.0);
                    if start_radius <= f64::EPSILON
                        || (start_radius - end_radius).abs() > 1e-6 * scale
                        || (start_vector.0 * end_vector.0 + start_vector.1 * end_vector.1).abs()
                            > 1e-6 * start_radius * end_radius
                    {
                        bail!("SES qarc for net '{net_name}' is not a finite quarter-circle");
                    }
                    let bisector = (start_vector.0 + end_vector.0, start_vector.1 + end_vector.1);
                    let bisector_length = bisector.0.hypot(bisector.1);
                    if bisector_length <= f64::EPSILON {
                        bail!("SES qarc for net '{net_name}' has no unique midpoint");
                    }
                    let mid = (
                        center.0 + start_radius * bisector.0 / bisector_length,
                        center.1 + start_radius * bisector.1 / bisector_length,
                    );
                    let key = (
                        net_name.to_string(),
                        (*layer).to_string(),
                        ordered_f64(width_mm),
                        (ordered_f64(start.0), ordered_f64(start.1)),
                        (ordered_f64(end.0), ordered_f64(end.1)),
                        (ordered_f64(center.0), ordered_f64(center.1)),
                    );
                    if !seen_arcs.insert(key) {
                        bail!("SES repeats an arc on net '{net_name}'");
                    }
                    arcs.push(SesArc {
                        net_name: net_name.to_string(),
                        layer: (*layer).to_string(),
                        width_mm,
                        start_x_mm: start.0,
                        start_y_mm: start.1,
                        mid_x_mm: mid.0,
                        mid_y_mm: mid.1,
                        end_x_mm: end.0,
                        end_y_mm: end.1,
                    });
                }
                _ => bail!("SES wire for net '{net_name}' must contain exactly one path or qarc"),
            }
        }
        for via_node in net_node.find_all("via") {
            require_direct_shape(via_node, 3, &["net", "type"])?;
            let padstack_name = atom(via_node, 1, "via padstack")?;
            let padstack = vias_by_name
                .get(padstack_name)
                .with_context(|| format!("SES via uses unknown padstack '{padstack_name}'"))?;
            if padstack.purpose == UNUSED_VIA {
                bail!(
                    "SES via on net '{net_name}' uses padstack '{padstack_name}', which no net's class uses"
                );
            }
            // KiCad's SES writer repeats `(net ...)` on a via; Freerouting's
            // native MCP output omits it because the via is already nested in
            // `network_out/net`. Inherit only that validated enclosing net.
            // When the redundant child is present, it must agree.
            if let Some(nested_net) = optional_child(via_node, "net")? {
                require_direct_shape(nested_net, 1, &[])?;
                if atom(nested_net, 1, "via net")? != net_name {
                    bail!("SES via net does not match enclosing net '{net_name}'");
                }
            }
            require_protect_type(via_node, "via", net_name)?;
            let x_um = scaled(number(via_node, 2, "via x")?, resolution, "via x")?;
            let y_um = scaled(number(via_node, 3, "via y")?, resolution, "via y")?;
            let x_mm = x_um / UM_PER_MM;
            let y_mm = -y_um / UM_PER_MM;
            let key = (net_name.to_string(), ordered_f64(x_mm), ordered_f64(y_mm));
            if !seen_vias.insert(key) {
                bail!("SES repeats a via on net '{net_name}'");
            }
            vias.push(SesVia {
                net_name: net_name.to_string(),
                padstack_name: padstack_name.to_string(),
                x_mm,
                y_mm,
                drill_mm: padstack
                    .via_drill_mm()
                    .context("manifest via has no drill")
                    .map_err(refusal_of(SesImportInput::Manifest))?,
                size_mm: padstack.via_size_mm(),
            });
        }
    }
    Ok((tracks, dropped_tracks, arcs, vias))
}

/// The point the DSN export writes for a track end once KiCad has stored it in
/// nanometres.
fn dsn_point(x_mm: f64, y_mm: f64) -> (f64, f64) {
    point_text((mm_to_nm(x_mm), mm_to_nm(y_mm)))
}

pub(crate) fn parse_resolution(node: &SexpNode) -> Result<f64> {
    require_direct_shape(node, 2, &[])?;
    if atom(node, 1, "resolution unit")? != "um" {
        bail!("only SES resolution unit 'um' is supported");
    }
    let resolution = number(node, 2, "resolution")?;
    if !resolution.is_finite() || resolution <= 0.0 || resolution.fract() != 0.0 {
        bail!("SES resolution must be a positive integer");
    }
    Ok(resolution)
}

fn require_head(node: &SexpNode, expected: &str) -> Result<()> {
    if node.head() != Some(expected) {
        bail!("expected ({expected} ...), got {:?}", node.head());
    }
    Ok(())
}

/// Freerouting writes `(type protect)` on a wire or via it holds fixed, such
/// as an exit stub it has not yet released or a BGA escape; KiCad's SES
/// import keeps either as ordinary copper, and so does this one.
fn require_protect_type(node: &SexpNode, item: &str, net_name: &str) -> Result<()> {
    if let Some(kind) = optional_child(node, "type")? {
        require_direct_shape(kind, 1, &[])?;
        let kind = atom(kind, 1, &format!("{item} type"))?;
        if kind != "protect" {
            bail!("SES {item} for net '{net_name}' has unsupported type '{kind}'");
        }
    }
    Ok(())
}

/// KiCad 11 gives the router a copper zone as a wire with a polygon, and Freerouting
/// repeats it in the session. It is no new copper, so it must be a zone the board has.
fn require_board_zone(
    wire: &SexpNode,
    outline: &SexpNode,
    net_name: &str,
    layers: &BTreeMap<&str, &str>,
    zones: &[crate::specctra::ManifestZoneCount],
) -> Result<()> {
    require_direct_shape(wire, 0, &["polygon", "window"])?;
    let dsn_layer = atom(outline, 1, "zone layer")?;
    let layer = layers
        .get(dsn_layer)
        .with_context(|| format!("SES zone uses unknown layer '{dsn_layer}'"))?;
    if !zones
        .iter()
        .any(|zone| zone.net == net_name && zone.layer == *layer)
    {
        bail!(
            "SES has a copper area on net '{net_name}' on layer '{layer}', where the board has no zone"
        );
    }
    Ok(())
}

fn require_direct_shape(node: &SexpNode, atom_count: usize, allowed_lists: &[&str]) -> Result<()> {
    let children = node.children().context("expected SES list")?;
    let mut seen_list = false;
    for (index, child) in children.iter().skip(1).enumerate() {
        match child {
            SexpNode::Atom(_) | SexpNode::Str(_) if !seen_list && index < atom_count => {}
            SexpNode::List(_) => {
                seen_list = true;
                let tag = child.head().context("SES contains an empty list")?;
                if !allowed_lists.contains(&tag) {
                    bail!(
                        "unsupported SES field '{tag}' inside '{}'",
                        node.head().unwrap_or("<root>")
                    );
                }
            }
            _ => bail!(
                "unexpected SES value inside '{}'",
                node.head().unwrap_or("<root>")
            ),
        }
    }
    let actual_atoms = children
        .iter()
        .skip(1)
        .take_while(|child| child.as_str().is_some())
        .count();
    if actual_atoms != atom_count {
        bail!(
            "SES '{}' expects {atom_count} direct value(s), got {actual_atoms}",
            node.head().unwrap_or("<root>")
        );
    }
    Ok(())
}

fn one_child<'a>(node: &'a SexpNode, tag: &str) -> Result<&'a SexpNode> {
    let children = node.find_all(tag);
    if children.len() != 1 {
        bail!(
            "SES '{}' must contain exactly one '{tag}', got {}",
            node.head().unwrap_or("<root>"),
            children.len()
        );
    }
    Ok(children[0])
}

fn optional_child<'a>(node: &'a SexpNode, tag: &str) -> Result<Option<&'a SexpNode>> {
    let children = node.find_all(tag);
    if children.len() > 1 {
        bail!("SES '{}' repeats '{tag}'", node.head().unwrap_or("<root>"));
    }
    Ok(children.first().copied())
}

fn atom<'a>(node: &'a SexpNode, index: usize, label: &str) -> Result<&'a str> {
    node.get(index)
        .and_then(SexpNode::as_str)
        .with_context(|| format!("SES {label} is missing"))
}

fn number(node: &SexpNode, index: usize, label: &str) -> Result<f64> {
    number_text(atom(node, index, label)?, label)
}

fn number_text(value: &str, label: &str) -> Result<f64> {
    let number = value
        .parse::<f64>()
        .with_context(|| format!("SES {label} is not a number"))?;
    if !number.is_finite() {
        bail!("SES {label} is not finite");
    }
    Ok(number)
}

fn atom_values(node: &SexpNode) -> Result<Vec<&str>> {
    let children = node.children().context("expected SES list")?;
    children
        .iter()
        .skip(1)
        .map(|child| child.as_str().context("unexpected nested SES route field"))
        .collect()
}

fn scaled(value: f64, resolution: f64, label: &str) -> Result<f64> {
    let scaled = value / resolution;
    if !scaled.is_finite() || scaled.abs() > 1_000_000_000.0 {
        bail!("SES {label} is outside the supported coordinate range");
    }
    Ok(scaled)
}

fn scaled_positive(value: f64, resolution: f64, label: &str) -> Result<f64> {
    let value = scaled(value, resolution, label)?;
    if value <= 0.0 {
        bail!("SES {label} must be positive");
    }
    Ok(value)
}

fn scaled_i64(value: f64, resolution: f64, label: &str) -> Result<i64> {
    let value = scaled(value, resolution, label)?;
    if value.fract().abs() > 1e-9 {
        bail!("SES {label} does not resolve to a whole micrometre");
    }
    Ok(value as i64)
}

fn ordered_f64(value: f64) -> u64 {
    let bits = value.to_bits();
    if bits >> 63 == 0 {
        bits | (1 << 63)
    } else {
        !bits
    }
}

fn canonical_existing(path: &Path) -> Result<std::path::PathBuf> {
    std::fs::canonicalize(path).with_context(|| format!("canonicalize {}", path.display()))
}

const KEEPOUT_CLEARANCE_TOLERANCE_MM: f64 = 1e-7;

fn validate_routes_against_rule_areas(
    tracks: &[SesTrack],
    arcs: &[SesArc],
    vias: &[SesVia],
    rule_areas: &[crate::specctra::ManifestRuleArea],
) -> Result<()> {
    if rule_areas.is_empty() {
        return Ok(());
    }
    let areas = rule_areas
        .iter()
        .map(|area| {
            let poly = area
                .outline_um
                .iter()
                .map(|point| {
                    (
                        point.x_um as f64 / UM_PER_MM,
                        -(point.y_um as f64) / UM_PER_MM,
                    )
                })
                .collect::<Vec<_>>();
            (area, poly)
        })
        .collect::<Vec<_>>();

    for track in tracks {
        let radius = track.width_mm / 2.0;
        let p1 = (track.x1_mm, track.y1_mm);
        let p2 = (track.x2_mm, track.y2_mm);
        for (area, poly) in &areas {
            if area.kind.keeps_out_tracks()
                && area.layers.iter().any(|layer| layer == &track.layer)
                && segment_overlaps_keepout(p1, p2, radius, poly)
            {
                bail!(
                    "SES track on net '{}' ({}) violates a rule-area keep-out",
                    track.net_name,
                    track.layer
                );
            }
        }
    }

    for arc in arcs {
        let radius = arc.width_mm / 2.0;
        for (area, poly) in &areas {
            if area.kind.keeps_out_tracks()
                && area.layers.iter().any(|layer| layer == &arc.layer)
                && arc_overlaps_keepout(arc, radius, poly)
            {
                bail!(
                    "SES arc on net '{}' ({}) violates a rule-area keep-out",
                    arc.net_name,
                    arc.layer
                );
            }
        }
    }

    for via in vias {
        let radius = via.size_mm / 2.0;
        let center = (via.x_mm, via.y_mm);
        for (area, poly) in &areas {
            if area.kind.keeps_out_vias() && disk_overlaps_keepout(center, radius, poly) {
                bail!(
                    "SES via on net '{}' at ({:.3}, {:.3}) mm violates a rule-area keep-out",
                    via.net_name,
                    via.x_mm,
                    via.y_mm
                );
            }
        }
    }

    Ok(())
}

fn polygon_edges(poly: &[(f64, f64)]) -> impl Iterator<Item = ((f64, f64), (f64, f64))> + '_ {
    poly.iter().enumerate().map(|(index, &start)| {
        let end = poly[(index + 1) % poly.len()];
        (start, end)
    })
}

pub(crate) fn point_in_or_on_polygon(p: (f64, f64), poly: &[(f64, f64)]) -> bool {
    let mut inside = false;
    for (a, b) in polygon_edges(poly) {
        if point_segment_distance(p, a, b) <= 1e-9 {
            return true;
        }
        if (a.1 > p.1) != (b.1 > p.1) {
            let x_intersect = a.0 + (p.1 - a.1) * (b.0 - a.0) / (b.1 - a.1);
            if p.0 < x_intersect {
                inside = !inside;
            }
        }
    }
    inside
}

fn disk_overlaps_keepout(center: (f64, f64), radius: f64, poly: &[(f64, f64)]) -> bool {
    if point_in_or_on_polygon(center, poly) {
        return true;
    }
    let threshold = radius - KEEPOUT_CLEARANCE_TOLERANCE_MM;
    polygon_edges(poly).any(|(a, b)| point_segment_distance(center, a, b) < threshold)
}

fn segment_overlaps_keepout(
    p1: (f64, f64),
    p2: (f64, f64),
    radius: f64,
    poly: &[(f64, f64)],
) -> bool {
    if point_in_or_on_polygon(p1, poly) || point_in_or_on_polygon(p2, poly) {
        return true;
    }
    let threshold = radius - KEEPOUT_CLEARANCE_TOLERANCE_MM;
    polygon_edges(poly).any(|(a, b)| segment_segment_distance(p1, p2, a, b) < threshold)
}

fn arc_overlaps_keepout(arc: &SesArc, copper_radius: f64, poly: &[(f64, f64)]) -> bool {
    let start = (arc.start_x_mm, arc.start_y_mm);
    let mid = (arc.mid_x_mm, arc.mid_y_mm);
    let end = (arc.end_x_mm, arc.end_y_mm);
    if point_in_or_on_polygon(start, poly)
        || point_in_or_on_polygon(mid, poly)
        || point_in_or_on_polygon(end, poly)
    {
        return true;
    }
    let threshold = copper_radius - KEEPOUT_CLEARANCE_TOLERANCE_MM;
    let Some((center, arc_radius)) = qarc_center_and_radius(start, mid, end) else {
        return polygon_edges(poly).any(|(a, b)| {
            segment_segment_distance(start, mid, a, b) < threshold
                || segment_segment_distance(mid, end, a, b) < threshold
        });
    };
    polygon_edges(poly)
        .any(|edge| arc_edge_distance(start, mid, end, center, arc_radius, edge) < threshold)
}

fn qarc_center_and_radius(
    a: (f64, f64),
    b: (f64, f64),
    c: (f64, f64),
) -> Option<((f64, f64), f64)> {
    let bx = b.0 - a.0;
    let by = b.1 - a.1;
    let cx = c.0 - a.0;
    let cy = c.1 - a.1;
    let denom = 2.0 * (bx * cy - by * cx);
    if denom.abs() <= 1e-18 {
        return None;
    }
    let b2 = bx * bx + by * by;
    let c2 = cx * cx + cy * cy;
    let ox = (cy * b2 - by * c2) / denom;
    let oy = (bx * c2 - cx * b2) / denom;
    let radius = ox.hypot(oy);
    radius.is_finite().then_some(((a.0 + ox, a.1 + oy), radius))
}

fn arc_edge_distance(
    start: (f64, f64),
    mid: (f64, f64),
    end: (f64, f64),
    center: (f64, f64),
    radius: f64,
    edge: ((f64, f64), (f64, f64)),
) -> f64 {
    let cross = |u: (f64, f64), v: (f64, f64)| u.0 * v.1 - u.1 * v.0;
    let unit = |v: (f64, f64)| -> Option<(f64, f64)> {
        let len = v.0.hypot(v.1);
        (len > 1e-12).then(|| (v.0 / len, v.1 / len))
    };
    let (Some(u_start), Some(u_mid), Some(u_end)) = (
        unit((start.0 - center.0, start.1 - center.1)),
        unit((mid.0 - center.0, mid.1 - center.1)),
        unit((end.0 - center.0, end.1 - center.1)),
    ) else {
        return f64::MAX;
    };
    let sweep = cross(u_start, u_mid).signum();
    let dir_on_arc = |v: (f64, f64)| -> bool {
        let Some(u) = unit(v) else { return false };
        sweep * cross(u_start, u) >= -1e-11 && sweep * cross(u, u_end) >= -1e-11
    };

    let c_rel = (edge.0.0 - center.0, edge.0.1 - center.1);
    let d_rel = (edge.1.0 - center.0, edge.1.1 - center.1);
    let v = (d_rel.0 - c_rel.0, d_rel.1 - c_rel.1);
    let a = v.0 * v.0 + v.1 * v.1;
    if a > 0.0 {
        let b = 2.0 * (c_rel.0 * v.0 + c_rel.1 * v.1);
        let c = c_rel.0 * c_rel.0 + c_rel.1 * c_rel.1 - radius * radius;
        let disc = b * b - 4.0 * a * c;
        if disc >= 0.0 {
            let sqrt_disc = disc.sqrt();
            for t in [(-b - sqrt_disc) / (2.0 * a), (-b + sqrt_disc) / (2.0 * a)] {
                if (-1e-11..=1.0 + 1e-11).contains(&t) {
                    let t = t.clamp(0.0, 1.0);
                    let p = (c_rel.0 + t * v.0, c_rel.1 + t * v.1);
                    if dir_on_arc(p) {
                        return 0.0;
                    }
                }
            }
        }
    }

    let mut min_dist = point_segment_distance(start, edge.0, edge.1)
        .min(point_segment_distance(end, edge.0, edge.1));
    if a > 0.0 {
        let t_perp = (-(c_rel.0 * v.0 + c_rel.1 * v.1) / a).clamp(0.0, 1.0);
        let p_perp = (c_rel.0 + t_perp * v.0, c_rel.1 + t_perp * v.1);
        if dir_on_arc(p_perp) {
            min_dist = min_dist.min((p_perp.0.hypot(p_perp.1) - radius).abs());
        }
    }
    for rel in [c_rel, d_rel] {
        if dir_on_arc(rel) {
            min_dist = min_dist.min((rel.0.hypot(rel.1) - radius).abs());
        }
    }
    min_dist
}

fn segment_segment_distance(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> f64 {
    let orient = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        (q.0 - p.0) * (r.1 - p.1) - (q.1 - p.1) * (r.0 - p.0)
    };
    let o1 = orient(a, b, c);
    let o2 = orient(a, b, d);
    let o3 = orient(c, d, a);
    let o4 = orient(c, d, b);
    if (o1 > 0.0) != (o2 > 0.0)
        && (o3 > 0.0) != (o4 > 0.0)
        && o1 != 0.0
        && o2 != 0.0
        && o3 != 0.0
        && o4 != 0.0
    {
        return 0.0;
    }
    point_segment_distance(a, c, d)
        .min(point_segment_distance(b, c, d))
        .min(point_segment_distance(c, a, b))
        .min(point_segment_distance(d, a, b))
}

#[cfg(test)]
mod tests;
