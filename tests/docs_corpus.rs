//! Run with `cargo test --test docs_corpus -- --ignored` after staging
//! the separate `docs/audio/g711/fixtures` corpus. Missing inputs fail the run.
//!
//! Integration tests against the `docs/audio/g711/fixtures/` corpus.
//!
//! Each fixture under `../../docs/audio/g711/fixtures/<name>/` ships:
//! * `input.{wav,au,raw}` — the encoded G.711 bitstream (one byte per
//!   sample-per-channel) wrapped in WAV / Sun .au / raw containers.
//! * `expected.wav` (occasionally `expected_from_raw.wav`) — the
//!   reference 16-bit left-justified signed PCM (the black-box validator output).
//! * `expected.sha256` / inlined SHAs in `notes.md` — bit-exact hash of
//!   the reference output (informational; not consumed here — we
//!   compare PCM samples directly).
//! * `trace.txt` + `notes.md` — implementor notes (not consumed by
//!   this driver).
//!
//! For every fixture we:
//! 1. Decode `input.*` to a (channels, sample_rate, codec_alias,
//!    payload-bytes) tuple by parsing the container header.
//! 2. Feed the payload bytes through the in-tree G.711 decoder under
//!    the codec alias the container advertises.
//! 3. Parse `expected.wav` to get the reference S16 PCM data chunk.
//! 4. Report per-channel RMS error and overall match percentage.
//!
//! Check the entire decoded stream against the reference, sample for sample.

use std::fs;
use std::path::{Path, PathBuf};

use oxideav_core::{
    CodecId, CodecParameters, CodecRegistry, Decoder, Frame, Packet, SampleFormat, TimeBase,
};
use oxideav_g711::register_codecs;

// ---------------------------------------------------------------------------
// Fixture path resolution
// ---------------------------------------------------------------------------

fn fixture_dir(name: &str) -> PathBuf {
    PathBuf::from("../../docs/audio/g711/fixtures").join(name)
}

// ---------------------------------------------------------------------------
// Container parsers — tiny in-test parsers, clean-room from spec/notes.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct G711Stream {
    /// Codec alias to feed `oxideav-g711` (`pcm_alaw` or `pcm_mulaw`).
    codec_alias: &'static str,
    sample_rate: u32,
    channels: u16,
    /// Raw, container-stripped G.711 codeword bytes (one per
    /// sample-per-channel; channels are byte-interleaved).
    payload: Vec<u8>,
}

#[derive(Debug, Clone)]
struct PcmS16 {
    sample_rate: u32,
    channels: u16,
    /// Interleaved S16LE bytes from the WAV `data` chunk.
    bytes: Vec<u8>,
}

/// Parse a RIFF WAVE header. Walks chunks until it locates `fmt ` and
/// `data`. Supports WAVEFORMAT / WAVEFORMATEX / WAVEFORMATEXTENSIBLE
/// to the extent G.711 / S16 PCM fixtures need (we only consume the
/// first 16 bytes of `fmt `; trailing extension bytes are skipped).
fn parse_wav(
    bytes: &[u8],
) -> Result<
    (
        u16,     /*format_tag*/
        u16,     /*channels*/
        u32,     /*sample_rate*/
        u16,     /*bits_per_sample*/
        Vec<u8>, /*data*/
    ),
    String,
> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".to_string());
    }
    let mut off = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None;
    let mut data: Option<Vec<u8>> = None;
    while off + 8 <= bytes.len() {
        let id = &bytes[off..off + 4];
        let size = u32::from_le_bytes([
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
        ]) as usize;
        let body_off = off + 8;
        if body_off + size > bytes.len() {
            return Err(format!(
                "WAV chunk {:?} body truncated (size {} from off {} > {})",
                std::str::from_utf8(id).unwrap_or("???"),
                size,
                body_off,
                bytes.len()
            ));
        }
        match id {
            b"fmt " => {
                if size < 16 {
                    return Err(format!("fmt chunk too small: {size}"));
                }
                let body = &bytes[body_off..body_off + size];
                let format_tag = u16::from_le_bytes([body[0], body[1]]);
                let channels = u16::from_le_bytes([body[2], body[3]]);
                let sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                let bits_per_sample = u16::from_le_bytes([body[14], body[15]]);
                fmt = Some((format_tag, channels, sample_rate, bits_per_sample));
            }
            b"data" => {
                data = Some(bytes[body_off..body_off + size].to_vec());
            }
            _ => {}
        }
        // RIFF chunks are word-aligned: pad odd sizes by one byte.
        off = body_off + size + (size & 1);
    }
    let (tag, ch, sr, bps) = fmt.ok_or_else(|| "WAV missing fmt chunk".to_string())?;
    let data = data.ok_or_else(|| "WAV missing data chunk".to_string())?;
    Ok((tag, ch, sr, bps, data))
}

/// Parse a Sun/NeXT `.au` (`.snd`) header. Big-endian throughout.
/// Encoding 1 = 8-bit µ-law, 27 = 8-bit A-law (per the historical
/// SUN_AUDIOFILE_ENCODING_* table). header_size points at the start
/// of the audio payload.
fn parse_au(
    bytes: &[u8],
) -> Result<
    (
        &'static str, /*alias*/
        u16,          /*ch*/
        u32,          /*sr*/
        Vec<u8>,
    ),
    String,
> {
    if bytes.len() < 24 || &bytes[0..4] != b".snd" {
        return Err("not a Sun .au file (.snd magic missing)".to_string());
    }
    let header_size = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let _data_size = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let encoding = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let sr = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let ch = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]) as u16;
    let alias: &'static str = match encoding {
        1 => "pcm_mulaw",
        27 => "pcm_alaw",
        other => return Err(format!(".au encoding {other} not supported by this driver")),
    };
    if header_size > bytes.len() {
        return Err(format!(
            ".au header_size {header_size} > file length {}",
            bytes.len()
        ));
    }
    let payload = bytes[header_size..].to_vec();
    Ok((alias, ch, sr, payload))
}

enum Input {
    Wav,
    Au,
    RawAlaw,
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn load_input(dir: &Path, kind: Input) -> G711Stream {
    let (codec_alias, channels, sample_rate, payload) = match kind {
        Input::Wav => {
            let (tag, ch, sr, bps, data) =
                parse_wav(&read(&dir.join("input.wav"))).expect("input WAV");
            assert_eq!(bps, 8, "expected 8-bit G.711 samples");
            let alias = match tag {
                6 => "pcm_alaw",
                7 => "pcm_mulaw",
                _ => panic!("unexpected G.711 format tag {tag:#x}"),
            };
            (alias, ch, sr, data)
        }
        Input::Au => parse_au(&read(&dir.join("input.au"))).expect("input AU"),
        Input::RawAlaw => ("pcm_alaw", 1, 8_000, read(&dir.join("input.raw"))),
    };
    G711Stream {
        codec_alias,
        channels,
        sample_rate,
        payload,
    }
}

fn load_expected_pcm(path: &Path) -> PcmS16 {
    let (tag, channels, sample_rate, bps, bytes) = parse_wav(&read(path)).expect("reference WAV");
    assert_eq!((tag, bps), (1, 16), "expected signed 16-bit PCM");
    PcmS16 {
        sample_rate,
        channels,
        bytes,
    }
}

// ---------------------------------------------------------------------------
// Decode + score
// ---------------------------------------------------------------------------

struct PerChannel {
    /// Number of samples in this channel.
    n: usize,
    /// Number of samples that matched bit-exactly.
    exact: usize,
    /// Maximum absolute amplitude difference observed in this channel.
    max_abs_diff: i32,
    /// Sum of squared differences, used to compute RMS.
    sse: f64,
}

impl PerChannel {
    fn new() -> Self {
        Self {
            n: 0,
            exact: 0,
            max_abs_diff: 0,
            sse: 0.0,
        }
    }

    fn rms(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            (self.sse / self.n as f64).sqrt()
        }
    }

    fn pct(&self) -> f64 {
        if self.n == 0 {
            100.0
        } else {
            self.exact as f64 / self.n as f64 * 100.0
        }
    }
}

/// Run the in-tree decoder over `stream.payload` and produce
/// interleaved S16LE bytes — same shape as `parse_wav` returns for a
/// 16-bit PCM `data` chunk.
fn decode_stream(stream: &G711Stream) -> Result<Vec<u8>, String> {
    let mut params = CodecParameters::audio(CodecId::new(stream.codec_alias));
    params.sample_rate = Some(stream.sample_rate);
    params.channels = Some(stream.channels);
    params.sample_format = Some(SampleFormat::S16);
    let mut reg = CodecRegistry::new();
    register_codecs(&mut reg);
    let mut dec: Box<dyn Decoder> = reg
        .first_decoder(&params)
        .map_err(|e| format!("{} ctor: {e:?}", stream.codec_alias))?;
    let pkt = Packet::new(
        0,
        TimeBase::new(1, stream.sample_rate as i64),
        stream.payload.clone(),
    );
    dec.send_packet(&pkt)
        .map_err(|e| format!("send_packet: {e:?}"))?;
    let frame = dec
        .receive_frame()
        .map_err(|e| format!("receive_frame: {e:?}"))?;
    let Frame::Audio(af) = frame else {
        return Err("decoder returned non-audio frame".to_string());
    };
    af.data
        .into_iter()
        .next()
        .ok_or_else(|| "decoder produced empty audio frame".to_string())
}

fn compare_per_channel(our_s16: &[u8], ref_s16: &[u8], channels: u16) -> Vec<PerChannel> {
    let mut out: Vec<PerChannel> = (0..channels).map(|_| PerChannel::new()).collect();
    let pair_size = channels as usize * 2;
    if pair_size == 0 {
        return out;
    }
    let n = our_s16.len().min(ref_s16.len()) / pair_size;
    for i in 0..n {
        for (c, entry) in out.iter_mut().enumerate().take(channels as usize) {
            let off = i * pair_size + c * 2;
            let our_v = i16::from_le_bytes([our_s16[off], our_s16[off + 1]]) as i32;
            let ref_v = i16::from_le_bytes([ref_s16[off], ref_s16[off + 1]]) as i32;
            let diff = our_v - ref_v;
            let abs = diff.abs();
            entry.n += 1;
            if abs == 0 {
                entry.exact += 1;
            }
            if abs > entry.max_abs_diff {
                entry.max_abs_diff = abs;
            }
            entry.sse += (diff as f64) * (diff as f64);
        }
    }
    out
}

fn evaluate(name: &str, kind: Input) {
    let dir = fixture_dir(name);
    let expected_file = match kind {
        Input::RawAlaw => "expected_from_raw.wav",
        _ => "expected.wav",
    };
    let stream = load_input(&dir, kind);
    let expected = load_expected_pcm(&dir.join(expected_file));
    assert!(stream.sample_rate > 0 && stream.channels > 0);
    assert_eq!(
        stream.sample_rate, expected.sample_rate,
        "{name}: sample rate"
    );
    assert_eq!(stream.channels, expected.channels, "{name}: channels");
    assert!(!expected.bytes.is_empty(), "{name}: empty reference");
    assert_eq!(expected.bytes.len() % (2 * usize::from(stream.channels)), 0);
    let our_s16 = decode_stream(&stream).unwrap_or_else(|e| panic!("{name}: {e}"));

    let stats = compare_per_channel(&our_s16, &expected.bytes, stream.channels);

    let mut total_n = 0usize;
    let mut total_exact = 0usize;
    let mut overall_max_abs = 0i32;
    for (c, st) in stats.iter().enumerate() {
        eprintln!(
            "  ch{}: {} samples, {} exact ({:.4}%), RMS={:.3}, max |diff|={}",
            c,
            st.n,
            st.exact,
            st.pct(),
            st.rms(),
            st.max_abs_diff
        );
        total_n += st.n;
        total_exact += st.exact;
        overall_max_abs = overall_max_abs.max(st.max_abs_diff);
    }
    let overall_pct = total_exact as f64 / total_n as f64 * 100.0;
    assert_eq!(
        our_s16.len(),
        expected.bytes.len(),
        "{name}: length mismatch"
    );
    assert_eq!(
        total_n * 2,
        expected.bytes.len(),
        "{name}: incomplete comparison"
    );
    assert_eq!(
        total_exact, total_n,
        "{name}: max |diff|={overall_max_abs}, {overall_pct:.4}% match"
    );
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_alaw_mono_16000_0_5s() {
    evaluate("alaw-mono-16000-0.5s", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_alaw_mono_8000_1s() {
    evaluate("alaw-mono-8000-1s", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_alaw_stereo_8000_0_5s() {
    evaluate("alaw-stereo-8000-0.5s", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_mulaw_mono_8000_1s() {
    evaluate("mulaw-mono-8000-1s", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_silence_alaw() {
    evaluate("silence-alaw", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_silence_mulaw() {
    evaluate("silence-mulaw", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_dc_positive_alaw() {
    evaluate("dc-positive-alaw", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_dc_negative_alaw() {
    evaluate("dc-negative-alaw", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_sine_1khz_alaw_0_5s() {
    // Bonus fixture present in docs/audio/g711/fixtures/ — 1 kHz sine
    // exercises a wider segment / quant range than the canonical
    // 440 Hz tone in alaw-mono-8000-1s.
    evaluate("sine-1khz-alaw-0.5s", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_sine_1khz_mulaw_0_5s() {
    // Bonus fixture, µ-law twin of the 1 kHz A-law sine above.
    evaluate("sine-1khz-mulaw-0.5s", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_au_container_mulaw() {
    // Sun .au container with µ-law payload — proves the codeword
    // layout in `.au` data chunks is identical to the WAV variant
    // (the .au header carries the same (codec, channels, rate) triple
    // and nothing decode-relevant beyond it).
    evaluate("au-container-mulaw", Input::Au);
}

// containerless-raw-alaw-vs-wav-pair ships TWO inputs that should
// produce identical PCM:
//   * input.wav (RIFF/WAVE-wrapped)  -> expected.wav
//   * input.raw (no container)      -> expected_from_raw.wav

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_containerless_raw_alaw_vs_wav_pair_wav_branch() {
    evaluate("containerless-raw-alaw-vs-wav-pair", Input::Wav);
}

#[test]
#[ignore = "requires the separate docs/audio/g711/fixtures checkout"]
fn corpus_containerless_raw_alaw_vs_wav_pair_raw_branch() {
    evaluate("containerless-raw-alaw-vs-wav-pair", Input::RawAlaw);
}
