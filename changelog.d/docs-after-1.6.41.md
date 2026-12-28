### Fixed

- **giong-cli**: the skill that `giong new` and `giong ai init` write says what `giong fix` does in
  the build sandbox: with macros of other crates in the build it shows what the compiler and clippy
  suggest and does not apply it (`GIONG-E5082`).
- The guide for code that comes from Tokio said that giong never makes a ready `.await` yield. It
  does: a task has a budget of 128 operations that finish at once for each poll, and the guide now
  says which operations count.
