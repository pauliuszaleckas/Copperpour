### JLCPCB orders and manufacturing validation need the custom rules loaded (patch release)

KiCad drops every rule of a `.kicad_dru` it cannot parse and says nothing of it in the DRC
report, so a board that breaks its custom rules could be uploaded, or called `READY`, as
if it had passed.

- `generate_jlcpcb_order_link` now returns `plan_blocked` with
  `upload_outcome: "not_sent"` before anything is sent, and adds
  `custom_rules_diagnostic`, which names the file and the faults found in it. When DRC
  also reports errors, the one refusal gives both. Fix the rules file and retry, or pass
  `skip_drc: true` after checking the board against those rules yourself.
- `validate_for_manufacturing` adds an `error` issue with the same text, so its verdict is
  `NOT READY`. It does so for a `.kicad_dru` it cannot read, too. Fix the file and run it
  again.

A project without a `.kicad_dru`, or with one that KiCad loads, sees no change. A rules
file in which Copperpour's own check finds a fault costs a second kicad-cli DRC, which
asks KiCad whether it loads the file.
