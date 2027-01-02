### `check_schematic_page_fit` and `preview_block_order` measure local power icons (minor release)

`check_schematic_page_fit` and `preview_block_order` previously reported
`local_power_icon_not_measured` (leaving `fits: null` in page fit, or refusing the sheet
in `preview_block_order`) whenever a `(power local)` symbol had a visible `Value` field.

Both tools now measure the teardrop map-pin icon that KiCad 10 draws beside a visible
`Value` field on `(power local)` symbols (and not on `(power global)` or legacy `(power)`
symbols):

- The icon is measured even when `Value` is empty or whitespace-only and when
  `show_name yes` is set. `check_schematic_page_fit` also measures it when `dnp yes` is
  set; `preview_block_order` still refuses such a symbol with `dnp_marker_not_measured`.
  Hidden `Value` fields (`(hide yes)` on the property or inside `(effects ...)`) draw no
  icon.
- Icon size follows the field's own stroke pen (clamped explicit `thickness`, bold
  `width / 5`, or default `width / 8`), not the project's `default_line_thickness` or
  `overbar_offset_ratio`.
- In `check_schematic_page_fit`, title-block intrusion tests the icon's three cubic Bezier
  curves and filled inner circle against the title block directly, so a bounding-box
  corner that misses the curved ink does not report a false intrusion.
  `preview_block_order` checks the moved bounding rectangle, as for every other item.
- A visible `Value` field on a `(power local)` symbol still reports
  `local_power_icon_not_measured` when the field or symbol rotation is not a quarter turn
  (or non-finite), a font size dimension is non-positive or non-finite, explicit
  `thickness` is negative or non-finite, or markup braces are unbalanced. Use a
  quarter-turn angle, positive font sizes, non-negative thickness, and balanced markup to
  have the icon measured. Missing or non-finite `(at ...)` `x`/`y` coordinates report
  `invalid_field_position`, matching the field text check.
- Blank-after-trim visible `Value` fields without `show_name yes` skip the whitespace text
  run and still check the field for unsupported text styles (`italic`, custom `face`,
  `line_spacing`, or `justify mirror` -> `unsupported_text_style`), unsupported glyphs
  such as `{tab}` (`unsupported_glyph`), newlines (`unsupported_multiline_text`), and
  variables (`unresolved_text_variable`).
- KiCad trims ASCII whitespace from the saved `Value` of a `(power local)` symbol before
  drawing it, so its text and icon are both measured from the trimmed value. An escaped
  `{space}` is not trimmed. Neither is a Unicode space such as U+00A0, which is reported
  as `unsupported_glyph`. Use ASCII spaces to have the field measured.

Other schematic tools that measure symbol fields (`check_schematic_overlaps`,
`check_placement`, `compare_schematic_layout`, `autoplace_schematic_fields`, and template
bounds helpers) do not yet include the local power icon. Arguments and response keys are
unchanged. KiCad 10.0.9 was observed; other KiCad versions were not checked.
