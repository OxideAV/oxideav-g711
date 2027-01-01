//! ITU-T G.711 µ-law / A-law PCM codec.
//!
//! G.711 is the classic PSTN audio codec — 8 kHz mono, 8-bit samples that
//! round-trip to ~13-bit linear quality via a logarithmic companding curve.
//! Two variants, selected by codec id:
//!
//! - **µ-law** (North America / Japan): codec ids `pcm_mulaw`, `ulaw`,
//!   `g711u`.
//! - **A-law** (rest of the world): codec ids `pcm_alaw`, `alaw`, `g711a`.
//!
//! Both variants are **byte-for-sample**: one encoded byte on input
//! yields one S16 PCM sample on output, and vice versa. The spec defines
//! G.711 at 8 kHz mono but the implementation is stateless per sample and
//! therefore works at any sample rate and any interleaved channel count
//! the caller provides. Encoders accept packed or planar integer and
//! floating-point PCM. Decoders return interleaved S16.
//!
//! # Algorithm
//!
//! Decoding uses a compile-time 256-entry lookup table generated from the
//! ITU-T G.711 bit layout (see [`tables`]). Encoding uses tables built from sign
//! extraction → bias + segment search → mantissa extraction → on-wire
//! inversion. There is no signal processing state, so each byte /sample
//! is independent and packets may be arbitrary-length.
//!
//! Three call surfaces expose the same per-sample math:
//!
//! - **single-sample** — [`mulaw::decode_sample`] / [`mulaw::encode_sample`]
//!   (and the A-law twins);
//! - **batch (slice)** — allocation-free bulk conversion over
//!   caller-provided buffers: [`mulaw::decode_slice`],
//!   [`mulaw::encode_slice`], the little-endian byte-plane forms
//!   [`mulaw::decode_slice_to_le_bytes`] /
//!   [`mulaw::encode_slice_from_le_bytes`], the §3.2
//!   [`mulaw::encode_slice_zero_suppress`], and the A-law twins;
//! - **trait surface** — [`oxideav_core::Decoder`] /
//!   [`oxideav_core::Encoder`] objects from the factories / registry,
//!   whose hot loops delegate to the batch helpers.
//!
//! # Registration
//!
//! [`register`] wires up both laws under each of their aliases via
//! `CodecRegistry::register_both` — i.e. `pcm_mulaw`, `ulaw`, and `g711u`
//! all resolve to the same [`mulaw::UlawDecoder`] / [`mulaw::UlawEncoder`]
//! pair, and likewise for A-law.

#![deny(unsafe_code)]
#![allow(clippy::needless_range_loop)]

pub mod alaw;
mod codec;
pub mod mulaw;
#[doc(hidden)]
pub mod tables;

use oxideav_core::{CodecCapabilities, CodecId, CodecTag};
use oxideav_core::{CodecInfo, CodecRegistry};

/// Canonical codec id for µ-law: `"pcm_mulaw"`. This is the
/// conventional string token used across multimedia tooling for
/// G.711 µ-law (see also the aliases below), chosen so codec-id
/// resolution interoperates with strings users already type.
pub const CODEC_ID_MULAW: &str = "pcm_mulaw";

/// Canonical codec id for A-law: `"pcm_alaw"`. Same convention as
/// [`CODEC_ID_MULAW`] above.
pub const CODEC_ID_ALAW: &str = "pcm_alaw";

/// Aliases that resolve to the µ-law implementation.
pub const MULAW_ALIASES: &[&str] = &["pcm_mulaw", "ulaw", "g711u"];

/// Aliases that resolve to the A-law implementation.
pub const ALAW_ALIASES: &[&str] = &["pcm_alaw", "alaw", "g711a"];

/// Register every G.711 codec id + alias for both decode and encode.
pub fn register_codecs(reg: &mut CodecRegistry) {
    // µ-law: one registration per alias so calls with any of them resolve
    // cleanly. The canonical alias carries the WAVEFORMATEX tag claim.
    for (idx, alias) in MULAW_ALIASES.iter().enumerate() {
        let caps = CodecCapabilities::audio("g711_mulaw_sw")
            .with_sample_formats(codec::INPUT_FORMATS.to_vec())
            .with_lossy(true)
            .with_intra_only(true);
        let mut info = CodecInfo::new(CodecId::new(*alias))
            .capabilities(caps)
            .decoder(mulaw::make_decoder)
            .encoder(mulaw::make_encoder);
        if idx == 0 {
            // WAVE_FORMAT_MULAW = 0x0007 — attach to the canonical alias.
            info = info.tag(CodecTag::wave_format(0x0007));
        }
        reg.register(info);
    }

    // A-law: same story.
    for (idx, alias) in ALAW_ALIASES.iter().enumerate() {
        let caps = CodecCapabilities::audio("g711_alaw_sw")
            .with_sample_formats(codec::INPUT_FORMATS.to_vec())
            .with_lossy(true)
            .with_intra_only(true);
        let mut info = CodecInfo::new(CodecId::new(*alias))
            .capabilities(caps)
            .decoder(alaw::make_decoder)
            .encoder(alaw::make_encoder);
        if idx == 0 {
            // WAVE_FORMAT_ALAW = 0x0006 — attach to the canonical alias.
            info = info.tag(CodecTag::wave_format(0x0006));
        }
        reg.register(info);
    }
}

/// Unified registration entry point — installs G.711 µ-law and A-law
/// (with their canonical aliases) into the codec sub-registry of the
/// supplied [`oxideav_core::RuntimeContext`].
pub fn register(ctx: &mut oxideav_core::RuntimeContext) {
    register_codecs(&mut ctx.codecs);
}

oxideav_core::register!("g711", register);

#[cfg(test)]
mod tests {
    use super::*;
    use oxideav_core::{CodecParameters, Frame, Packet, SampleFormat, TimeBase};

    fn params(id: &str) -> CodecParameters {
        let mut p = CodecParameters::audio(CodecId::new(id));
        p.sample_rate = Some(8_000);
        p.channels = Some(1);
        p.sample_format = Some(SampleFormat::S16);
        p
    }

    #[test]
    fn register_all_aliases() {
        let mut reg = CodecRegistry::new();
        register_codecs(&mut reg);
        for alias in MULAW_ALIASES.iter().chain(ALAW_ALIASES.iter()) {
            let id = CodecId::new(*alias);
            assert!(reg.has_decoder(&id), "no decoder for alias {alias}");
            assert!(reg.has_encoder(&id), "no encoder for alias {alias}");
        }
    }

    #[test]
    fn mulaw_aliases_resolve_to_same_impl() {
        let mut reg = CodecRegistry::new();
        register_codecs(&mut reg);
        // Build a decoder for every alias and feed it the same byte. All
        // must produce the same S16 result.
        let input = vec![0x55u8, 0xAA, 0x80, 0x00];
        let mut results = Vec::new();
        for alias in MULAW_ALIASES {
            let p = params(alias);
            let mut dec = reg.first_decoder(&p).expect("make_decoder");
            let pkt = Packet::new(0, TimeBase::new(1, 8_000), input.clone());
            dec.send_packet(&pkt).unwrap();
            let Frame::Audio(af) = dec.receive_frame().unwrap() else {
                panic!("expected audio frame");
            };
            results.push(af.data[0].clone());
        }
        for r in &results[1..] {
            assert_eq!(r, &results[0]);
        }
    }

    #[test]
    fn mulaw_roundtrip_samples() {
        let mut reg = CodecRegistry::new();
        register_codecs(&mut reg);
        let p = params(CODEC_ID_MULAW);
        let mut enc = reg.first_encoder(&p).expect("make_encoder");
        let mut dec = reg.first_decoder(&p).expect("make_decoder");

        let samples: Vec<i16> = vec![0, 1, -1, 100, -100, 10000, -10000, 32000, -32000];
        let mut pcm_bytes = Vec::with_capacity(samples.len() * 2);
        for &s in &samples {
            pcm_bytes.extend_from_slice(&s.to_le_bytes());
        }
        let input = Frame::Audio(oxideav_core::AudioFrame {
            samples: samples.len() as u32,
            pts: Some(0),
            data: vec![pcm_bytes],
        });
        enc.send_frame(&input).unwrap();
        let pkt = enc.receive_packet().unwrap();
        assert_eq!(pkt.data.len(), samples.len());
        dec.send_packet(&pkt).unwrap();
        let Frame::Audio(af) = dec.receive_frame().unwrap() else {
            panic!("expected audio frame");
        };
        assert_eq!(af.samples as usize, samples.len());
    }

    #[test]
    fn register_via_runtime_context_installs_codec_factory() {
        let mut ctx = oxideav_core::RuntimeContext::new();
        register(&mut ctx);
        for alias in MULAW_ALIASES.iter().chain(ALAW_ALIASES.iter()) {
            let id = CodecId::new(*alias);
            assert!(
                ctx.codecs.has_decoder(&id),
                "decoder factory not installed via RuntimeContext for {alias}"
            );
            assert!(
                ctx.codecs.has_encoder(&id),
                "encoder factory not installed via RuntimeContext for {alias}"
            );
        }
    }
}
