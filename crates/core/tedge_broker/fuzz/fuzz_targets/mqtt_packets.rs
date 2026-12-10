//! MQTT packets as a connection reads them
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    tedge_broker::fuzzing::mqtt_packets(data);
});
