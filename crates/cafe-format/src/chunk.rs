//! CAFE chunk structure (spec section 3): Length + Type + Flag + Data +
//! CRC32.
//!
//! Two reading primitives share the same framing/CRC logic ([`read_chunk`]
//! for a whole in-memory buffer, [`read_chunk_from`] for an arbitrary
//! [`std::io::Read`] stream) so a slice-based and a streaming caller can
//! never drift on what counts as a valid chunk.

use crate::constants::MAX_DECOMPRESSED_CHUNK_SIZE;
use crate::error::{CafeError, Result};
use crc32fast::Hasher;
use std::io::Read;

/// Computes the CRC32 of a chunk body (Type + Flag + Data), per spec
/// section 3: "CRC32 over Type + Flag + Data". Shared by `write_chunk` and
/// `read_chunk` so the two can never drift out of sync on what bytes are
/// hashed.
fn compute_chunk_crc(chunk_type: &[u8; 4], flag: u8, data: &[u8]) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(chunk_type);
    hasher.update(&[flag]);
    hasher.update(data);
    hasher.finalize()
}

/// Validates that `chunk_type` contains only alphabetic ASCII (A-Z, a-z),
/// per spec section 3.1: "The Type field must contain exactly 4 alphabetic
/// ASCII characters (A-Z, a-z)."
fn validate_chunk_type(chunk_type: &[u8; 4]) -> Result<()> {
    for &b in chunk_type {
        if !(b.is_ascii_uppercase() || b.is_ascii_lowercase()) {
            return Err(CafeError::TruncatedFile(format!(
                "Chunk type contains non-alphabetic bytes: {chunk_type:?}. Spec requires A-Z, a-z."
            )));
        }
    }
    Ok(())
}

/// Whether a chunk type's first letter marks it critical (uppercase, spec
/// section 3.1) — a decoder must understand or reject it — or ancillary
/// (lowercase) — a decoder may safely ignore an unrecognized one.
pub fn is_critical(chunk_type: &[u8; 4]) -> bool {
    chunk_type[0].is_ascii_uppercase()
}

/// Assembles a complete chunk: Length + Type + Flag + Data + CRC32.
pub fn write_chunk(chunk_type: &[u8; 4], flag: u8, data: &[u8]) -> Vec<u8> {
    let crc = compute_chunk_crc(chunk_type, flag, data);

    let mut out = Vec::with_capacity(4 + 4 + 1 + data.len() + 4);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.push(flag);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

/// A chunk already decoded, along with the offset where reading stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadChunk {
    pub chunk_type: [u8; 4],
    pub flag: u8,
    pub data: Vec<u8>,
    pub next_offset: usize,
}

/// Reads a chunk starting at `offset`. Verifies the CRC32 before returning.
///
/// All reads validate bounds against `buf.len()` before indexing — a
/// truncated file or a forged `Length` field returns `Err`
/// (`TruncatedFile`), never panics (spec section 8.1).
pub fn read_chunk(buf: &[u8], offset: usize) -> Result<ReadChunk> {
    const HEADER_LEN: usize = 4 + 4 + 1; // Length + Type + Flag
    const FOOTER_LEN: usize = 4; // CRC32

    if offset
        .checked_add(HEADER_LEN)
        .is_none_or(|end| end > buf.len())
    {
        return Err(CafeError::TruncatedFile(format!(
            "incomplete chunk header at offset {offset} ({} bytes remaining, {HEADER_LEN} needed)",
            buf.len().saturating_sub(offset)
        )));
    }

    let length = u32::from_be_bytes(
        buf[offset..offset + 4]
            .try_into()
            .map_err(|_| CafeError::TruncatedFile("Slice conversion to array failed".into()))?,
    ) as usize;
    let mut o = offset + 4;

    let mut chunk_type = [0u8; 4];
    chunk_type.copy_from_slice(&buf[o..o + 4]);
    o += 4;

    // SECURITY: see validate_chunk_type doc comment (spec section 3.1).
    validate_chunk_type(&chunk_type)?;

    let flag = buf[o];
    o += 1;

    // SECURITY (CWE-409): reject a declared Length exceeding the
    // decompression ceiling before even attempting to slice/allocate that
    // much data — a chunk's raw Data length is itself attacker-controlled
    // even before any decompression happens.
    if length as u64 > MAX_DECOMPRESSED_CHUNK_SIZE {
        return Err(CafeError::DecompressionLimitExceeded {
            limit: MAX_DECOMPRESSED_CHUNK_SIZE,
        });
    }

    // Validates that `length` (file-controlled) does not overrun the
    // buffer, and that the sum does not overflow usize before comparing.
    let data_end = o
        .checked_add(length)
        .ok_or_else(|| CafeError::TruncatedFile(format!("Length field overflow: {length}")))?;
    let footer_end = data_end
        .checked_add(FOOTER_LEN)
        .ok_or_else(|| CafeError::TruncatedFile(format!("Length field overflow: {length}")))?;
    if footer_end > buf.len() {
        return Err(CafeError::TruncatedFile(format!(
            "chunk {:?} declares Length={length}, but only {} bytes remaining in file",
            String::from_utf8_lossy(&chunk_type),
            buf.len().saturating_sub(o)
        )));
    }

    let data = buf[o..data_end].to_vec();
    o = data_end;

    let crc_expected = u32::from_be_bytes(
        buf[o..o + 4]
            .try_into()
            .map_err(|_| CafeError::TruncatedFile("Slice conversion to array failed".into()))?,
    );
    o += 4;

    let crc_actual = compute_chunk_crc(&chunk_type, flag, &data);

    if crc_actual != crc_expected {
        return Err(CafeError::CrcMismatch {
            chunk_type: String::from_utf8_lossy(&chunk_type).to_string(),
            expected: crc_expected,
            actual: crc_actual,
        });
    }

    Ok(ReadChunk {
        chunk_type,
        flag,
        data,
        next_offset: o,
    })
}

/// A chunk read from a stream: identical fields to [`ReadChunk`] minus
/// `next_offset` (meaningless for a `Read` stream — the reader's own
/// position already advanced past the chunk, there is no buffer to index
/// into).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamedChunk {
    pub chunk_type: [u8; 4],
    pub flag: u8,
    pub data: Vec<u8>,
}

/// Reads exactly `buf.len()` bytes from `reader`, treating EOF (a short
/// read) as [`CafeError::TruncatedFile`] rather than the generic
/// `std::io::Error` a bare `read_exact` would produce — every caller here
/// is reconstructing fixed-size chunk-framing fields, so a short read
/// always means a genuinely truncated file, per spec section 8.1.
fn read_exact_or_truncated<R: Read>(reader: &mut R, buf: &mut [u8], what: &str) -> Result<()> {
    reader.read_exact(buf).map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            CafeError::TruncatedFile(format!("stream ended while reading {what}"))
        } else {
            CafeError::Io(e)
        }
    })
}

/// Streaming counterpart to [`read_chunk`]: reads one chunk from an
/// arbitrary [`std::io::Read`] stream instead of an in-memory buffer,
/// verifying the CRC32 before returning exactly like [`read_chunk`] does.
///
/// Returns `Ok(None)` if the stream is already at EOF when this is called
/// (a clean end — no partial chunk header was read at all), distinguishing
/// "no more chunks" from "a chunk started but was cut short"
/// ([`CafeError::TruncatedFile`], same as [`read_chunk`]'s behavior for a
/// buffer that ends mid-chunk).
///
/// Applies the exact same [`MAX_DECOMPRESSED_CHUNK_SIZE`] ceiling as
/// [`read_chunk`] against the chunk's declared `Length` field, before
/// attempting to allocate or read that much `Data` (spec section 8.2,
/// CWE-409) — this is the one check that matters even more for a stream
/// than for a slice, since a slice's own length already bounds worst-case
/// allocation, while a stream's declared `Length` is the *only* bound
/// available before reading `Data`.
pub fn read_chunk_from<R: Read>(reader: &mut R) -> Result<Option<StreamedChunk>> {
    // A clean EOF right at a chunk boundary (zero bytes available at all)
    // means "no more chunks" — distinct from a chunk that started (any
    // bytes at all were read) but was cut short mid-Length, which is a
    // genuine TruncatedFile. `read_exact` alone can't distinguish those
    // two cases (it only reports success or one generic `UnexpectedEof`),
    // so the first byte is read manually via a loop that tolerates
    // `Ok(0)` from a single `read()` call meaning "truly nothing left".
    let mut length_bytes = [0u8; 4];
    let mut filled = 0usize;
    while filled < length_bytes.len() {
        match reader.read(&mut length_bytes[filled..]) {
            Ok(0) if filled == 0 => return Ok(None), // clean EOF, no more chunks
            Ok(0) => {
                return Err(CafeError::TruncatedFile(
                    "stream ended while reading Length field".into(),
                ))
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(CafeError::Io(e)),
        }
    }
    let length = u32::from_be_bytes(length_bytes) as usize;

    let mut chunk_type = [0u8; 4];
    read_exact_or_truncated(reader, &mut chunk_type, "Type field")?;
    validate_chunk_type(&chunk_type)?;

    let mut flag_byte = [0u8; 1];
    read_exact_or_truncated(reader, &mut flag_byte, "Flag field")?;
    let flag = flag_byte[0];

    // SECURITY (CWE-409): identical ceiling check to read_chunk, applied
    // before allocating a `length`-sized buffer for Data.
    if length as u64 > MAX_DECOMPRESSED_CHUNK_SIZE {
        return Err(CafeError::DecompressionLimitExceeded {
            limit: MAX_DECOMPRESSED_CHUNK_SIZE,
        });
    }

    // SECURITY (CWE-789): `length` is attacker-controlled and, for a
    // stream, nothing bounds it except `MAX_DECOMPRESSED_CHUNK_SIZE`
    // (1 GiB). Pre-allocating `vec![0u8; length]` would let a ~13-byte
    // forged header force a 1 GiB allocation before a single `Data` byte
    // is verified to exist. Reading through `Read::take` into a `Vec`
    // that grows only as bytes actually arrive keeps memory proportional
    // to what the stream really delivered.
    let mut data = Vec::new();
    let got = reader
        .by_ref()
        .take(length as u64)
        .read_to_end(&mut data)
        .map_err(CafeError::Io)?;
    if got != length {
        return Err(CafeError::TruncatedFile(
            "stream ended while reading Data field".into(),
        ));
    }

    let mut crc_bytes = [0u8; 4];
    read_exact_or_truncated(reader, &mut crc_bytes, "CRC32 field")?;
    let crc_expected = u32::from_be_bytes(crc_bytes);

    let crc_actual = compute_chunk_crc(&chunk_type, flag, &data);
    if crc_actual != crc_expected {
        return Err(CafeError::CrcMismatch {
            chunk_type: String::from_utf8_lossy(&chunk_type).to_string(),
            expected: crc_expected,
            actual: crc_actual,
        });
    }

    Ok(Some(StreamedChunk {
        chunk_type,
        flag,
        data,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_write_then_read_chunk_roundtrip() {
        let bytes = write_chunk(b"IDAT", 0x01, b"some pixel payload bytes");
        let chunk = read_chunk(&bytes, 0).expect("read_chunk should succeed");
        assert_eq!(&chunk.chunk_type, b"IDAT");
        assert_eq!(chunk.flag, 0x01);
        assert_eq!(chunk.data, b"some pixel payload bytes");
        assert_eq!(chunk.next_offset, bytes.len());
    }

    #[test]
    fn test_read_chunk_empty_data_payload() {
        let bytes = write_chunk(b"IEND", 0x00, b"");
        let chunk = read_chunk(&bytes, 0).expect("read_chunk should succeed");
        assert_eq!(&chunk.chunk_type, b"IEND");
        assert!(chunk.data.is_empty());
    }

    #[test]
    fn test_read_chunk_truncated_header_is_error() {
        let bytes = write_chunk(b"IDAT", 0x00, b"data");
        let result = read_chunk(&bytes[..5], 0);
        assert!(matches!(result, Err(CafeError::TruncatedFile(_))));
    }

    #[test]
    fn test_read_chunk_truncated_data_is_error() {
        let bytes = write_chunk(b"IDAT", 0x00, b"0123456789");
        let result = read_chunk(&bytes[..9 + 4], 0);
        assert!(matches!(result, Err(CafeError::TruncatedFile(_))));
    }

    #[test]
    fn test_read_chunk_forged_length_overruns_buffer_is_error() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(1000u32).to_be_bytes()); // Length = 1000
        buf.extend_from_slice(b"IDAT");
        buf.push(0x00);
        buf.extend_from_slice(b"short"); // far fewer than 1000 bytes
        let result = read_chunk(&buf, 0);
        assert!(matches!(result, Err(CafeError::TruncatedFile(_))));
    }

    #[test]
    fn test_read_chunk_crc_mismatch_is_error() {
        let mut bytes = write_chunk(b"IDAT", 0x00, b"payload");
        let len = bytes.len();
        bytes[len - 1] ^= 0xFF;
        let result = read_chunk(&bytes, 0);
        assert!(matches!(result, Err(CafeError::CrcMismatch { .. })));
    }

    #[test]
    fn test_read_chunk_invalid_chunk_type_is_error() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(0u32).to_be_bytes());
        buf.extend_from_slice(&[0x31, 0x32, 0x33, 0x34]); // "1234"
        buf.push(0x00);
        let crc = compute_chunk_crc(&[0x31, 0x32, 0x33, 0x34], 0x00, b"");
        buf.extend_from_slice(&crc.to_be_bytes());
        let result = read_chunk(&buf, 0);
        assert!(matches!(result, Err(CafeError::TruncatedFile(_))));
    }

    #[test]
    fn test_read_chunk_forged_huge_length_is_rejected_before_allocating() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(u32::MAX).to_be_bytes());
        buf.extend_from_slice(b"IDAT");
        buf.push(0x00);
        let result = read_chunk(&buf, 0);
        assert!(matches!(
            result,
            Err(CafeError::DecompressionLimitExceeded { .. })
        ));
    }

    #[test]
    fn test_read_chunk_sequential_chunks_advance_offset() {
        let mut bytes = write_chunk(b"IHDR", 0x00, &[0u8; 12]);
        let idat = write_chunk(b"IDAT", 0x01, b"tile-one-bytes");
        let iend = write_chunk(b"IEND", 0x00, b"");
        let idat_offset = bytes.len();
        bytes.extend(&idat);
        let iend_offset = bytes.len();
        bytes.extend(&iend);

        let c1 = read_chunk(&bytes, 0).unwrap();
        assert_eq!(&c1.chunk_type, b"IHDR");
        assert_eq!(c1.next_offset, idat_offset);

        let c2 = read_chunk(&bytes, c1.next_offset).unwrap();
        assert_eq!(&c2.chunk_type, b"IDAT");
        assert_eq!(c2.next_offset, iend_offset);

        let c3 = read_chunk(&bytes, c2.next_offset).unwrap();
        assert_eq!(&c3.chunk_type, b"IEND");
        assert_eq!(c3.next_offset, bytes.len());
    }

    #[test]
    fn test_is_critical_matches_naming_convention() {
        assert!(is_critical(b"IHDR"));
        assert!(is_critical(b"IDAT"));
        assert!(is_critical(b"IEND"));
        assert!(!is_critical(b"iDIM"));
        assert!(!is_critical(b"eXIF"));
        assert!(!is_critical(b"jSON"));
        assert!(!is_critical(b"iCCP"));
        assert!(!is_critical(b"xMPd"));
    }

    // --- read_chunk_from (streaming) tests ---

    #[test]
    fn test_read_chunk_from_matches_read_chunk_for_same_bytes() {
        let bytes = write_chunk(b"IDAT", 0x01, b"some pixel payload bytes");
        let sliced = read_chunk(&bytes, 0).unwrap();
        let mut cursor = std::io::Cursor::new(&bytes);
        let streamed = read_chunk_from(&mut cursor).unwrap().unwrap();
        assert_eq!(streamed.chunk_type, sliced.chunk_type);
        assert_eq!(streamed.flag, sliced.flag);
        assert_eq!(streamed.data, sliced.data);
        // The cursor should have consumed exactly the chunk's bytes.
        assert_eq!(cursor.position() as usize, bytes.len());
    }

    #[test]
    fn test_read_chunk_from_clean_eof_returns_none() {
        let mut cursor = std::io::Cursor::new(&[] as &[u8]);
        assert_eq!(read_chunk_from(&mut cursor).unwrap(), None);
    }

    #[test]
    fn test_read_chunk_from_sequential_chunks() {
        let mut bytes = write_chunk(b"IHDR", 0x00, &[0u8; 12]);
        bytes.extend(write_chunk(b"IDAT", 0x01, b"tile-one-bytes"));
        bytes.extend(write_chunk(b"IEND", 0x00, b""));
        let mut cursor = std::io::Cursor::new(&bytes);

        let c1 = read_chunk_from(&mut cursor).unwrap().unwrap();
        assert_eq!(&c1.chunk_type, b"IHDR");
        let c2 = read_chunk_from(&mut cursor).unwrap().unwrap();
        assert_eq!(&c2.chunk_type, b"IDAT");
        let c3 = read_chunk_from(&mut cursor).unwrap().unwrap();
        assert_eq!(&c3.chunk_type, b"IEND");
        assert_eq!(read_chunk_from(&mut cursor).unwrap(), None);
    }

    #[test]
    fn test_read_chunk_from_truncated_mid_header_is_error() {
        let bytes = write_chunk(b"IDAT", 0x00, b"data");
        let mut cursor = std::io::Cursor::new(&bytes[..5]);
        let result = read_chunk_from(&mut cursor);
        assert!(matches!(result, Err(CafeError::TruncatedFile(_))));
    }

    #[test]
    fn test_read_chunk_from_truncated_mid_length_is_error_not_eof() {
        // Only 2 of the 4 Length bytes are available — a chunk has
        // genuinely started, so this must be TruncatedFile, not a clean
        // Ok(None) end-of-stream.
        let bytes = write_chunk(b"IDAT", 0x00, b"data");
        let mut cursor = std::io::Cursor::new(&bytes[..2]);
        let result = read_chunk_from(&mut cursor);
        assert!(matches!(result, Err(CafeError::TruncatedFile(_))));
    }

    #[test]
    fn test_read_chunk_from_truncated_data_is_error() {
        let bytes = write_chunk(b"IDAT", 0x00, b"0123456789");
        let mut cursor = std::io::Cursor::new(&bytes[..9 + 4]);
        let result = read_chunk_from(&mut cursor);
        assert!(matches!(result, Err(CafeError::TruncatedFile(_))));
    }

    #[test]
    fn test_read_chunk_from_crc_mismatch_is_error() {
        let mut bytes = write_chunk(b"IDAT", 0x00, b"payload");
        let len = bytes.len();
        bytes[len - 1] ^= 0xFF;
        let mut cursor = std::io::Cursor::new(&bytes);
        let result = read_chunk_from(&mut cursor);
        assert!(matches!(result, Err(CafeError::CrcMismatch { .. })));
    }

    #[test]
    fn test_read_chunk_from_invalid_chunk_type_is_error() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(0u32).to_be_bytes());
        buf.extend_from_slice(&[0x31, 0x32, 0x33, 0x34]); // "1234"
        buf.push(0x00);
        let crc = compute_chunk_crc(&[0x31, 0x32, 0x33, 0x34], 0x00, b"");
        buf.extend_from_slice(&crc.to_be_bytes());
        let mut cursor = std::io::Cursor::new(&buf);
        let result = read_chunk_from(&mut cursor);
        assert!(matches!(result, Err(CafeError::TruncatedFile(_))));
    }

    #[test]
    fn test_read_chunk_from_forged_huge_length_is_rejected_before_allocating() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(u32::MAX).to_be_bytes());
        buf.extend_from_slice(b"IDAT");
        buf.push(0x00);
        let mut cursor = std::io::Cursor::new(&buf);
        let result = read_chunk_from(&mut cursor);
        assert!(matches!(
            result,
            Err(CafeError::DecompressionLimitExceeded { .. })
        ));
    }

    #[test]
    fn test_read_chunk_from_large_declared_length_with_short_stream_is_truncated() {
        // Length (512 MiB) is under the 1 GiB ceiling, but the stream holds
        // only 4 Data bytes. Must fail as TruncatedFile without having
        // allocated anything close to the declared size.
        let mut buf = Vec::new();
        buf.extend_from_slice(&(512u32 * 1024 * 1024).to_be_bytes());
        buf.extend_from_slice(b"IDAT");
        buf.push(0x00);
        buf.extend_from_slice(&[1, 2, 3, 4]);
        let mut cursor = std::io::Cursor::new(&buf);
        let result = read_chunk_from(&mut cursor);
        assert!(matches!(result, Err(CafeError::TruncatedFile(_))));
    }

    #[test]
    fn test_read_chunk_from_empty_data_payload() {
        let bytes = write_chunk(b"IEND", 0x00, b"");
        let mut cursor = std::io::Cursor::new(&bytes);
        let chunk = read_chunk_from(&mut cursor).unwrap().unwrap();
        assert_eq!(&chunk.chunk_type, b"IEND");
        assert!(chunk.data.is_empty());
    }
}
