//! Scalar, whole-file decoder (Phase 5-7, see `AGENTS.md`): header ->
//! chunks -> ZSTD decompress -> unpredict -> tile assembly -> pixels.
//!
//! Supports both the implicit single-tile case (`iDIM` absent — spec
//! section 4.2: "the decoder assumes a single `IDAT` covering the entire
//! image") and full 2D tiling (`iDIM` present, row-major or Z-order scan,
//! any number of tiles up to `MAX_TILE_COUNT`) via [`crate::tiling::TileLayout`].

use crate::error::{CodecError, Result};
use crate::palette::expand_indices;
use crate::tile::decode_tile_rows;
use crate::tiling::TileLayout;
use crate::zstd_codec::decompress_with_limit;
use cafe_format::chunk::{is_critical, read_chunk};
use cafe_format::ihdr::{read_ihdr, Ihdr};
use cafe_format::validate_signature;
use cafe_format::{Idim, JsonChunk, Plte, Xmpd};

/// A fully decoded CAFE image: the validated header plus raw, unpredicted
/// pixel bytes in row-major order (top-to-bottom), each sample stored per
/// `Ihdr::bit_depth`'s endianness (spec section 4.1: big-endian for
/// `bit_depth > 8`), channels interleaved per `Ihdr::color_type`'s order.
///
/// Also carries any of the four ancillary metadata chunks (spec sections
/// 4.5-4.8) found before the first `IDAT`, if present. All four are
/// `Option`/`Vec`-shaped so a file with none of them still decodes
/// normally with everything empty/`None` — metadata is purely additive,
/// never required (spec section 8.4: pixel decoding never depends on
/// metadata content).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub ihdr: Ihdr,
    pub pixels: Vec<u8>,
    /// Raw EXIF TIFF blob (spec section 4.5), if an `eXIF` chunk was
    /// present. Only the *first* instance is kept (spec section 4.5: "a
    /// decoder finding more than one must consider only the first").
    pub exif: Option<Vec<u8>>,
    /// Every successfully parsed `jSON` chunk (spec section 4.6), in file
    /// order. A chunk whose *content* is malformed (bad namespace length,
    /// non-ASCII namespace, invalid JSON syntax) is silently skipped
    /// here rather than surfaced as a decode error, per spec section
    /// 8.4 — it never appears in this list, but does not abort decoding
    /// either. Multiple entries may share the same namespace if the file
    /// deliberately repeats one; this type does not deduplicate.
    pub json_chunks: Vec<JsonChunk>,
    /// Raw ICC profile bytes (spec section 4.7), if an `iCCP` chunk was
    /// present. Only the first instance is kept (mirrors `eXIF`'s
    /// single-instance handling, since spec section 4.7 doesn't specify
    /// duplicate behavior explicitly). `None` means the default color
    /// space applies: sRGB (IEC 61966-2-1).
    pub icc_profile: Option<Vec<u8>>,
    /// Parsed XMP metadata (spec section 4.8), if an `xMPd` chunk was
    /// present and its payload was valid UTF-8. A non-UTF-8 `xMPd`
    /// payload is silently discarded here (spec section 8.4), leaving
    /// this `None`, rather than surfaced as a decode error. Only the
    /// first instance is kept if more than one is present.
    pub xmp: Option<Xmpd>,
}

/// The result of the sequential, spec-mandated chunk-framing/ordering pass
/// (spec section 5's mandatory chunk order; `iDIM`/`PLTE` single-instance
/// and before-first-`IDAT` rules; CRC validation via
/// [`cafe_format::chunk::read_chunk`]) — everything a `.cafe` file's byte
/// layout requires to be checked strictly in file order, before any tile's
/// pixel content is touched.
///
/// `idat_chunks` holds each `IDAT` [`cafe_format::ReadChunk`] in scan
/// order (the *i*-th entry is tile *i*, spec section 4.2), still
/// compressed/unfiltered — actually decompressing and reversing the
/// predictor for each one is deliberately deferred to the caller
/// ([`decode_bytes`] or [`decode_bytes_parallel`]), since spec section 4.4
/// ("Each `IDAT` is independent ... decoded as soon as it arrives") makes
/// that part of the work embarrassingly parallel, unlike the framing pass
/// itself (each chunk's offset depends on the previous chunk having been
/// fully parsed, so this part must stay sequential).
struct ParsedFile {
    ihdr: Ihdr,
    layout: TileLayout,
    effective_bpp: u32,
    bytes_per_row: u32,
    plte: Option<Plte>,
    exif: Option<Vec<u8>>,
    json_chunks: Vec<JsonChunk>,
    icc_profile: Option<Vec<u8>>,
    xmp: Option<Xmpd>,
    idat_chunks: Vec<cafe_format::ReadChunk>,
}

/// Everything a `.cafe` file's chunk sequence accumulates before (and
/// between) `IDAT`s: the validated header, optional `iDIM`/`PLTE`, and the
/// four ancillary metadata chunks. Shared by the whole-buffer path
/// ([`parse_chunks`]) and the streaming path ([`Decoder`]) so the two can
/// never drift on what a valid non-`IDAT` chunk is, how duplicates are
/// treated, or which ordering rules apply (spec section 5).
struct ChunkState {
    ihdr: Ihdr,
    /// Direct bytes per pixel (channels * bytes_per_sample), ignoring any
    /// palette — see [`ChunkState::build_layout`] for the effective value.
    bpp: u32,
    idim: Option<Idim>,
    plte: Option<Plte>,
    exif: Option<Vec<u8>>,
    json_chunks: Vec<JsonChunk>,
    icc_profile: Option<Vec<u8>>,
    xmp: Option<Xmpd>,
    /// Set once the first `IDAT` has been seen; `iDIM`/`PLTE` arriving
    /// after that violate spec section 5's mandatory chunk order.
    seen_idat: bool,
}

impl ChunkState {
    fn new(ihdr: Ihdr) -> Result<Self> {
        let bpp = ihdr.bytes_per_pixel().ok_or_else(|| {
            CodecError::Format(cafe_format::CafeError::InvalidIhdr(format!(
                "no channel count for color_type={}",
                ihdr.color_type
            )))
        })?;
        Ok(Self {
            ihdr,
            bpp,
            idim: None,
            plte: None,
            exif: None,
            json_chunks: Vec::new(),
            icc_profile: None,
            xmp: None,
            seen_idat: false,
        })
    }

    /// Handles every chunk type other than `IDAT`/`IEND` (which the two
    /// callers drive themselves, since their `IDAT` handling differs:
    /// collect-then-decode vs. decode-as-it-arrives).
    ///
    /// Per spec section 8.4, malformed *content* in any ancillary
    /// metadata chunk never aborts decoding — only a genuine framing
    /// error (caught by the chunk reader/`decompress_chunk` before the
    /// content is even parsed) does. Single-instance types
    /// (eXIF/iCCP/xMPd) keep only the first occurrence (spec section
    /// 4.5's explicit rule, applied consistently to iCCP/xMPd too since
    /// the spec doesn't call out different behavior for them).
    fn handle_other(&mut self, chunk_type: &[u8; 4], flag: u8, data: &[u8]) -> Result<()> {
        match chunk_type {
            b"iDIM" => {
                if self.idim.is_some() {
                    return Err(CodecError::TilingMismatch(
                        "duplicate iDIM chunk (spec section 4.2: single instance per file)".into(),
                    ));
                }
                if self.seen_idat {
                    return Err(CodecError::TilingMismatch(
                        "iDIM chunk must appear before the first IDAT (spec section 5's \
                         mandatory chunk order)"
                            .into(),
                    ));
                }
                let payload = crate::zstd_codec::decompress_chunk(flag, data)?;
                let parsed = Idim::from_payload(&payload)?;
                parsed.validate(self.ihdr.width, self.ihdr.height)?;
                self.idim = Some(parsed);
            }
            b"PLTE" => {
                if self.plte.is_some() {
                    return Err(CodecError::TilingMismatch(
                        "duplicate PLTE chunk (spec section 4.3: single instance per file)".into(),
                    ));
                }
                if self.seen_idat {
                    return Err(CodecError::TilingMismatch(
                        "PLTE chunk must appear before the first IDAT (spec section 5's \
                         mandatory chunk order)"
                            .into(),
                    ));
                }
                let payload = crate::zstd_codec::decompress_chunk(flag, data)?;
                let parsed = Plte::from_payload(&payload, self.ihdr.color_type)?;
                parsed.validate(self.ihdr.color_type, self.ihdr.bit_depth)?;
                self.plte = Some(parsed);
            }
            b"eXIF" => {
                if self.exif.is_none() {
                    self.exif = Some(crate::zstd_codec::decompress_chunk(flag, data)?);
                }
            }
            b"jSON" => {
                let payload = crate::zstd_codec::decompress_chunk(flag, data)?;
                if let Ok(parsed) = JsonChunk::from_payload(&payload) {
                    self.json_chunks.push(parsed);
                }
            }
            b"iCCP" => {
                if self.icc_profile.is_none() {
                    self.icc_profile = Some(crate::zstd_codec::decompress_chunk(flag, data)?);
                }
            }
            b"xMPd" => {
                if self.xmp.is_none() {
                    let payload = crate::zstd_codec::decompress_chunk(flag, data)?;
                    if let Ok(parsed) = Xmpd::from_payload(&payload) {
                        self.xmp = Some(parsed);
                    }
                }
            }
            other if is_critical(other) => {
                return Err(CodecError::Format(
                    cafe_format::CafeError::UnsupportedFeature(format!(
                        "unrecognized critical chunk type {:?}",
                        String::from_utf8_lossy(other)
                    )),
                ));
            }
            _ => {
                // Unrecognized ancillary chunk — spec section 8.4/3.1: a
                // decoder may always safely skip an ancillary chunk type
                // it doesn't understand.
            }
        }
        Ok(())
    }

    /// Builds the tile layout and the effective bytes-per-pixel `IDAT`
    /// payloads are laid out with (`1` when `PLTE` is present — `IDAT`
    /// then holds one index byte per pixel — otherwise the direct `bpp`).
    /// Called once, when the first `IDAT` is reached, since `iDIM`/`PLTE`
    /// must both precede it.
    fn build_layout(&mut self) -> Result<(TileLayout, u32)> {
        self.seen_idat = true;
        let effective_bpp = if self.plte.is_some() { 1 } else { self.bpp };
        let layout = TileLayout::new(self.idim, self.ihdr.width, self.ihdr.height)?;
        Ok((layout, effective_bpp))
    }
}

fn missing_iend() -> CodecError {
    CodecError::Format(cafe_format::CafeError::TruncatedFile(
        "file ended without an IEND chunk".into(),
    ))
}

fn missing_idat() -> CodecError {
    CodecError::Format(cafe_format::CafeError::TruncatedFile(
        "file contains no IDAT chunk".into(),
    ))
}

fn too_few_idats(expected: usize, got: usize) -> CodecError {
    CodecError::TilingMismatch(format!(
        "iDIM declares {expected} tile(s), but only {got} IDAT chunk(s) were present"
    ))
}

fn too_many_idats(expected: usize) -> CodecError {
    CodecError::TilingMismatch(format!(
        "file contains more IDAT chunks than iDIM declares tiles ({expected})"
    ))
}

/// Runs the sequential chunk-framing/validation pass shared by
/// [`decode_bytes`] and [`decode_bytes_parallel`]. See [`ParsedFile`]'s
/// doc comment for why `IDAT` decompression/unfiltering itself is not
/// done here.
fn parse_chunks(buf: &[u8]) -> Result<ParsedFile> {
    let mut offset = validate_signature(buf)?;
    let (ihdr, next) = read_ihdr(buf, offset)?;
    offset = next;

    let mut state = ChunkState::new(ihdr)?;
    let mut layout: Option<(TileLayout, u32)> = None;
    let mut idat_chunks: Vec<cafe_format::ReadChunk> = Vec::new();
    let mut saw_iend = false;

    while offset < buf.len() {
        let chunk = read_chunk(buf, offset)?;
        offset = chunk.next_offset;

        match &chunk.chunk_type {
            b"IDAT" => {
                if layout.is_none() {
                    layout = Some(state.build_layout()?);
                }
                let (layout_ref, _) = layout.as_ref().unwrap();
                if idat_chunks.len() >= layout_ref.tile_count() {
                    return Err(too_many_idats(layout_ref.tile_count()));
                }
                idat_chunks.push(chunk);
            }
            b"IEND" => {
                saw_iend = true;
                break;
            }
            _ => state.handle_other(&chunk.chunk_type, chunk.flag, &chunk.data)?,
        }
    }

    if !saw_iend {
        return Err(missing_iend());
    }

    let (layout, effective_bpp) = layout.ok_or_else(missing_idat)?;
    if idat_chunks.len() != layout.tile_count() {
        return Err(too_few_idats(layout.tile_count(), idat_chunks.len()));
    }
    let bytes_per_row = state.ihdr.width.checked_mul(effective_bpp).ok_or_else(|| {
        CodecError::Format(cafe_format::CafeError::TruncatedFile(
            "overflow computing bytes_per_row (width * bpp)".into(),
        ))
    })?;

    Ok(ParsedFile {
        ihdr: state.ihdr,
        layout,
        effective_bpp,
        bytes_per_row,
        plte: state.plte,
        exif: state.exif,
        json_chunks: state.json_chunks,
        icc_profile: state.icc_profile,
        xmp: state.xmp,
        idat_chunks,
    })
}

/// Decodes a whole in-memory `.cafe` file into pixel bytes.
///
/// This is the reference, whole-buffer path golden files are validated
/// against. For chunk-at-a-time decoding from any [`std::io::Read`]
/// source, without holding the whole file in memory, see [`Decoder`] (and
/// [`decode_reader`], its whole-image convenience wrapper).
///
/// This decodes tiles one at a time, sequentially, in scan order — see
/// [`decode_bytes_parallel`] for a version that decompresses/unfilters
/// tiles across multiple threads once framing has been validated (both
/// produce byte-for-byte identical [`DecodedImage::pixels`]).
pub fn decode_bytes(buf: &[u8]) -> Result<DecodedImage> {
    let parsed = parse_chunks(buf)?;
    let total_pixel_bytes = (parsed.ihdr.height as u64)
        .checked_mul(parsed.bytes_per_row as u64)
        .ok_or_else(|| {
            CodecError::Format(cafe_format::CafeError::TruncatedFile(
                "overflow computing total pixel buffer size".into(),
            ))
        })?;
    let mut pixels = vec![0u8; total_pixel_bytes as usize];

    for (index, chunk) in parsed.idat_chunks.iter().enumerate() {
        let tile = decode_tile(
            &parsed.layout,
            index,
            chunk.flag,
            &chunk.data,
            parsed.effective_bpp,
        )?;
        copy_tile_into_slice(&tile, parsed.bytes_per_row, &mut pixels);
    }

    finish_decoded_image(
        parsed.ihdr,
        pixels,
        parsed.plte,
        parsed.exif,
        parsed.json_chunks,
        parsed.icc_profile,
        parsed.xmp,
    )
}

/// Parallel counterpart to [`decode_bytes`]: identical chunk-framing,
/// validation, and error behavior (built on the exact same
/// `parse_chunks` pass — a malformed file is rejected the same way,
/// with the same [`CodecError`] variant, regardless of which function
/// decodes it), but once every `IDAT` chunk's bytes have been collected
/// in scan order, their decompression + predictor-reversal + copy into
/// the final pixel buffer runs across multiple threads instead of one
/// (spec section 4.4: "Each `IDAT` is independent ... decoded as soon as
/// it arrives" is exactly the independence property this relies on — see
/// `AGENTS.md`'s parallel-tiling benchmark for the measurements that
/// motivated adding this).
///
/// Produces byte-for-byte identical [`DecodedImage`] output to
/// [`decode_bytes`] for the same input — confirmed by this module's
/// `test_decode_bytes_parallel_matches_sequential_*` tests. For small
/// tile counts (below an internal threshold, see
/// `crate::parallel::MIN_TILES_FOR_PARALLEL`) or on a single-core host,
/// this transparently falls back to the same sequential loop
/// [`decode_bytes`] uses, so there's no reason to prefer [`decode_bytes`]
/// over this function purely to avoid thread overhead on small files —
/// the only reason to still call [`decode_bytes`] directly is to force
/// single-threaded, deterministic-scheduling behavior explicitly.
///
/// Contains no `unsafe` code: each worker thread decodes its assigned
/// tile(s) fully into its own freshly-allocated `Vec<u8>`
/// (`decode_tile`, via `crate::parallel::map_parallel` — no thread
/// ever touches the final pixel buffer, or any other thread's tile, at
/// all), and only once every tile has been collected back in scan order
/// does the (single-threaded) copy into the final pixel buffer happen,
/// via the same ordinary-slice-indexing `copy_tile_into_slice`
/// [`decode_bytes`] itself uses. An earlier version of this function
/// shared the pixel buffer across threads directly (a raw-pointer
/// `write_at` primitive, since removed) to avoid this second copy pass;
/// that copy is cheap relative to each tile's own ZSTD
/// decompression/predictor-reversal work (the actual bottleneck, per
/// `AGENTS.md`'s parallel-tiling benchmark), so trading a small amount
/// of copy parallelism for a fully safe implementation was a clear win.
pub fn decode_bytes_parallel(buf: &[u8]) -> Result<DecodedImage> {
    let parsed = parse_chunks(buf)?;
    let total_pixel_bytes = (parsed.ihdr.height as u64)
        .checked_mul(parsed.bytes_per_row as u64)
        .ok_or_else(|| {
            CodecError::Format(cafe_format::CafeError::TruncatedFile(
                "overflow computing total pixel buffer size".into(),
            ))
        })?;
    let mut pixels = vec![0u8; total_pixel_bytes as usize];

    let layout = &parsed.layout;
    let idat_chunks = &parsed.idat_chunks;
    let bpp = parsed.effective_bpp;
    let tiles = crate::parallel::map_parallel(idat_chunks.len(), move |index| {
        let chunk = &idat_chunks[index];
        decode_tile(layout, index, chunk.flag, &chunk.data, bpp)
    })?;
    for tile in &tiles {
        copy_tile_into_slice(tile, parsed.bytes_per_row, &mut pixels);
    }

    finish_decoded_image(
        parsed.ihdr,
        pixels,
        parsed.plte,
        parsed.exif,
        parsed.json_chunks,
        parsed.icc_profile,
        parsed.xmp,
    )
}

/// One decoded tile handed out by [`Decoder::next_tile`]: its position in
/// the image and its rows of final, direct pixel bytes (palette indices
/// already expanded, predictors already reversed).
///
/// `pixels` is `height` rows of `width * bytes_per_pixel` bytes each,
/// tightly packed — the same per-sample layout as
/// [`DecodedImage::pixels`], just for this tile's rectangle only (edge
/// tiles may be smaller than `iDIM`'s nominal tile size, spec section 4.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamedTile {
    /// 0-based position of this tile in scan order (the N-th `IDAT`).
    pub index: usize,
    /// Pixel-space x of the tile's left edge within the whole image.
    pub x: u32,
    /// Pixel-space y of the tile's top edge within the whole image.
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Streaming decoder: reads a `.cafe` file from any [`std::io::Read`]
/// source and yields one fully decoded tile at a time (spec section 6:
/// "Each `IDAT` is self-contained and can be decoded as soon as it
/// arrives"), so memory use is bounded by one tile plus the metadata
/// chunks, not by the whole file or image.
///
/// [`Decoder::new`] consumes the signature, `IHDR`, and every chunk up to
/// (not including) the first `IDAT` — spec section 5 puts `iDIM`, `PLTE`
/// and all four metadata chunks there — so [`Decoder::ihdr`],
/// [`Decoder::tile_count`] and the metadata accessors are all valid as
/// soon as `new` returns. [`Decoder::next_tile`] then yields tiles in scan
/// order until `IEND`.
///
/// Framing and validation are shared with [`decode_bytes`] (same
/// `ChunkState`, same ceilings, same error variants for the same
/// malformed input), so the two entry points cannot disagree about what
/// is a valid file. Any ancillary metadata chunk that appears *after* the
/// first `IDAT` is still honored (as in [`decode_bytes`]) and shows up in
/// the accessors once it has been read.
///
/// `R` is read in many small reads (chunk header fields are 1-4 bytes);
/// wrap unbuffered sources such as `File` in [`std::io::BufReader`].
///
/// After any method returns `Err`, the decoder is fused: later calls to
/// [`Decoder::next_tile`] return `Ok(None)` rather than trying to resume
/// from a stream whose position is no longer meaningful.
pub struct Decoder<R: std::io::Read> {
    reader: R,
    state: ChunkState,
    layout: TileLayout,
    effective_bpp: u32,
    /// The first `IDAT`, already read while looking for the end of the
    /// header chunks; handed out by the first `next_tile` call.
    pending_idat: Option<cafe_format::StreamedChunk>,
    tiles_decoded: usize,
    done: bool,
}

impl<R: std::io::Read> Decoder<R> {
    /// Reads the signature, `IHDR`, and all chunks before the first
    /// `IDAT`. Fails if the stream ends, or hits `IEND`, before any
    /// `IDAT` is found.
    pub fn new(mut reader: R) -> Result<Self> {
        cafe_format::validate_signature_from(&mut reader)?;
        let ihdr = cafe_format::read_ihdr_from(&mut reader)?;
        let mut state = ChunkState::new(ihdr)?;

        let first_idat = loop {
            let chunk = cafe_format::read_chunk_from(&mut reader)?.ok_or_else(missing_iend)?;
            match &chunk.chunk_type {
                b"IDAT" => break chunk,
                b"IEND" => return Err(missing_idat()),
                _ => state.handle_other(&chunk.chunk_type, chunk.flag, &chunk.data)?,
            }
        };

        let (layout, effective_bpp) = state.build_layout()?;
        Ok(Self {
            reader,
            state,
            layout,
            effective_bpp,
            pending_idat: Some(first_idat),
            tiles_decoded: 0,
            done: false,
        })
    }

    /// The validated image header.
    pub fn ihdr(&self) -> &Ihdr {
        &self.state.ihdr
    }

    /// Total number of tiles (`IDAT` chunks) this file must contain.
    pub fn tile_count(&self) -> usize {
        self.layout.tile_count()
    }

    /// Number of tiles already returned by [`Decoder::next_tile`].
    pub fn tiles_decoded(&self) -> usize {
        self.tiles_decoded
    }

    /// Raw EXIF blob, if an `eXIF` chunk has been read (first instance wins).
    pub fn exif(&self) -> Option<&[u8]> {
        self.state.exif.as_deref()
    }

    /// Every well-formed `jSON` chunk read so far, in file order.
    pub fn json_chunks(&self) -> &[JsonChunk] {
        &self.state.json_chunks
    }

    /// Raw ICC profile, if an `iCCP` chunk has been read (first instance wins).
    pub fn icc_profile(&self) -> Option<&[u8]> {
        self.state.icc_profile.as_deref()
    }

    /// Parsed XMP, if a valid-UTF-8 `xMPd` chunk has been read (first instance wins).
    pub fn xmp(&self) -> Option<&Xmpd> {
        self.state.xmp.as_ref()
    }

    /// Decodes and returns the next tile in scan order, or `Ok(None)` once
    /// `IEND` has been reached and every declared tile was delivered.
    pub fn next_tile(&mut self) -> Result<Option<StreamedTile>> {
        if self.done {
            return Ok(None);
        }
        match self.next_tile_inner() {
            Ok(Some(tile)) => Ok(Some(tile)),
            Ok(None) => {
                self.done = true;
                Ok(None)
            }
            Err(e) => {
                self.done = true;
                Err(e)
            }
        }
    }

    fn next_tile_inner(&mut self) -> Result<Option<StreamedTile>> {
        let chunk = loop {
            if let Some(chunk) = self.pending_idat.take() {
                break chunk;
            }
            let chunk = cafe_format::read_chunk_from(&mut self.reader)?.ok_or_else(missing_iend)?;
            match &chunk.chunk_type {
                b"IDAT" => break chunk,
                b"IEND" => {
                    if self.tiles_decoded != self.layout.tile_count() {
                        return Err(too_few_idats(self.layout.tile_count(), self.tiles_decoded));
                    }
                    return Ok(None);
                }
                _ => self
                    .state
                    .handle_other(&chunk.chunk_type, chunk.flag, &chunk.data)?,
            }
        };

        let index = self.tiles_decoded;
        if index >= self.layout.tile_count() {
            return Err(too_many_idats(self.layout.tile_count()));
        }
        let decoded = decode_tile(
            &self.layout,
            index,
            chunk.flag,
            &chunk.data,
            self.effective_bpp,
        )?;
        self.tiles_decoded += 1;

        // With PLTE, the decoded tile holds one index byte per pixel;
        // callers always get direct channel bytes (spec section 4.3:
        // expansion is purely a decoder-side concern).
        let pixels = match &self.state.plte {
            Some(plte) => expand_indices(&decoded.pixels, &plte.entries, plte.bytes_per_entry)?,
            None => decoded.pixels,
        };
        Ok(Some(StreamedTile {
            index,
            x: decoded.origin_x,
            y: decoded.origin_y,
            width: decoded.tile_w,
            height: decoded.tile_h,
            pixels,
        }))
    }
}

/// Decodes a whole `.cafe` file from any [`std::io::Read`] source into one
/// pixel buffer — the streaming-first counterpart of [`decode_bytes`],
/// built on [`Decoder`] (tiles are decoded as they arrive and copied into
/// place, so the compressed file is never held in memory all at once).
/// Produces a [`DecodedImage`] identical to [`decode_bytes`] for the same
/// bytes.
pub fn decode_reader<R: std::io::Read>(reader: R) -> Result<DecodedImage> {
    let mut decoder = Decoder::new(reader)?;
    let ihdr = decoder.state.ihdr;

    // Direct (palette-expanded) bytes per pixel, as tiles are delivered.
    let direct_bpp = decoder.state.bpp;
    let bytes_per_row = ihdr.width.checked_mul(direct_bpp).ok_or_else(|| {
        CodecError::Format(cafe_format::CafeError::TruncatedFile(
            "overflow computing bytes_per_row (width * bpp)".into(),
        ))
    })?;
    let total_pixel_bytes = (ihdr.height as u64)
        .checked_mul(bytes_per_row as u64)
        .ok_or_else(|| {
            CodecError::Format(cafe_format::CafeError::TruncatedFile(
                "overflow computing total pixel buffer size".into(),
            ))
        })?;
    let mut pixels = vec![0u8; total_pixel_bytes as usize];

    while let Some(tile) = decoder.next_tile()? {
        let tile_bytes_per_row = tile.width * direct_bpp;
        copy_tile_into_slice(
            &DecodedTile {
                origin_x: tile.x,
                origin_y: tile.y,
                tile_w: tile.width,
                tile_h: tile.height,
                bpp: direct_bpp,
                tile_bytes_per_row,
                pixels: tile.pixels,
            },
            bytes_per_row,
            &mut pixels,
        );
    }

    let state = decoder.state;
    Ok(DecodedImage {
        ihdr: state.ihdr,
        pixels,
        exif: state.exif,
        json_chunks: state.json_chunks,
        icc_profile: state.icc_profile,
        xmp: state.xmp,
    })
}

/// One tile's fully decompressed+unfiltered pixel rows, plus the
/// rectangular region of the whole image they belong in — an
/// intermediate result held entirely in its own freshly-allocated
/// buffer, with no reference to (or access of) any other tile's data or
/// the final shared pixel buffer. This separation (decode fully in
/// isolation, *then* copy into place) is what lets
/// [`decode_bytes_parallel`] run every tile's decompression/predictor-
/// reversal work concurrently via [`crate::parallel::map_parallel`]
/// while keeping the final copy into the shared pixel buffer
/// single-threaded and entirely free of `unsafe` code.
struct DecodedTile {
    origin_x: u32,
    origin_y: u32,
    tile_w: u32,
    tile_h: u32,
    bpp: u32,
    tile_bytes_per_row: u32,
    pixels: Vec<u8>,
}

/// Decompresses+unfilters tile `index`'s `IDAT` payload into its own
/// buffer — the single per-tile work unit shared by [`decode_bytes`]'s
/// sequential loop and [`decode_bytes_parallel`]'s per-thread work, so
/// the two can never drift in how a tile's bytes turn into pixels. Does
/// not touch the final image-sized pixel buffer at all; see
/// [`copy_tile_into_slice`] for that step.
fn decode_tile(
    layout: &TileLayout,
    index: usize,
    flag: u8,
    data: &[u8],
    bpp: u32,
) -> Result<DecodedTile> {
    let (origin_x, origin_y, tile_w, tile_h) = layout.tile_rect(index);
    let tile_bytes_per_row = tile_w.checked_mul(bpp).ok_or_else(|| {
        CodecError::Format(cafe_format::CafeError::TruncatedFile(
            "overflow computing tile bytes_per_row".into(),
        ))
    })?;
    let expected_tile_payload = (tile_h as u64)
        .checked_mul(tile_bytes_per_row as u64 + 1)
        .ok_or_else(|| {
            CodecError::Format(cafe_format::CafeError::TruncatedFile(
                "overflow computing expected tile IDAT payload size".into(),
            ))
        })?;

    let raw = decompress_with_limit(flag, data, expected_tile_payload)?;
    let pixels = decode_tile_rows(&raw, tile_h, tile_bytes_per_row, bpp)?;

    Ok(DecodedTile {
        origin_x,
        origin_y,
        tile_w,
        tile_h,
        bpp,
        tile_bytes_per_row,
        pixels,
    })
}

/// Copies a [`DecodedTile`]'s rows into the correct rectangular region of
/// `pixels_buf` via ordinary slice indexing — used by [`decode_bytes`]'s
/// sequential loop, which owns `pixels_buf` exclusively and has no
/// concurrent-access concern at all.
fn copy_tile_into_slice(tile: &DecodedTile, full_bytes_per_row: u32, pixels_buf: &mut [u8]) {
    let row_bytes = (tile.tile_w * tile.bpp) as usize;
    for row in 0..tile.tile_h {
        let dst_start = (tile.origin_y + row) as usize * full_bytes_per_row as usize
            + tile.origin_x as usize * tile.bpp as usize;
        let src_start = row as usize * tile.tile_bytes_per_row as usize;
        pixels_buf[dst_start..dst_start + row_bytes]
            .copy_from_slice(&tile.pixels[src_start..src_start + row_bytes]);
    }
}

/// Shared tail end of [`decode_bytes`]/[`decode_bytes_parallel`]: expands
/// palette indices back to direct pixels (if `plte` is present) and
/// assembles the final [`DecodedImage`].
fn finish_decoded_image(
    ihdr: Ihdr,
    pixels: Vec<u8>,
    plte: Option<Plte>,
    exif: Option<Vec<u8>>,
    json_chunks: Vec<JsonChunk>,
    icc_profile: Option<Vec<u8>>,
    xmp: Option<Xmpd>,
) -> Result<DecodedImage> {
    // When PLTE is present, everything decoded above is palette indices
    // (one byte per pixel), not final channel bytes — expand them into
    // real pixels here so DecodedImage::pixels always holds direct
    // channel data, matching every non-palette decode's shape (spec
    // section 4.3: expansion is purely a decoder-side concern).
    let pixels = if let Some(plte) = &plte {
        expand_indices(&pixels, &plte.entries, plte.bytes_per_entry)?
    } else {
        pixels
    };

    Ok(DecodedImage {
        ihdr,
        pixels,
        exif,
        json_chunks,
        icc_profile,
        xmp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cafe_format::chunk::write_chunk;
    use cafe_format::constants::{
        COLOR_TYPE_GRAY, COLOR_TYPE_RGBA, COMPRESSION_METHOD_ZSTD_BIT, SAMPLE_FORMAT_UINT,
        SIGNATURE,
    };
    use std::path::{Path, PathBuf};

    fn golden_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("golden")
    }

    fn read_golden(name: &str) -> Vec<u8> {
        let path = golden_dir().join(name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("failed to read golden {path:?}: {e}"))
    }

    fn read_malformed(name: &str) -> Vec<u8> {
        let path = golden_dir().join("malformed").join(name);
        std::fs::read(&path).unwrap_or_else(|e| panic!("failed to read golden {path:?}: {e}"))
    }

    #[test]
    fn test_decode_golden_minimal_1x1_gray() {
        let buf = read_golden("minimal_1x1_gray.cafe");
        let img = decode_bytes(&buf).expect("golden file should decode");
        assert_eq!(img.ihdr.width, 1);
        assert_eq!(img.ihdr.height, 1);
        assert_eq!(img.ihdr.color_type, COLOR_TYPE_GRAY);
        // predictor=None row, one gray sample = 0x7F.
        assert_eq!(img.pixels, vec![0x7F]);
    }

    #[test]
    fn test_decode_golden_minimal_2x2_rgba() {
        let buf = read_golden("minimal_2x2_rgba.cafe");
        let img = decode_bytes(&buf).expect("golden file should decode");
        assert_eq!(img.ihdr.width, 2);
        assert_eq!(img.ihdr.height, 2);
        assert_eq!(img.ihdr.color_type, COLOR_TYPE_RGBA);
        assert_eq!(
            img.pixels,
            vec![
                0x10, 0x20, 0x30, 0xFF, 0x11, 0x21, 0x31, 0xFF, // row 0
                0x12, 0x22, 0x32, 0xFF, 0x13, 0x23, 0x33, 0xFF, // row 1
            ]
        );
    }

    #[test]
    fn test_decode_golden_minimal_2x2_indexed_rgb() {
        use cafe_format::constants::COLOR_TYPE_RGB;
        let buf = read_golden("minimal_2x2_indexed_rgb.cafe");
        let img = decode_bytes(&buf).expect("golden file should decode");
        assert_eq!(img.ihdr.width, 2);
        assert_eq!(img.ihdr.height, 2);
        assert_eq!(img.ihdr.color_type, COLOR_TYPE_RGB);
        // row0=[red,green], row1=[green,red], expanded from indices.
        assert_eq!(
            img.pixels,
            vec![0xFF, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0x00]
        );
    }

    #[test]
    fn test_decode_golden_minimal_1x1_gray_with_metadata() {
        let buf = read_golden("minimal_1x1_gray_with_metadata.cafe");
        let img = decode_bytes(&buf).expect("golden file should decode");
        assert_eq!(img.ihdr.width, 1);
        assert_eq!(img.ihdr.height, 1);
        assert_eq!(img.ihdr.color_type, COLOR_TYPE_GRAY);
        assert_eq!(img.pixels, vec![0x7F]);
        assert_eq!(img.exif.as_deref(), Some(b"fake exif bytes".as_slice()));
        assert_eq!(img.json_chunks.len(), 1);
        assert_eq!(img.json_chunks[0].namespace, "com.example");
        assert_eq!(img.json_chunks[0].payload, "{\"a\":1}");
        assert_eq!(
            img.icc_profile.as_deref(),
            Some(b"fake icc profile bytes".as_slice())
        );
        assert_eq!(img.xmp.as_ref().unwrap().xml, "<x:xmpmeta></x:xmpmeta>");
    }

    #[test]
    fn test_decode_malformed_bad_signature_is_rejected() {
        let buf = read_malformed("bad_signature.cafe");
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(cafe_format::CafeError::InvalidSignature))
        ));
    }

    #[test]
    fn test_decode_malformed_truncated_header_is_rejected() {
        let buf = read_malformed("truncated_header.cafe");
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(cafe_format::CafeError::TruncatedFile(_)))
        ));
    }

    #[test]
    fn test_decode_malformed_crc_mismatch_is_rejected() {
        let buf = read_malformed("crc_mismatch.cafe");
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(
                cafe_format::CafeError::CrcMismatch { .. }
            ))
        ));
    }

    #[test]
    fn test_decode_malformed_invalid_ihdr_zero_width_is_rejected() {
        let buf = read_malformed("invalid_ihdr_zero_width.cafe");
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(cafe_format::CafeError::InvalidIhdr(_)))
        ));
    }

    #[test]
    fn test_decode_malformed_forged_length_is_rejected() {
        let buf = read_malformed("forged_length.cafe");
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(cafe_format::CafeError::TruncatedFile(_)))
        ));
    }

    #[test]
    fn test_decode_malformed_wrong_first_chunk_is_rejected() {
        let buf = read_malformed("wrong_first_chunk.cafe");
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(
                cafe_format::CafeError::UnexpectedChunkType { .. }
            ))
        ));
    }

    /// Builds a minimal valid file (signature + IHDR + one IDAT + IEND)
    /// with a caller-supplied predictor code and raw pixel rows, letting
    /// tests exercise the full decode path with different predictors,
    /// ZSTD-compressed IDATs, and adversarial trailers.
    fn build_file(
        ihdr: &Ihdr,
        idat_flag: u8,
        idat_data: &[u8],
        include_idim: Option<(u16, u16, u16, u16, u8)>,
        include_iend: bool,
    ) -> Vec<u8> {
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        if let Some((tw, th, tx, ty, scan)) = include_idim {
            let mut payload = Vec::with_capacity(9);
            payload.extend_from_slice(&tw.to_be_bytes());
            payload.extend_from_slice(&th.to_be_bytes());
            payload.extend_from_slice(&tx.to_be_bytes());
            payload.extend_from_slice(&ty.to_be_bytes());
            payload.push(scan);
            buf.extend(write_chunk(b"iDIM", 0x00, &payload));
        }
        buf.extend(write_chunk(b"IDAT", idat_flag, idat_data));
        if include_iend {
            buf.extend(write_chunk(b"IEND", 0x00, b""));
        }
        buf
    }

    fn gray_2x2_ihdr() -> Ihdr {
        Ihdr {
            width: 2,
            height: 2,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_GRAY,
            compression_method: 0,
        }
    }

    #[test]
    fn test_decode_with_explicit_1x1_idim_succeeds() {
        let ihdr = gray_2x2_ihdr();
        // bytes_per_row = 2, bpp = 1: rows are [pred, s0, s1].
        let idat_payload = vec![0u8, 10, 20, 0u8, 30, 40];
        let buf = build_file(&ihdr, 0x00, &idat_payload, Some((2, 2, 1, 1, 0)), true);
        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, vec![10, 20, 30, 40]);
    }

    #[test]
    fn test_decode_rejects_idim_declaring_multiple_tiles_with_only_one_idat() {
        let ihdr = gray_2x2_ihdr();
        // Consistent iDIM (2x2 tiles of 1x1 pixels covers a 2x2 image), but
        // the file only supplies one IDAT (correctly sized for the first
        // 1x1 tile: one row of [predictor, sample]) — a genuine
        // tile-count/IDAT-count mismatch, not a malformed iDIM or an
        // oversized/undersized payload.
        let idat_payload = vec![0u8, 10];
        let buf = build_file(&ihdr, 0x00, &idat_payload, Some((1, 1, 2, 2, 0)), true);
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::TilingMismatch(_))
        ));
    }

    #[test]
    fn test_decode_rejects_idim_single_tile_smaller_than_image() {
        let ihdr = gray_2x2_ihdr();
        let idat_payload = vec![0u8, 10, 20, 0u8, 30, 40];
        // Declares 1x1 tiles but a 1x1-pixel tile size, inconsistent with a 2x2 image.
        let buf = build_file(&ihdr, 0x00, &idat_payload, Some((1, 1, 1, 1, 0)), true);
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(cafe_format::CafeError::InvalidIdim(_)))
        ));
    }

    #[test]
    fn test_decode_rejects_multiple_idat_without_idim() {
        let ihdr = Ihdr {
            width: 1,
            height: 1,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_GRAY,
            compression_method: 0,
        };
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 5]));
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 6]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::TilingMismatch(_))
        ));
    }

    #[test]
    fn test_decode_rejects_fewer_idat_than_idim_declares() {
        let ihdr = Ihdr {
            width: 4,
            height: 4,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_GRAY,
            compression_method: 0,
        };
        // 2x2 tiles of 2x2 pixels = 4 tiles total, but only one correctly-
        // sized IDAT (one 2x2 tile: 2 rows of [predictor, 2 samples]) is
        // given for the first tile.
        let idat_payload = vec![0u8, 1, 2, 0u8, 3, 4];
        let buf = build_file(&ihdr, 0x00, &idat_payload, Some((2, 2, 2, 2, 0)), true);
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::TilingMismatch(_))
        ));
    }

    #[test]
    fn test_decode_rejects_duplicate_idim_chunk() {
        let ihdr = gray_2x2_ihdr();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        let mut payload = Vec::with_capacity(9);
        payload.extend_from_slice(&2u16.to_be_bytes());
        payload.extend_from_slice(&2u16.to_be_bytes());
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.push(0u8);
        buf.extend(write_chunk(b"iDIM", 0x00, &payload));
        buf.extend(write_chunk(b"iDIM", 0x00, &payload));
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::TilingMismatch(_))
        ));
    }

    #[test]
    fn test_decode_rejects_idim_appearing_after_first_idat() {
        let ihdr = gray_2x2_ihdr();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        let mut payload = Vec::with_capacity(9);
        payload.extend_from_slice(&2u16.to_be_bytes());
        payload.extend_from_slice(&2u16.to_be_bytes());
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.push(0u8);
        buf.extend(write_chunk(b"iDIM", 0x00, &payload));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::TilingMismatch(_))
        ));
    }

    #[test]
    fn test_decode_multi_tile_row_major_roundtrip() {
        use crate::predictor::PREDICTOR_NONE;
        use crate::tile::encode_tile_rows;

        // 4x4 gray image split into 2x2 tiles of 2x2 pixels each, row-major
        // scan order (spec section 4.2).
        let width = 4u32;
        let height = 4u32;
        let ihdr = Ihdr {
            width,
            height,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_GRAY,
            compression_method: 0,
        };
        // Full image, row-major, values = row*10 + col for easy checking.
        let full: Vec<u8> = (0..height)
            .flat_map(|r| (0..width).map(move |c| (r * 10 + c) as u8))
            .collect();

        // Tiles in row-major order: (0,0),(1,0),(0,1),(1,1), each 2x2.
        let tile_at = |tx: u32, ty: u32| -> Vec<u8> {
            let mut out = Vec::new();
            for r in 0..2u32 {
                for c in 0..2u32 {
                    let row = ty * 2 + r;
                    let col = tx * 2 + c;
                    out.push(full[(row * width + col) as usize]);
                }
            }
            out
        };

        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        let mut idim_payload = Vec::with_capacity(9);
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.push(0u8); // row-major
        buf.extend(write_chunk(b"iDIM", 0x00, &idim_payload));
        for (tx, ty) in [(0u32, 0u32), (1, 0), (0, 1), (1, 1)] {
            let raw = tile_at(tx, ty);
            let payload = encode_tile_rows(&raw, 2, 2, 1, PREDICTOR_NONE).unwrap();
            buf.extend(write_chunk(b"IDAT", 0x00, &payload));
        }
        buf.extend(write_chunk(b"IEND", 0x00, b""));

        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, full);
    }

    #[test]
    fn test_decode_multi_tile_z_order_roundtrip() {
        use crate::predictor::PREDICTOR_NONE;
        use crate::tile::encode_tile_rows;

        // Same 4x4 image and tiling as the row-major test, but scan_order=1
        // (Z-order): IDATs must appear in Morton order (0,0),(1,0),(0,1),(1,1)
        // for a 2x2 tile grid (matches tiling::tests's known sequence).
        let width = 4u32;
        let height = 4u32;
        let ihdr = Ihdr {
            width,
            height,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_GRAY,
            compression_method: 0,
        };
        let full: Vec<u8> = (0..height)
            .flat_map(|r| (0..width).map(move |c| (r * 10 + c) as u8))
            .collect();
        let tile_at = |tx: u32, ty: u32| -> Vec<u8> {
            let mut out = Vec::new();
            for r in 0..2u32 {
                for c in 0..2u32 {
                    let row = ty * 2 + r;
                    let col = tx * 2 + c;
                    out.push(full[(row * width + col) as usize]);
                }
            }
            out
        };

        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        let mut idim_payload = Vec::with_capacity(9);
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.push(1u8); // Z-order
        buf.extend(write_chunk(b"iDIM", 0x00, &idim_payload));
        // Morton order for a 2x2 grid is the same as row-major: (0,0),(1,0),(0,1),(1,1).
        for (tx, ty) in [(0u32, 0u32), (1, 0), (0, 1), (1, 1)] {
            let raw = tile_at(tx, ty);
            let payload = encode_tile_rows(&raw, 2, 2, 1, PREDICTOR_NONE).unwrap();
            buf.extend(write_chunk(b"IDAT", 0x00, &payload));
        }
        buf.extend(write_chunk(b"IEND", 0x00, b""));

        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, full);
    }

    #[test]
    fn test_decode_multi_tile_with_partial_edge_tiles() {
        use crate::predictor::PREDICTOR_NONE;
        use crate::tile::encode_tile_rows;

        // 3x3 image, tile size 2x2 -> tiles_x=tiles_y=2 (ceil(3/2)), so the
        // right column and bottom row of tiles are only 1 pixel wide/tall.
        let width = 3u32;
        let height = 3u32;
        let ihdr = Ihdr {
            width,
            height,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_GRAY,
            compression_method: 0,
        };
        let full: Vec<u8> = (0..(width * height) as u8).collect();

        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        let mut idim_payload = Vec::with_capacity(9);
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.extend_from_slice(&2u16.to_be_bytes());
        idim_payload.push(0u8);
        buf.extend(write_chunk(b"iDIM", 0x00, &idim_payload));

        // Tile rects (row-major order): (0,0)=2x2, (1,0)=1x2, (0,1)=2x1, (1,1)=1x1.
        let rects = [
            (0u32, 0u32, 2u32, 2u32),
            (2, 0, 1, 2),
            (0, 2, 2, 1),
            (2, 2, 1, 1),
        ];
        for (ox, oy, tw, th) in rects {
            let mut raw = Vec::new();
            for r in 0..th {
                for c in 0..tw {
                    raw.push(full[((oy + r) * width + (ox + c)) as usize]);
                }
            }
            let payload = encode_tile_rows(&raw, th, tw, 1, PREDICTOR_NONE).unwrap();
            buf.extend(write_chunk(b"IDAT", 0x00, &payload));
        }
        buf.extend(write_chunk(b"IEND", 0x00, b""));

        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, full);
    }

    #[test]
    fn test_decode_rejects_missing_idat() {
        let ihdr = gray_2x2_ihdr();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(cafe_format::CafeError::TruncatedFile(_)))
        ));
    }

    #[test]
    fn test_decode_rejects_missing_iend() {
        let ihdr = gray_2x2_ihdr();
        let idat_payload = vec![0u8, 10, 20, 0u8, 30, 40];
        let buf = build_file(&ihdr, 0x00, &idat_payload, None, false);
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(cafe_format::CafeError::TruncatedFile(_)))
        ));
    }

    #[test]
    fn test_decode_skips_unrecognized_ancillary_chunk() {
        let ihdr = gray_2x2_ihdr();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"zzzz", 0x00, b"unknown ancillary data"));
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, vec![10, 20, 30, 40]);
    }

    #[test]
    fn test_decode_rejects_unrecognized_critical_chunk() {
        let ihdr = gray_2x2_ihdr();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"ZZZZ", 0x00, b"unknown critical data"));
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(
                cafe_format::CafeError::UnsupportedFeature(_)
            ))
        ));
    }

    #[test]
    fn test_decode_zstd_compressed_idat_roundtrip() {
        // Large enough (32x32, constant gray value) that the ZSTD
        // candidate reliably beats raw despite per-frame overhead (spec
        // section 3.2's fallback only picks ZSTD when it actually wins) —
        // a tiny tile's ZSTD frame overhead can exceed its raw size.
        let width = 32u32;
        let height = 32u32;
        let ihdr = Ihdr {
            width,
            height,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_GRAY,
            compression_method: COMPRESSION_METHOD_ZSTD_BIT,
        };
        let mut raw_payload = Vec::new();
        for _ in 0..height {
            raw_payload.push(0u8); // predictor: None
            raw_payload.extend(std::iter::repeat_n(42u8, width as usize));
        }
        let (flag, compressed) =
            crate::zstd_codec::compress_with_fallback(&raw_payload, 19).unwrap();
        assert_eq!(flag, crate::zstd_codec::FLAG_ZSTD);
        let buf = build_file(&ihdr, flag, &compressed, None, true);
        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, vec![42u8; (width * height) as usize]);
    }

    #[test]
    fn test_decode_rgba_with_paeth_predictor_roundtrip() {
        use crate::predictor::PREDICTOR_PAETH;
        use crate::tile::encode_tile_rows;

        let ihdr = Ihdr {
            width: 3,
            height: 3,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_RGBA,
            compression_method: 0,
        };
        let raw: Vec<u8> = (0..(3 * 3 * 4)).map(|i| ((i * 13) % 251) as u8).collect();
        let bytes_per_row = 3 * 4;
        let idat_payload = encode_tile_rows(&raw, 3, bytes_per_row, 4, PREDICTOR_PAETH).unwrap();
        let buf = build_file(&ihdr, 0x00, &idat_payload, None, true);
        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, raw);
    }

    #[test]
    fn test_decode_plte_roundtrip() {
        use crate::predictor::PREDICTOR_NONE;
        use crate::tile::encode_tile_rows;
        use cafe_format::constants::COLOR_TYPE_RGB;
        use cafe_format::Plte;

        // 2x2 RGB image, 2 distinct colors: red, green, red, green.
        let ihdr = Ihdr {
            width: 2,
            height: 2,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_RGB,
            compression_method: 0,
        };
        let plte = Plte::from_colors(COLOR_TYPE_RGB, &[255, 0, 0, 0, 255, 0]).unwrap();
        // Indices: row0=[0,1], row1=[0,1], bpp=1 (one index byte/pixel).
        let indices = vec![0u8, 1, 0, 1];
        let idat_payload = encode_tile_rows(&indices, 2, 2, 1, PREDICTOR_NONE).unwrap();

        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(plte.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &idat_payload));
        buf.extend(write_chunk(b"IEND", 0x00, b""));

        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, vec![255, 0, 0, 0, 255, 0, 255, 0, 0, 0, 255, 0]);
    }

    #[test]
    fn test_decode_rejects_duplicate_plte_chunk() {
        use cafe_format::constants::COLOR_TYPE_RGB;
        use cafe_format::Plte;

        let ihdr = Ihdr {
            width: 1,
            height: 1,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_RGB,
            compression_method: 0,
        };
        let plte = Plte::from_colors(COLOR_TYPE_RGB, &[255, 0, 0]).unwrap();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(plte.to_chunk_bytes());
        buf.extend(plte.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 0]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::TilingMismatch(_))
        ));
    }

    #[test]
    fn test_decode_rejects_plte_appearing_after_first_idat() {
        use cafe_format::constants::COLOR_TYPE_RGB;
        use cafe_format::Plte;

        let ihdr = Ihdr {
            width: 1,
            height: 1,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_RGB,
            compression_method: 0,
        };
        let plte = Plte::from_colors(COLOR_TYPE_RGB, &[255, 0, 0]).unwrap();
        // Without PLTE parsed yet, the decoder treats bpp as 3 (RGB direct)
        // for this first IDAT: one predictor byte + 3 sample bytes.
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 0, 0, 0]));
        buf.extend(plte.to_chunk_bytes());
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::TilingMismatch(_))
        ));
    }

    #[test]
    fn test_decode_rejects_out_of_range_palette_index() {
        use crate::predictor::PREDICTOR_NONE;
        use crate::tile::encode_tile_rows;
        use cafe_format::constants::COLOR_TYPE_RGB;
        use cafe_format::Plte;

        let ihdr = Ihdr {
            width: 1,
            height: 1,
            bit_depth: 8,
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_RGB,
            compression_method: 0,
        };
        // Only 1 entry (index 0 valid), but the IDAT references index 5.
        let plte = Plte::from_colors(COLOR_TYPE_RGB, &[255, 0, 0]).unwrap();
        let idat_payload = encode_tile_rows(&[5u8], 1, 1, 1, PREDICTOR_NONE).unwrap();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(plte.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &idat_payload));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::InvalidPaletteIndex(5))
        ));
    }

    #[test]
    fn test_decode_rejects_plte_with_inconsistent_bit_depth() {
        use cafe_format::constants::COLOR_TYPE_RGB;
        use cafe_format::Plte;

        let ihdr = Ihdr {
            width: 1,
            height: 1,
            bit_depth: 16, // PLTE requires bit_depth=8
            sample_format: SAMPLE_FORMAT_UINT,
            color_type: COLOR_TYPE_RGB,
            compression_method: 0,
        };
        let plte = Plte::from_colors(COLOR_TYPE_RGB, &[255, 0, 0]).unwrap();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(plte.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 0]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            decode_bytes(&buf),
            Err(CodecError::Format(cafe_format::CafeError::InvalidPlte(_)))
        ));
    }

    #[test]
    fn test_decode_parses_exif_json_iccp_xmpd_chunks() {
        let ihdr = gray_2x2_ihdr();
        let json = JsonChunk::new("com.example", "{\"a\":1}").unwrap();
        let xmpd = Xmpd::new("<x:xmpmeta></x:xmpmeta>");
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"eXIF", 0x00, b"fake exif bytes"));
        buf.extend(json.to_chunk_bytes());
        buf.extend(write_chunk(b"iCCP", 0x00, b"fake icc profile bytes"));
        buf.extend(xmpd.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));

        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, vec![10, 20, 30, 40]);
        assert_eq!(img.exif.as_deref(), Some(b"fake exif bytes".as_slice()));
        assert_eq!(img.json_chunks, vec![json]);
        assert_eq!(
            img.icc_profile.as_deref(),
            Some(b"fake icc profile bytes".as_slice())
        );
        assert_eq!(img.xmp, Some(xmpd));
    }

    #[test]
    fn test_decode_keeps_only_first_instance_of_single_instance_metadata_chunks() {
        // Spec section 4.5: "a decoder finding more than one must consider
        // only the first" — applied consistently here to eXIF/iCCP/xMPd.
        let ihdr = gray_2x2_ihdr();
        let xmpd_first = Xmpd::new("first");
        let xmpd_second = Xmpd::new("second");
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"eXIF", 0x00, b"first exif"));
        buf.extend(write_chunk(b"eXIF", 0x00, b"second exif"));
        buf.extend(write_chunk(b"iCCP", 0x00, b"first icc"));
        buf.extend(write_chunk(b"iCCP", 0x00, b"second icc"));
        buf.extend(xmpd_first.to_chunk_bytes());
        buf.extend(xmpd_second.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));

        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.exif.as_deref(), Some(b"first exif".as_slice()));
        assert_eq!(img.icc_profile.as_deref(), Some(b"first icc".as_slice()));
        assert_eq!(img.xmp, Some(xmpd_first));
    }

    #[test]
    fn test_decode_keeps_multiple_json_chunks_in_file_order() {
        // Spec section 4.6: jSON is the only metadata chunk type allowed
        // to repeat.
        let ihdr = gray_2x2_ihdr();
        let json_a = JsonChunk::new("a.namespace", "{\"n\":1}").unwrap();
        let json_b = JsonChunk::new("b.namespace", "{\"n\":2}").unwrap();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(json_a.to_chunk_bytes());
        buf.extend(json_b.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));

        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.json_chunks, vec![json_a, json_b]);
    }

    #[test]
    fn test_decode_silently_discards_malformed_json_content() {
        // Spec section 8.4: malformed ancillary *content* must not
        // invalidate the file — this jSON payload has invalid JSON
        // syntax (unterminated object) but valid chunk framing, so
        // decoding as a whole must still succeed with the chunk simply
        // absent from json_chunks.
        let ihdr = gray_2x2_ihdr();
        let mut json_payload = vec![b"ns".len() as u8];
        json_payload.extend_from_slice(b"ns");
        json_payload.extend_from_slice(b"{not valid json");
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"jSON", 0x00, &json_payload));
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));

        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, vec![10, 20, 30, 40]);
        assert!(img.json_chunks.is_empty());
    }

    #[test]
    fn test_decode_silently_discards_non_utf8_xmpd_content() {
        // Spec section 8.4: a non-UTF-8 xMPd payload is a content-level
        // problem, discarded, not a decode-aborting error.
        let ihdr = gray_2x2_ihdr();
        let invalid_utf8: &[u8] = &[0xFF, 0xFE, 0xFD];
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"xMPd", 0x00, invalid_utf8));
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));

        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.pixels, vec![10, 20, 30, 40]);
        assert_eq!(img.xmp, None);
    }

    #[test]
    fn test_decode_with_no_metadata_chunks_leaves_metadata_fields_empty() {
        let ihdr = gray_2x2_ihdr();
        let buf = build_file(&ihdr, 0x00, &[0u8, 10, 20, 0u8, 30, 40], None, true);
        let img = decode_bytes(&buf).unwrap();
        assert_eq!(img.exif, None);
        assert!(img.json_chunks.is_empty());
        assert_eq!(img.icc_profile, None);
        assert_eq!(img.xmp, None);
    }

    // --- decode_bytes_parallel parity tests -------------------------------
    //
    // `decode_bytes_parallel` shares `parse_chunks`/`decode_tile_into`/
    // `finish_decoded_image` with `decode_bytes`, so these tests focus
    // specifically on confirming the two produce identical output across a
    // range of tile counts (including counts below/above
    // `crate::parallel::MIN_TILES_FOR_PARALLEL`), not on re-testing framing
    // rules already covered above.

    fn encode_test_image(
        width: u32,
        height: u32,
        color_type: u8,
        tile_size: Option<(u16, u16)>,
    ) -> (Vec<u8>, Vec<u8>) {
        let channels = match color_type {
            COLOR_TYPE_GRAY => 1u32,
            COLOR_TYPE_RGBA => 4,
            other => panic!("unsupported color_type {other} in test helper"),
        };
        let raw: Vec<u8> = (0..(width * height * channels))
            .map(|i| ((i * 37 + 11) % 251) as u8)
            .collect();
        let buf = crate::encoder::encode_bytes(
            width,
            height,
            8,
            SAMPLE_FORMAT_UINT,
            color_type,
            &raw,
            crate::encoder::EncoderOptions {
                tile_size,
                ..Default::default()
            },
        )
        .unwrap();
        (buf, raw)
    }

    #[test]
    fn test_decode_bytes_parallel_matches_sequential_single_tile() {
        let (buf, raw) = encode_test_image(4, 4, COLOR_TYPE_GRAY, None);
        let seq = decode_bytes(&buf).unwrap();
        let par = decode_bytes_parallel(&buf).unwrap();
        assert_eq!(seq, par);
        assert_eq!(seq.pixels, raw);
    }

    #[test]
    fn test_decode_bytes_parallel_matches_sequential_below_threshold_tile_count() {
        // 2x2 tiles of 3x2 pixels each = 4 tiles total, below
        // MIN_TILES_FOR_PARALLEL (falls back to sequential internally, but
        // must still match decode_bytes exactly).
        let (buf, raw) = encode_test_image(6, 4, COLOR_TYPE_GRAY, Some((3, 2)));
        let seq = decode_bytes(&buf).unwrap();
        let par = decode_bytes_parallel(&buf).unwrap();
        assert_eq!(seq, par);
        assert_eq!(seq.pixels, raw);
    }

    #[test]
    fn test_decode_bytes_parallel_matches_sequential_many_tiles() {
        // 8x8 tiles of 4x4 pixels each = 16 tiles, well above the
        // parallel threshold, RGBA to also exercise bpp > 1.
        let (buf, raw) = encode_test_image(32, 32, COLOR_TYPE_RGBA, Some((4, 4)));
        let seq = decode_bytes(&buf).unwrap();
        let par = decode_bytes_parallel(&buf).unwrap();
        assert_eq!(seq, par);
        assert_eq!(seq.pixels, raw);
    }

    #[test]
    fn test_decode_bytes_parallel_matches_sequential_with_partial_edge_tiles() {
        // 5x5 image with 2x2 tiles: tiles_x=tiles_y=3, right/bottom tiles
        // are partial.
        let (buf, raw) = encode_test_image(5, 5, COLOR_TYPE_GRAY, Some((2, 2)));
        let seq = decode_bytes(&buf).unwrap();
        let par = decode_bytes_parallel(&buf).unwrap();
        assert_eq!(seq, par);
        assert_eq!(seq.pixels, raw);
    }

    #[test]
    fn test_decode_bytes_parallel_propagates_same_errors_as_sequential() {
        let malformed = read_malformed("bad_signature.cafe");
        let seq_err = decode_bytes(&malformed).unwrap_err();
        let par_err = decode_bytes_parallel(&malformed).unwrap_err();
        assert_eq!(format!("{seq_err:?}"), format!("{par_err:?}"));
    }

    #[test]
    fn test_decode_bytes_parallel_matches_sequential_against_golden_fixture() {
        let buf = read_golden("minimal_2x2_rgba.cafe");
        let seq = decode_bytes(&buf).unwrap();
        let par = decode_bytes_parallel(&buf).unwrap();
        assert_eq!(seq, par);
    }

    // --- Decoder<R> / decode_reader (streaming) tests ---

    /// A `Read` that hands out at most one byte per call, to prove the
    /// streaming path never assumes a read returns a full chunk field.
    struct OneByteAtATime<'a>(&'a [u8]);

    impl std::io::Read for OneByteAtATime<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() || out.is_empty() {
                return Ok(0);
            }
            out[0] = self.0[0];
            self.0 = &self.0[1..];
            Ok(1)
        }
    }

    fn collect_tiles(buf: &[u8]) -> (Vec<StreamedTile>, Ihdr) {
        let mut dec = Decoder::new(buf).unwrap();
        let ihdr = *dec.ihdr();
        let mut tiles = Vec::new();
        while let Some(t) = dec.next_tile().unwrap() {
            tiles.push(t);
        }
        assert_eq!(dec.tiles_decoded(), dec.tile_count());
        (tiles, ihdr)
    }

    #[test]
    fn test_decode_reader_matches_decode_bytes_for_goldens() {
        for name in [
            "minimal_1x1_gray.cafe",
            "minimal_2x2_rgba.cafe",
            "minimal_2x2_indexed_rgb.cafe",
            "minimal_1x1_gray_with_metadata.cafe",
        ] {
            let buf = read_golden(name);
            assert_eq!(
                decode_reader(buf.as_slice()).unwrap(),
                decode_bytes(&buf).unwrap(),
                "{name}"
            );
        }
    }

    #[test]
    fn test_decode_reader_matches_decode_bytes_tiled_and_partial() {
        for (w, h, ct, tile) in [
            (8, 8, COLOR_TYPE_GRAY, None),
            (32, 32, COLOR_TYPE_RGBA, Some((4, 4))),
            (5, 5, COLOR_TYPE_GRAY, Some((2, 2))),
            (37, 19, COLOR_TYPE_RGBA, Some((8, 4))),
        ] {
            let (buf, raw) = encode_test_image(w, h, ct, tile);
            let img = decode_reader(buf.as_slice()).unwrap();
            assert_eq!(img, decode_bytes(&buf).unwrap());
            assert_eq!(img.pixels, raw);
        }
    }

    #[test]
    fn test_decode_reader_z_order_matches_decode_bytes() {
        let raw: Vec<u8> = (0..(16 * 16 * 4)).map(|i| (i * 13 % 251) as u8).collect();
        let buf = crate::encoder::encode_bytes(
            16,
            16,
            8,
            SAMPLE_FORMAT_UINT,
            COLOR_TYPE_RGBA,
            &raw,
            crate::encoder::EncoderOptions {
                tile_size: Some((4, 4)),
                scan_order: cafe_format::constants::SCAN_ORDER_Z_ORDER,
                ..Default::default()
            },
        )
        .unwrap();
        let img = decode_reader(buf.as_slice()).unwrap();
        assert_eq!(img, decode_bytes(&buf).unwrap());
        assert_eq!(img.pixels, raw);
    }

    #[test]
    fn test_decode_reader_palette_matches_decode_bytes() {
        use cafe_format::constants::COLOR_TYPE_RGB;
        let pixels: Vec<u8> = (0..(8 * 8))
            .flat_map(|i| {
                if i % 3 == 0 {
                    [255u8, 0, 0]
                } else {
                    [0, 255, 0]
                }
            })
            .collect();
        let pal = crate::palette::build_palette(&pixels, 3).unwrap();
        let buf = crate::encoder::encode_bytes(
            8,
            8,
            8,
            SAMPLE_FORMAT_UINT,
            COLOR_TYPE_RGB,
            &pal.indices,
            crate::encoder::EncoderOptions {
                palette: Some(pal.entries.clone()),
                tile_size: Some((4, 4)),
                ..Default::default()
            },
        )
        .unwrap();
        let img = decode_reader(buf.as_slice()).unwrap();
        assert_eq!(img, decode_bytes(&buf).unwrap());
        assert_eq!(img.pixels, pixels);
    }

    #[test]
    fn test_decoder_handles_one_byte_reads() {
        let (buf, raw) = encode_test_image(20, 12, COLOR_TYPE_RGBA, Some((8, 8)));
        let img = decode_reader(OneByteAtATime(&buf)).unwrap();
        assert_eq!(img.pixels, raw);
        assert_eq!(img, decode_bytes(&buf).unwrap());
    }

    #[test]
    fn test_decoder_yields_tiles_in_scan_order_with_correct_geometry() {
        // 5x5 with 2x2 tiles: 3x3 grid, edge tiles partial, row-major.
        let (buf, raw) = encode_test_image(5, 5, COLOR_TYPE_GRAY, Some((2, 2)));
        let (tiles, ihdr) = collect_tiles(&buf);
        assert_eq!(tiles.len(), 9);
        let expected = [
            (0, 0, 2, 2),
            (2, 0, 2, 2),
            (4, 0, 1, 2),
            (0, 2, 2, 2),
            (2, 2, 2, 2),
            (4, 2, 1, 2),
            (0, 4, 2, 1),
            (2, 4, 2, 1),
            (4, 4, 1, 1),
        ];
        for (i, (t, (x, y, w, h))) in tiles.iter().zip(expected).enumerate() {
            assert_eq!(
                (t.index, t.x, t.y, t.width, t.height),
                (i, x, y, w, h),
                "tile {i}"
            );
            assert_eq!(t.pixels.len() as u32, w * h);
            // Each tile's pixels must equal that rectangle of the source.
            for row in 0..h {
                for col in 0..w {
                    let src = ((y + row) * ihdr.width + x + col) as usize;
                    assert_eq!(t.pixels[(row * w + col) as usize], raw[src]);
                }
            }
        }
    }

    #[test]
    fn test_decoder_header_and_metadata_available_before_first_tile() {
        let buf = read_golden("minimal_1x1_gray_with_metadata.cafe");
        let dec = Decoder::new(buf.as_slice()).unwrap();
        assert_eq!(dec.ihdr().width, 1);
        assert_eq!(dec.tile_count(), 1);
        assert_eq!(dec.tiles_decoded(), 0);
        assert_eq!(dec.exif(), Some(b"fake exif bytes".as_slice()));
        assert_eq!(dec.json_chunks().len(), 1);
        assert_eq!(
            dec.icc_profile(),
            Some(b"fake icc profile bytes".as_slice())
        );
        assert_eq!(dec.xmp().unwrap().xml, "<x:xmpmeta></x:xmpmeta>");
    }

    #[test]
    fn test_decoder_fused_after_end_and_after_error() {
        let buf = read_golden("minimal_1x1_gray.cafe");
        let mut dec = Decoder::new(buf.as_slice()).unwrap();
        assert!(dec.next_tile().unwrap().is_some());
        assert!(dec.next_tile().unwrap().is_none());
        assert!(dec.next_tile().unwrap().is_none());

        // Truncate before IEND: first tile decodes, then the error, then fused.
        let mut cut = read_golden("minimal_2x2_rgba.cafe");
        cut.truncate(cut.len() - 12); // drop the whole IEND chunk
        let mut dec = Decoder::new(cut.as_slice()).unwrap();
        assert!(dec.next_tile().unwrap().is_some());
        assert!(matches!(
            dec.next_tile(),
            Err(CodecError::Format(cafe_format::CafeError::TruncatedFile(_)))
        ));
        assert!(dec.next_tile().unwrap().is_none());
    }

    #[test]
    fn test_decoder_rejects_same_malformed_goldens_as_decode_bytes() {
        for name in [
            "bad_signature.cafe",
            "truncated_header.cafe",
            "crc_mismatch.cafe",
            "invalid_ihdr_zero_width.cafe",
            "forged_length.cafe",
            "wrong_first_chunk.cafe",
            "plte_entry_count_zero.cafe",
        ] {
            let buf = read_malformed(name);
            let streamed = decode_reader(buf.as_slice()).unwrap_err();
            let whole = decode_bytes(&buf).unwrap_err();
            assert_eq!(
                std::mem::discriminant(&streamed),
                std::mem::discriminant(&whole),
                "{name}: streamed={streamed:?} whole={whole:?}"
            );
        }
    }

    #[test]
    fn test_decoder_new_rejects_file_with_no_idat() {
        let ihdr = gray_2x2_ihdr();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        assert!(matches!(
            Decoder::new(buf.as_slice()),
            Err(CodecError::Format(cafe_format::CafeError::TruncatedFile(_)))
        ));
    }

    #[test]
    fn test_decoder_rejects_too_many_and_too_few_idats() {
        // Too many: no iDIM (1 tile) but two IDATs.
        let ihdr = Ihdr {
            width: 1,
            height: 1,
            ..gray_2x2_ihdr()
        };
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 5]));
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 6]));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        let mut dec = Decoder::new(buf.as_slice()).unwrap();
        assert!(dec.next_tile().unwrap().is_some());
        assert!(matches!(
            dec.next_tile(),
            Err(CodecError::TilingMismatch(_))
        ));

        // Too few: iDIM declares 4 tiles, only 1 IDAT, then IEND.
        let ihdr = Ihdr {
            width: 4,
            height: 4,
            ..gray_2x2_ihdr()
        };
        let buf = build_file(
            &ihdr,
            0x00,
            &[0u8, 1, 2, 0u8, 3, 4],
            Some((2, 2, 2, 2, 0)),
            true,
        );
        let mut dec = Decoder::new(buf.as_slice()).unwrap();
        assert!(dec.next_tile().unwrap().is_some());
        assert!(matches!(
            dec.next_tile(),
            Err(CodecError::TilingMismatch(_))
        ));
    }

    #[test]
    fn test_decoder_rejects_idim_after_first_idat() {
        let ihdr = gray_2x2_ihdr();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend(write_chunk(b"IDAT", 0x00, &[0u8, 10, 20, 0u8, 30, 40]));
        let idim = [0u8, 2, 0, 2, 0, 1, 0, 1, 0];
        buf.extend(write_chunk(b"iDIM", 0x00, &idim));
        buf.extend(write_chunk(b"IEND", 0x00, b""));
        let mut dec = Decoder::new(buf.as_slice()).unwrap();
        // The out-of-order iDIM is hit while looking for the next chunk
        // after the (valid, single-tile) first IDAT was delivered.
        assert!(dec.next_tile().unwrap().is_some());
        assert!(matches!(
            dec.next_tile(),
            Err(CodecError::TilingMismatch(_))
        ));
    }

    #[test]
    fn test_decoder_forged_huge_length_does_not_allocate_declared_size() {
        // Valid signature + IHDR, then a chunk header claiming ~512 MiB of
        // Data followed by nothing. Must fail promptly as truncated.
        let ihdr = gray_2x2_ihdr();
        let mut buf = SIGNATURE.to_vec();
        buf.extend(ihdr.to_chunk_bytes());
        buf.extend_from_slice(&(512u32 * 1024 * 1024).to_be_bytes());
        buf.extend_from_slice(b"IDAT");
        buf.push(0x00);
        assert!(matches!(
            Decoder::new(buf.as_slice()),
            Err(CodecError::Format(cafe_format::CafeError::TruncatedFile(_)))
        ));
    }

    #[test]
    fn test_decode_reader_never_panics_on_every_truncation_of_a_valid_file() {
        let (buf, _) = encode_test_image(9, 9, COLOR_TYPE_RGBA, Some((4, 4)));
        for len in 0..buf.len() {
            assert!(
                decode_reader(&buf[..len]).is_err(),
                "truncation to {len} bytes must be an error"
            );
        }
    }
}
