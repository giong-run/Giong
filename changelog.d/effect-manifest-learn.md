### Added

- **giong**: `Grant::parse` (feature `unstable-grants`) reads an effect manifest from text,
  one rule per line in the words `Grant::rules` prints (`files /srv/data read-write`,
  `listen 0.0.0.0:8080`, `connect db.internal:5432`).
- **giong**: learning mode for the effect manifest. With `GIONG_EFFECTS_LEARN=<file>`, a
  runtime given `Builder::effects` refuses nothing (its sandbox runs in audit mode), and
  each effect giong checks is added to the file as a manifest line when the runtime ends:
  directories read or changed, ports listened on, hosts and addresses connected to,
  programs run. A connect to an address a name resolved to is the name's line.
- **giong**: a runtime whose manifest let the start-up layers allow more file access than the
  sandbox's `FileAccess`, and that ends without `sandbox::seal`, says on stderr that only
  giong's own lexical check of paths kept that access to the manifest's directories.
- **giong-cli**: `giong sandbox check <manifest> <learned>` fails (`GIONG-E5026`) for each
  effect of a learning run that no manifest rule allows, and lists unused rules
  (`GIONG-E5027`). A CI step catches code reaching for something the sealed service would
  be refused.
