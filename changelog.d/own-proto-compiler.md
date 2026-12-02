### Changed

- **giong-grpc-build**: `.proto` files are compiled by the crate's own parser and linker
  instead of protox, which takes 17 crates out of every build that generates code (28
  dependencies to 11; a clean build of the crate takes 5.8 s instead of 9.2 s). The
  descriptors, so the generated code, are the same as before byte for byte: checked on the
  280 files of protobuf 21.12 and googleapis that protox compiles, and on the repository's
  own. Compiling them takes 37% less time (25% in a debug build script); numbers in
  `bench/results/own-proto`. It also refuses what `protoc` refuses and
  protox let through: overlapping reserved and extension ranges, two extensions with one
  number, `packed` on a field that cannot be packed, a proto2 enum in a proto3 message, a
  proto3 extension that is not a custom option, `allow_alias` with no alias, a field named
  in `reserved`, and `map_entry` set by hand. Messages nest at most 100 deep. A new fuzz
  target, `proto_files`, runs the compiler and the code generator on arbitrary files.
