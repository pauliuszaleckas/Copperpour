//! Local power symbol icons (`(power local)`). Expected coordinates and ink bounds
//! come from KiCad 10.0.9 `kicad-cli sch export svg --exclude-drawing-sheet`, recorded
//! in `schematic_page_fit_kicad10.README.md`.
use super::*;
use copperpour_sexp::schematic::symbol_instance;
use copperpour_sexp::text_bounds::local_power_icon;

const LOCAL_POWER_FIXTURE: &str =
    "power_driver_priority_kicad10/after/ERC_same_name_local_global_power_port.kicad_sch";
const LOCAL_GND: &str = "1fc1cfd6-80d5-4eaf-9101-2601aa18535d";
const GLOBAL_VCC: &str = "26e539ab-0f72-4a4e-8c8d-d16107f0e27e";
const FRAME_LEFT: f64 = 12.0;
const FRAME_BOTTOM: f64 = 198.0072;
const FRAME_RIGHT: f64 = 285.0022;

fn source() -> String {
    read_fixture(LOCAL_POWER_FIXTURE)
}

fn symbol_block<'a>(source: &'a str, uuid: &str) -> &'a str {
    let at = source.find(uuid).unwrap_or_else(|| panic!("no {uuid}"));
    let start = source[..at].rfind("\n\t(symbol").unwrap() + 1;
    let end = at + source[at..].find("\n\t)\n").unwrap() + 4;
    &source[start..end]
}

fn edit_symbol(source: &str, uuid: &str, from: &str, to: &str) -> String {
    let old = symbol_block(source, uuid);
    assert!(old.contains(from), "{from:?} not in {old}");
    source.replacen(old, &old.replacen(from, to, 1), 1)
}

fn edit_value_property(source: &str, uuid: &str, f: impl FnOnce(&str) -> String) -> String {
    let old = symbol_block(source, uuid);
    let start = old.find("(property \"Value\"").unwrap();
    let end = start + old[start..].find("(property \"Footprint\"").unwrap();
    let updated = f(&old[start..end]);
    let new = format!("{}{updated}{}", &old[..start], &old[end..]);
    source.replacen(old, &new, 1)
}

async fn report(source: &str) -> Value {
    let sheet = Sheet::new(LOCAL_POWER_FIXTURE).await;
    fs::write(&sheet.path, source).unwrap();
    fs::write(sheet.path.with_extension("kicad_pro"), "{}").unwrap();
    sheet.report().await
}

async fn report_with_project(source: &str, project: Value) -> Value {
    let sheet = Sheet::new(LOCAL_POWER_FIXTURE).await;
    fs::write(&sheet.path, source).unwrap();
    fs::write(sheet.path.with_extension("kicad_pro"), project.to_string()).unwrap();
    sheet.report().await
}

fn find_unmeasured<'a>(body: &'a Value, uuid: &str) -> Option<&'a Value> {
    body["unmeasured"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["uuid"] == uuid)
}

fn find_finding<'a>(body: &'a Value, uuid: &str) -> Option<&'a Value> {
    body["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["uuid"] == uuid)
}

fn assert_left_overflow(body: &Value, uuid: &str, expected_ink_x_min: f64) {
    assert_eq!(body["fits"], json!(false), "{body}");
    assert_eq!(body["unmeasured"], json!([]), "{body}");
    let finding = find_finding(body, uuid).expect("local power finding");
    let left = finding["frame_overflow_mm"]["left"].as_f64().unwrap();
    let expected = FRAME_LEFT - expected_ink_x_min;
    assert!(
        (left - expected).abs() < 0.002,
        "left overflow {left}, expected {expected} (body: {body})"
    );
    assert_eq!(finding["title_block_intrusion"], json!(false));
}

#[tokio::test]
async fn unmodified_local_power_fixture_fits_with_no_unmeasured_items() {
    let body = report(&source()).await;
    assert_complete(&body, 18, true);
}

#[tokio::test]
async fn local_power_icon_overflows_left_and_bottom_while_text_stays_inside() {
    // Horizontal: text starts at 12.9345 mm; icon ink reaches 11.6283 mm.
    let left = edit_value_property(&source(), LOCAL_GND, |v| {
        v.replace("(at 134.62 86.36 0)", "(at 18.0 86.36 0)")
    });
    assert_left_overflow(&report(&left).await, LOCAL_GND, 11.6283);

    // Project default_line_thickness does not resize the icon.
    let thick_proj = report_with_project(
        &left,
        json!({ "schematic": { "drawing": { "default_line_thickness": 20.0 } } }),
    )
    .await;
    assert_left_overflow(&thick_proj, LOCAL_GND, 11.6283);

    // Vertical (field rotated 90 deg): text ends at 197.0654 mm; icon ink reaches 198.3716 mm.
    let bottom = edit_value_property(&source(), LOCAL_GND, |v| {
        v.replace("(at 134.62 86.36 0)", "(at 134.62 192.0 90)")
    });
    let body = report(&bottom).await;
    assert_eq!(body["fits"], json!(false), "{body}");
    assert_eq!(body["unmeasured"], json!([]), "{body}");
    let finding = find_finding(&body, LOCAL_GND).expect("vertical finding");
    let got = finding["frame_overflow_mm"]["bottom"].as_f64().unwrap();
    let expected = 198.3716 - FRAME_BOTTOM;
    assert!((got - expected).abs() < 0.002, "bottom {got} vs {expected}");
}

#[tokio::test]
async fn local_power_icon_tracks_show_name_overbar_superscript_bold_thickness_empty_and_dnp() {
    let base = source();

    // show_name yes: text starts at 13.0176 mm; icon ink reaches 11.7719 mm.
    let show_name = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("(at 134.62 86.36 0)", "(at 21.5 86.36 0)")
            .replace("(show_name no)", "(show_name yes)")
    });
    assert_left_overflow(&report(&show_name).await, LOCAL_GND, 11.7719);

    // overbar ~{ZZZ_LOCAL}: icon ink reaches 11.4731 mm.
    let overbar = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("\"ZZZ_LOCAL\"", "\"~{ZZZ_LOCAL}\"")
            .replace("(at 134.62 86.36 0)", "(at 18.0 86.36 0)")
    });
    assert_left_overflow(&report(&overbar).await, LOCAL_GND, 11.4731);

    // superscript Z^{2}: text starts at 13.0167 mm; icon ink reaches 11.6217 mm.
    let sup = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("\"ZZZ_LOCAL\"", "\"Z^{2}\"")
            .replace("(at 134.62 86.36 0)", "(at 14.0 86.36 0)")
    });
    assert_left_overflow(&report(&sup).await, LOCAL_GND, 11.6217);

    // bold: icon ink reaches 11.3074 mm.
    let bold = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("(at 134.62 86.36 0)", "(at 18.0 86.36 0)")
            .replace("(size 1.27 1.27)", "(size 1.27 1.27) (bold yes)")
    });
    assert_left_overflow(&report(&bold).await, LOCAL_GND, 11.3074);

    // explicit thickness 0.3: icon ink reaches 11.1522 mm.
    let thick = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("(at 134.62 86.36 0)", "(at 18.0 86.36 0)")
            .replace("(size 1.27 1.27)", "(size 1.27 1.27) (thickness 0.3)")
    });
    assert_left_overflow(&report(&thick).await, LOCAL_GND, 11.1522);

    // explicit thickness 0 falls back to the default pen (same as omitted).
    let thick_zero = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("(at 134.62 86.36 0)", "(at 18.0 86.36 0)")
            .replace("(size 1.27 1.27)", "(size 1.27 1.27) (thickness 0)")
    });
    assert_left_overflow(&report(&thick_zero).await, LOCAL_GND, 11.6283);

    // empty Value "" and whitespace-only "   ": icon ink reaches 11.8646 mm.
    for val in ["", "   "] {
        let empty = edit_value_property(&base, LOCAL_GND, |v| {
            v.replace("\"ZZZ_LOCAL\"", &format!("\"{val}\""))
                .replace("(at 134.62 86.36 0)", "(at 12.4 86.36 0)")
        });
        assert_left_overflow(&report(&empty).await, LOCAL_GND, 11.8646);
    }

    // dnp yes on a local power symbol still draws the icon (and here the body has no
    // drawable text, so DNP cross is measured too).
    let dnp = edit_symbol(
        &edit_value_property(&base, LOCAL_GND, |v| {
            v.replace("(at 134.62 86.36 0)", "(at 18.0 86.36 0)")
        }),
        LOCAL_GND,
        "(dnp no)",
        "(dnp yes)",
    );
    let body = report(&dnp).await;
    assert_eq!(body["fits"], json!(false), "{body}");
    assert_eq!(body["unmeasured"], json!([]), "{body}");
    let finding = find_finding(&body, LOCAL_GND).expect("dnp local power finding");
    let left = finding["frame_overflow_mm"]["left"].as_f64().unwrap();
    assert!((left - (FRAME_LEFT - 11.6283)).abs() < 0.002, "{body}");
}

#[tokio::test]
async fn padded_local_power_value_is_measured_as_the_trimmed_text_kicad_draws() {
    let base = source();
    for (value, x, show_name, ink_x_max) in [
        ("VCC", "284", "no", 285.6485),
        ("VCC        ", "284", "no", 285.6485),
        ("        VCC", "284", "no", 285.6485),
        ("VCC\t\t", "284", "no", 285.6485),
        ("VCC        ", "281", "yes", 286.0049),
    ] {
        let sheet = edit_value_property(&base, LOCAL_GND, |v| {
            v.replace("\"ZZZ_LOCAL\"", &format!("\"{value}\""))
                .replace("(at 134.62 86.36 0)", &format!("(at {x} 86.36 0)"))
                .replace("(show_name no)", &format!("(show_name {show_name})"))
        });
        let body = report(&sheet).await;
        assert_eq!(body["fits"], json!(false), "{value:?}: {body}");
        assert_eq!(body["unmeasured"], json!([]), "{value:?}: {body}");
        let finding = find_finding(&body, LOCAL_GND).expect("right overflow");
        let right = finding["frame_overflow_mm"]["right"].as_f64().unwrap();
        let expected = ink_x_max - FRAME_RIGHT;
        assert!(
            (right - expected).abs() < 0.002,
            "{value:?}: right overflow {right}, expected {expected}"
        );
    }

    // KiCad draws Unicode spaces. The text then ends inside the frame, at 281.7781,
    // 282.7457 and 280.3265 mm, but their width is not measured here.
    for space in ['\u{a0}', '\u{2003}', '\u{3000}'] {
        let sheet = edit_value_property(&base, LOCAL_GND, |v| {
            let value = format!("\"VCC{}\"", space.to_string().repeat(8));
            v.replace("\"ZZZ_LOCAL\"", &value)
                .replace("(at 134.62 86.36 0)", "(at 284 86.36 0)")
        });
        let body = report(&sheet).await;
        assert_eq!(body["fits"], Value::Null, "{space:?}: {body}");
        assert_eq!(body["findings"], json!([]), "{space:?}: {body}");
        let row = find_unmeasured(&body, LOCAL_GND).expect("unmeasured Value");
        assert_eq!(row["reason"], "unsupported_glyph", "{space:?}: {body}");
    }

    // KiCad trims the saved string, so an escaped space stays and moves the icon.
    for (value, x, ink_x_min) in [
        ("VCC{space}{space}{space}", "16", 11.5333),
        ("{space}", "12.4", 10.7152),
    ] {
        let sheet = edit_value_property(&base, LOCAL_GND, |v| {
            v.replace("\"ZZZ_LOCAL\"", &format!("\"{value}\""))
                .replace("(at 134.62 86.36 0)", &format!("(at {x} 86.36 0)"))
        });
        assert_left_overflow(&report(&sheet).await, LOCAL_GND, ink_x_min);
    }
    // Blank text draws no ink: here only its cell crosses the frame, and the icon ends
    // at 284.8932 mm.
    let blank = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("\"ZZZ_LOCAL\"", "\"{space}\"")
            .replace("(at 134.62 86.36 0)", "(at 285.6 86.36 0)")
    });
    assert_complete(&report(&blank).await, 18, true);
}

#[tokio::test]
async fn another_visible_field_on_a_local_power_symbol_draws_no_icon() {
    // With Value hidden, a visible Note at the same place has text from 12.9345 mm
    // and no icon; the Value's icon there would reach 11.6283 mm.
    let note = edit_value_property(&source(), LOCAL_GND, |v| {
        let note = v
            .replace("\"Value\"", "\"Note\"")
            .replace("(at 134.62 86.36 0)", "(at 18.0 86.36 0)");
        let hidden = v.replace("(show_name no)", "(hide yes)\n\t\t\t(show_name no)");
        format!("{hidden}{note}")
    });
    assert_complete(&report(&note).await, 18, true);
}

#[tokio::test]
async fn global_legacy_and_hidden_power_symbols_draw_no_local_power_icon() {
    let base = source();

    // Global VCC_1 at x=18.0 has no icon, so it fits cleanly (text starts > 12 mm).
    let global_at_edge = edit_value_property(&base, GLOBAL_VCC, |v| {
        v.replace("\"VCC\"", "\"ZZZ_LOCAL\"")
            .replace("(at 143.51 78.74 0)", "(at 18.0 86.36 0)")
    });
    assert_complete(&report(&global_at_edge).await, 18, true);

    // Turning power:GND from (power local) into (power global) or legacy (power) removes
    // the icon and makes the exact same position fit.
    let left = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("(at 134.62 86.36 0)", "(at 18.0 86.36 0)")
    });
    for tag in ["(power global)", "(power)"] {
        let idx = left.find("(symbol \"power:GND\"").unwrap();
        let needle = "(power local)";
        let rel = left[idx..].find(needle).unwrap();
        let mut modified = left.clone();
        modified.replace_range(idx + rel..idx + rel + needle.len(), tag);
        assert_complete(&report(&modified).await, 18, true);
    }

    // Hidden Value property draws no icon in either form.
    for hide in [
        ("(show_name no)", "(show_name no)\n\t\t\t(hide yes)"),
        ("(font", "(hide yes)\n\t\t\t(font"),
    ] {
        let hidden = edit_value_property(&left, LOCAL_GND, |v| v.replace(hide.0, hide.1));
        assert_complete(&report(&hidden).await, 18, true);
    }
}

#[tokio::test]
async fn local_power_icon_title_block_check_uses_curves_and_inner_circle() {
    let base = source();

    // Size 10.16 mm empty Value at (179.4656, 165.0955): KiCad 10.0.9 SVG ink bbox is
    // [175.1832, 163.3744, 177.3168, 166.7300], overlapping the title block corner
    // (177.0022, 166.0072), while the curve centerline clears it by 0.4735 mm > 0.1485 mm.
    let miss = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("\"ZZZ_LOCAL\"", "\"\"")
            .replace("(at 134.62 86.36 0)", "(at 179.4656 165.0955 0)")
            .replace("(size 1.27 1.27)", "(size 10.16 10.16)")
    });
    assert_complete(&report(&miss).await, 18, true);

    // Nudged down-right to (179.80, 165.30): curve enters title block (0.0830 < 0.1485 mm).
    let hit = edit_value_property(&base, LOCAL_GND, |v| {
        v.replace("\"ZZZ_LOCAL\"", "\"\"")
            .replace("(at 134.62 86.36 0)", "(at 179.80 165.30 0)")
            .replace("(size 1.27 1.27)", "(size 10.16 10.16)")
    });
    let body = report(&hit).await;
    assert_eq!(body["fits"], json!(false), "{body}");
    assert_eq!(body["unmeasured"], json!([]), "{body}");
    let finding = find_finding(&body, LOCAL_GND).expect("title block curve finding");
    assert_eq!(finding["title_block_intrusion"], json!(true));

    // Inner-circle-only intrusion: place a tiny box centred inside the filled inner
    // circle without touching any outer Bezier curve.
    let tree = parse_sexp(&miss).unwrap();
    let sym = tree
        .find_all("symbol")
        .into_iter()
        .find(|n| n.find_str("uuid") == Some(LOCAL_GND))
        .unwrap();
    let prop = sym
        .find_all("property")
        .into_iter()
        .find(|p| p.get(1).and_then(SexpNode::as_str) == Some("Value"))
        .unwrap();
    let inst = symbol_instance(sym).unwrap();
    let icon = local_power_icon(prop, &inst).unwrap().unwrap();
    let (cx, cy) = icon.circle_center;
    let ring_box = SymbolBounds {
        min_x: cx - 0.01,
        max_x: cx + 0.01,
        min_y: cy - 0.01,
        max_y: cy + 0.01,
    };
    let mut measured = Measurement::default();
    measured.include_local_power_icon(&icon, ring_box).unwrap();
    assert!(
        measured.intrudes,
        "filled inner circle must intrude a box placed strictly inside it"
    );
}

#[tokio::test]
async fn unmeasured_local_power_icon_variants_return_explicit_reasons() {
    let base = source();
    let cases = [
        (
            "field rot 45",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("(at 134.62 86.36 0)", "(at 134.62 86.36 45)")
            }),
            "local_power_icon_not_measured",
        ),
        (
            "symbol rot 45",
            edit_symbol(
                &base,
                LOCAL_GND,
                "(at 134.62 81.28 0)",
                "(at 134.62 81.28 45)",
            ),
            "local_power_icon_not_measured",
        ),
        (
            "height 0",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("(size 1.27 1.27)", "(size 0 1.27)")
            }),
            "local_power_icon_not_measured",
        ),
        (
            "width 0",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("(size 1.27 1.27)", "(size 1.27 0)")
            }),
            "local_power_icon_not_measured",
        ),
        (
            "negative thickness",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("(size 1.27 1.27)", "(size 1.27 1.27) (thickness -0.1)")
            }),
            "local_power_icon_not_measured",
        ),
        (
            "unbalanced markup",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"~{VCC\"")
            }),
            "local_power_icon_not_measured",
        ),
        (
            "empty italic",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"\"")
                    .replace("(size 1.27 1.27)", "(size 1.27 1.27) (italic yes)")
            }),
            "unsupported_text_style",
        ),
        (
            "empty face",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"\"").replace(
                    "(size 1.27 1.27)",
                    "(face \"DejaVu Sans\") (size 1.27 1.27)",
                )
            }),
            "unsupported_text_style",
        ),
        (
            "empty justify mirror",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"\"")
                    .replace("(effects", "(effects\n\t\t\t\t(justify mirror)")
            }),
            "unsupported_text_style",
        ),
        (
            "line_spacing",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"\"")
                    .replace("(size 1.27 1.27)", "(size 1.27 1.27) (line_spacing 1.5)")
            }),
            "unsupported_text_style",
        ),
        (
            "escaped tab blank",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"{tab}\"")
            }),
            "unsupported_glyph",
        ),
        (
            "multiline",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"A\\nB\"")
            }),
            "unsupported_multiline_text",
        ),
        (
            "variable",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"${VAR}\"")
            }),
            "unresolved_text_variable",
        ),
        (
            "at variable",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"@{VAR}\"")
            }),
            "unresolved_text_variable",
        ),
        (
            "non-finite x",
            edit_value_property(&base, LOCAL_GND, |v| {
                v.replace("\"ZZZ_LOCAL\"", "\"\"")
                    .replace("(at 134.62 86.36 0)", "(at nan 86.36 0)")
            }),
            "invalid_field_position",
        ),
    ];
    for (label, sch, expected) in cases {
        let body = report(&sch).await;
        assert_eq!(body["fits"], json!(null), "{label}: {body}");
        let row = find_unmeasured(&body, LOCAL_GND)
            .unwrap_or_else(|| panic!("{label}: missing unmeasured row in {body}"));
        assert_eq!(row["reason"], json!(expected), "{label}: {body}");
    }
}

#[test]
fn sheet_bounds_includes_local_power_icon_and_refuses_unmeasured_ones() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sheet.kicad_sch");
    let left = edit_value_property(&source(), LOCAL_GND, |v| {
        v.replace("(at 134.62 86.36 0)", "(at 18.0 86.36 0)")
    });
    fs::write(&path, &left).unwrap();
    fs::write(path.with_extension("kicad_pro"), "{}").unwrap();
    let tree = parse_sexp(&left).unwrap();
    let libs = tree.find("lib_symbols").unwrap().find_all("symbol");
    let sym = tree
        .find_all("symbol")
        .into_iter()
        .find(|n| n.find_str("uuid") == Some(LOCAL_GND))
        .unwrap();
    let page = SheetBounds::new(&path, &tree).unwrap();
    let bounds = page.item(sym, &libs).unwrap().unwrap();
    assert!(
        (bounds.min_x - 11.6283).abs() < 0.002,
        "SheetBounds min_x {} expected ~11.6283",
        bounds.min_x
    );
    assert_eq!(page.conflict(bounds), Some("page frame"));

    let rotated = edit_value_property(&source(), LOCAL_GND, |v| {
        v.replace("(at 134.62 86.36 0)", "(at 134.62 86.36 45)")
    });
    let tree = parse_sexp(&rotated).unwrap();
    let libs = tree.find("lib_symbols").unwrap().find_all("symbol");
    let sym = tree
        .find_all("symbol")
        .into_iter()
        .find(|n| n.find_str("uuid") == Some(LOCAL_GND))
        .unwrap();
    assert_eq!(page.item(sym, &libs), Err("local_power_icon_not_measured"));
}
