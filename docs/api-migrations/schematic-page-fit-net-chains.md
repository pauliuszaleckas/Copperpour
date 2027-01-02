### Page-fit checks accept KiCad 11 net chains (patch release)

`check_schematic_page_fit` no longer lists the `net_chain` entries of a KiCad 11
schematic in `unmeasured`. They draw nothing, but each was reported as
`unsupported_item_type`, which kept `fits` at `null` unless a finding made it `false`.
If the chains were the only gap, `fits` changes from `null` to `true`.

`preview_block_order` no longer stops on such a sheet with `cannot measure net_chain`.

Arguments and response keys are unchanged.
