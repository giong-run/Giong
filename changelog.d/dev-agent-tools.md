### Added

- **giong-cli**: when a save builds a binary identical to the one that serves and
  `giong dev` keeps that build serving, it now also prints the `ready` event (with
  `"kept": true`; a new build's has `"kept": false`), so an agent that follows the
  `--json` events after a save gets `ready` either way. Before, it got `built` and a
  `note` only.
