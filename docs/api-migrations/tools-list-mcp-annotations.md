### `tools/list` emits MCP tool `annotations` (minor release)

Issue #2096. Every registered tool and meta-tool returned by `tools/list` now carries an
additive MCP `annotations` object with `readOnlyHint`, `destructiveHint`,
`idempotentHint`, and `openWorldHint`, over both `2025-06-18` and `2026-07-28`.

`readOnlyHint` is derived from `call_tool_policy`'s audited read-only lists: a tool
advertises `readOnlyHint: true` only when `call_tool` always permits it as read-only
(with `destructiveHint: false`, `idempotentHint: true`, and `openWorldHint: false`).
Other tools carry hints audited by hand:

- `destructiveHint` is `true` when any mode of the tool deletes or replaces something
  already in a design, library, configuration or caller-named output file. In-place edits
  count, and so do moves and rotations, so `move_component` and `create_netclass` (which
  can update a class) are marked. It is `false` for tools that only add, such as
  `place_component` and `add_wire`, or that touch only session state, the editor
  selection or Copperpour's temporary files. `report_issue` (changes the reporting
  setting and clears pending reports), `reload_server` and, conservatively, `call_tool`
  are `true`.
- `idempotentHint` is `true` when repeating the same call changes nothing more. It is
  `false` for relative moves, for `edit_symbol_pins`, where a repeated pin-number swap
  swaps back, and for `mirror_schematic_component` and `rotate_schematic_component`, where
  normalization can change the orientation again.
- `openWorldHint` is `true` for `download_jlcpcb_database`, `enrich_datasheets`,
  `generate_jlcpcb_order_link`, `get_datasheet_url`, `import_jlcpcb_part`, `report_issue`
  and, conservatively, `call_tool`.

Any unlisted name fails closed to `readOnlyHint: false`, `destructiveHint: true`,
`idempotentHint: false`, and `openWorldHint: true`.

Annotations are advisory hints for MCP hosts and do not change tool names, arguments,
results, or server-side `call_tool` enforcement. Clients that ignore `annotations` need
no change.
