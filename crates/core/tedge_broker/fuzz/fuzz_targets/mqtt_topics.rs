//! MQTT topic names and filters mapped to NATS subjects
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    tedge_broker::fuzzing::mqtt_topics(data);
});
