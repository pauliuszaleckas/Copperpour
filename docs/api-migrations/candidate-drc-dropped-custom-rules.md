### Design review and candidate DRCs say when KiCad dropped the custom rules (patch release)

KiCad drops every rule of a `.kicad_dru` it cannot parse and says nothing of it in the DRC
report, so these tools could pass a board that no custom rule had checked. They now say so:

- `run_design_review` adds the diagnostic `custom_rules_not_loaded`, which names the file
  and the faults found in it. The review is then `partial` and its verdict `INCOMPLETE`.
- `apply_specctra_ses`, `update_pcb_from_schematic` after an apply of acknowledged net
  changes, and `apply_copper` with `dry_run` and `drc: true` add
  `drc.custom_rules_diagnostic`: `null`, or the same reason. With one,
  `drc.project_rules_applied` is `false`, and so is `drc.clean` where the tool has it.
  Nothing is refused or undone.
- With that diagnostic, the apply of `update_pcb_from_schematic` also counts its DRC as
  incomplete, as it does when KiCad leaves out a category: `isError: true`, a `partial`
  outcome and the note `acknowledged_apply_unchecked`. The change stands; do not apply the
  plan again.

Fix the rules file, then run `run_drc`. A project without a `.kicad_dru`, or with one that
KiCad loads, sees only the `null`. A rules file in which Copperpour's own check finds a
fault costs one more kicad-cli DRC, which asks KiCad whether it loads the file.
