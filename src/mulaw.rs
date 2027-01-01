//! µ-law (ITU-T G.711 §3) codec — single-sample conversion helpers plus
//! [`UlawDecoder`] / [`UlawEncoder`] implementing the `oxideav_core`
//! traits. Each encoded byte carries exactly one S16 PCM sample.

use crate::codec::{Decode, Encode};
use crate::tables::{
    MULAW_DECODE, MULAW_DECODE_LE, MULAW_ENCODE, MULAW_ENCODE_ZERO_SUPPRESS, mulaw_encode_arith,
};
use oxideav_core::{
    CodecId, CodecParameters, Decoder, Encoder, Frame, Packet, Result, SharedPacket,
};

/// Decode one µ-law byte to a linear S16 sample. Direct LUT lookup
/// against [`MULAW_DECODE`].
#[inline]
pub fn decode_sample(byte: u8) -> i16 {
    MULAW_DECODE[byte as usize]
}

/// Encode one S16 sample as a µ-law byte (ITU-T G.711 §3). Direct LUT
/// lookup against [`MULAW_ENCODE`] — every entry in that table was
/// produced at compile time by [`encode_sample_arith`] (the arithmetic
/// implementation of §3.2), so the table is bit-exact-by-construction
/// relative to the spec formula and the runtime hot path is a single
/// 64 KiB-LUT load instead of bias + segment search + mantissa shift +
/// on-wire inversion.
///
/// If you want the formula instead of the table — e.g. to assert
/// equality with the LUT in a test — call [`encode_sample_arith`].
#[inline]
pub fn encode_sample(sample: i16) -> u8 {
    MULAW_ENCODE[sample as u16 as usize]
}

/// The µ-law wire codeword that all-zero suppression replaces, and its
/// replacement (ITU-T G.711 §3.2).
///
/// G.711 §3.2 third paragraph: *"When using the µ-law in networks where
/// suppression of the all 0 character signal is required, the character
/// signal corresponding to negative input values between decision values
/// numbers 127 and 128 should be `00000010`."*
///
/// On T1-style transmission a long run of all-zero octets (`0x00`) on the
/// wire starves the receiver's bit-clock recovery, so the standard mandates
/// that the one codeword that would be transmitted as all zeros never appear
/// — the encoder substitutes the spec-given wire codeword `00000010` (`0x02`)
/// in its place. The substitution is a pure wire-byte rewrite at encode time;
/// the decoder is untouched (a conformant decoder already maps `0x02` to its
/// table value).
pub const MULAW_ZERO_CODEWORD: u8 = 0x00;
/// Replacement codeword for [`MULAW_ZERO_CODEWORD`] under §3.2 all-zero
/// suppression — the literal `00000010` from the spec text.
pub const MULAW_ZERO_SUPPRESS_CODEWORD: u8 = 0x02;

/// Encode one S16 sample as a µ-law byte with **all-zero suppression**
/// (ITU-T G.711 §3.2): identical to [`encode_sample`] except the single
/// codeword that would be transmitted as `00000000` ([`MULAW_ZERO_CODEWORD`])
/// is rewritten to the spec-mandated `00000010`
/// ([`MULAW_ZERO_SUPPRESS_CODEWORD`]). Use this on links (classic T1 spans)
/// that require a minimum ones-density for bit-clock recovery, where a run of
/// all-zero octets would break receiver synchronisation.
///
/// Every other codeword is unchanged, so the mapping is bit-identical to
/// [`encode_sample`] on all inputs that do not quantise to the all-zero
/// codeword. The suppression is purely a transmit-side concern: a standard
/// [`decode_sample`] handles the substituted `0x02` like any other byte.
///
/// Since r406 this is a direct lookup against
/// [`MULAW_ENCODE_ZERO_SUPPRESS`] — the §3.2 rewrite is folded into the
/// table at compile time, so the suppressed wire costs the same single
/// load as the plain law instead of a load + compare + select. A CI
/// test pins the table against the rewritten plain LUT on all 65 536
/// entries.
#[inline]
pub fn encode_sample_zero_suppress(sample: i16) -> u8 {
    MULAW_ENCODE_ZERO_SUPPRESS[sample as u16 as usize]
}

/// Arithmetic µ-law encode (ITU-T G.711 §3.2). Same result as
/// [`encode_sample`] but computed from the formula every call instead of
/// loaded from [`MULAW_ENCODE`]:
///
/// 1. Extract sign; work with absolute magnitude clamped to 0..=32635 (the
///    largest µ-law-representable amplitude after bias).
/// 2. Add the bias (132).
/// 3. Find the segment (0..=7) as `exp = position_of_highest_set_bit - 7`.
/// 4. The 4-bit mantissa is the next four bits below the segment bit.
/// 5. Compose S|E|M, then complement every bit for the on-wire encoding.
///
/// Kept public so callers that legitimately do not want the 64 KiB
/// static LUT linked into their binary (e.g. wasm size-sensitive
/// callers, or a test that wants a second source of truth) can still
/// reach the spec formula directly.
#[inline]
pub fn encode_sample_arith(sample: i16) -> u8 {
    mulaw_encode_arith(sample)
}

// -------------- batch (slice) helpers --------------
//
// Allocation-free bulk conversion over caller-provided buffers. Each
// helper is the exact loop the trait surface runs (the decoder /
// encoder below delegate to `decode_slice_to_le_bytes` /
// `encode_slice_from_le_bytes`), exposed so callers that already own
// their buffers — a jitter buffer, a ring buffer, an FFI boundary —
// can convert in place-adjacent memory without constructing a
// `Packet` / `Frame` pair or paying a per-call `Vec` allocation.
// Every output value is defined per-sample by the corresponding
// single-sample function; the slice forms add no state and no
// rounding of their own.

/// Decode a slice of µ-law bytes into a caller-provided S16 buffer.
/// `output[i]` is exactly [`decode_sample`]`(input[i])` for every `i`.
///
/// # Panics
///
/// Panics if `input.len() != output.len()`.
pub fn decode_slice(input: &[u8], output: &mut [i16]) {
    assert_eq!(
        input.len(),
        output.len(),
        "G.711 µ-law decode_slice: input and output lengths must match"
    );
    for (&b, dst) in input.iter().zip(output.iter_mut()) {
        *dst = MULAW_DECODE[b as usize];
    }
}

/// Decode a slice of µ-law bytes into a caller-provided buffer of
/// **little-endian S16 byte pairs** — `output[2*i..2*i+2]` is exactly
/// [`decode_sample`]`(input[i]).to_le_bytes()`. This is the loop the
/// trait-surface decoder ([`UlawDecoder`]) runs; it indexes the
/// pre-serialized [`MULAW_DECODE_LE`] table so each sample is a single
/// fixed-width 2-byte copy from `.rodata`.
///
/// # Panics
///
/// Panics if `output.len() != input.len() * 2`.
pub fn decode_slice_to_le_bytes(input: &[u8], output: &mut [u8]) {
    assert_eq!(
        input.len() * 2,
        output.len(),
        "G.711 µ-law decode_slice_to_le_bytes: output must be exactly 2 bytes per input byte"
    );
    for (&b, dst) in input.iter().zip(output.as_chunks_mut::<2>().0) {
        *dst = MULAW_DECODE_LE[b as usize];
    }
}

/// Encode a slice of S16 samples into a caller-provided µ-law byte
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
        "G.711 µ-law encode_slice: input and output lengths must match"
    );
    for (&s, dst) in input.iter().zip(output.iter_mut()) {
        *dst = MULAW_ENCODE[s as u16 as usize];
    }
}

/// Encode a slice of **little-endian S16 byte pairs** into a
/// caller-provided µ-law byte buffer — `output[i]` is exactly
/// [`encode_sample`] applied to `i16::from_le_bytes(input[2*i..2*i+2])`.
/// This is the loop the trait-surface encoder ([`UlawEncoder`]) runs on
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
        "G.711 µ-law encode_slice_from_le_bytes: input must be exactly 2 bytes per output byte"
    );
    for (src, dst) in input.as_chunks::<2>().0.iter().zip(output.iter_mut()) {
        let s = i16::from_le_bytes([src[0], src[1]]);
        *dst = MULAW_ENCODE[s as u16 as usize];
    }
}

/// Encode a slice of S16 samples into a caller-provided µ-law byte
/// buffer with **all-zero suppression** (ITU-T G.711 §3.2) —
/// `output[i]` is exactly [`encode_sample_zero_suppress`]`(input[i])`
/// for every `i`: the all-zero octet never appears in `output`, and
/// every sample that does not quantise to it is byte-identical to
/// [`encode_slice`].
///
/// # Panics
///
/// Panics if `input.len() != output.len()`.
pub fn encode_slice_zero_suppress(input: &[i16], output: &mut [u8]) {
    assert_eq!(
        input.len(),
        output.len(),
        "G.711 µ-law encode_slice_zero_suppress: input and output lengths must match"
    );
    for (&s, dst) in input.iter().zip(output.iter_mut()) {
        *dst = MULAW_ENCODE_ZERO_SUPPRESS[s as u16 as usize];
    }
}

// -------------- decoder --------------

/// Build a boxed [`Decoder`] for G.711 µ-law with the given codec
/// parameters. This is the direct-factory entry point — the
/// [`crate::register`] / [`crate::register_codecs`] paths install
/// this same function into the codec registry, so callers who don't
/// want a registry lookup may invoke this directly with `params`
/// they constructed manually.
pub fn make_decoder(params: &CodecParameters) -> Result<Box<dyn Decoder>> {
    Ok(Box::new(UlawDecoder(Decode::new(params)?)))
}

/// Interleaved S16 output from µ-law packets.
pub struct UlawDecoder(Decode);

impl Decoder for UlawDecoder {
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

/// Build a µ-law encoder for the requested PCM format (default S16).
pub fn make_encoder(params: &CodecParameters) -> Result<Box<dyn Encoder>> {
    Ok(Box::new(UlawEncoder(Encode::new(params)?)))
}

/// µ-law output from packed or planar PCM.
pub struct UlawEncoder(Encode);

impl Encoder for UlawEncoder {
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
