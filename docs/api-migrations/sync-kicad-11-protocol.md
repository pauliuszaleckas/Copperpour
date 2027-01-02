### Vendored KiCad IPC protocol synced to `11.0.0-rc1` (minor release)

The vendored KiCad IPC protocol snapshot is now synced to KiCad `11.0.0-rc1`
(`119962927dfe431dd4f1f5cd3bd637b726817410`), replacing the `10.0.8` base snapshot and
all 16 `[newer]` excerpt files. Callers should expect these observable changes:

- **KiCad 11 `AS_INTERNAL_ERROR` (status 9):** Live IPC tools (such as
  `add_drc_exclusion` and other tools that report KiCad API statuses) now decode status
  9 as `AS_INTERNAL_ERROR` instead of an unknown status code decode error. Because an
  internal error does not prove that nothing changed, IPC tools that emit a `recovery`
  object report `mutation_outcome: "unknown"` with `retry_safe: false`.
  `add_drc_exclusion` continues returning `error.kind: "handler_error"` without a
  `recovery` object, now with message
  `KiCad IPC error: <reason> (AS_INTERNAL_ERROR). The project is unchanged.`. When
  KiCad answers the opening or publishing of a commit with it, later writes outside a
  commit stay blocked until KiCad accepts a new commit.
- **KiCad 11 ellipse refusals:** `move_component`, `rotate_component`,
  `set_component_placements`, and `transform_pcb_items` now decode KiCad 11 `Ellipse` and
  `EllipseArc` graphics natively and still refuse to move or rotate them, with an
  explicit message: `cannot move or rotate footprint '<ref>': it contains an ellipse
  graphic; make the change in KiCad` for footprints, or `Copperpour cannot move or rotate
  an ellipse graphic; move it in KiCad` for board graphics. A graphic with missing
  geometry still refuses with `Copperpour cannot read its geometry; move it in KiCad`.
- **Removed schematic selection type:** `get_editor_selection` no longer accepts the
  removed `kiapi.schematic.types.Line` message; KiCad 11 sends
  `kiapi.schematic.types.SchematicLine` (already handled), and KiCad 10 does not report
  schematic selection identities.
- **Footprint graphic listing for KiCad 11 ellipses:** `list_board_footprint_graphics`
  previously skipped KiCad 11 `Ellipse` and `EllipseArc` graphics because their geometry
  could not be decoded; it now reports them with `kind: "ellipse"` or `"ellipse_arc"`,
  `points: [center]`, and `editable: false`. `delete_graphics` continues grouping KiCad
  11 ellipses under `"shape"` in both live and file modes.
- **KiCad 10 post-machined vias and pads:** KiCad 11 `PostMachiningProperties`
  (`Distance` and `Angle` submessages) now decode natively, while KiCad 10's `int32`
  varint `size`, `depth`, and `angle` fields are bridged on decode and preserved on
  write. Behavior for KiCad 10 callers of `query_pcb_items`, `query_vias`, `move_via`,
  `move_component`, `copy_routing_pattern`, `repeat_layout`, and `apply_copper` is
  unchanged.
- **KiCad 11 fields in footprint refresh:** `update_footprints_from_library` and PCB sync
  now carry over footprint `height`, `exclude_from_simulation` (unless fabrication
  attributes are reset), and per-pad `custom_properties`, simulation roles and front and
  back post-machining (counterbore or countersink) when the pad remains. They refuse,
  before writing:
  - removing a pad with that data, or changing the hole of a post-machined pad;
  - pads sharing a number whose data differs, including default and non-default values;
  - a footprint with a `Body3D` extrusion body, an ellipse or elliptical arc;
  - KiCad 11 custom properties on the footprint's graphics, texts, text boxes, points,
    zones, dimensions, barcodes, tables and their cells, reference images or groups;
  - KiCad 11 custom properties on a custom field that the library footprint has too. A
    field that only the placed footprint has is kept with its properties. PCB sync
    replacing a footprint with another one drops every custom field, so there any field
    with such properties is refused;
  - line endings or custom-pad-shape options on graphics or a pad's `custom_shapes`, and
    a turned or translucent reference image.

  A footprint that matches its library is not sent, so it is not refused. Before, an
  update that would erase such data was refused when sent, as Copperpour could not read
  it. Make the change in KiCad.
- **Dry run of a footprint refresh:** `update_footprints_from_library` now checks in the
  dry run for data that Copperpour cannot read and the update would erase, and returns
  `status: "conflict"` with a `footprint_update_conflict` diagnostic that names the
  footprint. Before, the dry run planned the update and only the apply refused it. On
  KiCad 10 this also covers a counterbored or countersunk pad, which the update would
  leave plain: update that footprint in KiCad, or leave it out with `references`.
  `update_pcb_from_schematic` checks a footprint it would replace the same way, and
  skips that part as `unsupported_library_footprint`.
- **KiCad 11 fields in footprint repair:** `repair_corrupted_footprints` keeps the same
  per-pad data, and reports `repair_merge_failed` for a footprint whose graphics or pad
  `custom_shapes` hold KiCad 11 data, or whose post-machined pad has another hole in the
  library. As with any diagnostic, the call then returns `status: "conflict"` with
  `applied: false` and repairs no footprint. Update the reported one in KiCad first.
