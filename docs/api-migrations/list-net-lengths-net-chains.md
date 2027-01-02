### `list_net_lengths` reports KiCad 11 net chain lengths (minor release)

Issue #1898 (part 3). `list_net_lengths` now accepts optional `net_chains` and
`net_chain_groups` arguments to measure KiCad 11 net chains with `net_chain_length`
rules (`A.inNetChain('<name>')`), including spans through series parts.

- A chain's `length_mm` counts its stubs, unless KiCad resolves both of the chain's
  terminal pads, when it measures only the path between them. The second case is from
  KiCad 11.0.0-rc1's source and was not observed: its `kicad-cli` drops
  `(terminal_pad ...)` when it loads a board.
- `nets` is now optional; pass at least one of `nets` or `net_chains`.
- `nets` and `net_chains` share KiCad's 199-violation limit for `length_out_of_range`:
  their combined length must not exceed 199.
- `net_chains` names are checked against the board's `(net_chains ...)` section. KiCad
  11's `A.inNetChain('<name>')` is case-sensitive while treating `*` and `?` as
  wildcards, expands `${...}`, and cannot quote a trailing `\`.
- `net_chain_groups` maps group names to two or more unique names also listed in
  `net_chains`.
- Additive response fields: `net_chains` (`[{net_chain, length_mm}]`),
  `net_chain_pairs` (`[{positive, negative, skew_mm}]`), and `net_chain_groups`
  (`[{name, longest, shortest, spread_mm}]`). `count` now counts both `nets` and
  `net_chains`. For `nets`-only calls, `net_chains`, `net_chain_pairs`, and
  `net_chain_groups` are empty arrays and all existing fields and values are unchanged.
- Refusals:
  - `invalid_argument` on `nets` when neither `nets` nor `net_chains` is provided, on
    `net_chains` when combined items exceed 199, a chain is missing from the board, a
    chain cannot be isolated by `A.inNetChain(...)`, or KiCad reports no length for a
    chain, and on `net_chain_groups` / `net_chain_groups.<name>` for invalid group
    memberships (fix the argument and retry).
  - `malformed_file` when the board's `(net_chains ...)` section cannot be parsed (repair
    the board file in KiCad and retry).
  - `handler_error` when KiCad's report gives one rule two lengths (new, for nets too),
    or names a rule with no single length. The tool does not guess a figure, and the
    project is unchanged: report it as an issue with the board.
  - Existing `file_not_found`, `malformed_file` (board/project/unloadable CLI input),
    and `plan_blocked` (missing or silent `kicad-cli`) refusals are unchanged.

Checked with KiCad 11.0.0-rc1 (Docker) and KiCad 10.0.9.
