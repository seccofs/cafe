#![no_main]

use cafe_codec::{decode_bytes, decode_reader};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Attempt to decode arbitrary bytes. Success or Err is expected.
    // The only bad outcome is panic or hang.
    let whole = decode_bytes(data);

    // The streaming decoder shares its framing/validation with the
    // whole-buffer path, so it must agree on accept-vs-reject for any input.
    let streamed = decode_reader(data);
    assert_eq!(whole.is_ok(), streamed.is_ok());
    if let (Ok(a), Ok(b)) = (whole, streamed) {
        assert_eq!(a, b);
    }
});
