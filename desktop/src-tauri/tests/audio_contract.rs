use matinier_desktop::audio::{
    clock::qpc_100ns,
    format::{InputFormat, SampleKind},
};

#[test]
fn clock_uses_wide_integer_and_floors() {
    assert_eq!(
        qpc_100ns(i64::MAX, i64::MAX).ok(),
        Some(10_000_000),
        "wide-qpc"
    );
    assert_eq!(qpc_100ns(1, 3).ok(), Some(3_333_333), "floor-qpc");
    assert!(qpc_100ns(10, 0).is_err(), "zero-frequency");
}

#[test]
fn native_mix_contract_rejects_wrong_channels_and_masks() {
    assert!(
        InputFormat::new(48_000, 6, SampleKind::Float32, 0x3f, 24).is_ok(),
        "mask-5.1"
    );
    assert!(
        InputFormat::new(48_000, 6, SampleKind::Float32, 0, 24).is_err(),
        "six-no-mask"
    );
    assert!(
        InputFormat::new(48_000, 4, SampleKind::Float32, 0x33, 16).is_err(),
        "four-channels"
    );
}

mod audio_fixture;

use audio_fixture::{Packet, input, origin_at, start};
use matinier_desktop::audio::AudioError;
use matinier_desktop::audio::wasapi::{SILENT, TIMESTAMP_ERROR, begin_capture};

#[test]
fn packet_acquire_and_release_match_success_empty_and_faults() {
    for case in 0..7 {
        let (control, ingress, mut processor) =
            begin_capture(start(1), input(48_000)).expect("begin");
        let mut packet = Packet::f32(48_000, 0, 960, |_| 0.5);
        let (release, observed) = match case {
            0 => (Some(960), None),
            1 => {
                packet.info = None;
                (None, None)
            }
            2 => {
                packet.acquire_failure = Some(AudioError::ServiceInterrupted);
                (None, Some(AudioError::ServiceInterrupted))
            }
            3 => {
                packet.info.as_mut().unwrap().frames = 0;
                (Some(0), None)
            }
            4 => {
                packet.data.truncate(100);
                (Some(960), Some(AudioError::Truncated))
            }
            5 => {
                packet.release_failure = true;
                (Some(960), Some(AudioError::ReleaseFailed))
            }
            _ => {
                packet.info.as_mut().unwrap().flags = TIMESTAMP_ERROR;
                (Some(960), Some(AudioError::Timestamp))
            }
        };
        let batch = ingress.read(&mut packet);
        assert_eq!(
            batch.as_ref().err().copied(),
            observed,
            "packet-case-{case}"
        );
        assert_eq!(packet.released, release, "release-case-{case}");
        if let Ok(Some(batch)) = batch {
            processor
                .process(batch, &mut || Ok(origin_at(960, 48_000)))
                .expect("convert-release");
        }
        assert_eq!(ingress.raw_slots_in_use(), 0, "raw-lease-case-{case}");
        control.invalidate(AudioError::EpochClosed);
    }
}

#[test]
fn raw_pool_reserves_whole_packets_and_checks_envelope_before_copy() {
    let (control, ingress, _) = begin_capture(start(2), input(48_000)).expect("begin");
    let mut first = Packet::f32(48_000, 0, 4800, |_| 0.5);
    let first_loan = ingress
        .read(&mut first)
        .expect("raw-first")
        .expect("loan-first");
    assert_eq!(first_loan.slot_count(), 5, "raw-100ms-occupancy");
    let mut second = Packet::f32(48_000, 4800, 3840, |_| 0.25);
    let second_loan = ingress
        .read(&mut second)
        .expect("raw-second")
        .expect("loan-second");
    assert_eq!(ingress.raw_slots_in_use(), 9, "raw-nine-slots");
    let mut third = Packet::f32(48_000, 8640, 961, |_| 0.25);
    assert!(
        matches!(ingress.read(&mut third), Err(AudioError::PoolFull)),
        "raw-atomic-failure"
    );
    assert_eq!(third.reads.get(), 0, "raw-must-reserve-before-copy");
    assert_eq!(third.released, Some(961), "raw-pool-full-release");
    assert_eq!(ingress.raw_slots_in_use(), 9, "raw-no-partial-reservation");
    assert!(
        matches!(
            control.status(),
            matinier_desktop::audio::wasapi::CaptureStatus::Invalid(AudioError::PoolFull)
        ),
        "raw-epoch-failure"
    );
    drop((first_loan, second_loan));
    assert_eq!(ingress.raw_slots_in_use(), 0, "raw-all-returned");

    let (_, ingress, _) = begin_capture(start(3), input(96_000)).expect("begin");
    let mut excessive = Packet::bytes(96_000, 0, 9601, SILENT, Vec::new());
    assert!(
        matches!(
            ingress.read(&mut excessive),
            Err(AudioError::PacketTooLarge)
        ),
        "raw-over-envelope"
    );
    assert_eq!(excessive.released, Some(9601), "raw-oversize-release");
    assert_eq!(excessive.reads.get(), 0, "raw-no-copy-overspec");
}

#[test]
fn silent_packet_uses_zeroed_slot_without_dereferencing_driver_memory() {
    let (control, ingress, mut processor) = begin_capture(start(4), input(48_000)).expect("begin");
    let mut dirty = Packet::f32(48_000, 0, 960, |_| 0.4);
    let discarded = ingress
        .read(&mut dirty)
        .expect("dirty")
        .expect("dirty-loan");
    drop(discarded);
    let mut silent = Packet::bytes(48_000, 0, 4800, SILENT, Vec::new());
    let batch = ingress
        .read(&mut silent)
        .expect("silent")
        .expect("silent-loan");
    let mut clock = || Ok(origin_at(4800, 48_000));
    processor
        .process(batch, &mut clock)
        .expect("silent-process");
    control.stop();
    processor.finish(&mut clock).expect("silent-finish");
    let mut count = 0;
    while let Some(frame) = control.next_frame(&mut clock).expect("silent-next") {
        assert!(
            frame
                .with_pcm(&mut clock, |bytes| bytes.iter().all(|byte| *byte == 0))
                .expect("silent-view"),
            "silent-storage-zeroed"
        );
        count += frame.info().samples;
    }
    assert_eq!(count, 1600, "silent-normalized-samples");
    assert_eq!(silent.reads.get(), 0, "silent-never-read");
    assert_eq!(silent.released, Some(4800), "silent-release");
}

#[test]
fn normalized_budget_includes_assembly_queue_and_a_borrowed_frame() {
    let (control, ingress, mut processor) = begin_capture(start(5), input(48_000)).expect("begin");
    let mut first = Packet::bytes(48_000, 0, 4800, SILENT, Vec::new());
    let mut second = Packet::bytes(48_000, 4800, 4800, SILENT, Vec::new());
    let mut clock = || Ok(origin_at(14_400, 48_000));
    let batch = ingress
        .read(&mut first)
        .expect("norm-first")
        .expect("norm-first-batch");
    processor
        .process(batch, &mut clock)
        .expect("norm-first-out");
    let borrowed = control
        .next_frame(&mut clock)
        .expect("norm-next")
        .expect("norm-borrow");
    let batch = ingress
        .read(&mut second)
        .expect("norm-second")
        .expect("norm-second-batch");
    processor
        .process(batch, &mut clock)
        .expect("norm-second-out");
    assert_eq!(
        processor.normalized_slots_in_use(),
        10,
        "norm-capacity-with-borrow-and-assembler"
    );

    let mut third = Packet::bytes(48_000, 9600, 4800, SILENT, Vec::new());
    let batch = ingress
        .read(&mut third)
        .expect("norm-third")
        .expect("norm-third-batch");
    assert_eq!(
        processor.process(batch, &mut clock).err(),
        Some(AudioError::PoolFull),
        "norm-overload-stops"
    );
    assert_eq!(
        processor.normalized_slots_in_use(),
        1,
        "norm-only-consumer-keeps-loan"
    );
    assert!(
        matches!(
            borrowed.with_pcm(&mut clock, |_| ()),
            Err(AudioError::PoolFull)
        ),
        "norm-loan-does-not-reenter-failed-epoch"
    );
    drop(borrowed);
    assert_eq!(
        processor.normalized_slots_in_use(),
        0,
        "norm-last-consumer-releases"
    );
}
