//! A-law (ITU-T G.711 §2) codec — single-sample conversion helpers plus
//! [`AlawDecoder`] / [`AlawEncoder`] implementing the `oxideav_core`
//! traits. Each encoded byte carries exactly one S16 PCM sample.

use crate::codec::{Decode, Encode};
use crate::tables::{ALAW_DECODE, ALAW_DECODE_LE, ALAW_ENCODE, alaw_encode_arith};
use oxideav_core::{
    CodecId, CodecParameters, Decoder, Encoder, Frame, Packet, Result, SharedPacket,
};

/// Decode one A-law byte to a linear S16 sample. Direct LUT lookup
/// against [`ALAW_DECODE`].
#[inline]
pub fn decode_sample(byte: u8) -> i16 {
    ALAW_DECODE[byte as usize]
}

/// Encode one S16 sample as an A-law byte (ITU-T G.711 §2). Direct LUT
/// lookup against [`ALAW_ENCODE`] — every entry in that table was
/// produced at compile time by [`encode_sample_arith`] (the arithmetic
/// implementation of §2), so the table is bit-exact-by-construction
/// relative to the spec formula and the runtime hot path is a single
/// 64 KiB-LUT load instead of segment branch + mantissa shift + XOR.
///
/// If you want the formula instead of the table — e.g. to assert
/// equality with the LUT in a test — call [`encode_sample_arith`].
#[inline]
pub fn encode_sample(sample: i16) -> u8 {
    ALAW_ENCODE[sample as u16 as usize]
}

/// Arithmetic A-law encode (ITU-T G.711 §2). Same result as
/// [`encode_sample`] but computed from the formula every call instead of
/// loaded from [`ALAW_ENCODE`]:
///
/// 1. Extract sign; work with absolute magnitude (clamped to the largest
///    representable A-law level = 32256).
/// 2. Find the segment — the position of the topmost set bit of the
///    magnitude. Segments 1..=7 correspond to the magnitude falling into
///    the ranges `[256..512), [512..1024), ..., [16384..32768)`.
/// 3. Extract the 4-bit mantissa from the bits immediately below the
///    segment bit.
/// 4. Compose S|E|M, then XOR with 0x55 for the on-wire alternate-bit
///    inversion.
///
/// Kept public so callers that legitimately do not want the 64 KiB
/// static LUT linked into their binary, or a test that wants a second
/// source of truth, can reach the spec formula directly.
#[inline]
pub fn encode_sample_arith(sample: i16) -> u8 {
    alaw_encode_arith(sample)
}

// -------------- batch (slice) helpers --------------
//
// Allocation-free bulk conversion over caller-provided buffers. Each
// helper is the exact loop the trait surface runs (the decoder /
// encoder below delegate to `decode_slice_to_le_bytes` /
// `encode_slice_from_le_bytes`), exposed so callers that already own
// their buffers — a jitter buffer, a ring buffer, an FFI boundary —
// can convert without constructing a `Packet` / `Frame` pair or
// paying a per-call `Vec` allocation. Every output value is defined
// per-sample by the corresponding single-sample function; the slice
// forms add no state and no rounding of their own.

/// Decode a slice of A-law bytes into a caller-provided S16 buffer.
/// `output[i]` is exactly [`decode_sample`]`(input[i])` for every `i`.
///
/// # Panics
///
/// Panics if `input.len() != output.len()`.
pub fn decode_slice(input: &[u8], output: &mut [i16]) {
    assert_eq!(
        input.len(),
        output.len(),
        "G.711 A-law decode_slice: input and output lengths must match"
    );
    for (&b, dst) in input.iter().zip(output.iter_mut()) {
        *dst = ALAW_DECODE[b as usize];
    }
}

/// Decode a slice of A-law bytes into a caller-provided buffer of
/// **little-endian S16 byte pairs** — `output[2*i..2*i+2]` is exactly
/// [`decode_sample`]`(input[i]).to_le_bytes()`. This is the loop the
/// trait-surface decoder ([`AlawDecoder`]) runs; it indexes the
/// pre-serialized [`ALAW_DECODE_LE`] table so each sample is a single
/// fixed-width 2-byte copy from `.rodata`.
///
/// # Panics
///
/// Panics if `output.len() != input.len() * 2`.
pub fn decode_slice_to_le_bytes(input: &[u8], output: &mut [u8]) {
    assert_eq!(
        input.len() * 2,
        output.len(),
        "G.711 A-law decode_slice_to_le_bytes: output must be exactly 2 bytes per input byte"
    );
    for (&b, dst) in input.iter().zip(output.as_chunks_mut::<2>().0) {
        *dst = ALAW_DECODE_LE[b as usize];
    }
}

/// Encode a slice of S16 samples into a caller-provided A-law byte
/// buffer. `output[i]` is exactly [`encode_sample`]`(input[i])` for
/// every `i`.
///
/// # Panics
///
/// Panics if `input.len() != output.len()`.
pub fn encode_slice(input: &[i16], output: &mut [u8]) {
    assert_eq!(
        input.len(),
        output.len(),
        "G.711 A-law encode_slice: input and output lengths must match"
    );
    for (&s, dst) in input.iter().zip(output.iter_mut()) {
        *dst = ALAW_ENCODE[s as u16 as usize];
    }
}

/// Encode a slice of **little-endian S16 byte pairs** into a
/// caller-provided A-law byte buffer — `output[i]` is exactly
/// [`encode_sample`] applied to `i16::from_le_bytes(input[2*i..2*i+2])`.
/// This is the loop the trait-surface encoder ([`AlawEncoder`]) runs on
/// each frame's raw byte plane.
///
/// # Panics
///
/// Panics if `input.len() != output.len() * 2` (which also enforces
/// that `input.len()` is even).
pub fn encode_slice_from_le_bytes(input: &[u8], output: &mut [u8]) {
    assert_eq!(
        input.len(),
        output.len() * 2,
        "G.711 A-law encode_slice_from_le_bytes: input must be exactly 2 bytes per output byte"
    );
    for (src, dst) in input.as_chunks::<2>().0.iter().zip(output.iter_mut()) {
        let s = i16::from_le_bytes([src[0], src[1]]);
        *dst = ALAW_ENCODE[s as u16 as usize];
    }
}

// -------------- decoder --------------

/// Build a boxed [`Decoder`] for G.711 A-law with the given codec
/// parameters. This is the direct-factory entry point — the
/// [`crate::register`] / [`crate::register_codecs`] paths install
/// this same function into the codec registry, so callers who don't
/// want a registry lookup may invoke this directly with `params`
/// they constructed manually.
pub fn make_decoder(params: &CodecParameters) -> Result<Box<dyn Decoder>> {
    Ok(Box::new(AlawDecoder(Decode::new(params)?)))
}

/// Interleaved S16 output from A-law packets.
pub struct AlawDecoder(Decode);

impl Decoder for AlawDecoder {
    fn codec_id(&self) -> &CodecId {
        &self.0.output.codec_id
    }

    fn output_params(&self) -> Option<CodecParameters> {
        Some(self.0.output.clone())
    }

    fn send_packet(&mut self, packet: &Packet) -> Result<()> {
        self.0
            .send(&packet.data, packet.pts, decode_slice_to_le_bytes)
    }

    fn send_shared_packet(&mut self, packet: SharedPacket) -> Result<()> {
        self.0
            .send(&packet.data, packet.pts, decode_slice_to_le_bytes)
    }

    fn receive_frame(&mut self) -> Result<Frame> {
        self.0.receive()
    }

    fn flush(&mut self) -> Result<()> {
        self.0.eof = true;
        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        self.0.reset();
        Ok(())
    }
}

/// Build an A-law encoder for the requested PCM format (default S16).
pub fn make_encoder(params: &CodecParameters) -> Result<Box<dyn Encoder>> {
    Ok(Box::new(AlawEncoder(Encode::new(params)?)))
}

/// A-law output from packed or planar PCM.
pub struct AlawEncoder(Encode);

impl Encoder for AlawEncoder {
    fn codec_id(&self) -> &CodecId {
        &self.0.output.codec_id
    }

    fn output_params(&self) -> &CodecParameters {
        &self.0.output
    }

    fn send_frame(&mut self, frame: &Frame) -> Result<()> {
        self.0
            .send(frame, encode_slice_from_le_bytes, encode_sample)
    }

    fn receive_packet(&mut self) -> Result<Packet> {
        self.0.receive()
    }

    fn flush(&mut self) -> Result<()> {
        self.0.eof = true;
        Ok(())
    }
}
