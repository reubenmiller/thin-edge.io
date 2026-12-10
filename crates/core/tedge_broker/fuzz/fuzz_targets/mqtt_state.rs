//! The saved MQTT state file (mqtt.dat)
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    tedge_broker::fuzzing::mqtt_state_file(data);
});
