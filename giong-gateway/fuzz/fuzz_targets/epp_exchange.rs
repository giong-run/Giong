//! Arbitrary messages as what a proxy sends the endpoint picker on one
//! stream: no panic, a request answered at most once and with pods of the
//! pool, its body given back byte for byte, and no pod left with a request
//! when the stream is gone.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    giong_gateway::fuzzing::epp_exchange(data);
});
