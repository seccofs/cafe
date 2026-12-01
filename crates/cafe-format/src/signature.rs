//! File signature (spec section 2): the 9 fixed bytes every `.cafe` file
//! starts with.

use crate::constants::SIGNATURE;
use crate::error::{CafeError, Result};
use std::io::Read;

/// Checks that `buf` starts with the CAFE signature, returning the offset
/// immediately after it (always `SIGNATURE.len()`) on success.
pub fn validate_signature(buf: &[u8]) -> Result<usize> {
    if buf.len() < SIGNATURE.len() || buf[..SIGNATURE.len()] != SIGNATURE {
        return Err(CafeError::InvalidSignature);
    }
    Ok(SIGNATURE.len())
}

/// Streaming counterpart to [`validate_signature`]: reads exactly
/// `SIGNATURE.len()` bytes from an arbitrary [`std::io::Read`] stream and
/// checks them against the CAFE signature. Any short read (including a
/// completely empty stream) is reported as [`CafeError::InvalidSignature`],
/// matching [`validate_signature`]'s own treatment of a too-short buffer —
/// a stream too short to even hold a signature is just as invalid as one
/// holding the wrong bytes.
pub fn validate_signature_from<R: Read>(reader: &mut R) -> Result<()> {
    let mut buf = [0u8; SIGNATURE.len()];
    reader
        .read_exact(&mut buf)
        .map_err(|_| CafeError::InvalidSignature)?;
    if buf != SIGNATURE {
        return Err(CafeError::InvalidSignature);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_signature_accepts_exact_match() {
        let mut buf = SIGNATURE.to_vec();
        buf.extend_from_slice(b"trailing bytes");
        assert_eq!(validate_signature(&buf).unwrap(), 9);
    }

    #[test]
    fn test_validate_signature_rejects_wrong_bytes() {
        let buf = [0u8; 9];
        assert!(matches!(
            validate_signature(&buf),
            Err(CafeError::InvalidSignature)
        ));
    }

    #[test]
    fn test_validate_signature_rejects_truncated_buffer() {
        let buf = &SIGNATURE[..5];
        assert!(matches!(
            validate_signature(buf),
            Err(CafeError::InvalidSignature)
        ));
    }

    #[test]
    fn test_validate_signature_rejects_empty_buffer() {
        assert!(matches!(
            validate_signature(&[]),
            Err(CafeError::InvalidSignature)
        ));
    }

    #[test]
    fn test_validate_signature_from_accepts_exact_match() {
        let mut buf = SIGNATURE.to_vec();
        buf.extend_from_slice(b"trailing bytes");
        let mut cursor = std::io::Cursor::new(&buf);
        assert!(validate_signature_from(&mut cursor).is_ok());
        // Confirm the stream position advanced exactly past the signature,
        // leaving the trailing bytes available for the next read.
        assert_eq!(cursor.position() as usize, SIGNATURE.len());
    }

    #[test]
    fn test_validate_signature_from_rejects_wrong_bytes() {
        let mut cursor = std::io::Cursor::new([0u8; 9]);
        assert!(matches!(
            validate_signature_from(&mut cursor),
            Err(CafeError::InvalidSignature)
        ));
    }

    #[test]
    fn test_validate_signature_from_rejects_truncated_stream() {
        let mut cursor = std::io::Cursor::new(&SIGNATURE[..5]);
        assert!(matches!(
            validate_signature_from(&mut cursor),
            Err(CafeError::InvalidSignature)
        ));
    }

    #[test]
    fn test_validate_signature_from_rejects_empty_stream() {
        let mut cursor = std::io::Cursor::new(&[] as &[u8]);
        assert!(matches!(
            validate_signature_from(&mut cursor),
            Err(CafeError::InvalidSignature)
        ));
    }
}
