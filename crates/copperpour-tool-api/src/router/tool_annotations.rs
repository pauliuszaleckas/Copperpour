//! MCP `ToolAnnotations` derived from [`super::call_tool_policy`].
//!
//! Server-side authorization remains owned by [`super::call_tool_policy`].
//! Annotations emitted here are advisory hints for MCP hosts:
//!
//! - A tool receives `readOnlyHint: true` if and only if
//!   [`call_tool_policy::is_read_only`] returns `true` (meaning it is on
//!   [`call_tool_policy::READ_ONLY_TOOLS`] or
//!   [`call_tool_policy::READ_ONLY_META_TOOLS`]).
//! - Every other classified tool has an audited entry in
//!   [`NON_READ_ONLY_ANNOTATIONS`] specifying `destructiveHint`,
//!   `idempotentHint`, and `openWorldHint`.
//!   `destructiveHint` follows the MCP definition, where `false` promises
//!   only additive updates. It is `true` when any mode of the tool deletes or
//!   replaces something already in a design, library, configuration or
//!   caller-named output file. Changing a stored value counts, and a position,
//!   rotation or side is a stored value, so a move is destructive. It is
//!   `false` for a tool that only adds, or that touches only session state,
//!   editor selection or Copperpour's own temporary files.
//!   `idempotentHint` is `true` only when repeating the same call changes
//!   nothing more. Relative moves and swaps are not idempotent.
//! - Any unlisted name fails closed to conservative MCP defaults
//!   (`readOnlyHint: false`, `destructiveHint: true`, `idempotentHint: false`,
//!   `openWorldHint: true`).

use super::call_tool_policy;
use crate::mcp::protocol::ToolAnnotations;

/// Behavioral hints for a tool that is not on the audited read-only lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NonReadOnlyHints {
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}

const READ_LIKE_LOCAL: NonReadOnlyHints = NonReadOnlyHints {
    destructive: false,
    idempotent: true,
    open_world: false,
};

const OPEN_WORLD_READ_LIKE: NonReadOnlyHints = NonReadOnlyHints {
    destructive: false,
    idempotent: true,
    open_world: true,
};

const ADDITIVE: NonReadOnlyHints = NonReadOnlyHints {
    destructive: false,
    idempotent: false,
    open_world: false,
};

const NON_DESTRUCTIVE_IDEMPOTENT: NonReadOnlyHints = NonReadOnlyHints {
    destructive: false,
    idempotent: true,
    open_world: false,
};

const DESTRUCTIVE: NonReadOnlyHints = NonReadOnlyHints {
    destructive: true,
    idempotent: false,
    open_world: false,
};

const DESTRUCTIVE_IDEMPOTENT: NonReadOnlyHints = NonReadOnlyHints {
    destructive: true,
    idempotent: true,
    open_world: false,
};

const OPEN_WORLD_DESTRUCTIVE: NonReadOnlyHints = NonReadOnlyHints {
    destructive: true,
    idempotent: false,
    open_world: true,
};

const OPEN_WORLD_DESTRUCTIVE_IDEMPOTENT: NonReadOnlyHints = NonReadOnlyHints {
    destructive: true,
    idempotent: true,
    open_world: true,
};

/// Audited annotations for every tool outside `READ_ONLY_TOOLS` and
/// `READ_ONLY_META_TOOLS` (sorted alphabetically).
///
/// The contract test in this module checks exact set equality with
/// `OTHER_TOOLS ∪ SESSION_META_TOOLS ∪ ISSUE_REPORTING_META_TOOLS ∪
/// NEVER_THROUGH_CALL_TOOL`.
pub const NON_READ_ONLY_ANNOTATIONS: &[(&str, NonReadOnlyHints)] = &[
    ("add_board_outline", ADDITIVE),
    ("add_board_text", ADDITIVE),
    ("add_bus", ADDITIVE),
    ("add_bus_entry", ADDITIVE),
    ("add_component_annotation", DESTRUCTIVE_IDEMPOTENT),
    ("add_copper_pour", ADDITIVE),
    ("add_design_rule", ADDITIVE),
    ("add_drc_exclusion", ADDITIVE),
    ("add_fastener_keepouts", ADDITIVE),
    ("add_hierarchical_sheet", ADDITIVE),
    ("add_junction", NON_DESTRUCTIVE_IDEMPOTENT),
    ("add_layer", ADDITIVE),
    ("add_mounting_hole", ADDITIVE),
    ("add_net", NON_DESTRUCTIVE_IDEMPOTENT),
    ("add_no_connect", ADDITIVE),
    ("add_power_symbol", ADDITIVE),
    ("add_rule_area", ADDITIVE),
    ("add_schematic_component", ADDITIVE),
    ("add_schematic_connection", ADDITIVE),
    ("add_schematic_net_label", ADDITIVE),
    ("add_schematic_shapes", ADDITIVE),
    ("add_schematic_table", ADDITIVE),
    ("add_schematic_text", ADDITIVE),
    ("add_sheet_pin", ADDITIVE),
    ("add_stackup_table", ADDITIVE),
    ("add_symbol_pin", ADDITIVE),
    ("add_via", ADDITIVE),
    ("add_wire", ADDITIVE),
    ("add_zone", ADDITIVE),
    ("align_components", DESTRUCTIVE_IDEMPOTENT),
    ("annotate_schematic", DESTRUCTIVE_IDEMPOTENT),
    ("apply_copper", DESTRUCTIVE),
    ("apply_pcb_design_block", DESTRUCTIVE),
    ("apply_schematic_cleanup", DESTRUCTIVE),
    ("apply_schematic_split", DESTRUCTIVE),
    ("apply_specctra_ses", DESTRUCTIVE),
    ("apply_template", ADDITIVE),
    ("assign_net_to_class", DESTRUCTIVE_IDEMPOTENT),
    ("audit_reference_planes", READ_LIKE_LOCAL),
    ("auto_place_from_schematic", DESTRUCTIVE),
    ("autoplace_schematic_fields", DESTRUCTIVE),
    ("batch_add_bus", ADDITIVE),
    ("batch_add_junction", NON_DESTRUCTIVE_IDEMPOTENT),
    ("batch_add_no_connect", ADDITIVE),
    ("batch_add_power_symbol", ADDITIVE),
    ("batch_add_schematic_net_label", ADDITIVE),
    ("batch_add_wire", ADDITIVE),
    ("batch_connect_pins", ADDITIVE),
    ("batch_connect_to_net", ADDITIVE),
    ("batch_delete", DESTRUCTIVE_IDEMPOTENT),
    ("batch_delete_no_connect", DESTRUCTIVE_IDEMPOTENT),
    ("batch_delete_schematic_components", DESTRUCTIVE_IDEMPOTENT),
    ("batch_delete_schematic_wire", DESTRUCTIVE_IDEMPOTENT),
    ("batch_edit_schematic_components", DESTRUCTIVE_IDEMPOTENT),
    ("batch_place_components", ADDITIVE),
    ("batch_rotate_labels", DESTRUCTIVE_IDEMPOTENT),
    ("bulk_move_schematic_components", DESTRUCTIVE),
    // Conservative: can dispatch any tool when `call_tool_allow_writes = true`.
    ("call_tool", OPEN_WORLD_DESTRUCTIVE),
    ("check_freerouting", READ_LIKE_LOCAL),
    ("compare_visual_baseline", READ_LIKE_LOCAL),
    ("connect_passthrough", ADDITIVE),
    ("connect_pins", ADDITIVE),
    ("connect_pins_to_bus", ADDITIVE),
    ("connect_to_net", ADDITIVE),
    ("copy_routing_pattern", ADDITIVE),
    ("copy_symbol", ADDITIVE),
    ("create_3d_model", ADDITIVE),
    // `replace_existing` can overwrite an existing `.kicad_mod` file.
    ("create_footprint", DESTRUCTIVE),
    ("create_netclass", DESTRUCTIVE_IDEMPOTENT),
    ("create_project", ADDITIVE),
    ("create_schematic", ADDITIVE),
    ("create_symbol", ADDITIVE),
    ("delete_component", DESTRUCTIVE_IDEMPOTENT),
    ("delete_custom_rule", DESTRUCTIVE_IDEMPOTENT),
    ("delete_footprint", DESTRUCTIVE_IDEMPOTENT),
    ("delete_graphics", DESTRUCTIVE_IDEMPOTENT),
    ("delete_netclass", DESTRUCTIVE_IDEMPOTENT),
    ("delete_no_connect", DESTRUCTIVE_IDEMPOTENT),
    ("delete_routing", DESTRUCTIVE_IDEMPOTENT),
    ("delete_schematic_component", DESTRUCTIVE_IDEMPOTENT),
    ("delete_schematic_net_label", DESTRUCTIVE_IDEMPOTENT),
    ("delete_schematic_text", DESTRUCTIVE_IDEMPOTENT),
    ("delete_schematic_wire", DESTRUCTIVE_IDEMPOTENT),
    ("delete_sheet", DESTRUCTIVE_IDEMPOTENT),
    ("delete_sheet_pin", DESTRUCTIVE_IDEMPOTENT),
    ("delete_symbol", DESTRUCTIVE_IDEMPOTENT),
    ("delete_symbol_pin", DESTRUCTIVE_IDEMPOTENT),
    ("delete_trace", DESTRUCTIVE_IDEMPOTENT),
    ("delete_tuning_profile", DESTRUCTIVE_IDEMPOTENT),
    ("delete_via", DESTRUCTIVE_IDEMPOTENT),
    ("delete_zone", DESTRUCTIVE_IDEMPOTENT),
    ("derive_symbol", ADDITIVE),
    ("discard_pending_reports", DESTRUCTIVE_IDEMPOTENT),
    ("downgrade_design", ADDITIVE),
    // HTTP GitHub feed; `force: true` overwrites local DB.
    (
        "download_jlcpcb_database",
        OPEN_WORLD_DESTRUCTIVE_IDEMPOTENT,
    ),
    ("duplicate_component", ADDITIVE),
    ("duplicate_sheet", ADDITIVE),
    ("edit_board_footprint_graphic", DESTRUCTIVE_IDEMPOTENT),
    ("edit_board_text", DESTRUCTIVE_IDEMPOTENT),
    ("edit_component", DESTRUCTIVE_IDEMPOTENT),
    ("edit_footprint_field", DESTRUCTIVE_IDEMPOTENT),
    ("edit_footprint_pad", DESTRUCTIVE_IDEMPOTENT),
    // Accepts `remove_fields` and replaces existing field values.
    ("edit_schematic_component", DESTRUCTIVE_IDEMPOTENT),
    ("edit_schematic_table", DESTRUCTIVE_IDEMPOTENT),
    ("edit_schematic_text", DESTRUCTIVE_IDEMPOTENT),
    ("edit_sheet", DESTRUCTIVE_IDEMPOTENT),
    ("edit_sheet_pin", DESTRUCTIVE_IDEMPOTENT),
    ("edit_symbol_pin", DESTRUCTIVE_IDEMPOTENT),
    // One call can swap two pin numbers, so repeating it swaps them back.
    ("edit_symbol_pins", DESTRUCTIVE),
    // LCSC HTTPS API fallback; `overwrite_existing: true` replaces Datasheet fields.
    ("enrich_datasheets", OPEN_WORLD_DESTRUCTIVE_IDEMPOTENT),
    ("exchange_schematic_wires_and_labels", DESTRUCTIVE),
    ("expand_copper_layers", ADDITIVE),
    // Exports/renders may overwrite existing files at caller-chosen output paths.
    ("export_3d", DESTRUCTIVE_IDEMPOTENT),
    ("export_bom", DESTRUCTIVE_IDEMPOTENT),
    ("export_dxf", DESTRUCTIVE_IDEMPOTENT),
    ("export_gencad", DESTRUCTIVE_IDEMPOTENT),
    ("export_gerber", DESTRUCTIVE_IDEMPOTENT),
    ("export_interactive_bom", DESTRUCTIVE_IDEMPOTENT),
    ("export_ipc2581", DESTRUCTIVE_IDEMPOTENT),
    ("export_manufacturing_package", DESTRUCTIVE_IDEMPOTENT),
    ("export_netlist", DESTRUCTIVE_IDEMPOTENT),
    ("export_odb", DESTRUCTIVE_IDEMPOTENT),
    ("export_pdf", DESTRUCTIVE_IDEMPOTENT),
    ("export_position_file", DESTRUCTIVE_IDEMPOTENT),
    ("export_schematic_pdf", DESTRUCTIVE_IDEMPOTENT),
    ("export_schematic_svg", DESTRUCTIVE_IDEMPOTENT),
    ("export_specctra_dsn", DESTRUCTIVE_IDEMPOTENT),
    ("export_svg", DESTRUCTIVE_IDEMPOTENT),
    ("fix_connectivity", DESTRUCTIVE_IDEMPOTENT),
    ("flip_component", DESTRUCTIVE_IDEMPOTENT),
    // Uploads board/BOM/CPL to EasyEDA/JLCPCB order endpoint.
    ("generate_jlcpcb_order_link", OPEN_WORLD_DESTRUCTIVE),
    ("generate_netlist", DESTRUCTIVE_IDEMPOTENT),
    ("get_board_2d_view", READ_LIKE_LOCAL),
    // LCSC HTTPS API fallback, no local design mutation.
    ("get_datasheet_url", OPEN_WORLD_READ_LIKE),
    // `sync_live_board: true` saves the live board, `live_board: true` replaces markers, and `output` writes JSON.
    ("get_drc_violations", DESTRUCTIVE_IDEMPOTENT),
    ("get_effective_config", READ_LIKE_LOCAL),
    ("get_schematic_view", READ_LIKE_LOCAL),
    ("group_components", DESTRUCTIVE_IDEMPOTENT),
    ("import_design", ADDITIVE),
    // EasyEDA HTTPS API + 3D models; re-import replaces existing footprint/symbol.
    ("import_jlcpcb_part", OPEN_WORLD_DESTRUCTIVE),
    ("import_sheet_pins", NON_DESTRUCTIVE_IDEMPOTENT),
    ("import_svg_logo", ADDITIVE),
    ("launch_kicad_ui", ADDITIVE),
    ("list_design_rules", READ_LIKE_LOCAL),
    ("list_drc_exclusions", READ_LIKE_LOCAL),
    ("list_net_lengths", READ_LIKE_LOCAL),
    ("load_project_config", READ_LIKE_LOCAL),
    ("load_toolset", NON_DESTRUCTIVE_IDEMPOTENT),
    ("load_user_config", READ_LIKE_LOCAL),
    // `kicad_orientation` normalizes `(rotation, mirror)`, so repeating can change orientation again.
    ("mirror_schematic_component", DESTRUCTIVE),
    ("modify_trace", DESTRUCTIVE_IDEMPOTENT),
    ("move_component", DESTRUCTIVE_IDEMPOTENT),
    ("move_connected", DESTRUCTIVE_IDEMPOTENT),
    ("move_labels_by_offset", DESTRUCTIVE),
    ("move_region", DESTRUCTIVE),
    ("move_schematic_component", DESTRUCTIVE_IDEMPOTENT),
    ("move_schematic_label", DESTRUCTIVE_IDEMPOTENT),
    ("move_schematic_objects_between_sheets", DESTRUCTIVE),
    ("move_sheet", DESTRUCTIVE_IDEMPOTENT),
    ("move_via", DESTRUCTIVE_IDEMPOTENT),
    ("mutate_editor_selection", ADDITIVE),
    ("open_board", NON_DESTRUCTIVE_IDEMPOTENT),
    ("open_schematic_viewer", NON_DESTRUCTIVE_IDEMPOTENT),
    ("place_component", ADDITIVE),
    ("place_component_array", ADDITIVE),
    ("place_decoupling_caps", DESTRUCTIVE),
    ("plan_bga_fanout", ADDITIVE),
    ("refill_zones", DESTRUCTIVE_IDEMPOTENT),
    ("refine_placement_force_directed", DESTRUCTIVE),
    ("register_footprint_library", DESTRUCTIVE_IDEMPOTENT),
    ("register_symbol_library", DESTRUCTIVE_IDEMPOTENT),
    ("reload_server", DESTRUCTIVE),
    ("remove_drc_exclusion", DESTRUCTIVE_IDEMPOTENT),
    ("rename_footprint", DESTRUCTIVE),
    ("rename_project", DESTRUCTIVE),
    ("rename_schematic_net_label", DESTRUCTIVE),
    ("rename_symbol", DESTRUCTIVE),
    ("render_board_png", DESTRUCTIVE_IDEMPOTENT),
    ("render_schematic_png", DESTRUCTIVE_IDEMPOTENT),
    ("renumber_sheet_pages", DESTRUCTIVE_IDEMPOTENT),
    ("repair_corrupted_footprints", DESTRUCTIVE_IDEMPOTENT),
    ("repair_instance_metadata", DESTRUCTIVE_IDEMPOTENT),
    // By default replaces the routing inside each target's area.
    ("repeat_layout", DESTRUCTIVE),
    ("replace_board_outline", DESTRUCTIVE_IDEMPOTENT),
    ("replace_component", DESTRUCTIVE_IDEMPOTENT),
    // Sends Sentry event(s); `always_send: true` updates config and `pending_ids` clears local pending reports.
    ("report_issue", OPEN_WORLD_DESTRUCTIVE),
    ("reset_schematic_field_positions", DESTRUCTIVE_IDEMPOTENT),
    ("rotate_component", DESTRUCTIVE_IDEMPOTENT),
    // `kicad_orientation` normalizes `(rotation, mirror)`, so repeating can change orientation again.
    ("rotate_schematic_component", DESTRUCTIVE),
    ("rotate_schematic_label", DESTRUCTIVE_IDEMPOTENT),
    ("route_differential_pair", ADDITIVE),
    ("route_pad_to_pad", ADDITIVE),
    ("route_specctra_dsn", ADDITIVE),
    ("route_trace", ADDITIVE),
    ("run_design_review", READ_LIKE_LOCAL),
    // `sync_live_board: true` saves the live board, `live_board: true` replaces markers, and `output` writes JSON.
    ("run_drc", DESTRUCTIVE_IDEMPOTENT),
    ("run_erc", DESTRUCTIVE_IDEMPOTENT),
    ("save_pcb_design_block", DESTRUCTIVE_IDEMPOTENT),
    ("save_project", DESTRUCTIVE_IDEMPOTENT),
    ("save_project_config", DESTRUCTIVE_IDEMPOTENT),
    ("save_user_config", DESTRUCTIVE_IDEMPOTENT),
    ("set_active_layer", NON_DESTRUCTIVE_IDEMPOTENT),
    ("set_board_layer_name", DESTRUCTIVE_IDEMPOTENT),
    ("set_board_page", DESTRUCTIVE_IDEMPOTENT),
    ("set_board_size", DESTRUCTIVE_IDEMPOTENT),
    ("set_board_stackup", DESTRUCTIVE_IDEMPOTENT),
    ("set_board_title_block", DESTRUCTIVE_IDEMPOTENT),
    ("set_component_placements", DESTRUCTIVE_IDEMPOTENT),
    ("set_custom_rule", DESTRUCTIVE_IDEMPOTENT),
    ("set_design_rules", DESTRUCTIVE_IDEMPOTENT),
    ("set_drc_severity", DESTRUCTIVE_IDEMPOTENT),
    ("set_erc_severity", DESTRUCTIVE_IDEMPOTENT),
    ("set_footprint_field", DESTRUCTIVE_IDEMPOTENT),
    ("set_footprint_field_style", DESTRUCTIVE_IDEMPOTENT),
    ("set_footprint_graphics", DESTRUCTIVE),
    ("set_footprint_metadata", DESTRUCTIVE_IDEMPOTENT),
    ("set_footprint_models", DESTRUCTIVE),
    ("set_footprint_rule_areas", DESTRUCTIVE),
    ("set_layer_constraints", DESTRUCTIVE_IDEMPOTENT),
    ("set_pad_net", DESTRUCTIVE_IDEMPOTENT),
    ("set_placed_footprint_models", DESTRUCTIVE),
    ("set_predefined_sizes", DESTRUCTIVE_IDEMPOTENT),
    ("set_routing_lock", DESTRUCTIVE_IDEMPOTENT),
    ("set_routing_net", DESTRUCTIVE_IDEMPOTENT),
    ("set_schematic_page", DESTRUCTIVE_IDEMPOTENT),
    ("set_schematic_title_block", DESTRUCTIVE_IDEMPOTENT),
    ("set_solder_mask_settings", DESTRUCTIVE_IDEMPOTENT),
    ("set_symbol_graphics", DESTRUCTIVE),
    ("set_symbol_properties", DESTRUCTIVE_IDEMPOTENT),
    ("set_teardrop_settings", DESTRUCTIVE_IDEMPOTENT),
    ("set_tuning_profile", DESTRUCTIVE_IDEMPOTENT),
    // Replaces existing via positions; supports relative offset (non-idempotent).
    ("set_via_positions", DESTRUCTIVE),
    ("set_visual_baseline", DESTRUCTIVE_IDEMPOTENT),
    ("snapshot_project", ADDITIVE),
    // Deletes the wire and adds its two halves.
    ("split_wire_at_point", DESTRUCTIVE),
    ("transform_pcb_items", DESTRUCTIVE),
    ("unload_toolset", NON_DESTRUCTIVE_IDEMPOTENT),
    ("unregister_footprint_library", DESTRUCTIVE_IDEMPOTENT),
    ("unregister_symbol_library", DESTRUCTIVE_IDEMPOTENT),
    ("update_footprints_from_library", DESTRUCTIVE_IDEMPOTENT),
    ("update_pcb_from_schematic", DESTRUCTIVE_IDEMPOTENT),
    ("update_symbols_from_library", DESTRUCTIVE_IDEMPOTENT),
    ("upgrade_library", DESTRUCTIVE_IDEMPOTENT),
    ("validate_for_manufacturing", DESTRUCTIVE_IDEMPOTENT),
];

/// MCP `ToolAnnotations` for `name`.
///
/// Only tools on [`call_tool_policy::READ_ONLY_TOOLS`] or
/// [`call_tool_policy::READ_ONLY_META_TOOLS`] receive `readOnlyHint: true`.
/// Unlisted names fail closed to conservative MCP defaults.
pub fn for_tool(name: &str) -> ToolAnnotations {
    if call_tool_policy::is_read_only(name) {
        return ToolAnnotations {
            title: None,
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        };
    }
    if let Ok(index) = NON_READ_ONLY_ANNOTATIONS.binary_search_by_key(&name, |(entry, _)| *entry) {
        let hints = NON_READ_ONLY_ANNOTATIONS[index].1;
        return ToolAnnotations {
            title: None,
            read_only_hint: Some(false),
            destructive_hint: Some(hints.destructive),
            idempotent_hint: Some(hints.idempotent),
            open_world_hint: Some(hints.open_world),
        };
    }
    ToolAnnotations {
        title: None,
        read_only_hint: Some(false),
        destructive_hint: Some(true),
        idempotent_hint: Some(false),
        open_world_hint: Some(true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::call_tool_policy::{
        ISSUE_REPORTING_META_TOOLS, NEVER_THROUGH_CALL_TOOL, OTHER_TOOLS, READ_ONLY_META_TOOLS,
        READ_ONLY_TOOLS, SESSION_META_TOOLS,
    };
    use std::collections::BTreeSet;

    fn unique_set(names: &[&'static str]) -> BTreeSet<&'static str> {
        let set: BTreeSet<_> = names.iter().copied().collect();
        assert_eq!(set.len(), names.len(), "duplicate tool name in list");
        set
    }

    #[test]
    fn non_read_only_table_is_sorted_and_matches_call_tool_policy_exactly() {
        let names: Vec<_> = NON_READ_ONLY_ANNOTATIONS
            .iter()
            .map(|(name, _)| *name)
            .collect();
        assert!(
            names.windows(2).all(|pair| pair[0] < pair[1]),
            "NON_READ_ONLY_ANNOTATIONS must be strictly sorted for binary search"
        );

        let annotated = unique_set(&names);
        let read_only: BTreeSet<_> = READ_ONLY_TOOLS
            .iter()
            .chain(READ_ONLY_META_TOOLS.iter())
            .copied()
            .collect();
        let overlap: Vec<_> = annotated.intersection(&read_only).copied().collect();
        assert!(
            overlap.is_empty(),
            "tools in both read-only policy and NON_READ_ONLY_ANNOTATIONS: {overlap:?}"
        );

        let expected: BTreeSet<_> = OTHER_TOOLS
            .iter()
            .chain(SESSION_META_TOOLS.iter())
            .chain(ISSUE_REPORTING_META_TOOLS.iter())
            .chain(NEVER_THROUGH_CALL_TOOL.iter())
            .copied()
            .collect();
        let missing: Vec<_> = expected.difference(&annotated).copied().collect();
        let extra: Vec<_> = annotated.difference(&expected).copied().collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "NON_READ_ONLY_ANNOTATIONS drifted from call_tool_policy: missing={missing:?}, extra={extra:?}"
        );
    }

    #[test]
    fn read_only_lists_produce_read_only_annotations_and_others_do_not() {
        for name in READ_ONLY_TOOLS.iter().chain(READ_ONLY_META_TOOLS.iter()) {
            assert_eq!(
                for_tool(name),
                ToolAnnotations {
                    title: None,
                    read_only_hint: Some(true),
                    destructive_hint: Some(false),
                    idempotent_hint: Some(true),
                    open_world_hint: Some(false),
                },
                "{name}"
            );
        }
        for (name, hints) in NON_READ_ONLY_ANNOTATIONS {
            assert_eq!(
                for_tool(name),
                ToolAnnotations {
                    title: None,
                    read_only_hint: Some(false),
                    destructive_hint: Some(hints.destructive),
                    idempotent_hint: Some(hints.idempotent),
                    open_world_hint: Some(hints.open_world),
                },
                "{name}"
            );
        }
    }

    #[test]
    fn unknown_tool_fails_closed() {
        assert_eq!(
            for_tool("tool_added_tomorrow"),
            ToolAnnotations {
                title: None,
                read_only_hint: Some(false),
                destructive_hint: Some(true),
                idempotent_hint: Some(false),
                open_world_hint: Some(true),
            }
        );
    }

    #[test]
    fn representative_tool_profiles_match_expected_hints() {
        let expect = |name: &str, ro: bool, destr: bool, idem: bool, open: bool| {
            assert_eq!(
                for_tool(name),
                ToolAnnotations {
                    title: None,
                    read_only_hint: Some(ro),
                    destructive_hint: Some(destr),
                    idempotent_hint: Some(idem),
                    open_world_hint: Some(open),
                },
                "{name}"
            );
        };
        expect("get_project_info", true, false, true, false);
        expect("find_tools", true, false, true, false);
        expect("get_jlcpcb_part", true, false, true, false);
        expect("delete_component", false, true, true, false);
        expect("batch_delete", false, true, true, false);
        expect("replace_board_outline", false, true, true, false);
        expect("unregister_symbol_library", false, true, true, false);
        expect("discard_pending_reports", false, true, true, false);
        expect("reload_server", false, true, false, false);
        expect("rename_project", false, true, false, false);
        expect("generate_jlcpcb_order_link", false, true, false, true);
        expect("download_jlcpcb_database", false, true, true, true);
        expect("import_jlcpcb_part", false, true, false, true);
        expect("enrich_datasheets", false, true, true, true);
        expect("get_datasheet_url", false, false, true, true);
        expect("report_issue", false, true, false, true);
        expect("call_tool", false, true, false, true);
        expect("add_junction", false, false, true, false);
        expect("add_wire", false, false, false, false);
        expect("place_component", false, false, false, false);
        expect("load_toolset", false, false, true, false);
        expect("unload_toolset", false, false, true, false);
        expect("add_net", false, false, true, false);
        expect("set_board_page", false, true, true, false);
        expect("edit_schematic_component", false, true, true, false);
        expect("export_gerber", false, true, true, false);
        expect("export_interactive_bom", false, true, true, false);
        expect("mirror_schematic_component", false, true, false, false);
        expect("rotate_schematic_component", false, true, false, false);
        expect("set_via_positions", false, true, false, false);
        expect("run_drc", false, true, true, false);
        expect("get_drc_violations", false, true, true, false);
        expect("repeat_layout", false, true, false, false);
        expect("edit_symbol_pins", false, true, false, false);
        expect("edit_symbol_pin", false, true, true, false);
        expect("split_wire_at_point", false, true, false, false);
        expect("assign_net_to_class", false, true, true, false);
        expect("create_netclass", false, true, true, false);
        expect("group_components", false, true, true, false);
        expect("modify_trace", false, true, true, false);
        expect("move_component", false, true, true, false);
        expect("set_component_placements", false, true, true, false);
        expect("transform_pcb_items", false, true, false, false);

        let open_world: Vec<_> = NON_READ_ONLY_ANNOTATIONS
            .iter()
            .filter(|(_, hints)| hints.open_world)
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(
            open_world,
            vec![
                "call_tool",
                "download_jlcpcb_database",
                "enrich_datasheets",
                "generate_jlcpcb_order_link",
                "get_datasheet_url",
                "import_jlcpcb_part",
                "report_issue",
            ]
        );
    }

    /// A tool named for changing or removing something existing is not
    /// additive. `set_active_layer` never writes: it only refuses.
    #[test]
    fn tools_named_for_changing_existing_items_are_destructive() {
        const VERBS: &[&str] = &[
            "align_",
            "assign_",
            "delete_",
            "edit_",
            "flip_",
            "mirror_",
            "modify_",
            "move_",
            "remove_",
            "rename_",
            "renumber_",
            "repair_",
            "replace_",
            "reset_",
            "rotate_",
            "set_",
            "split_",
            "transform_",
            "unregister_",
            "update_",
        ];
        for verb in VERBS {
            let named: Vec<_> = NON_READ_ONLY_ANNOTATIONS
                .iter()
                .filter(|(name, _)| {
                    let name = name
                        .strip_prefix("batch_")
                        .or_else(|| name.strip_prefix("bulk_"))
                        .unwrap_or(name);
                    name.starts_with(verb) && name != "set_active_layer"
                })
                .collect();
            assert!(!named.is_empty(), "no tool starts with {verb}");
            for (name, hints) in named {
                assert!(hints.destructive, "{name} changes existing items");
            }
        }
    }
}
