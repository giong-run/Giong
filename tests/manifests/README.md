# Manifests for every reader of them

The text form of the rules of a grant (`docs/design/capability-grants.md`) is read by giong
(`src/grant/text.rs`) and, on its own, by `giong sandbox check` (`giong-cli/src/grant_rules.rs`). Both
are tested with what is here, so that a manifest means the same to both, or to neither. A change of the
form starts here.

- `*.rules`: a manifest, byte for byte as it is read. `*.meaning` beside it says what it means, a line
  for each rule: the number of its line, what it is, and its parts, in words that no reader or writer of
  the form makes. `<NN>` is the byte `NN`, in hexadecimal digits, for all but `A-Z a-z 0-9 / . _ -`.
- `refused.txt`: texts that are no manifest, one a line: the number of the line that is wrong, and the
  text after a space, with `<NN>` for the byte `NN`. Empty lines and those that start with `#` are none.
- `gives.txt`: what a rule for an address or a range gives: `yes` or `no`, the rule, `->`, an address
  and a port. Each address that no range gives is in it.
