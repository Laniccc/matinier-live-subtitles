mod audio_fixture;

use audio_fixture::{Packet, input, origin_at, start};
use matinier_desktop::audio::AudioError;
use matinier_desktop::audio::wasapi::{CaptureStatus, DeviceNotice, begin_capture};

#[test]
fn start_requires_user_and_provider_and_old_notifications_do_not_revive_run() {
    for (user_started, source_ready) in [(false, true), (true, false), (false, false)] {
        let mut request = start(1);
        request.user_started = user_started;
        request.source_ready = source_ready;
        assert!(
            matches!(
                begin_capture(request, input(48_000)),
                Err(AudioError::NotReady)
            ),
            "explicit-start-gate"
        );
    }

    let (old, ingress, mut processor) = begin_capture(start(1), input(48_000)).expect("old");
    let mut first = Packet::f32(48_000, 0, 1920, |_| 0.3);
    let raw = ingress.read(&mut first).expect("raw").expect("batch");
    let mut clock = || Ok(origin_at(1920, 48_000));
    processor.process(raw, &mut clock).expect("old-processed");
    let loan = old.next_frame(&mut clock).expect("next").expect("old-loan");
    old.device_notice(
        [1; 16],
        DeviceNotice::DefaultChanged {
            render_console: false,
            same_id: false,
        },
    );
    old.device_notice(
        [1; 16],
        DeviceNotice::DefaultChanged {
            render_console: true,
            same_id: true,
        },
    );
    assert_eq!(
        old.status(),
        CaptureStatus::Active,
        "ignore-other-role-and-same-id"
    );
    old.device_notice(
        [1; 16],
        DeviceNotice::DefaultChanged {
            render_console: true,
            same_id: false,
        },
    );
    assert_eq!(
        old.status(),
        CaptureStatus::Invalid(AudioError::DeviceChanged),
        "same-label-new-id-invalidates"
    );
    assert!(
        matches!(
            loan.with_pcm(&mut clock, |_| ()),
            Err(AudioError::DeviceChanged)
        ),
        "old-loan-cannot-enter-new-epoch"
    );
    assert!(
        matches!(old.next_frame(&mut clock), Err(AudioError::DeviceChanged)),
        "old-queue-closed"
    );
    drop(loan);
    processor.discard();
    assert_eq!(
        processor.normalized_slots_in_use(),
        0,
        "old-slots-all-released"
    );
    let mut now = Packet::f32(48_000, 1920, 960, |_| 0.3);
    assert!(
        ingress.read(&mut now).expect("old-read").is_none() && now.calls == 0,
        "old-stream-never-restarts"
    );

    let (new, _, _) = begin_capture(start(2), input(48_000)).expect("manual-restart");
    new.device_notice([1; 16], DeviceNotice::CurrentDeviceDisabled);
    assert_eq!(
        new.status(),
        CaptureStatus::Active,
        "stale-callback-rejected"
    );
}

#[test]
fn notification_while_borrowed_still_releases_and_cannot_dispatch() {
    let (control, ingress, mut processor) = begin_capture(start(3), input(48_000)).expect("begin");
    let mut packet = Packet::f32(48_000, 0, 960, |_| 0.3);
    packet.invalidate_on_acquire = Some(control.clone());
    assert!(
        ingress.read(&mut packet).expect("borrowed").is_none(),
        "racing-packet-not-dispatched"
    );
    assert_eq!(packet.released, Some(960), "racing-packet-release");
    assert_eq!(ingress.raw_slots_in_use(), 0, "racing-raw-slots");
    processor.discard();
    assert_eq!(
        processor.normalized_slots_in_use(),
        0,
        "racing-normalized-slots"
    );
}

#[test]
fn device_loss_format_change_service_and_power_are_terminal() {
    for (notice, error) in [
        (
            DeviceNotice::CurrentDeviceDisabled,
            AudioError::DeviceInvalidated,
        ),
        (
            DeviceNotice::CurrentFormatChanged,
            AudioError::FormatChanged,
        ),
        (
            DeviceNotice::AudioServiceInterrupted,
            AudioError::ServiceInterrupted,
        ),
        (DeviceNotice::PowerInterrupted, AudioError::PowerInterrupted),
    ] {
        let (control, ingress, mut processor) =
            begin_capture(start(4), input(48_000)).expect("begin");
        let mut packet = Packet::f32(48_000, 0, 480, |_| 0.3);
        let batch = ingress.read(&mut packet).expect("raw").expect("batch");
        control.device_notice([4; 16], notice);
        assert_eq!(
            control.status(),
            CaptureStatus::Invalid(error),
            "notice-terminal"
        );
        assert!(
            matches!(processor.process(batch, &mut || Ok(origin_at(480, 48_000))), Err(failure) if failure == error),
            "old-batch-rejected"
        );
        assert_eq!(ingress.raw_slots_in_use(), 0, "notified-raw-release");
        control.stop();
        assert_eq!(
            control.status(),
            CaptureStatus::Invalid(error),
            "no-tail-after-notice"
        );
    }
}

#[test]
fn old_raw_batch_is_rejected_by_a_different_run_even_with_same_public_epoch() {
    let (old, ingress, _) = begin_capture(start(5), input(48_000)).expect("old");
    let mut p = Packet::f32(48_000, 0, 960, |_| 0.3);
    let batch = ingress.read(&mut p).expect("old-raw").expect("old-batch");
    old.invalidate(AudioError::DeviceChanged);
    let (new, _new_ingress, mut processor) = begin_capture(start(5), input(48_000)).expect("new");
    let mut now = || Ok(origin_at(960, 48_000));
    assert_eq!(
        processor.process(batch, &mut now).err(),
        Some(AudioError::EpochClosed),
        "raw-identity-isolation"
    );
    assert_eq!(ingress.raw_slots_in_use(), 0, "old-raw-returned");
    assert_eq!(
        new.status(),
        CaptureStatus::Active,
        "late-old-batch-cannot-stop-new-run"
    );
}
