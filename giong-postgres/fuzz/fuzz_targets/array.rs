//! The text of array columns: read as every element type, never a panic;
//! strings written back as a literal read the same.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_postgres::fuzzing::check_array(data);
});
