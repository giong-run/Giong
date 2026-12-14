//! Arbitrary bytes as a configuration file: no panic, and a file that reads
//! builds a gateway or is refused with GIONG-E4400.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    giong_gateway::fuzzing::config(data);
});
