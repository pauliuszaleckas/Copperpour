//! Data only KiCad 11 has, which a rebuild from the library keeps or refuses
//! to drop (#67).

use super::*;
use kiapi::board::types as board;
use kiapi::common::types as common;

/// KiCad 11's `GetItems` answer with `J1`, whose pad 1 has a front counterbore,
/// and a via with a back countersink (`post_machined_via_kicad11.README.md`).
const POST_MACHINED: &[u8] = include_bytes!(
    "../../../../../copperpour-ipc/tests/fixtures/post_machined_via_kicad11.ipc.bin"
);
/// KiCad's stock 1x03 header: pads 1 and 2 are those of the 1x02 that `J1` is.
const PIN_HEADER: &str = include_str!(
    "../../../../../copperpour-core/tests/fixtures/pin_functions_pinheader_1x03_p2.54mm_vertical_kicad10.kicad_mod"
);

fn captured<M: Message + Default>(name: &str) -> Vec<M> {
    kiapi::common::commands::GetItemsResponse::decode(POST_MACHINED)
        .unwrap()
        .items
        .iter()
        .filter(|item| builders::any_is(item, name))
        .map(|item| M::decode(item.value.as_slice()).unwrap())
        .collect()
}

fn j1() -> board::FootprintInstance {
    let mut j1: Vec<board::FootprintInstance> = captured("kiapi.board.types.FootprintInstance");
    assert_eq!(j1.len(), 1);
    let mut j1 = j1.remove(0);
    // The captured board names the footprint without its library.
    let id = j1.definition.as_mut().unwrap().id.as_mut().unwrap();
    id.library_nickname = "Connector_PinHeader_2.54mm".into();
    j1
}

fn header() -> LibraryFootprint {
    parse_library_footprint(
        "Connector_PinHeader_2.54mm:PinHeader_1x02_P2.54mm_Vertical",
        PIN_HEADER,
    )
    .unwrap()
}

fn refresh(
    current: &board::FootprintInstance,
    library: &LibraryFootprint,
) -> Result<board::FootprintInstance> {
    let prepared = build_updated_instance(
        current,
        library,
        CopperStack::new(2).unwrap(),
        &BTreeMap::new(),
        &BTreeSet::new(),
        Resets::default(),
    )?;
    Ok(board::FootprintInstance::decode(
        prepared.item.value.as_slice(),
    )?)
}

fn edit_pad(instance: &mut board::FootprintInstance, number: &str, edit: impl Fn(&mut board::Pad)) {
    for item in &mut instance.definition.as_mut().unwrap().items {
        if builders::any_is(item, "kiapi.board.types.Pad") {
            let mut pad = board::Pad::decode(item.value.as_slice()).unwrap();
            if pad.number == number {
                edit(&mut pad);
                item.value = pad.encode_to_vec();
            }
        }
    }
}

type Machining = Option<board::PostMachiningProperties>;

fn machining(instance: &board::FootprintInstance, number: &str) -> (Machining, Machining) {
    let pad = decoded_pads(instance)
        .into_iter()
        .find(|pad| pad.number == number)
        .unwrap();
    let stack = pad.pad_stack.unwrap();
    (stack.front_post_machining, stack.back_post_machining)
}

#[test]
fn a_refresh_keeps_a_pads_post_machining() {
    let front = j1();
    let (counterbore, none) = machining(&front, "1");
    assert!(counterbore.unwrap().depth.is_some() && none.is_none());
    assert_eq!(machining(&front, "2"), (None, None));
    let countersink = captured::<board::Via>("kiapi.board.types.Via")
        .into_iter()
        .find_map(|via| via.pad_stack.unwrap().back_post_machining);
    assert!(countersink.is_some());
    let mut back = j1();
    edit_pad(&mut back, "1", |pad| {
        let stack = pad.pad_stack.as_mut().unwrap();
        stack.front_post_machining = None;
        stack.back_post_machining = countersink;
    });

    for (placed, expected) in [(front, (counterbore, None)), (back, (None, countersink))] {
        let updated = refresh(&placed, &header()).unwrap();
        assert_eq!(machining(&updated, "1"), expected);
        assert_eq!(machining(&updated, "2"), (None, None));
    }
}

#[test]
fn a_refresh_that_cannot_keep_post_machining_is_refused() {
    let refused = |placed: &board::FootprintInstance, library: &LibraryFootprint, why: &str| {
        let error = refresh(placed, library).expect_err(why).to_string();
        assert!(error.contains(why), "{error}");
    };
    let mut placed = j1();
    edit_pad(&mut placed, "1", |pad| pad.net = None);

    for drill in [Some(1.2), None] {
        let mut library = header();
        library.pads[0].drill_x = drill;
        library.pads[0].drill_y = drill;
        refused(&placed, &library, "changes the hole of pad 1");
    }

    let mut library = header();
    assert_eq!(library.pads[0].number, "1");
    library.pads.remove(0);
    library.pad_properties.remove(0);
    library.pad_zones.remove(0);
    library.pad_margins.remove(0);
    refused(
        &placed,
        &library,
        "removes pad 1, which holds KiCad 11 data",
    );

    // Pad 2 is plain, so the machined pad comes first, then last.
    for (from, to) in [("2", "1"), ("1", "2")] {
        let mut shared = placed.clone();
        edit_pad(&mut shared, from, |pad| {
            pad.net = None;
            pad.number = to.to_string();
        });
        edit_pad(&mut shared, to, |pad| pad.net = None);
        refused(&shared, &header(), "conflicting KiCad 11 post-machining");
        shared.definition.as_mut().unwrap().items.reverse();
        refused(&shared, &header(), "conflicting KiCad 11 post-machining");
    }
}

#[test]
fn a_post_machined_pad_is_read_back_after_the_update() {
    let expected_pads = |placed: &board::FootprintInstance| {
        build_updated_instance(
            placed,
            &header(),
            CopperStack::new(2).unwrap(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            Resets::default(),
        )
        .unwrap()
        .expected_pads
    };
    let mut placed = j1();
    assert!(expected_pads(&placed).is_some());
    edit_pad(&mut placed, "1", |pad| {
        pad.pad_stack.as_mut().unwrap().front_post_machining = None;
    });
    assert!(expected_pads(&placed).is_none());
}

/// KiCad's pad dialog writes this mode for each drilled pad it saves.
#[test]
fn a_pad_marked_as_not_post_machined_has_nothing_to_keep() {
    let plain = Some(board::PostMachiningProperties {
        mode: board::ViaDrillPostMachiningMode::VdpmNotPostMachined as i32,
        ..Default::default()
    });
    let mut placed = j1();
    edit_pad(&mut placed, "1", |pad| {
        let stack = pad.pad_stack.as_mut().unwrap();
        stack.front_post_machining = plain;
        stack.back_post_machining = plain;
    });
    let mut library = header();
    library.pads[0].drill_x = Some(1.2);
    library.pads[0].drill_y = Some(1.2);
    let updated = refresh(&placed, &library).unwrap();
    assert_eq!(machining(&updated, "1"), (None, None));
}

fn property() -> Vec<common::CustomProperty> {
    vec![common::CustomProperty {
        key: "k".into(),
        value: "v".into(),
    }]
}

fn with_child(child: prost_types::Any) -> board::FootprintInstance {
    let mut placed = j1();
    placed.definition.as_mut().unwrap().items.push(child);
    placed
}

fn ellipse(geometry: common::graphic_shape::Geometry) -> prost_types::Any {
    let mut graphic = builders::board_segment("F.SilkS", 0.12, 0.0, 0.0, 1.0, 0.0);
    graphic.shape.as_mut().unwrap().geometry = Some(geometry);
    builders::pack_any(&graphic, "kiapi.board.types.BoardGraphicShape")
}

fn image(edit: impl Fn(&mut board::ReferenceImage)) -> prost_types::Any {
    let mut image = board::ReferenceImage::default();
    edit(&mut image);
    builders::pack_any(&image, "kiapi.board.types.ReferenceImage")
}

fn table(edit: impl Fn(&mut board::Table)) -> prost_types::Any {
    let mut table = board::Table {
        cells: vec![board::TableCell {
            text_box: Some(Default::default()),
            ..Default::default()
        }],
        ..Default::default()
    };
    edit(&mut table);
    builders::pack_any(&table, "kiapi.board.types.Table")
}

#[test]
fn a_refresh_that_would_drop_a_child_with_kicad_11_data_is_refused() {
    use common::graphic_shape::Geometry;

    let dimension = board::Dimension {
        custom_properties: property(),
        ..Default::default()
    };
    let barcode = board::Barcode {
        custom_properties: property(),
        ..Default::default()
    };
    let group = board::Group {
        custom_properties: property(),
        ..Default::default()
    };
    let cases = [
        (
            ellipse(Geometry::Ellipse(Default::default())),
            "graphic data",
        ),
        (
            ellipse(Geometry::EllipseArc(Default::default())),
            "graphic data",
        ),
        (
            builders::pack_any(&dimension, "kiapi.board.types.Dimension"),
            "dimension custom properties",
        ),
        (
            builders::pack_any(&barcode, "kiapi.board.types.Barcode"),
            "barcode custom properties",
        ),
        (
            builders::pack_any(&group, "kiapi.board.types.Group"),
            "group custom properties",
        ),
        (
            image(|image| image.custom_properties = property()),
            "reference-image data",
        ),
        (
            image(|image| {
                image.orientation = Some(common::Angle {
                    value_degrees: 90.0,
                })
            }),
            "reference-image data",
        ),
        (
            image(|image| image.opacity = Some(0.5)),
            "reference-image data",
        ),
        (
            table(|table| table.custom_properties = property()),
            "table custom properties",
        ),
        (
            table(|table| table.cells[0].custom_properties = property()),
            "table custom properties",
        ),
        (
            table(|table| {
                table.cells[0].text_box.as_mut().unwrap().custom_properties = property();
            }),
            "table custom properties",
        ),
    ];
    for (child, held) in cases {
        let error = refresh(&with_child(child), &header())
            .expect_err(held)
            .to_string();
        assert!(
            error.contains(&format!("footprint 'J1' holds KiCad 11 {held}")),
            "{error}"
        );
    }

    // What KiCad 11 sends for an image nobody turned or faded.
    let plain = image(|image| {
        image.orientation = Some(Default::default());
        image.opacity = Some(1.0);
    });
    refresh(&with_child(plain), &header()).unwrap();
}

/// The refresh replaces a field the library has too, and keeps one that only
/// the placed footprint has as it is.
#[test]
fn a_refresh_refuses_a_field_with_kicad_11_data_only_if_it_replaces_it() {
    const SHARED: &str = "KiLib_Generator";
    let fields = |placed: &board::FootprintInstance| -> Vec<board::Field> {
        let items = &placed.definition.as_ref().unwrap().items;
        items
            .iter()
            .filter(|item| builders::any_is(item, "kiapi.board.types.Field"))
            .map(|item| board::Field::decode(item.value.as_slice()).unwrap())
            .collect()
    };
    let mut library = header();
    assert!(library.properties.iter().any(|field| field.name == SHARED));
    // Another hole, so that there is something to send.
    library.pads[1].drill_x = Some(1.2);
    library.pads[1].drill_y = Some(1.2);

    let on_field: fn(&mut board::Field) = |field| field.custom_properties = property();
    let on_text: fn(&mut board::Field) = |field| {
        field.text.as_mut().unwrap().custom_properties = property();
    };
    for hold in [on_field, on_text] {
        let mut note = field("Note", "abc", 0.0, 0.0, false);
        hold(&mut note);
        let placed = with_child(builders::pack_any(&note, "kiapi.board.types.Field"));
        let updated = refresh(&placed, &library).unwrap();
        assert!(fields(&updated).contains(&note), "{:?}", fields(&updated));

        let mut placed = j1();
        let mut shared = fields(&placed)
            .into_iter()
            .find(|field| field.name == SHARED)
            .unwrap();
        hold(&mut shared);
        let items = &mut placed.definition.as_mut().unwrap().items;
        items.retain(|item| !builders::any_is(item, "kiapi.board.types.Field"));
        items.push(builders::pack_any(&shared, "kiapi.board.types.Field"));
        let error = refresh(&placed, &library).unwrap_err().to_string();
        assert!(
            error.contains("footprint 'J1' holds KiCad 11 field custom properties"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn the_served_plan_names_the_kicad_11_data_it_will_not_drop() {
    let placed = with_child(ellipse(common::graphic_shape::Geometry::Ellipse(
        Default::default(),
    )));
    let plan = super::kicad_11_graphics::plan(&placed.encode_to_vec(), PIN_HEADER).await;
    let diagnostic = &plan["diagnostics"][0];
    assert_eq!(diagnostic["code"], "footprint_update_conflict", "{plan}");
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("footprint 'J1' holds KiCad 11 graphic data"),
        "{plan}"
    );
}

/// KiCad 10 sends the size, depth and angle of a pad's post-machining as
/// numbers, which the vendored protocol cannot decode, so no rebuilt pad has
/// them. Without the plan's refusal, only the apply would say so.
#[tokio::test]
async fn the_served_plan_refuses_to_drop_kicad_10_post_machining() {
    use prost::encoding::{bytes, int32};

    let mut kicad_10 = j1();
    for item in &mut kicad_10.definition.as_mut().unwrap().items {
        if !builders::any_is(item, "kiapi.board.types.Pad") {
            continue;
        }
        let mut pad = board::Pad::decode(item.value.as_slice()).unwrap();
        let mut stack = pad.pad_stack.take().unwrap();
        let Some(machining) = stack.front_post_machining.take() else {
            continue;
        };
        let mut numbers = Vec::new();
        int32::encode(1, &machining.mode, &mut numbers);
        int32::encode(2, &2_000_000, &mut numbers);
        int32::encode(3, &400_000, &mut numbers);
        let mut stack = stack.encode_to_vec();
        bytes::encode(12, &numbers, &mut stack);
        item.value = pad.encode_to_vec();
        bytes::encode(6, &stack, &mut item.value);
    }
    for (placed, version, status) in [
        (j1(), (11, 0, 0), "ready"),
        (kicad_10, (10, 0, 8), "conflict"),
    ] {
        let (_temp, board) = library_project(
            "Connector_PinHeader_2.54mm",
            "PinHeader_1x02_P2.54mm_Vertical",
            PIN_HEADER,
        );
        let item = builders::pack_any(&placed, "kiapi.board.types.FootprintInstance");
        let mock = spawn_planner_mock_on(&board, vec![item], false, true, version);
        let handler = served(mock.kicad.address()).await;
        let plan = result_json(&served_call(&handler, json!({ "board": board })).await);
        assert_eq!(plan["status"], status, "{plan}");
        if status == "conflict" {
            let diagnostic = &plan["diagnostics"][0];
            assert_eq!(diagnostic["code"], "footprint_update_conflict", "{plan}");
            assert_eq!(diagnostic["reference"], "J1", "{plan}");
            let message = diagnostic["message"].as_str().unwrap();
            assert!(message.contains("field 6.12."), "{plan}");
            assert!(message.contains("Make the change in KiCad"), "{plan}");
        }
    }
}

/// It is not sent, so it loses nothing, and must not stop the refresh of the
/// footprints that need one.
#[tokio::test]
async fn a_footprint_that_matches_its_library_plans_nothing_whatever_it_holds() {
    use super::kicad_11_graphics::*;

    fn edit<M: Message + Default>(item: &mut prost_types::Any, edit: impl Fn(&mut M)) {
        let mut message = M::decode(item.value.as_slice()).unwrap();
        edit(&mut message);
        item.value = message.encode_to_vec();
    }
    let mut edited = BTreeSet::new();
    let mut hold_kicad_11_data = |capture: &[u8]| {
        let mut placed = decode_captured_footprint(capture);
        for item in &mut placed.definition.as_mut().unwrap().items {
            let name = item.type_url.rsplit('.').next().unwrap().to_string();
            match name.as_str() {
                "Pad" => edit(item, |pad: &mut board::Pad| {
                    pad.custom_properties = property();
                    pad.sim_electrical_type = board::PadSimElectricalType::PsetSink as i32;
                }),
                "BoardGraphicShape" => edit(item, |graphic: &mut board::BoardGraphicShape| {
                    graphic.custom_properties = property();
                    graphic.shape.as_mut().unwrap().end_ending = Some(Default::default());
                }),
                "BoardText" => edit(item, |text: &mut board::BoardText| {
                    text.custom_properties = property();
                }),
                "Field" => edit(item, |field: &mut board::Field| {
                    field.custom_properties = property();
                    field.text.as_mut().unwrap().custom_properties = property();
                }),
                "Zone" => edit(item, |zone: &mut board::Zone| {
                    zone.custom_properties = property();
                }),
                _ => continue,
            }
            edited.insert(name);
        }
        placed.encode_to_vec()
    };
    let captures = [
        (OSCILLATOR_FRONT_30, OSCILLATOR),
        (HIROSE_FRONT_180, HIROSE),
        (ATPAK_FRONT_37, ATPAK),
    ]
    .map(|(capture, source)| (hold_kicad_11_data(capture), source));
    for name in ["BoardGraphicShape", "BoardText", "Field", "Pad", "Zone"] {
        assert!(edited.contains(name), "the capture has no {name}");
    }
    for (placed, source) in &captures {
        let unchanged = plan(placed, source).await;
        assert_eq!(unchanged["status"], "noop", "{unchanged}");
        assert_eq!(
            unchanged["coverage"]["unchanged"]["planned"], 1,
            "{unchanged}"
        );
    }

    let moved = OSCILLATOR.replacen("(width 0.12)", "(width 0.13)", 1);
    assert_ne!(moved, OSCILLATOR);
    let changed = plan(&captures[0].0, &moved).await;
    assert_eq!(
        changed["diagnostics"][0]["code"], "footprint_update_conflict",
        "{changed}"
    );
}

/// A replacement drops the placed footprint's fields, which is not a licence to
/// drop what KiCad 11 attached to one.
#[test]
fn a_replacement_refuses_a_field_with_kicad_11_data() {
    let replace = |placed: &board::FootprintInstance| {
        super::super::apply::replace_footprint(
            placed,
            &ReplacementFootprint(header()),
            2,
            &BTreeMap::new(),
            FootprintZoneFrame::Board,
        )
    };
    let mut note = field("Note", "abc", 0.0, 0.0, false);
    let pack = |note: &board::Field| builders::pack_any(note, "kiapi.board.types.Field");
    replace(&with_child(pack(&note))).unwrap();
    note.custom_properties = property();
    let error = replace(&with_child(pack(&note))).unwrap_err().to_string();
    assert!(
        error.contains("KiCad 11 field custom properties"),
        "{error}"
    );
}
