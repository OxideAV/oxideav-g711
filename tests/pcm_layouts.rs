//! The two encoders accept the same PCM formats for every codec id.
use oxideav_core::{
    AudioFrame, CodecId, CodecParameters, CodecRegistry, Error, Frame, Packet, SampleFormat,
    TimeBase, VideoFrame,
};
use oxideav_g711::{ALAW_ALIASES, MULAW_ALIASES, alaw, mulaw, register_codecs};

fn registry() -> CodecRegistry {
    let mut reg = CodecRegistry::new();
    register_codecs(&mut reg);
    reg
}

fn sample(fmt: SampleFormat, v: i16) -> Vec<u8> {
    use SampleFormat::*;
    match fmt {
        U8 | U8P => vec![(v / 256 + 128) as u8],
        S8 => vec![(v / 256) as u8],
        S16 | S16P => v.to_le_bytes().to_vec(),
        S24 => (i32::from(v) << 8).to_le_bytes()[..3].to_vec(),
        S32 | S32P => (i32::from(v) << 16).to_le_bytes().to_vec(),
        F32 | F32P => (f32::from(v) / 32768.0).to_le_bytes().to_vec(),
        F64 | F64P => (f64::from(v) / 32768.0).to_le_bytes().to_vec(),
        _ => panic!("missing format {fmt:?}"),
    }
}

#[test]
fn all_layouts_match_linear_s16_for_both_laws() {
    let reg = registry();
    let values = [-32768, 0, -256, 256, 32512, -12800, 16384, -6144];
    for name in ALAW_ALIASES.iter().chain(MULAW_ALIASES) {
        let mut p = CodecParameters::audio(CodecId::new(*name));
        p.channels = Some(2);
        p.sample_rate = Some(16_000);
        let caps = &reg.implementations(&p.codec_id)[0].caps;
        assert_eq!(caps.accepted_sample_formats.len(), 12);
        for &fmt in &caps.accepted_sample_formats {
            p.sample_format = Some(fmt);
            let mut enc = reg.first_encoder(&p).unwrap();
            let mut data = vec![vec![]; fmt.plane_count(2)];
            for (i, &v) in values.iter().enumerate() {
                data[i % fmt.plane_count(2)].extend(sample(fmt, v));
            }
            enc.send_frame(&Frame::Audio(AudioFrame {
                samples: 4,
                pts: Some(21),
                data,
            }))
            .unwrap();
            enc.flush().unwrap();
            let pkt = enc.receive_packet().unwrap();
            assert_eq!(
                pkt.data,
                values.map(if ALAW_ALIASES.contains(name) {
                    alaw::encode_sample as fn(i16) -> u8
                } else {
                    mulaw::encode_sample
                })
            );
            assert_eq!(pkt.pts, Some(21));
            assert_eq!(pkt.dts, pkt.pts);
            assert_eq!(pkt.duration, Some(4));
            assert_eq!(pkt.time_base, TimeBase::new(1, 16_000));
            assert!(matches!(enc.receive_packet(), Err(Error::Eof)));
            let mut dec = reg.first_decoder(enc.output_params()).unwrap();
            let output = dec.output_params().unwrap();
            assert_eq!(output.sample_format, Some(SampleFormat::S16));
            assert_eq!(output.bit_rate, Some(256_000));
            let shared = pkt.into_shared();
            dec.send_shared_packet(shared.clone()).unwrap();
            assert!(dec.send_shared_packet(shared.clone()).is_err());
            dec.flush().unwrap();
            let Frame::Audio(a) = dec.receive_frame().unwrap() else {
                panic!()
            };
            assert_eq!(a.pts, Some(21));
            assert_eq!(a.samples, 4);
            let expected: Vec<_> = shared
                .data
                .iter()
                .flat_map(|&byte| {
                    let decode: fn(u8) -> i16 = if ALAW_ALIASES.contains(name) {
                        alaw::decode_sample
                    } else {
                        mulaw::decode_sample
                    };
                    decode(byte).to_le_bytes()
                })
                .collect();
            assert_eq!(a.data[0], expected);
            assert!(matches!(dec.receive_frame(), Err(Error::Eof)));
            dec.send_shared_packet(shared).unwrap();
            dec.reset().unwrap();
            assert!(matches!(dec.receive_frame(), Err(Error::NeedMore)));
        }
    }
}

#[test]
fn nonfinite_and_overrange_samples_are_saturated() {
    let mut p = CodecParameters::audio(CodecId::new("pcm_mulaw"));
    p.sample_format = Some(SampleFormat::F32);
    let mut enc = mulaw::make_encoder(&p).unwrap();
    let bytes = [f32::NAN, f32::INFINITY, -2.0, 1.0, -1.0]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    enc.send_frame(&Frame::Audio(AudioFrame {
        samples: 5,
        pts: None,
        data: vec![bytes],
    }))
    .unwrap();
    assert_eq!(
        enc.receive_packet().unwrap().data,
        [0, 32767, -32768, 32767, -32768].map(mulaw::encode_sample)
    );
}

#[test]
fn reject_incomplete_pcm_without_queueing_wrong_duration() {
    let reg = registry();
    for name in ["g711u", "g711a"] {
        let mut p = CodecParameters::audio(CodecId::new(name));
        let mut enc = reg.first_encoder(&p).unwrap();
        assert_eq!(enc.output_params().sample_rate, Some(8000));
        assert!(
            enc.send_frame(&Frame::Video(VideoFrame {
                planes: vec![],
                pts: None
            }))
            .is_err()
        );
        for data in [
            vec![],
            vec![vec![0]],
            vec![vec![0; 4]],
            vec![vec![0; 2], vec![0; 2]],
        ] {
            assert!(
                enc.send_frame(&Frame::Audio(AudioFrame {
                    samples: 1,
                    pts: None,
                    data
                }))
                .is_err()
            );
            assert!(matches!(enc.receive_packet(), Err(Error::NeedMore)));
        }
        p.channels = Some(2);
        let mut dec = reg.first_decoder(&p).unwrap();
        dec.send_packet(&Packet::new(0, TimeBase::new(1, 8000), vec![0]))
            .unwrap();
        assert!(dec.receive_frame().is_err());
        p.channels = Some(0);
        assert!(reg.first_decoder(&p).is_err() && reg.first_encoder(&p).is_err());
        p.channels = Some(1);
        p.sample_rate = Some(0);
        assert!(reg.first_decoder(&p).is_err() && reg.first_encoder(&p).is_err());
    }
}
