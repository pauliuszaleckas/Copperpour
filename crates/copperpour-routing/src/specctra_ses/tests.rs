use super::*;
use crate::specctra::export_dsn;
use copperpour_ipc::{IpcEffectiveRoutingRules, IpcRoutingRules};

fn rules() -> IpcEffectiveRoutingRules {
    ["GND", "VCC"]
        .into_iter()
        .map(|net| {
            (
                net.to_string(),
                IpcRoutingRules {
                    class_name: "Default".to_string(),
                    constituents: vec!["Default".to_string()],
                    track_width_mm: Some(0.25),
                    clearance_mm: Some(0.2),
                    via_diameter_mm: Some(0.6),
                    via_drill_mm: Some(0.3),
                },
            )
        })
        .collect()
}

fn sample_ses() -> &'static str {
    r#"(session board
  (base_design board)
  (placement
    (resolution um 10)
    (component copperpour_image_R1 (place R1 1000000 -500000 front 0))
    (component copperpour_image_R2 (place R2 1100000 -500000 front 0))
  )
  (was_is)
  (routes
    (resolution um 10)
    (parser (host_cad KiCad) (host_version 10.0.5))
    (library_out
      (padstack copperpour_via_0001
        (shape (circle F.Cu 6000 0 0))
        (shape (circle B.Cu 6000 0 0))
        (attach off)
      )
    )
    (network_out
      (net GND
        (wire (path F.Cu 2500 995000 -500000 1050000 -500000 1050000 -510000))
        (via copperpour_via_0001 1050000 -510000 (net GND) (type protect))
      )
    )
  )
)"#
}

fn fixture() -> (tempfile::TempDir, std::path::PathBuf, String, String) {
    let source =
        include_str!("../../../copperpour-core/tests/fixtures/specctra_two_resistors.kicad_pcb")
            .to_string();
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("board.kicad_pcb");
    std::fs::write(&board, &source).unwrap();
    let export = export_dsn(&board, &source, &rules()).unwrap();
    (dir, board, source, export.manifest)
}

/// `fixture`, exported with the nets in `except` left out of routing
/// (#1654).
fn unrouted_fixture(except: &[&str]) -> (tempfile::TempDir, std::path::PathBuf, String, String) {
    let (dir, board, source, _) = fixture();
    let mut snapshot = crate::specctra::prepare_export(&board, &source, &rules()).unwrap();
    let except = except.iter().map(|net| net.to_string()).collect();
    snapshot.select_routed_nets(None, Some(&except)).unwrap();
    let manifest = snapshot.export_rust().unwrap().manifest;
    (dir, board, source, manifest)
}

/// Removes each padstack's `size_nm` and `drill_nm`, which schemas before 13 lack.
fn without_nanometre_sizes(manifest: &mut serde_json::Value) {
    for padstack in manifest["padstacks"].as_array_mut().unwrap() {
        let padstack = padstack.as_object_mut().unwrap();
        padstack.remove("size_nm");
        padstack.remove("drill_nm");
    }
}

/// A schema 12 manifest imports by its whole-micrometre sizes and may not have the
/// nanometre ones, which must be a possible via's (#1935).
#[test]
fn the_manifest_nanometre_via_sizes_are_checked() {
    let (_dir, board, source, manifest) = fixture();
    let manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    let plan = |edit: &dyn Fn(&mut serde_json::Value)| {
        let mut manifest = manifest.clone();
        edit(&mut manifest);
        parse_import_plan(&board, &source, &manifest.to_string(), sample_ses())
    };
    let set = |field: &'static str, value: i64| {
        move |manifest: &mut serde_json::Value| {
            let padstacks = manifest["padstacks"].as_array_mut().unwrap();
            let via = padstacks.iter_mut().find(|p| p["purpose"] == "via");
            via.unwrap()[field] = value.into();
        }
    };
    let expected = plan(&|_| {}).unwrap().vias;
    assert!(!expected.is_empty());
    let mut old = manifest.clone();
    old["schema_version"] = 12.into();
    without_nanometre_sizes(&mut old);
    let old = old.to_string();
    let plan_old = |session: &str| parse_import_plan(&board, &source, &old, session);
    assert_eq!(plan_old(sample_ses()).unwrap().vias, expected);
    let session = sample_ses().replace("Cu 6000 0 0", "Cu 6010 0 0");
    let error = plan_old(&session).unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "SES via padstack 'copperpour_via_0001' geometry differs from the manifest"
    );

    for field in ["size_nm", "drill_nm"] {
        let error = plan(&|m| {
            let value = if field == "size_nm" { 600_000 } else { 300_000 };
            m["schema_version"] = 12.into();
            without_nanometre_sizes(m);
            set(field, value)(m);
        })
        .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "manifest records size_nm or drill_nm of padstack 'copperpour_via_0001' under \
                 schema 12, before 13",
            "{field}"
        );
    }
    for (field, value) in [
        ("size_nm", 0),
        ("size_nm", -600_000),
        ("drill_nm", 0),
        ("drill_nm", -300_000),
        ("drill_nm", 600_000),
    ] {
        let error = plan(&set(field, value)).unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!("manifest padstack 'copperpour_via_0001' has an invalid {field} {value}")
        );
        assert_eq!(
            error.downcast_ref::<SesImportRefusal>().map(|r| r.input),
            Some(SesImportInput::Manifest)
        );
    }
}

/// The diameters Freerouting 2.6.0 wrote at resolution 10 for KiCad 10.0.9's DSNs of
/// these vias. KiCad prints 1000.496 um as 1000.5.
#[test]
fn a_session_via_diameter_is_twice_the_rounded_radius() {
    for (size_nm, written) in [
        (600_400, 6004.0),
        (700_100, 7002.0),
        (700_300, 7004.0),
        (800_100, 8002.0),
        (800_300, 8004.0),
        (800_400, 8004.0),
        (800_430, 8004.0),
        (800_470, 8004.0),
        (800_500, 8006.0),
        (800_700, 8008.0),
        (800_900, 8010.0),
        (1_000_456, 10004.0),
        (1_000_496, 10006.0),
        (1_000_512, 10006.0),
        (1_100_300, 11004.0),
        (1_200_350, 12004.0),
    ] {
        assert!(is_session_diameter(written, size_nm, 10.0), "{size_nm}");
        for off in [-2.0, -1.0, 1.0] {
            // 1000.496 um with every digit, as KiCad 11 prints it, is written as 10004.
            if (size_nm, off) != (1_000_496, -2.0) {
                let steps = written + off;
                assert!(
                    !is_session_diameter(steps, size_nm, 10.0),
                    "{size_nm} {steps}"
                );
            }
        }
    }
    assert!(is_session_diameter(10004.0, 1_000_496, 10.0));
}

/// A session that routes only nets the export routed plans; one that
/// gives copper to a net the export left out is refused, plan and apply
/// alike, as both read it here (#1654). An entry for that net with no
/// wire or via adds nothing and plans.
#[test]
fn a_session_routing_a_net_left_out_of_routing_is_refused() {
    let (_dir, board, source, manifest) = unrouted_fixture(&["VCC"]);
    let plan = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap();
    assert_eq!(plan.tracks.len(), 2);
    assert_eq!(plan.vias.len(), 1);

    let (_dir, board, source, manifest) = unrouted_fixture(&["GND"]);
    let error = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap_err();
    assert!(
        format!("{error:#}").contains("SES routes net 'GND', which the export left out of routing"),
        "{error:#}"
    );
    assert_eq!(
        error
            .downcast_ref::<SesImportRefusal>()
            .map(|refusal| refusal.input),
        Some(SesImportInput::Session),
        "{error:#}"
    );

    // A GND entry with a via alone, or a wire alone, is refused too.
    let (_dir, board, source, manifest) = unrouted_fixture(&["GND"]);
    for (label, gnd) in [
        (
            "via",
            "      (net GND\n        \
                 (via copperpour_via_0001 1050000 -510000 (net GND) (type protect))\n      )\n",
        ),
        (
            "wire",
            "      (net GND\n        \
                 (wire (path F.Cu 2500 1095000 -500000 1050000 -500000))\n      )\n",
        ),
    ] {
        let ses = sample_ses()
            .replace("GND", "VCC")
            .replace("    (network_out\n", &format!("    (network_out\n{gnd}"));
        let error = parse_import_plan(&board, &source, &manifest, &ses).unwrap_err();
        assert!(
            format!("{error:#}")
                .contains("SES routes net 'GND', which the export left out of routing"),
            "{label}: {error:#}"
        );
    }

    let vcc_and_empty_gnd = sample_ses()
        .replace("GND", "VCC")
        .replace("    (network_out\n", "    (network_out\n      (net GND)\n");
    assert_ne!(vcc_and_empty_gnd, sample_ses().replace("GND", "VCC"));
    let plan = parse_import_plan(&board, &source, &manifest, &vcc_and_empty_gnd).unwrap();
    assert!(plan.tracks.iter().all(|track| track.net_name == "VCC"));
    assert_eq!(plan.tracks.len(), 2);
}

/// Before schema 11 every net was routed, so a schema 10 manifest with no
/// unrouted list still imports. A list in a manifest older than schema 11
/// (even an empty one) is refused, as is one that names a net the
/// manifest lacks, repeats one, leaves no net to route, or is not exactly
/// the nets the manifest puts in unrouted classes: a list taken away,
/// emptied or swapped would let the session route a left-out net (#1654).
#[test]
fn the_manifest_unrouted_net_list_is_checked() {
    let (_dir, board, source, manifest) = fixture();
    let schema_10 = {
        let mut value: serde_json::Value = serde_json::from_str(&manifest).unwrap();
        assert!(value.get("unrouted_nets").is_none());
        value["schema_version"] = 10.into();
        without_nanometre_sizes(&mut value);
        value.to_string()
    };
    assert_eq!(
        parse_import_plan(&board, &source, &schema_10, sample_ses())
            .unwrap()
            .tracks
            .len(),
        2
    );
    let mut schema_10_listing: serde_json::Value = serde_json::from_str(&schema_10).unwrap();
    schema_10_listing["unrouted_nets"] = serde_json::json!([]);
    let error = parse_import_plan(
        &board,
        &source,
        &schema_10_listing.to_string(),
        sample_ses(),
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("manifest unrouted-net list is invalid"),
        "{error:#}"
    );

    let (_dir, board, source, manifest) = unrouted_fixture(&["VCC"]);
    let parsed: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(parsed["unrouted_nets"], serde_json::json!(["VCC"]));
    for (label, edit) in [
        ("older", serde_json::json!({ "schema_version": 10 })),
        ("unknown", serde_json::json!({ "unrouted_nets": ["NOPE"] })),
        (
            "repeated",
            serde_json::json!({ "unrouted_nets": ["VCC", "VCC"] }),
        ),
        (
            "every net",
            serde_json::json!({ "unrouted_nets": ["GND", "VCC"] }),
        ),
        ("taken away", serde_json::json!({ "unrouted_nets": null })),
        ("emptied", serde_json::json!({ "unrouted_nets": [] })),
        ("swapped", serde_json::json!({ "unrouted_nets": ["GND"] })),
    ] {
        let mut edited = parsed.clone();
        for (key, value) in edit.as_object().unwrap() {
            if value.is_null() {
                edited.as_object_mut().unwrap().remove(key);
            } else {
                edited[key] = value.clone();
            }
        }
        let error =
            parse_import_plan(&board, &source, &edited.to_string(), sample_ses()).unwrap_err();
        assert!(
            format!("{error:#}").contains("manifest unrouted-net list is invalid"),
            "{label}: {error:#}"
        );
    }
}

/// A native export's manifest has KiCad's net class names, and one that
/// only starts like an unrouted class leaves no net out (#1939).
#[test]
fn a_net_class_with_the_unrouted_prefix_imports() {
    let (_dir, board, source, manifest) = fixture();
    let named = manifest.replace("copperpour_class_0001", "copperpour_unrouted_signals");
    assert_ne!(named, manifest);
    let plan = parse_import_plan(&board, &source, &named, sample_ses()).unwrap();
    assert_eq!(plan.tracks.len(), 2);
}

/// A pad-only rules file, as `export_specctra_dsn` accepts it.
const PAD_ONLY_RULES: &str = "(version 1)\n(rule \"silk\" (condition \"A.Type == 'Pad'\") \
                                  (constraint silk_clearance (min 0.15mm)))\n";

/// `fixture` with `PAD_ONLY_RULES` beside the board and the manifest
/// recording them as the export does.
fn pad_only_rules_fixture() -> (tempfile::TempDir, std::path::PathBuf, String, String) {
    let (dir, board, source, manifest) = fixture();
    std::fs::write(board.with_extension("kicad_dru"), PAD_ONLY_RULES).unwrap();
    let mut manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    manifest["router_invariant_rules"] = serde_json::json!({
        "rules_sha256": sha256_hex(PAD_ONLY_RULES.as_bytes()),
        "rules": ["silk"],
    });
    (dir, board, source, manifest.to_string())
}

/// A manifest that records pad-only custom rules plans while the
/// project's rules file is the one the export hashed.
#[test]
fn recorded_pad_only_rules_plan_while_the_rules_file_is_unchanged() {
    let (_dir, board, source, manifest) = pad_only_rules_fixture();
    let plan = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap();
    assert_eq!(plan.tracks.len(), 2);
}

/// Once the rules file changes, even by a byte, or is gone, the import
/// refuses and names the rules the export accepted.
#[test]
fn recorded_pad_only_rules_refuse_a_changed_or_missing_rules_file() {
    let (_dir, board, source, manifest) = pad_only_rules_fixture();
    let rules_path = board.with_extension("kicad_dru");
    let expected = "changed or is gone since the export, which accepted only rules [silk]";
    std::fs::write(&rules_path, format!("{PAD_ONLY_RULES}\n")).unwrap();
    let error = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap_err();
    assert!(format!("{error:#}").contains(expected), "{error:#}");
    assert!(
        format!("{error:#}").contains(CUSTOM_RULES_NOT_CARRIED),
        "{error:#}"
    );
    std::fs::remove_file(&rules_path).unwrap();
    let error = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap_err();
    assert!(format!("{error:#}").contains(expected), "{error:#}");
}

/// Schemas before 7 never recorded custom rules: a manifest that claims
/// them under an older schema is refused, even with the file unchanged.
#[test]
fn recorded_pad_only_rules_need_schema_7() {
    let (_dir, board, source, manifest) = pad_only_rules_fixture();
    let mut manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    manifest["schema_version"] = 6.into();
    let error =
        parse_import_plan(&board, &source, &manifest.to_string(), sample_ses()).unwrap_err();
    assert!(
        format!("{error:#}").contains("records custom rules under schema 6, before 7"),
        "{error:#}"
    );
}

/// A rules file a route can break, which `export_specctra_dsn` records
/// for `route_specctra_dsn` to hand to Freerouting.
const ROUTER_RULES: &str = "(version 1)\n(rule \"wide\" (constraint clearance (min 0.3mm)))\n";

/// `fixture` with `ROUTER_RULES` beside the board and the manifest
/// recording them as the export does.
fn router_rules_fixture() -> (tempfile::TempDir, std::path::PathBuf, String, String) {
    let (dir, board, source, manifest) = fixture();
    std::fs::write(board.with_extension("kicad_dru"), ROUTER_RULES).unwrap();
    let mut manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    manifest["custom_rules_for_router"] = serde_json::json!({
        "rules_sha256": sha256_hex(ROUTER_RULES.as_bytes()),
        "rules": ["wide"],
    });
    (dir, board, source, manifest.to_string())
}

/// Rules recorded for the router plan while the project's rules file is
/// the one the export hashed; once it changes, even by a byte, or is
/// gone, the import refuses and names them.
#[test]
fn recorded_router_rules_refuse_a_changed_or_missing_rules_file() {
    let (_dir, board, source, manifest) = router_rules_fixture();
    let plan = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap();
    assert_eq!(plan.tracks.len(), 2);
    let rules_path = board.with_extension("kicad_dru");
    let expected =
        "changed or is gone since the export, which bound its rules [wide] for the router";
    std::fs::write(&rules_path, format!("{ROUTER_RULES}\n")).unwrap();
    let error = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap_err();
    assert!(format!("{error:#}").contains(expected), "{error:#}");
    std::fs::remove_file(&rules_path).unwrap();
    let error = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap_err();
    assert!(format!("{error:#}").contains(expected), "{error:#}");
}

/// Schemas before 10 never recorded rules for the router: a manifest that
/// claims them under an older schema is refused, even with the file
/// unchanged.
#[test]
fn recorded_router_rules_need_schema_10() {
    let (_dir, board, source, manifest) = router_rules_fixture();
    let mut manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    manifest["schema_version"] = 9.into();
    let error =
        parse_import_plan(&board, &source, &manifest.to_string(), sample_ses()).unwrap_err();
    assert!(
        format!("{error:#}")
            .contains("records custom rules for the router under schema 9, before 10"),
        "{error:#}"
    );
}

/// KiCad's stock JST SH `1MP` connector, whose two `MP` pads are on GND
/// (#338).
const DUPLICATE_MP: &str =
    include_str!("../../../copperpour-core/tests/fixtures/specctra_duplicate_mp.kicad_pcb");

fn duplicate_fixture() -> (tempfile::TempDir, std::path::PathBuf, serde_json::Value) {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("board.kicad_pcb");
    std::fs::write(&board, DUPLICATE_MP).unwrap();
    let export = export_dsn(&board, DUPLICATE_MP, &rules()).unwrap();
    (dir, board, serde_json::from_str(&export.manifest).unwrap())
}

fn check(board: &std::path::Path, manifest: &serde_json::Value) -> String {
    let manifest: Manifest = serde_json::from_value(manifest.clone()).unwrap();
    match validate_manifest(board, DUPLICATE_MP, &manifest) {
        Ok(()) => "ok".to_string(),
        Err(error) => format!("{error:#}"),
    }
}

/// J1's manifest pin named `dsn_pin`.
fn j1_pin<'a>(manifest: &'a mut serde_json::Value, dsn_pin: &str) -> &'a mut serde_json::Value {
    manifest["components"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|component| component["reference"] == "J1")
        .unwrap()["pads"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|pin| pin["dsn_pin"] == dsn_pin)
        .unwrap()
}

/// The KiCad-saved hole board: the two resistors plus a stock MX switch
/// on the front (SW1, 90 degrees), one on the back (SW2, 30 degrees) and
/// a back-side M3 mounting hole (H1, no pad). Board and project are
/// written where the manifest names them; returns the export's manifest.
fn holes_fixture() -> (tempfile::TempDir, std::path::PathBuf, String, String) {
    let source = include_str!("../../../copperpour-core/tests/fixtures/specctra_holes.kicad_pcb")
        .to_string();
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("board.kicad_pcb");
    std::fs::write(&board, &source).unwrap();
    std::fs::write(
        board.with_extension("kicad_pro"),
        include_str!("../../../copperpour-core/tests/fixtures/specctra_holes.kicad_pro"),
    )
    .unwrap();
    let export = export_dsn(&board, &source, &rules()).unwrap();
    (dir, board, source, export.manifest)
}

/// `sample_ses` with the hole board's components placed as exported.
fn holes_ses() -> String {
    let r2 = "    (component copperpour_image_R2 (place R2 1100000 -500000 front 0))\n";
    let ses = sample_ses().replacen(
        r2,
        &format!(
            "{r2}    (component copperpour_image_SW1 (place SW1 910000 -600000 front 90))\n    \
                 (component copperpour_image_SW2 (place SW2 1190000 -600000 back 330))\n    \
                 (component copperpour_image_H1 (place H1 1220000 -380000 back 0))\n"
        ),
        1,
    );
    assert!(ses != sample_ses(), "R2's placement not found");
    ses
}

/// The manifest entry of one component, for editing.
fn component_mut<'a>(
    manifest: &'a mut serde_json::Value,
    reference: &str,
) -> &'a mut serde_json::Value {
    manifest["components"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|component| component["reference"] == reference)
        .unwrap()
}

/// A session for a board with non-plated holes, including a footprint
/// of holes alone, plans as before: the holes are keep-outs, not pins.
#[test]
fn a_session_for_a_board_with_non_plated_holes_is_accepted() {
    let (_dir, board, source, manifest) = holes_fixture();
    let mut parsed: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(
        component_mut(&mut parsed, "H1")["pads"],
        serde_json::json!([])
    );
    assert_eq!(
        component_mut(&mut parsed, "H1")["holes"][0]["drill_um"],
        3200
    );
    assert_eq!(
        component_mut(&mut parsed, "SW2")["holes"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let plan = parse_import_plan(&board, &source, &manifest, &holes_ses()).unwrap();
    assert_eq!(plan.tracks.len(), 2);
    assert_eq!(plan.vias.len(), 1);
}

/// A labelled edit of a manifest and the refusal it should cause.
type ManifestCase = (&'static str, fn(&mut serde_json::Value), &'static str);

/// The board must still have each recorded hole, where and as large as
/// it was exported; a manifest that records holes needs schema 6, a pad's drill or a
/// padstack's offset needs schema 9, and a hole needs a UUID of its own.
#[test]
fn a_manifest_whose_holes_differ_from_the_live_board_is_refused() {
    let (_dir, board, source, manifest) = holes_fixture();
    let manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    let check = |edited: &serde_json::Value| {
        let edited: Manifest = serde_json::from_value(edited.clone()).unwrap();
        match validate_manifest(&board, &source, &edited) {
            Ok(()) => "ok".to_string(),
            Err(error) => format!("{error:#}"),
        }
    };
    assert_eq!(check(&manifest), "ok");
    let mismatch = "routing manifest non-plated holes of SW2 do not match the live board";
    let invalid = "manifest contains an invalid non-plated hole for SW2";
    let cases: [ManifestCase; 8] = [
        (
            "padstack offset under schema 8",
            |m| {
                m["schema_version"] = 8.into();
                m["padstacks"][0]["offset_x_nm"] = 100_000.into();
            },
            "manifest records padstack offsets under schema 8, before 9",
        ),
        (
            "pad drill under schema 8",
            |m| m["schema_version"] = 8.into(),
            "manifest records pad drills under schema 8, before 9",
        ),
        (
            "drill",
            |m| component_mut(m, "SW2")["holes"][0]["drill_um"] = 1600.into(),
            mismatch,
        ),
        (
            "moved",
            |m| {
                let hole = &mut component_mut(m, "SW2")["holes"][0];
                let y = hole["y_nm"].as_i64().unwrap();
                hole["y_nm"] = (-y).into();
            },
            mismatch,
        ),
        (
            "dropped",
            |m| component_mut(m, "SW2")["holes"] = serde_json::json!([]),
            mismatch,
        ),
        (
            "hole-only footprint's hole dropped",
            |m| component_mut(m, "H1")["holes"] = serde_json::json!([]),
            "routing manifest non-plated holes of H1 do not match the live board",
        ),
        (
            "schema 5",
            |m| m["schema_version"] = 5.into(),
            "invalid non-plated hole",
        ),
        (
            "pad uuid",
            |m| {
                let component = component_mut(m, "SW2");
                let uuid = component["pads"][0]["pad_uuid"].clone();
                component["holes"][0]["pad_uuid"] = uuid;
            },
            invalid,
        ),
    ];
    for (label, edit, expected) in cases {
        let mut edited = manifest.clone();
        edit(&mut edited);
        assert!(
            check(&edited).contains(expected),
            "{label}: {}",
            check(&edited)
        );
    }
}

/// The slotted holes board (see its README): unnumbered round and oval holes in
/// two footprints, one on the bottom.
const SLOTTED_HOLES: &str =
    include_str!("../../../copperpour-core/tests/fixtures/specctra_slotted_holes.kicad_pcb");

/// A slot's length is recorded and checked as the hole's drill is: the live board
/// must have each slot as long as it was exported, a round hole must stay round,
/// a slot needs schema 9, and a hole's UUID must name the same hole.
#[test]
fn a_manifest_whose_slots_differ_from_the_live_board_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("board.kicad_pcb");
    std::fs::write(&board, SLOTTED_HOLES).unwrap();
    let export = export_dsn(&board, SLOTTED_HOLES, &rules()).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&export.manifest).unwrap();
    let check = |edited: &serde_json::Value| {
        let edited: Manifest = serde_json::from_value(edited.clone()).unwrap();
        match validate_manifest(&board, SLOTTED_HOLES, &edited) {
            Ok(()) => "ok".to_string(),
            Err(error) => format!("{error:#}"),
        }
    };
    assert_eq!(check(&manifest), "ok");
    let mismatch = "routing manifest non-plated holes of H1 do not match the live board";
    let cases: [ManifestCase; 7] = [
        (
            "slot under schema 8",
            |m| m["schema_version"] = 8.into(),
            "manifest records slots under schema 8, before 9",
        ),
        (
            "slot direction under schema 8",
            |m| {
                m["schema_version"] = 8.into();
                for reference in ["H1", "H2"] {
                    for hole in component_mut(m, reference)["holes"].as_array_mut().unwrap() {
                        hole.as_object_mut().unwrap().remove("drill_length_um");
                    }
                }
            },
            "manifest records slots under schema 8, before 9",
        ),
        (
            "slot length",
            |m| {
                let hole = component_mut(m, "H1")["holes"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|hole| hole.get("drill_length_um").is_some())
                    .unwrap();
                hole["drill_length_um"] = 2100.into();
            },
            mismatch,
        ),
        (
            "slot recorded as round",
            |m| {
                let hole = component_mut(m, "H1")["holes"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|hole| hole.get("drill_length_um").is_some())
                    .unwrap();
                hole.as_object_mut().unwrap().remove("drill_length_um");
            },
            mismatch,
        ),
        (
            "slot turned a quarter turn",
            |m| {
                let hole = component_mut(m, "H1")["holes"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|hole| hole.get("drill_length_um").is_some())
                    .unwrap();
                let turned = (hole["drill_direction_degrees"].as_f64().unwrap() + 90.0) % 180.0;
                hole["drill_direction_degrees"] = turned.into();
            },
            mismatch,
        ),
        (
            "round recorded as a slot",
            |m| {
                let hole = component_mut(m, "H1")["holes"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|hole| hole.get("drill_length_um").is_none())
                    .unwrap();
                hole["drill_length_um"] = 1500.into();
            },
            mismatch,
        ),
        (
            "uuids swapped",
            |m| {
                let holes = component_mut(m, "H1")["holes"].as_array_mut().unwrap();
                let first = holes[0]["pad_uuid"].clone();
                holes[0]["pad_uuid"] = holes[1]["pad_uuid"].clone();
                holes[1]["pad_uuid"] = first;
            },
            mismatch,
        ),
    ];
    for (label, edit, expected) in cases {
        let mut edited = manifest.clone();
        edit(&mut edited);
        assert!(
            check(&edited).contains(expected),
            "{label}: {}",
            check(&edited)
        );
    }
}

/// A manifest written before schema 9 has its pad's drill on the padstack and none on
/// its pins, and still imports: the import reads no pad's drill.
#[test]
fn a_manifest_of_schema_8_without_pin_drills_still_validates() {
    let (_dir, board, source, manifest) = holes_fixture();
    let mut manifest: serde_json::Value = serde_json::from_str(&manifest).unwrap();
    manifest["schema_version"] = 8.into();
    without_nanometre_sizes(&mut manifest);
    for component in manifest["components"].as_array_mut().unwrap() {
        for pin in component["pads"].as_array_mut().unwrap() {
            pin.as_object_mut().unwrap().remove("drill_um");
        }
    }
    for padstack in manifest["padstacks"].as_array_mut().unwrap() {
        if padstack["purpose"] == "pad" {
            padstack["drill_um"] = 600.into();
        }
    }
    let edited: Manifest = serde_json::from_value(manifest).unwrap();
    validate_manifest(&board, &source, &edited).unwrap();
}

/// Every manifest pin must be the live board's pad with that UUID,
/// number and net, under the name the export gives it. A swapped, stale,
/// missing or invented mapping is refused before anything is planned.
/// KiCad's stock TO-252-2 on the front and TO-263-2 on the bottom, each
/// with four unnumbered paste-aperture pads (#458).
const PASTE_PADS: &str =
    include_str!("../../../copperpour-core/tests/fixtures/specctra_paste_pads.kicad_pcb");

fn paste_fixture() -> (tempfile::TempDir, std::path::PathBuf, serde_json::Value) {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("board.kicad_pcb");
    std::fs::write(&board, PASTE_PADS).unwrap();
    let export = export_dsn(&board, PASTE_PADS, &rules()).unwrap();
    (dir, board, serde_json::from_str(&export.manifest).unwrap())
}
fn check_paste(board: &std::path::Path, manifest: &serde_json::Value) -> String {
    let manifest: Manifest = serde_json::from_value(manifest.clone()).unwrap();
    match validate_manifest(board, PASTE_PADS, &manifest) {
        Ok(()) => "ok".to_string(),
        Err(error) => format!("{error:#}"),
    }
}
fn u1_pads(manifest: &mut serde_json::Value) -> &mut Vec<serde_json::Value> {
    manifest["components"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|component| component["reference"] == "U1")
        .unwrap()["non_copper_pads"]
        .as_array_mut()
        .unwrap()
}

/// The pads on no copper layer the manifest records are the live
/// board's: one missing, one too many, another UUID or other layers
/// refuse the import (#458).
#[test]
fn manifest_pads_on_no_copper_layer_must_be_the_live_boards() {
    let (_dir, board, manifest) = paste_fixture();
    assert_eq!(check_paste(&board, &manifest), "ok");
    let mismatch = "routing manifest pads on no copper layer of U1 do not match the live board";

    let mut missing = manifest.clone();
    u1_pads(&mut missing).pop();
    assert_eq!(check_paste(&board, &missing), mismatch);

    let mut stale = manifest.clone();
    u1_pads(&mut stale)[0]["pad_uuid"] = "00000000-0000-4000-8000-000000000000".into();
    assert_eq!(check_paste(&board, &stale), mismatch);

    let mut moved = manifest.clone();
    u1_pads(&mut moved)[0]["layers"] = serde_json::json!(["F.Mask"]);
    assert_eq!(check_paste(&board, &moved), mismatch);

    let mut renumbered = manifest.clone();
    u1_pads(&mut renumbered)[0]["pad_number"] = "25".into();
    assert_eq!(check_paste(&board, &renumbered), mismatch);
}

/// A recorded pad on no copper layer must have its own UUID and only
/// technical layers, and only a schema 4 manifest records one (#458).
#[test]
fn manifest_pads_on_no_copper_layer_are_validated() {
    let (_dir, board, manifest) = paste_fixture();
    let invalid = "manifest contains an invalid pad on no copper layer for U1";

    let mut copper = manifest.clone();
    u1_pads(&mut copper)[0]["layers"] = serde_json::json!(["F.Cu", "F.Paste"]);
    assert_eq!(check_paste(&board, &copper), invalid);

    let mut no_layers = manifest.clone();
    u1_pads(&mut no_layers)[0]["layers"] = serde_json::json!([]);
    assert_eq!(check_paste(&board, &no_layers), invalid);

    let mut repeated = manifest.clone();
    let uuid = u1_pads(&mut repeated)[0]["pad_uuid"].clone();
    u1_pads(&mut repeated)[1]["pad_uuid"] = uuid;
    assert_eq!(check_paste(&board, &repeated), invalid);

    let mut schema_3 = manifest.clone();
    schema_3["schema_version"] = 3.into();
    assert_eq!(check_paste(&board, &schema_3), invalid);
}

#[test]
fn manifest_pins_must_be_the_live_boards_pads() {
    let (_dir, board, manifest) = duplicate_fixture();
    assert_eq!(check(&board, &manifest), "ok");
    let mismatch = "routing manifest pins of J1 do not match its pads on the live board";

    let mut swapped = manifest.clone();
    let first = j1_pin(&mut swapped, "J1-MP")["pad_uuid"].clone();
    let second = j1_pin(&mut swapped, "J1-MP@1")["pad_uuid"].clone();
    j1_pin(&mut swapped, "J1-MP")["pad_uuid"] = second;
    j1_pin(&mut swapped, "J1-MP@1")["pad_uuid"] = first;
    assert_eq!(check(&board, &swapped), mismatch);

    let mut stale = manifest.clone();
    j1_pin(&mut stale, "J1-MP@1")["pad_uuid"] = "00000000-0000-4000-8000-000000000000".into();
    assert_eq!(check(&board, &stale), mismatch);

    let mut renet = manifest.clone();
    j1_pin(&mut renet, "J1-MP@1")["net"] = "VCC".into();
    assert_eq!(check(&board, &renet), mismatch);

    let mut missing = manifest.clone();
    for component in missing["components"].as_array_mut().unwrap() {
        if component["reference"] == "J1" {
            component["pads"]
                .as_array_mut()
                .unwrap()
                .retain(|pin| pin["dsn_pin"] != "J1-MP@1");
        }
    }
    assert_eq!(check(&board, &missing), mismatch);
}

/// The pin records themselves: a schema 2 pin needs its UUID, names are
/// `<number>` or `<number>@<k>`, and neither a name nor a UUID repeats.
/// Schema 1, written before repeated numbers were exported, can't name one.
#[test]
fn malformed_pin_records_are_refused() {
    let (_dir, board, manifest) = duplicate_fixture();
    let invalid = "manifest contains invalid pin mapping for J1";
    type Edit = fn(&mut serde_json::Value);
    let cases: [(&str, Edit); 5] = [
        ("no uuid", |m| {
            j1_pin(m, "J1-MP@1")
                .as_object_mut()
                .unwrap()
                .remove("pad_uuid");
        }),
        ("padded suffix", |m| {
            j1_pin(m, "J1-MP@1")["dsn_pin"] = "J1-MP@01".into()
        }),
        ("empty suffix", |m| {
            j1_pin(m, "J1-MP@1")["dsn_pin"] = "J1-MP@".into()
        }),
        ("repeated name", |m| {
            j1_pin(m, "J1-MP@1")["dsn_pin"] = "J1-MP".into()
        }),
        ("repeated uuid", |m| {
            let uuid = j1_pin(m, "J1-MP")["pad_uuid"].clone();
            j1_pin(m, "J1-MP@1")["pad_uuid"] = uuid;
        }),
    ];
    for (label, edit) in cases {
        let mut edited = manifest.clone();
        edit(&mut edited);
        assert_eq!(check(&board, &edited), invalid, "{label}");
    }

    let mut schema_1 = manifest.clone();
    schema_1["schema_version"] = 1.into();
    for component in schema_1["components"].as_array_mut().unwrap() {
        for pin in component["pads"].as_array_mut().unwrap() {
            pin.as_object_mut().unwrap().remove("pad_uuid");
        }
    }
    assert_eq!(check(&board, &schema_1), invalid);
    let future_schema = crate::specctra::MANIFEST_SCHEMA_VERSION + 1;
    let mut unsupported_schema = manifest.clone();
    unsupported_schema["schema_version"] = future_schema.into();
    assert!(check(&board, &unsupported_schema).contains(&format!(
        "unsupported Specctra manifest schema {future_schema}"
    )));
}

#[test]
fn valid_session_lowers_to_kicad_coordinates() {
    let (_dir, board, source, manifest) = fixture();
    let plan = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap();
    assert_eq!(plan.tracks.len(), 2);
    assert_eq!(plan.vias.len(), 1);
    assert!(plan.arcs.is_empty());
    assert_eq!(plan.tracks[0].width_mm, 0.25);
    assert_eq!(plan.tracks[0].x1_mm, 99.5);
    assert_eq!(plan.tracks[0].y1_mm, 50.0);
    assert_eq!(plan.vias[0].x_mm, 105.0);
    assert_eq!(plan.vias[0].y_mm, 51.0);
    assert_eq!(plan.vias[0].drill_mm, 0.3);
}

#[test]
fn native_mcp_job_alias_is_accepted_as_the_transport_design_name() {
    let (_dir, board, source, manifest) = fixture();
    let ses = sample_ses()
        .replacen("(session board", "(session J-ABC123", 1)
        .replacen("(base_design board)", "(base_design J-ABC123)", 1);
    let plan = parse_import_plan(&board, &source, &manifest, &ses).unwrap();
    assert_eq!(plan.session_id, "J-ABC123");
}

#[test]
fn unrelated_base_design_is_still_refused() {
    let (_dir, board, source, manifest) = fixture();
    let ses = sample_ses().replacen("(base_design board)", "(base_design other)", 1);
    let error = parse_import_plan(&board, &source, &manifest, &ses).unwrap_err();
    assert!(error.to_string().contains("matches neither"), "{error:#}");
}

#[test]
fn native_mcp_via_inherits_its_validated_enclosing_net() {
    let (_dir, board, source, manifest) = fixture();
    let ses = sample_ses().replace(" (net GND) (type protect)", "");
    let plan = parse_import_plan(&board, &source, &manifest, &ses).unwrap();
    assert_eq!(plan.vias.len(), 1);
    assert_eq!(plan.vias[0].net_name, "GND");
}

#[test]
fn redundant_via_net_must_match_its_enclosing_net() {
    let (_dir, board, source, manifest) = fixture();
    let ses = sample_ses().replace("(net GND) (type protect)", "(net VCC) (type protect)");
    let error = parse_import_plan(&board, &source, &manifest, &ses).unwrap_err();
    assert!(error.to_string().contains("enclosing net"), "{error:#}");
}

/// Freerouting, not KiCad, writes this mark, after a held wire's path
/// (`SesWriter.java:406-418` at v2.6.0); here it is added by hand to
/// `sample_ses`. Freerouting's own session is tested beside the native
/// export (`native_profile_protected_wiring_session_imports`).
#[test]
fn protected_wire_imports_as_ordinary_copper() {
    let (_dir, board, source, manifest) = fixture();
    let ses = sample_ses().replace("1050000 -510000))", "1050000 -510000) (type protect))");
    assert_ne!(ses, sample_ses());
    let marked = parse_import_plan(&board, &source, &manifest, &ses).unwrap();
    let unmarked = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap();
    assert_eq!(marked.tracks.len(), 2);
    assert_eq!(marked, unmarked);
}

/// Freerouting 2.6.0 can repeat a point within a wire, and writes a trace of no length as
/// a path with two equal points (`SesTracePath.java` at v2.6.0). Neither is copper of
/// its own, so the rest imports as without it, and it is named (#2115).
#[test]
fn segments_of_no_length_are_dropped_and_the_rest_imports() {
    let (_dir, board, source, manifest) = fixture();
    let clean = parse_import_plan(&board, &source, &manifest, sample_ses()).unwrap();
    assert!(clean.dropped_tracks.is_empty());
    let wire = "(wire (path F.Cu 2500 995000 -500000 1050000 -500000 1050000 -510000))";
    for (repeated, dropped) in [
        (
            "(wire (path F.Cu 2500 995000 -500000 1050000 -500000 1050000 -500000 1050000 -510000 1050000 -510000))",
            2,
        ),
        (
            &format!("{wire} (wire (path B.Cu 2500 1050000 -510000 1050000 -510000))"),
            1,
        ),
        // The next point 0.02 um on: the DSN writes both as 105000.
        (
            "(wire (path F.Cu 2500 995000 -500000 1050000 -500000 1050000.2 -500000 1050000 -500000 1050000 -510000))",
            2,
        ),
    ] {
        let ses = sample_ses().replacen(wire, repeated, 1);
        assert_ne!(ses, sample_ses());
        let mut plan = parse_import_plan(&board, &source, &manifest, &ses).unwrap();
        assert_eq!(plan.dropped_tracks.len(), dropped, "{repeated}");
        plan.dropped_tracks.clear();
        assert_eq!(plan, clean, "{repeated}");
    }
}

/// Freerouting writes no type but `protect`, and leaves an item it holds
/// as `fix` out of the session (`SesWriter.java:325-326` at v2.6.0), so
/// these are inline; anything but a lone `protect` is refused, on a wire
/// as on a via.
#[test]
fn type_other_than_protect_is_refused() {
    let (_dir, board, source, manifest) = fixture();
    for (from, to, refusal) in [
        (
            "1050000 -510000))",
            "1050000 -510000) (type fix))",
            "SES wire for net 'GND' has unsupported type 'fix'",
        ),
        (
            "1050000 -510000))",
            "1050000 -510000) (type protect fix))",
            "unexpected SES value inside 'type'",
        ),
        (
            "(type protect)",
            "(type fix)",
            "SES via for net 'GND' has unsupported type 'fix'",
        ),
    ] {
        let ses = sample_ses().replacen(from, to, 1);
        assert_ne!(ses, sample_ses());
        let error = parse_import_plan(&board, &source, &manifest, &ses).unwrap_err();
        assert!(error.to_string().contains(refusal), "{to}: {error:#}");
    }
}

#[test]
fn freerouting_owned_ses_corpus_parses() {
    let source = include_str!(
        "../../../copperpour-core/tests/fixtures/freerouting_issue368_no_gui_v2_3_0.ses"
    );
    let root = parse_sexp(source).unwrap();
    require_head(&root, "session").unwrap();
    assert_eq!(
        atom(&root, 1, "session id").unwrap(),
        "corney_island_wireless"
    );
    assert_eq!(one_child(&root, "routes").unwrap().head(), Some("routes"));
}

#[test]
fn stale_board_revision_is_refused() {
    let (_dir, board, mut source, manifest) = fixture();
    source.push(' ');
    let error = parse_import_plan(&board, &source, &manifest, sample_ses())
        .unwrap_err()
        .to_string();
    assert!(error.contains("revision"), "{error}");
}

/// Each refusal names the input at fault, for the tools to type it
/// (#1621); a live board whose text does not parse names none.
#[test]
fn each_refusal_names_the_input_at_fault() {
    use SesImportInput::{Board, Manifest, Session};
    fn edited(manifest: &str, edit: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut manifest: serde_json::Value = serde_json::from_str(manifest).unwrap();
        edit(&mut manifest);
        manifest.to_string()
    }
    fn via_padstacks(manifest: &mut serde_json::Value) -> Vec<&mut serde_json::Value> {
        let padstacks = manifest["padstacks"].as_array_mut().unwrap().iter_mut();
        padstacks
            .filter(|padstack| padstack["purpose"] == "via")
            .collect()
    }
    let (dir, board, source, manifest) = fixture();
    let repeated = edited(&manifest, |m| {
        m["padstacks"][1]["name"] = m["padstacks"][0]["name"].clone();
    });
    let schema = edited(&manifest, |m| m["schema_version"] = 99.into());
    // The board is the exported revision, so a pad that differs is the
    // manifest's.
    let other_pad = edited(&manifest, |m| {
        m["components"][0]["pads"][0]["pad_uuid"] = "00000000-0000-0000-0000-000000000000".into();
    });
    // Found while the session is read, but the manifest's.
    let square = edited(&manifest, |m| {
        via_padstacks(m)
            .into_iter()
            .for_each(|v| v["shape"] = "square".into());
    });
    let no_drill = edited(&manifest, |m| {
        via_padstacks(m).into_iter().for_each(|v| {
            v["drill_um"] = serde_json::Value::Null;
            v.as_object_mut().unwrap().remove("drill_nm");
        });
    });
    let sample = sample_ses();
    let unlisted = format!(
        "{}(library_out)\n    {}",
        &sample[..sample.find("(library_out").unwrap()],
        &sample[sample.find("(network_out").unwrap()..]
    );
    // What the export refuses, or what has changed on the board since.
    // A space after the closing parenthesis, which KiCad never writes:
    // another revision.
    let changed = format!("{source} ");
    let locked = edited(&manifest, |m| {
        m["supported_profile"]["locked_track_count"] = 1.into();
    });
    // KiCad's import of a session, its tracks unlocked.
    let unlocked = include_str!(
        "../../../copperpour-core/tests/fixtures/specctra_native_circle.native-applied.kicad_pcb"
    );
    // A rule area in each of four footprints, no routing.
    let zoned = include_str!(
        "../../../copperpour-sexp/tests/fixtures/kicad_10_99_footprint_frame/footprint_rule_areas_kicad10.kicad_pcb"
    );
    let gone = edited(&manifest, |m| {
        m["board_path"] = dir
            .path()
            .join("gone.kicad_pcb")
            .display()
            .to_string()
            .into();
    });
    let other = dir.path().join("other.kicad_pcb");
    std::fs::write(&other, &source).unwrap();
    let elsewhere = edited(&manifest, |m| {
        m["board_path"] = other.display().to_string().into();
    });
    let (source, manifest) = (source.as_str(), manifest.as_str());
    for (case, board_source, manifest, ses, input) in [
        ("JSON", source, "{", sample, Some(Manifest)),
        ("padstack", source, &repeated, sample, Some(Manifest)),
        ("schema", source, &schema, sample, Some(Manifest)),
        ("pad", source, &other_pad, sample, Some(Manifest)),
        ("via shape", source, &square, sample, Some(Manifest)),
        ("via drill", source, &no_drill, &unlisted, Some(Manifest)),
        ("revision", &changed, manifest, sample, Some(Board)),
        ("locked count", source, &locked, sample, Some(Board)),
        ("unlocked", unlocked, manifest, sample, Some(Board)),
        ("zone", zoned, manifest, sample, Some(Board)),
        ("board gone", source, &gone, sample, Some(Board)),
        ("other board", source, &elsewhere, sample, Some(Board)),
        ("session text", source, manifest, "(session", Some(Session)),
        ("board text", "(kicad_pcb", manifest, sample, None),
    ] {
        let error = parse_import_plan(&board, board_source, manifest, ses).unwrap_err();
        let refused = error.downcast_ref::<SesImportRefusal>();
        assert_eq!(refused.map(|r| r.input), input, "{case}: {error:#}");
    }
}

/// KiCad 10.0.8's board with footprints at -90, 0, -45 and 180 degrees
/// (`specctra_negative_rotation.generate.py`), and Freerouting 2.3.0's
/// session for its Rust export, which writes the angles in [0, 360).
const NEGATIVE_ROTATION: &str =
    include_str!("../../../copperpour-core/tests/fixtures/specctra_negative_rotation.kicad_pcb");
const NEGATIVE_ROTATION_SES: &str = include_str!(
    "../../../copperpour-core/tests/fixtures/specctra_negative_rotation.freerouting-2.3.0.ses"
);

fn negative_rotation_fixture() -> (tempfile::TempDir, std::path::PathBuf, String) {
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("board.kicad_pcb");
    std::fs::write(&board, NEGATIVE_ROTATION).unwrap();
    let export = export_dsn(&board, NEGATIVE_ROTATION, &rules()).unwrap();
    (dir, board, export.manifest)
}

#[test]
fn freerouting_session_of_negative_angles_imports() {
    let (_dir, board, manifest) = negative_rotation_fixture();
    let rotations = serde_json::from_str::<serde_json::Value>(&manifest).unwrap()["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|component| {
            (
                component["reference"].as_str().unwrap().to_string(),
                component["rotation_degrees"].as_f64().unwrap(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let expected = [("R1", -90.0), ("R2", 0.0), ("R3", -45.0), ("R4", 180.0)]
        .into_iter()
        .map(|(reference, degrees)| (reference.to_string(), degrees))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(rotations, expected);
    for place in [
        "(place R1 1000000 -500000 front 270)",
        "(place R3 1000000 -400000 front 315)",
        "(place R4 1100000 -400000 front 180)",
    ] {
        assert!(NEGATIVE_ROTATION_SES.contains(place), "{place}");
    }
    let plan =
        parse_import_plan(&board, NEGATIVE_ROTATION, &manifest, NEGATIVE_ROTATION_SES).unwrap();
    assert!(!plan.tracks.is_empty());
}

#[test]
fn session_angle_written_as_kicad_does_still_imports() {
    let (_dir, board, manifest) = negative_rotation_fixture();
    let ses = NEGATIVE_ROTATION_SES
        .replace(
            "(place R1 1000000 -500000 front 270)",
            "(place R1 1000000 -500000 front -90)",
        )
        .replace(
            "(place R4 1100000 -400000 front 180)",
            "(place R4 1100000 -400000 front -180)",
        );
    parse_import_plan(&board, NEGATIVE_ROTATION, &manifest, &ses).unwrap();
}

#[test]
fn real_rotation_in_session_is_refused() {
    let (_dir, board, manifest) = negative_rotation_fixture();
    for (from, to, reference) in [
        (
            "(place R1 1000000 -500000 front 270)",
            "(place R1 1000000 -500000 front 180)",
            "R1",
        ),
        (
            "(place R1 1000000 -500000 front 270)",
            "(place R1 1000000 -500000 front 90)",
            "R1",
        ),
        (
            "(place R2 1100000 -500000 front 0)",
            "(place R2 1100000 -500000 front 90)",
            "R2",
        ),
        (
            "(place R3 1000000 -400000 front 315)",
            "(place R3 1000000 -400000 front 45)",
            "R3",
        ),
        (
            "(place R4 1100000 -400000 front 180)",
            "(place R4 1100000 -400000 front 0)",
            "R4",
        ),
    ] {
        assert!(NEGATIVE_ROTATION_SES.contains(from), "{from}");
        let ses = NEGATIVE_ROTATION_SES.replace(from, to);
        let error = parse_import_plan(&board, NEGATIVE_ROTATION, &manifest, &ses)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            format!("SES changes placement of component '{reference}'"),
            "{to}"
        );
    }
}

#[test]
fn same_angle_compares_modulo_a_full_turn() {
    for (a, b) in [
        (-90.0, 270.0),
        (270.0, -90.0),
        (-45.0, 315.0),
        (180.0, -180.0),
        (0.0, 360.0),
        (0.0, -720.0),
        (-90.0, 269.999_999_999_9),
        (-90.0, 270.000_000_000_1),
        (12.3456789, 12.346),
        (-12.3456789, 347.654),
        (12.3455, 12.346),
        (359.9999, 0.0),
    ] {
        assert!(same_angle(a, b), "{a} {b}");
    }
    for (a, b) in [
        (90.0, 180.0),
        (-90.0, 90.0),
        (0.0, 0.001),
        (0.0, 359.999),
        (12.3454, 12.346),
        (-45.0, 45.0),
    ] {
        assert!(!same_angle(a, b), "{a} {b}");
    }
}

#[test]
fn placement_change_is_refused() {
    let (_dir, board, source, manifest) = fixture();
    let ses = sample_ses().replace("1000000 -500000", "1001000 -500000");
    let error = parse_import_plan(&board, &source, &manifest, &ses)
        .unwrap_err()
        .to_string();
    assert!(error.contains("changes placement"), "{error}");
}

#[test]
fn quarter_arc_lowers_to_kicad_start_mid_end() {
    let (_dir, board, source, manifest) = fixture();
    let ses = sample_ses().replace(
        "(wire (path F.Cu 2500",
        "(wire (qarc F.Cu 2500 995000 -500000 1000000 -495000 1000000 -500000)) (wire (path F.Cu 2500",
    );
    let plan = parse_import_plan(&board, &source, &manifest, &ses).unwrap();
    assert_eq!(plan.arcs.len(), 1);
    assert_eq!(plan.arcs[0].mid_x_mm, 99.64644660940672);
    assert_eq!(plan.arcs[0].mid_y_mm, 49.64644660940672);
}

#[test]
fn mixed_path_and_qarc_wire_is_refused() {
    let (_dir, board, source, manifest) = fixture();
    let ses = sample_ses().replace(
        "(wire (path F.Cu 2500",
        "(wire (qarc F.Cu 2500 995000 -500000 1000000 -495000 1000000 -500000) (path F.Cu 2500",
    );
    let error = parse_import_plan(&board, &source, &manifest, &ses)
        .unwrap_err()
        .to_string();
    assert!(error.contains("exactly one path or qarc"), "{error}");
}

#[test]
fn ses_routes_violating_rule_area_keepouts_are_refused() {
    let base_source =
        include_str!("../../../copperpour-core/tests/fixtures/specctra_two_resistors.kicad_pcb");
    let dir = tempfile::tempdir().unwrap();
    let board = dir.path().join("board.kicad_pcb");
    // Keep-out on F.Cu across (103..107, 48..52): right in the path from
    // R1-2 (100.5, 50) to R2-1 (109.5, 50).
    let with_keepout = |tracks: &str, vias: &str, layer: &str| {
        let zone = format!(
            "\t(zone\n\t\t(layer \"{layer}\")\n\t\t(uuid \"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa\")\n\t\t(keepout\n\t\t\t(tracks {tracks})\n\t\t\t(vias {vias})\n\t\t\t(pads allowed)\n\t\t\t(copperpour allowed)\n\t\t\t(footprints allowed)\n\t\t)\n\t\t(placement (enabled no))\n\t\t(polygon (pts (xy 103 48) (xy 107 48) (xy 107 52) (xy 103 52)))\n\t)\n"
        );
        let idx = base_source.rfind("\t(embedded_fonts").unwrap();
        let source = format!("{}{zone}{}", &base_source[..idx], &base_source[idx..]);
        std::fs::write(&board, &source).unwrap();
        let export = export_dsn(&board, &source, &rules()).unwrap();
        (source, export.manifest)
    };
    let ses_with_routes = |wires: &str, vias: &str| {
        format!(
            "(session board (base_design board)\n\
                 (placement (resolution um 10)\n\
                   (component copperpour_image_R1 (place R1 1000000 -500000 front 0))\n\
                   (component copperpour_image_R2 (place R2 1100000 -500000 front 0)))\n\
                 (was_is)\n\
                 (routes (resolution um 10)\n\
                   (library_out\n\
                     (padstack copperpour_via_0001\n\
                       (shape (circle F.Cu 6000 0 0))\n\
                       (shape (circle B.Cu 6000 0 0))\n\
                       (attach off)))\n\
                   (network_out\n\
                     (net GND {wires} {vias}))))\n"
        )
    };

    // 1. `keepout` on F.Cu: track crossing, wholly inside, and copper-overlapping fail;
    //    tangent track outside (width 0.2mm => radius 0.1mm => y=47.9mm) and B.Cu pass.
    let (src, manifest) = with_keepout("not_allowed", "not_allowed", "F.Cu");
    for (label, wire) in [
        (
            "crosses polygon",
            "(wire (path F.Cu 2000 1005000 -500000 1095000 -500000))",
        ),
        (
            "inside polygon",
            "(wire (path F.Cu 2000 1040000 -500000 1060000 -500000))",
        ),
        (
            "copper overlaps edge",
            "(wire (path F.Cu 2000 1005000 -479500 1095000 -479500))",
        ),
        (
            "qarc crosses polygon",
            "(wire (qarc F.Cu 2000 1020000 -500000 1040000 -480000 1040000 -500000))",
        ),
        // Center (100,40), radius 12: start (112,40), midpoint
        // (108.485...,48.485...), end (100,52) are all outside the
        // polygon. The arc enters it between midpoint and end.
        (
            "qarc crosses between sample points",
            "(wire (qarc F.Cu 2000 1120000 -400000 1000000 -520000 1000000 -400000))",
        ),
        // Radius 8.5 keeps the centerline outside the polygon. Its
        // 0.1-mm copper radius overlaps the corner (103,48), whose
        // distance from the circle center is sqrt(73) mm.
        (
            "qarc copper overlaps corner between sample points",
            "(wire (qarc F.Cu 2000 1085000 -400000 1000000 -485000 1000000 -400000))",
        ),
    ] {
        let err = parse_import_plan(&board, &src, &manifest, &ses_with_routes(wire, ""))
            .expect_err(label)
            .to_string();
        assert!(
            err.contains("violates a rule-area keep-out"),
            "{label}: {err}"
        );
    }
    for (label, wire) in [
        (
            "tangent outside F.Cu",
            "(wire (path F.Cu 2000 1005000 -479000 1095000 -479000))",
        ),
        (
            "uncovered B.Cu",
            "(wire (path B.Cu 2000 1005000 -500000 1095000 -500000))",
        ),
        (
            "qarc copper clears corner",
            "(wire (qarc F.Cu 2000 1084000 -400000 1000000 -484000 1000000 -400000))",
        ),
        (
            "qarc crosses on uncovered B.Cu",
            "(wire (qarc B.Cu 2000 1120000 -400000 1000000 -520000 1000000 -400000))",
        ),
    ] {
        parse_import_plan(&board, &src, &manifest, &ses_with_routes(wire, ""))
            .unwrap_or_else(|e| panic!("{label}: {e}"));
    }
    let padstack = "copperpour_via_0001";
    let via_at = |x: i64, y: i64| format!("(via {padstack} {x} {y})");
    for (label, via) in [
        ("via inside keepout", via_at(1050000, -500000)),
        ("via copper overlaps edge", via_at(1028000, -500000)),
    ] {
        let wire = "(wire (path B.Cu 2000 1005000 -500000 1095000 -500000))";
        let err = parse_import_plan(&board, &src, &manifest, &ses_with_routes(wire, &via))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("violates a rule-area keep-out"),
            "{label}: {err}"
        );
    }

    // 2. `wire_keepout`: forbids track on F.Cu, allows via inside.
    let (src, manifest) = with_keepout("not_allowed", "allowed", "F.Cu");
    let via_ok = parse_import_plan(
        &board,
        &src,
        &manifest,
        &ses_with_routes(
            "(wire (path B.Cu 2000 1005000 -500000 1095000 -500000))",
            &via_at(1050000, -500000),
        ),
    );
    assert!(via_ok.is_ok(), "{via_ok:?}");
    let track_err = parse_import_plan(
        &board,
        &src,
        &manifest,
        &ses_with_routes(
            "(wire (path F.Cu 2000 1005000 -500000 1095000 -500000))",
            "",
        ),
    )
    .unwrap_err()
    .to_string();
    assert!(
        track_err.contains("violates a rule-area keep-out"),
        "{track_err}"
    );

    // 3. `via_keepout` (even on B.Cu only): allows F.Cu track through, forbids through-via,
    //    allows tangent via outside (radius 0.3mm => x=102.7mm).
    let (src, manifest) = with_keepout("allowed", "not_allowed", "B.Cu");
    let track_ok = parse_import_plan(
        &board,
        &src,
        &manifest,
        &ses_with_routes(
            "(wire (path F.Cu 2000 1005000 -500000 1095000 -500000))",
            &via_at(1027000, -500000),
        ),
    );
    assert!(track_ok.is_ok(), "{track_ok:?}");
    let via_err = parse_import_plan(
        &board,
        &src,
        &manifest,
        &ses_with_routes(
            "(wire (path F.Cu 2000 1005000 -500000 1095000 -500000))",
            &via_at(1050000, -500000),
        ),
    )
    .unwrap_err()
    .to_string();
    assert!(
        via_err.contains("violates a rule-area keep-out"),
        "{via_err}"
    );
}
