//! `.proto` files, which a build compiles from wherever they came from:
//! the compiler and the code generator never panic and never hang.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_grpc_build::fuzzing::proto_files(data);
});
