#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| mkc_fuzz::fingerprint(data));
