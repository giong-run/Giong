//! Redis Cluster's parsers: a command table and a slot map from any
//! replies, the keys of any command, any redirection; what is read is
//! valid, and nothing panics.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    giong_redis::fuzzing::check_cluster(data);
});
