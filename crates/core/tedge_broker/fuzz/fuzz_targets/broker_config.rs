//! nats-server style configuration files, and the users they define
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        tedge_broker::fuzzing::config(text);
    }
});
