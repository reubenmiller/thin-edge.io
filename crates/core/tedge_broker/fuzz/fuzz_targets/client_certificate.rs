//! A client certificate (DER), mapped to user names for verify_and_map
#![no_main]

libfuzzer_sys::fuzz_target!(|der: &[u8]| {
    tedge_broker::fuzzing::certificate(der);
});
