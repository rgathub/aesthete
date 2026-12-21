//! Reads the EXIF orientation of arbitrary bytes. It must never panic.
#![no_main]

#[path = "../../src/exif.rs"]
mod exif;

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let _ = exif::exif_orientation(data);
});
