//! Packet handling shared by both G.711 laws. Encoder input layout
//! and decoder output layout are independent.

use oxideav_core::{
    AudioFrame, CodecParameters, Error, Frame, MediaType, Packet, Result, SampleFormat, TimeBase,
};
use std::collections::VecDeque;

use SampleFormat::*;

pub(crate) const INPUT_FORMATS: &[SampleFormat] =
    &[S16, S16P, F32, F32P, F64, F64P, S32, S32P, S24, S8, U8, U8P];

fn output_params(params: &CodecParameters) -> Result<CodecParameters> {
    let channels = params.channels.unwrap_or(1);
    let rate = params.sample_rate.unwrap_or(8000);
    if channels == 0 || rate == 0 {
        return Err(Error::unsupported(
            "G.711 requires positive channel count and sample rate",
        ));
    }
    let mut out = params.clone();
    out.media_type = MediaType::Audio;
    out.channels = Some(channels);
    out.sample_rate = Some(rate);
    out.sample_format = Some(S16);
    out.bit_rate = Some(u64::from(rate) * u64::from(channels) * 8);
    Ok(out)
}

pub(crate) struct Decode {
    pub output: CodecParameters,
    pending: Option<Result<Frame>>,
    pub eof: bool,
}

impl Decode {
    pub fn new(params: &CodecParameters) -> Result<Self> {
        Ok(Self {
            output: output_params(params)?,
            pending: None,
            eof: false,
        })
    }

    pub fn send(
        &mut self,
        data: &[u8],
        pts: Option<i64>,
        decode: impl FnOnce(&[u8], &mut [u8]),
    ) -> Result<()> {
        if self.pending.is_some() {
            return Err(Error::other(
                "G.711 decoder: call receive_frame before sending another packet",
            ));
        }
        // Decode while the bytes are borrowed. Preserve the historical
        // receive-side error for partial channel frames.
        let ch = usize::from(self.output.channels.unwrap());
        self.pending = Some(if !data.len().is_multiple_of(ch) {
            Err(Error::invalid(format!(
                "G.711 packet length {} is not a multiple of channel count {ch}",
                data.len()
            )))
        } else {
            let samples = u32::try_from(data.len() / ch)
                .map_err(|_| Error::invalid("G.711 sample count overflow"))?;
            let len = data
                .len()
                .checked_mul(2)
                .filter(|&n| n <= isize::MAX as usize)
                .ok_or_else(|| Error::invalid("G.711 decoded frame is too large"))?;
            let mut out = vec![0; len];
            decode(data, &mut out);
            Ok(Frame::Audio(AudioFrame {
                samples,
                pts,
                data: vec![out],
            }))
        });
        Ok(())
    }

    pub fn receive(&mut self) -> Result<Frame> {
        self.pending.take().unwrap_or_else(|| {
            Err(if self.eof {
                Error::Eof
            } else {
                Error::NeedMore
            })
        })
    }

    pub fn reset(&mut self) {
        self.pending = None;
        self.eof = false;
    }
}

pub(crate) struct Encode {
    pub output: CodecParameters,
    format: SampleFormat,
    queue: VecDeque<Packet>,
    pub eof: bool,
}

impl Encode {
    pub fn new(params: &CodecParameters) -> Result<Self> {
        let format = params.sample_format.unwrap_or(S16);
        if !INPUT_FORMATS.contains(&format) {
            return Err(Error::unsupported(format!("G.711 input format {format:?}")));
        }
        Ok(Self {
            output: output_params(params)?,
            format,
            queue: VecDeque::new(),
            eof: false,
        })
    }

    pub fn send(
        &mut self,
        frame: &Frame,
        encode_s16: impl FnOnce(&[u8], &mut [u8]),
        sample: impl Fn(i16) -> u8,
    ) -> Result<()> {
        let Frame::Audio(a) = frame else {
            return Err(Error::invalid("G.711 encoder: audio frames only"));
        };
        let channels = self.output.channels.unwrap();
        let planes = self.format.plane_count(channels);
        let bps = self.format.bytes_per_sample();
        let count = (a.samples as usize)
            .checked_mul(usize::from(channels))
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or_else(|| Error::invalid("G.711 sample count overflow"))?;
        let len = (count / planes)
            .checked_mul(bps)
            .ok_or_else(|| Error::invalid("G.711 plane size overflow"))?;
        if a.data.len() != planes || a.data.iter().any(|p| p.len() != len) {
            return Err(Error::invalid(format!(
                "G.711 {:?} input requires {planes} plane(s) of {len} bytes for {} samples and {channels} channel(s)",
                self.format, a.samples
            )));
        }
        let mut out = vec![0; count];
        if matches!(self.format, S16 | S16P) && planes == 1 {
            encode_s16(&a.data[0], &mut out);
        } else {
            // Interleave while companding, without a temporary PCM buffer.
            for (channel, plane) in a.data.iter().enumerate() {
                for (bytes, dst) in plane
                    .chunks_exact(bps)
                    .zip(out.iter_mut().skip(channel).step_by(planes))
                {
                    *dst = sample(linear(self.format, bytes));
                }
            }
        }
        let time_base = TimeBase::new(1, i64::from(self.output.sample_rate.unwrap()));
        let mut packet = Packet::new(0, time_base, out);
        packet.pts = a.pts;
        packet.dts = a.pts;
        packet.duration = Some(i64::from(a.samples));
        packet.flags.keyframe = true;
        self.queue.push_back(packet);
        Ok(())
    }

    pub fn receive(&mut self) -> Result<Packet> {
        self.queue.pop_front().ok_or(if self.eof {
            Error::Eof
        } else {
            Error::NeedMore
        })
    }
}

/// Quantize to linear S16 with nearest rounding, ties away from zero.
/// Rust's saturating float-to-int cast clamps full scale and maps NaN to zero.
fn linear(format: SampleFormat, b: &[u8]) -> i16 {
    match format {
        U8 | U8P => (i16::from(b[0]) - 128) << 8,
        S8 => i16::from(b[0] as i8) << 8,
        S16 | S16P => i16::from_le_bytes(b.try_into().unwrap()),
        S24 => {
            let value = i32::from_le_bytes([0, b[0], b[1], b[2]]);
            (f64::from(value) / 65536.0).round() as i16
        }
        S32 | S32P => {
            (f64::from(i32::from_le_bytes(b.try_into().unwrap())) / 65536.0).round() as i16
        }
        F32 | F32P => (f32::from_le_bytes(b.try_into().unwrap()) * 32768.0).round() as i16,
        F64 | F64P => (f64::from_le_bytes(b.try_into().unwrap()) * 32768.0).round() as i16,
        _ => unreachable!("checked by Encode::new"),
    }
}
