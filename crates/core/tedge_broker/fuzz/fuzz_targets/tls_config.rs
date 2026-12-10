//! The certificate, key and CA files of a tls block
#![no_main]

use arbitrary::Arbitrary;
use camino::Utf8Path;

#[derive(Arbitrary, Debug)]
struct Files<'a> {
    cert: &'a [u8],
    key: &'a [u8],
    ca: Option<&'a [u8]>,
    map: bool,
}

libfuzzer_sys::fuzz_target!(|files: Files| {
    let dir = tempfile::tempdir().unwrap();
    let path = Utf8Path::from_path(dir.path()).unwrap();
    tedge_broker::fuzzing::tls_files(path, files.cert, files.key, files.ca, files.map);
});
