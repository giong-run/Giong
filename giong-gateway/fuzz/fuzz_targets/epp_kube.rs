//! Arbitrary bytes as what the Kubernetes API sends the endpoint picker:
//! watch lines whole and in pieces, events of the pods' and of the pool's
//! watch, an InferencePool. No panic, the same lines however the stream is
//! cut, and only the picker's own errors.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    giong_gateway::fuzzing::epp_kube(data);
});
