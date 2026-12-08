mod audio_fixture;

use audio_fixture::{Packet, input, origin_at, start};
use matinier_desktop::audio::format::{InputFormat, SampleKind, pcm16};
use matinier_desktop::audio::wasapi::begin_capture;
use std::f64::consts::TAU;

#[test]
fn channel_positions_nonfinite_and_pcm_quantization() {
    let six = InputFormat::new(48_000, 6, SampleKind::Float32, 0x3f, 24).expect("mix-six");
    let eight = InputFormat::new(48_000, 8, SampleKind::Float32, 0x63f, 32).expect("mix-eight");
    for (format, count, sum) in [(six, 6, 4.0), (eight, 8, 5.0)] {
        let mut bytes = [0_u8; 32];
        for channel in 0..count {
            let weights = [1.0, 1.0, 1.0, 0.0, 0.5, 0.5, 0.5, 0.5];
            bytes.fill(0);
            bytes[channel * 4..channel * 4 + 4].copy_from_slice(&1.0_f32.to_le_bytes());
            let actual = format.mix_frame(&bytes[..count * 4]).expect("mix-channel");
            assert!(
                (actual - weights[channel] / sum).abs() <= 0.000_001,
                "mix-position-{count}-{channel}"
            );
        }
    }
    let stereo = InputFormat::new(96_000, 2, SampleKind::Float32, 3, 8).expect("mix-stereo");
    let invalid = [f32::INFINITY.to_le_bytes(), f32::NAN.to_le_bytes()].concat();
    assert_eq!(stereo.mix_frame(&invalid).ok(), Some(0.0), "mix-nonfinite");
    for (value, expected) in [
        (1.4, 32767),
        (-1.4, -32768),
        (0.5 / 32768.0, 1),
        (-0.5 / 32768.0, -1),
        (f64::NAN, 0),
    ] {
        assert_eq!(pcm16(value), expected, "pcm-round-saturation");
    }
}

#[test]
fn all_supported_input_combinations_flow_through_the_converter() {
    for rate in [44_100, 48_000, 96_000] {
        for (channels, mask) in [(1, 4), (2, 3), (6, 0x60f), (8, 0x63f)] {
            for kind in [SampleKind::Pcm16, SampleKind::Float32] {
                let sample = match kind {
                    SampleKind::Pcm16 => 8192_i16.to_le_bytes().to_vec(),
                    SampleKind::Float32 => 0.25_f32.to_le_bytes().to_vec(),
                };
                let format = InputFormat::new(rate, channels, kind, mask, channels * sample.len())
                    .expect("supported-format");
                let (ctrl, ingress, mut processor) =
                    begin_capture(start(11), format).expect("format-begin");
                let frames = rate / 25;
                let mut packet =
                    Packet::bytes(rate, 0, frames, 0, sample.repeat(frames * channels));
                let mut clock = || Ok(origin_at(frames, rate));
                processor
                    .process(
                        ingress
                            .read(&mut packet)
                            .expect("format-read")
                            .expect("format-batch"),
                        &mut clock,
                    )
                    .expect("format-process");
                ctrl.stop();
                processor.finish(&mut clock).expect("format-finish");
                let mut total = 0;
                while let Some(out) = ctrl.next_frame(&mut clock).expect("format-next") {
                    out.with_pcm(&mut clock, |bytes| {
                        assert_eq!(bytes.len(), 640, "format-packet-bytes");
                        for sample in bytes.chunks_exact(2) {
                            if (160..480).contains(&total) {
                                let value = i32::from(i16::from_le_bytes([sample[0], sample[1]]));
                                assert!((value - 8192).abs() <= 1, "format-dc-{rate}-{channels}");
                            }
                            total += 1;
                        }
                    })
                    .expect("format-loan");
                }
                assert_eq!(total, 640, "format-actual-output-count");
            }
        }
    }
}

#[test]
fn streaming_resampler_preserves_band_and_rejects_aliases() {
    for rate in [44_100, 48_000, 96_000] {
        for hz in [0, 1000, 6400, 8000, 10000, 17500, rate / 2 - 100] {
            let (ctrl, ingress, mut processor) =
                begin_capture(start(12), input(rate)).expect("tone-begin");
            let mut count = 0;
            let mut used = 0;
            let mut sum_squared = 0.0;
            for block in 0..7 {
                let packet_frames = rate / 50;
                let mut packet = Packet::f32(rate, block * packet_frames, packet_frames, |index| {
                    (0.5 * (TAU * index as f64 * hz as f64 / rate as f64).cos()) as f32
                });
                let mut clock = || Ok(origin_at((block + 1) * packet_frames, rate));
                processor
                    .process(
                        ingress
                            .read(&mut packet)
                            .expect("tone-read")
                            .expect("tone-batch"),
                        &mut clock,
                    )
                    .expect("tone-process");
                while let Some(out) = ctrl.next_frame(&mut clock).expect("tone-next") {
                    out.with_pcm(&mut clock, |bytes| {
                        for sample in bytes.chunks_exact(2) {
                            if (320..1920).contains(&count) {
                                let value =
                                    f64::from(i16::from_le_bytes([sample[0], sample[1]])) / 32768.0;
                                sum_squared += value * value;
                                used += 1;
                            }
                            count += 1;
                        }
                    })
                    .expect("tone-loan");
                }
            }
            let expected = if hz == 0 { 0.5 } else { 0.5 / 2_f64.sqrt() };
            let rms = (sum_squared / used as f64).sqrt();
            let gain_db = 20.0 * (rms / expected).log10();
            assert!(used == 1600, "tone-measurement-size");
            if hz < 8000 {
                assert!(gain_db.abs() <= 0.25, "tone-pass-{rate}-{hz}-{gain_db:.4}");
            } else {
                assert!(gain_db <= -48.0, "tone-stop-{rate}-{hz}-{gain_db:.4}");
            }
            println!("stream {rate}Hz {hz}Hz gain_db={gain_db:.4}");
        }
    }
}
