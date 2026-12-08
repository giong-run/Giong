### Added

- **giong-postgres**: one-dimensional arrays. `&[T]`, `Vec<T>` and `[T; N]` are array
  parameters of whatever `T` converts to, so a list goes into a statement as
  `WHERE id = ANY($1)` with `&ids`; they travel in binary, or as an array literal when
  the elements are text the server parses (`&str` for a `uuid[]`). An array column reads
  as `Vec<T>` (`Vec<Option<T>>` when elements may be `NULL`), taken apart from the text
  form array columns have always arrived in, so no column changes format. Arrays of
  enums and other types this crate does not know read as `Vec<String>` and go in as
  literals. Arrays of more than one dimension, and a list passed to `IN ($1)`, fail with
  an error that says what to do instead. The built-in `FromSql` implementations read
  their type's text too, which is how an array's elements reach them, and `Type::name`
  names the built-in array types (`integer[]`). New fuzz target `array`.
