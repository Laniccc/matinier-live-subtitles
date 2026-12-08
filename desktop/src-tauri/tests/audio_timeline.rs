mod audio_fixture;

use audio_fixture::{Packet, START_QPC, input, origin_at, start};
use matinier_desktop::audio::AudioError;
use matinier_desktop::audio::timeline::FrameInfo;
use matinier_desktop::audio::wasapi::{CaptureStatus, DISCONTINUITY, begin_capture};

fn identity_clock(value: u64) -> impl FnMut() -> Result<u64, AudioError> {
    move || Ok(value)
}

#[test]
fn impulse_has_one_delay_and_output_count_is_rational_for_all_rates() {
    for rate in [44_100, 48_000, 96_000] {
        let (control, ingress, mut processor) =
            begin_capture(start(7), input(rate)).expect("begin");
        let length = rate + rate / 233;
        let impulse_at = rate * 3 / 100;
        let mut offset = 0;
        let mut pcm_index = 0;
        let mut sequence = 0;
        let mut peak = 0;
        let mut peak_index = 0;
        let mut last = None;
        let mut timing_error = 0;
        let mut oldest_error = 0;
        let mut consume = |frame: FrameInfo, sample: &[u8]| {
            assert_eq!(
                frame.first_output_index, pcm_index,
                "timeline-output-contiguous-{rate}"
            );
            assert_eq!(
                frame.sequence, sequence,
                "timeline-sequence-contiguous-{rate}"
            );
            let expected_signal = START_QPC + pcm_index * 625;
            timing_error = timing_error.max(frame.first_sample_qpc_100ns.abs_diff(expected_signal));
            let center = pcm_index * rate as u64 / 16_000;
            let oldest = origin_at(center.saturating_sub(255) as usize, rate);
            oldest_error = oldest_error.max(frame.oldest_input_qpc_100ns.abs_diff(oldest));
            for bytes in sample.chunks_exact(2) {
                let magnitude = i16::from_le_bytes([bytes[0], bytes[1]]).unsigned_abs();
                if magnitude > peak {
                    peak = magnitude;
                    peak_index = pcm_index;
                }
                pcm_index += 1;
            }
            sequence += 1;
            last = Some(frame);
        };
        while offset < length {
            let frames = (rate / 111 + offset % 13).min(length - offset);
            let mut packet = Packet::f32(rate, offset, frames, |index| {
                if index == impulse_at { 0.75 } else { 0.0 }
            });
            if offset == 0 {
                packet.info.as_mut().unwrap().flags |= DISCONTINUITY;
            }
            let batch = ingress
                .read(&mut packet)
                .expect("timeline-read")
                .expect("timeline-batch");
            offset += frames;
            let mut clock = identity_clock(origin_at(offset, rate));
            processor
                .process(batch, &mut clock)
                .expect("timeline-process");
            while let Some(frame) = control.next_frame(&mut clock).expect("timeline-next") {
                frame
                    .with_pcm(&mut clock, |sample| consume(frame.info(), sample))
                    .expect("timeline-view");
            }
        }
        let mut clock = identity_clock(origin_at(length, rate));
        control.stop();
        processor.finish(&mut clock).expect("timeline-normal-stop");
        while let Some(frame) = control.next_frame(&mut clock).expect("timeline-tail") {
            frame
                .with_pcm(&mut clock, |sample| consume(frame.info(), sample))
                .expect("timeline-tail-view");
        }
        assert_eq!(control.status(), CaptureStatus::Stopped, "timeline-stopped");
        assert_eq!(
            pcm_index,
            (length as u64 * 16_000).div_ceil(rate as u64),
            "timeline-exact-count-{rate}"
        );
        assert_eq!(peak_index, 480, "timeline-impulse-alignment-{rate}");
        assert!(peak > 1000, "timeline-peak-present-{rate}");
        assert!(
            timing_error <= 1,
            "timeline-center-ticks-{rate}-{timing_error}"
        );
        assert!(
            oldest_error <= 1,
            "timeline-oldest-ticks-{rate}-{oldest_error}"
        );
        let final_info = last.expect("timeline-final-packet");
        assert_eq!(
            final_info.short_tail,
            final_info.samples < 320,
            "timeline-tail-flag"
        );
        println!(
            "timeline {rate}Hz outputs={pcm_index} center_error={timing_error} oldest_error={oldest_error} impulse_index={peak_index}"
        );
    }
}

#[test]
fn capture_waits_for_future_samples_and_cancel_does_not_flush() {
    let (control, ingress, mut processor) = begin_capture(start(8), input(48_000)).expect("begin");
    let mut clock = identity_clock(origin_at(960, 48_000));
    let mut packet = Packet::f32(48_000, 0, 960, |_| 0.2);
    processor
        .process(
            ingress
                .read(&mut packet)
                .expect("lookahead-read")
                .expect("lookahead-batch"),
            &mut clock,
        )
        .expect("lookahead");
    assert!(
        control
            .next_frame(&mut clock)
            .expect("no-complete-frame")
            .is_none(),
        "required-future-samples"
    );
    control.invalidate(AudioError::EpochClosed);
    assert_eq!(
        processor.finish(&mut clock).err(),
        Some(AudioError::EpochClosed),
        "cancel-no-flush"
    );
    assert_eq!(
        processor.normalized_slots_in_use(),
        0,
        "cancel-clears-assembly"
    );
}

#[test]
fn position_timestamp_discontinuity_and_drift_fail_closed() {
    for (case, expected) in [
        (0, AudioError::Discontinuity),
        (1, AudioError::Timestamp),
        (2, AudioError::Timestamp),
        (3, AudioError::Discontinuity),
        (4, AudioError::Expired),
    ] {
        let (control, ingress, mut processor) =
            begin_capture(start(9), input(48_000)).expect("begin");
        let mut first = Packet::f32(48_000, 0, 240, |_| 0.0);
        processor
            .process(
                ingress
                    .read(&mut first)
                    .expect("first")
                    .expect("first-batch"),
                &mut identity_clock(origin_at(240, 48_000)),
            )
            .expect("first-process");
        let mut second = Packet::f32(48_000, 240, 240, |_| 0.0);
        let info = second.info.as_mut().unwrap();
        let mut now = origin_at(480, 48_000);
        match case {
            0 => info.position += 2,
            1 => info.qpc_100ns = now + 20_001,
            2 => info.qpc_100ns = START_QPC - 1,
            3 => {
                info.flags |= DISCONTINUITY;
                info.qpc_100ns -= 20_001;
            }
            _ => now = info.qpc_100ns + 7_500_000,
        }
        let result = processor.process(
            ingress
                .read(&mut second)
                .expect("second")
                .expect("second-batch"),
            &mut identity_clock(now),
        );
        assert_eq!(result.err(), Some(expected), "timeline-reject-{case}");
        assert_eq!(
            control.status(),
            CaptureStatus::Invalid(expected),
            "timeline-invalid-{case}"
        );
    }

    let (control, ingress, mut processor) = begin_capture(start(10), input(48_000)).expect("begin");
    for i in 0..=100 {
        let mut packet = Packet::f32(48_000, i * 480, 480, |_| 0.0);
        packet.info.as_mut().unwrap().qpc_100ns += 310 * i as u64;
        let mut clock = identity_clock(packet.info.unwrap().qpc_100ns + 100_000);
        let result = processor.process(
            ingress
                .read(&mut packet)
                .expect("drift-read")
                .expect("drift-batch"),
            &mut clock,
        );
        if i < 100 {
            assert!(result.is_ok(), "drift-before-one-second");
            while control
                .next_frame(&mut clock)
                .expect("drift-next")
                .is_some()
            {}
        } else {
            assert_eq!(result.err(), Some(AudioError::Drift), "drift-window-reject");
        }
    }
}

#[test]
fn one_sample_position_rounding_preserves_pcm_sequence_with_valid_qpc() {
    let (control, ingress, mut processor) = begin_capture(start(16), input(48_000)).unwrap();
    let mut clock = identity_clock(origin_at(2_880, 48_000));
    let mut sequence = 0;
    for (i, position_offset) in [0, 1, 0].into_iter().enumerate() {
        let mut packet = Packet::f32(48_000, i * 960, 960, |_| 0.1);
        let info = packet.info.as_mut().unwrap();
        info.position += position_offset;
        info.flags = DISCONTINUITY;
        processor.process(ingress.read(&mut packet).unwrap().unwrap(), &mut clock).unwrap();
        while let Some(frame) = control.next_frame(&mut clock).unwrap() {
            assert_eq!(frame.info().sequence, sequence);
            assert_eq!(frame.info().first_output_index, sequence * 320);
            sequence += 1;
        }
    }
    assert_eq!(sequence, 2);
    assert_eq!(control.status(), CaptureStatus::Active);
}

#[test]
fn idle_age_failure_clears_history_queue_and_partial_output() {
    let (control, ingress, mut processor) =
        begin_capture(start(13), input(48_000)).expect("idle-begin");
    let mut packet = Packet::f32(48_000, 0, 1920, |_| 0.3);
    let batch = ingress
        .read(&mut packet)
        .expect("idle-read")
        .expect("idle-batch");
    assert_eq!(
        batch
            .check_age(&mut identity_clock(START_QPC + 7_500_000))
            .err(),
        Some(AudioError::Expired),
        "raw-enqueue-expiry"
    );
    processor
        .process(batch, &mut identity_clock(origin_at(1920, 48_000)))
        .expect("idle-process");
    assert!(
        processor.normalized_slots_in_use() > 0,
        "idle-owns-audio-before-timeout"
    );
    let result = processor.idle_lifetime_100ns(&mut identity_clock(START_QPC + 7_500_000));
    assert_eq!(
        result.err(),
        Some(AudioError::Expired),
        "idle-expiry-without-next-packet"
    );
    assert_eq!(
        processor.normalized_slots_in_use(),
        0,
        "idle-expiry-clears-queue-and-assembly"
    );
    assert_eq!(
        control.status(),
        CaptureStatus::Invalid(AudioError::Expired),
        "idle-stops-epoch"
    );
}

#[test]
fn sixty_seconds_per_rate_has_no_accumulated_frame_count_error() {
    use matinier_desktop::audio::wasapi::SILENT;

    for rate in [44_100, 48_000, 96_000] {
        let (control, ingress, mut processor) =
            begin_capture(start(14), input(rate)).expect("long-begin");
        let target = rate * 60 + 17;
        let mut offset = 0;
        let mut count = 0;
        while offset < target {
            let frames = (rate / 50).min(target - offset);
            let mut packet = Packet::bytes(rate, offset, frames, SILENT, Vec::new());
            let batch = ingress
                .read(&mut packet)
                .expect("long-read")
                .expect("long-batch");
            offset += frames;
            let mut clock = identity_clock(origin_at(offset, rate));
            processor.process(batch, &mut clock).expect("long-convert");
            while let Some(frame) = control.next_frame(&mut clock).expect("long-next") {
                assert_eq!(frame.info().first_output_index, count, "long-index-{rate}");
                count += u64::from(frame.info().samples);
            }
        }
        control.stop();
        let mut clock = identity_clock(origin_at(offset, rate));
        processor.finish(&mut clock).expect("long-stop");
        while let Some(frame) = control.next_frame(&mut clock).expect("long-tail") {
            assert_eq!(
                frame.info().first_output_index,
                count,
                "long-tail-index-{rate}"
            );
            count += u64::from(frame.info().samples);
        }
        assert_eq!(
            count,
            (target as u64 * 16_000).div_ceil(rate as u64),
            "long-zero-drift-{rate}"
        );
        println!("timeline {rate}Hz virtual_seconds=60 outputs={count} frame_error=0");
    }
}

#[test]
fn flagged_first_packet_cannot_publish_until_a_continuous_second_anchor() {
    for failure in [
        None,
        Some(AudioError::Timestamp),
        Some(AudioError::Discontinuity),
    ] {
        let (control, ingress, mut processor) =
            begin_capture(start(15), input(48_000)).expect("first-disc-begin");
        let mut first = Packet::f32(48_000, 0, 4800, |_| 0.1);
        first.info.as_mut().unwrap().flags = DISCONTINUITY;
        let batch = ingress
            .read(&mut first)
            .expect("first-disc-read")
            .expect("first-disc-batch");
        let mut clock = identity_clock(origin_at(5280, 48_000) + 100_000);
        processor
            .process(batch, &mut clock)
            .expect("first-disc-provisional");
        assert!(
            control
                .next_frame(&mut clock)
                .expect("first-disc-next")
                .is_none(),
            "first-disc-nothing-published"
        );
        assert_eq!(
            ingress.raw_slots_in_use(),
            5,
            "first-disc-uses-existing-raw-pool"
        );

        if failure == Some(AudioError::Discontinuity) {
            control.stop();
            assert_eq!(
                processor.finish(&mut clock).err(),
                failure,
                "first-disc-no-unconfirmed-tail"
            );
        } else {
            let mut second = Packet::f32(48_000, 4800, 480, |_| 0.1);
            if failure.is_some() {
                second.info.as_mut().unwrap().qpc_100ns -= 20_001;
            }
            let batch = ingress
                .read(&mut second)
                .expect("first-disc-second-read")
                .expect("first-disc-second-batch");
            assert_eq!(
                processor.process(batch, &mut clock).err(),
                failure,
                "first-disc-continuity"
            );
            if failure.is_none() {
                let frame = control
                    .next_frame(&mut clock)
                    .expect("first-disc-confirmed")
                    .expect("first-disc-output");
                assert_eq!(
                    frame.info().first_sample_qpc_100ns,
                    START_QPC,
                    "first-disc-anchor-retained"
                );
            }
        }
        assert_eq!(ingress.raw_slots_in_use(), 0, "first-disc-raw-cleared");
    }
}

#[test]
fn output_age_covers_every_real_support_sample_when_packet_time_jitters() {
    const RATE: usize = 48_000;
    const PACKET: usize = 48;
    const TOTAL_PACKETS: usize = 57;
    let packet_time = |packet| {
        origin_at(packet * PACKET, RATE)
            - match packet {
                15 => 9_000,
                30 => 6_000,
                43 => 8_000,
                _ => 0,
            }
    };
    let input_time =
        |index| packet_time(index / PACKET) + (index % PACKET) as u64 * 10_000_000 / RATE as u64;
    let (control, ingress, mut processor) =
        begin_capture(start(16), input(RATE)).expect("jitter-begin");
    let mut observed_second = None;
    let mut checked = 0;
    let mut drain = |clock: &mut _| {
        while let Some(frame) = control.next_frame(clock).expect("jitter-next") {
            let info = frame.info();
            let first_center = info.first_output_index as usize * 3;
            let last_center =
                (info.first_output_index as usize + usize::from(info.samples) - 1) * 3;
            let start = first_center.saturating_sub(255);
            let end = (last_center + 256).min(TOTAL_PACKETS * PACKET - 1);
            let expected = (start..=end)
                .map(input_time)
                .min()
                .expect("jitter-real-window");
            assert_eq!(
                info.oldest_input_qpc_100ns, expected,
                "jitter-complete-frame-age"
            );
            assert_eq!(
                info.first_sample_qpc_100ns,
                input_time(first_center),
                "jitter-independent-signal"
            );
            if info.first_output_index == 320 {
                observed_second = Some(info.oldest_input_qpc_100ns);
            }
            checked += 1;
        }
    };
    for index in 0..TOTAL_PACKETS {
        let mut source = Packet::f32(RATE, index * PACKET, PACKET, |_| 0.0);
        source.info.as_mut().unwrap().qpc_100ns = packet_time(index);
        let batch = ingress
            .read(&mut source)
            .expect("jitter-read")
            .expect("jitter-batch");
        let mut clock = identity_clock(origin_at((index + 1) * PACKET, RATE));
        processor
            .process(batch, &mut clock)
            .expect("jitter-admitted");
        drain(&mut clock);
    }
    let mut clock = identity_clock(origin_at(TOTAL_PACKETS * PACKET, RATE));
    control.stop();
    processor.finish(&mut clock).expect("jitter-stop");
    drain(&mut clock);
    assert_eq!(checked, 3, "jitter-includes-tail");
    let second = observed_second.expect("jitter-second-frame");
    assert_eq!(second - START_QPC, 141_000, "jitter-earliest-time-offset");
    println!(
        "jitter second_frame_oldest_offset_100ns={}",
        second - START_QPC
    );
}
