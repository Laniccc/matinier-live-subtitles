use matinier_desktop::backend::protocol::Header;

#[test]
fn first_cross_language_contract_rejects_large_body() {
    let mut head = [0_u8; 44];
    head[..4].copy_from_slice(b"MAT2");
    head[4..6].copy_from_slice(&[2, 2]);
    head[8..24].fill(1);
    head[32..40].copy_from_slice(&1_u64.to_le_bytes());
    head[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(Header::decode(&head).is_err(), "mat2-oversize");
}

use matinier_desktop::backend::SidecarError;
use matinier_desktop::backend::protocol::{
    Control, Credit, Kind, Reply, Writer, clock_bracket, reply,
};
use std::io::{self, Write};
use std::time::{Duration, Instant};

#[test]
fn little_endian_reference_header_and_strict_status_line() {
    let epoch = std::array::from_fn(|i| i as u8 + 1);
    let header = Header {
        kind: Kind::Audio,
        epoch,
        sequence: 0x0102030405060708,
        oldest: 0x1112131415161718,
        body: 660,
    };
    let mut buffer = [0; 44];
    header.encode(&mut buffer);
    let expected =
        "4d415432020200000102030405060708090a0b0c0d0e0f100807060504030201181716151413121194020000";
    assert!(
        buffer
            .iter()
            .map(|i| format!("{i:02x}"))
            .collect::<String>()
            == expected,
        "mat2-common-reference-vector"
    );
    assert_eq!(Header::decode(&buffer), Ok(header), "mat2-known-fields");
    let good = b"{\"protocol_version\":2,\"epoch\":\"0102030405060708090a0b0c0d0e0f10\",\"sequence\":0,\"kind\":\"credit\",\"audio_sequence\":0}\n";
    assert_eq!(
        reply(good, epoch, 0),
        Ok(Reply::Credit(0)),
        "stdout-credit-shape"
    );
    assert_eq!(
        reply(good, epoch, 1).err(),
        Some(SidecarError::Protocol),
        "stdout-duplicate"
    );
    assert_eq!(
        reply(good, [4; 16], 0).err(),
        Some(SidecarError::Protocol),
        "stdout-old-epoch"
    );
    let bad = b"{\"protocol_version\":2,\"epoch\":\"0102030405060708090a0b0c0d0e0f10\",\"sequence\":0,\"kind\":\"credit\",\"audio_sequence\":0,\"key\":\"fixture\"}\n";
    assert!(reply(bad, epoch, 0).is_err(), "stdout-no-key");
}

#[test]
fn credit_limit_age_and_recovery_pace_are_independent() {
    let epoch = [1; 16];
    let mut credit = Credit::new(epoch);
    let start = 100_000_u64;
    credit
        .reserve(epoch, 0, start, start)
        .expect("credit-initial");
    assert_eq!(
        credit.reserve(epoch, 0, start, start).err(),
        Some(SidecarError::Protocol),
        "credit-never-retry-sequence"
    );

    let mut credit = Credit::new(epoch);
    credit
        .reserve(epoch, 0, start, start)
        .expect("credit-flight");
    assert_eq!(
        credit.reserve(epoch, 1, start, start + 10).err(),
        Some(SidecarError::NoCredit),
        "credit-one-flight"
    );
    credit.ack(epoch, 0, start + 10).expect("credit-ack");
    assert!(
        !credit.available(start + 99_999) && credit.available(start + 100_000),
        "credit-recovery-100pps"
    );
    assert_eq!(credit.last_latency_100ns, 10, "credit-latency-same-domain");
    assert_eq!(
        credit.ack(epoch, 0, start + 100_000).err(),
        Some(SidecarError::Protocol),
        "credit-duplicate"
    );

    let mut credit = Credit::new(epoch);
    credit.reserve(epoch, 0, start, start).expect("credit-lost");
    assert_eq!(
        credit.tick(start + 1_000_000).err(),
        Some(SidecarError::Deadline),
        "credit-100ms"
    );
    assert!(!credit.available(start + 2_000_000), "credit-no-replay");
    let mut credit = Credit::new(epoch);
    assert_eq!(
        credit.reserve(epoch, 0, 2, 7_500_002).err(),
        Some(SidecarError::Expired),
        "credit-oldest-age"
    );
}

struct FragmentWriter {
    written: Vec<u8>,
    limit: usize,
    fail_at: Option<usize>,
}

impl Write for FragmentWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self
            .fail_at
            .is_some_and(|count| self.written.len() >= count)
        {
            return Ok(0);
        }
        let size = bytes.len().min(self.limit);
        self.written.extend_from_slice(&bytes[..size]);
        Ok(size)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn sole_writer_handles_short_writes_and_does_not_retry_a_broken_pipe() {
    let epoch = [1; 16];
    let mut writer = Writer::new(epoch);
    let mut wire = FragmentWriter {
        written: Vec::new(),
        limit: 3,
        fail_at: None,
    };
    writer
        .control(
            &mut wire,
            &Control::Clock(1),
            Instant::now() + Duration::from_millis(100),
        )
        .expect("partial-control");
    let head = Header::decode(wire.written[..44].try_into().unwrap()).expect("writer-head");
    assert!(
        head.kind == Kind::Control && head.sequence == 0 && head.oldest == 0,
        "writer-control-head"
    );
    assert!(
        wire.written[44..].len() == head.body as usize,
        "writer-bounded-body"
    );
    wire.fail_at = Some(wire.written.len() + 4);
    assert_eq!(
        writer
            .control(
                &mut wire,
                &Control::Cancel,
                Instant::now() + Duration::from_millis(100)
            )
            .err(),
        Some(SidecarError::Pipe),
        "writer-broken"
    );
}

#[test]
fn qpc_handshake_is_exact_bracket_in_one_domain() {
    assert!(
        clock_bracket(10_000_000, 500, 200_500, 10_000_000, 1024).is_ok(),
        "qpc-20ms-included"
    );
    assert!(
        clock_bracket(10_000_000, 500, 200_501, 10_000_000, 1024).is_err(),
        "qpc-over-20ms"
    );
    assert!(
        clock_bracket(10_000_000, 500, 900, 1_000_000, 700).is_err(),
        "qpc-frequency-mismatch"
    );
    assert!(
        clock_bracket(10_000_000, 500, 900, 10_000_000, 901).is_err(),
        "qpc-outside-bracket"
    );
}

mod audio_fixture;

#[test]
fn pcm_writer_takes_exactly_one_fixed_packet_and_releases_normalized_loan_before_write() {
    use audio_fixture::{Packet, input, origin_at, start};
    use matinier_desktop::audio::wasapi::begin_capture;
    let epoch = [8; 16];
    let (control, ingress, mut processor) =
        begin_capture(start(8), input(48_000)).expect("writer-capture");
    let mut packet = Packet::f32(48_000, 0, 1440, |_| 0.2);
    let batch = ingress
        .read(&mut packet)
        .expect("writer-raw")
        .expect("writer-batch");
    let mut clock = || Ok(origin_at(1440, 48_000));
    processor
        .process(batch, &mut clock)
        .expect("writer-normalization");
    let frame = control
        .next_frame(&mut clock)
        .expect("writer-frame")
        .expect("writer-loan");
    assert_eq!(
        processor.normalized_slots_in_use(),
        2,
        "writer-loan-and-assembler"
    );

    struct Sink<'a> {
        ready: &'a matinier_desktop::audio::wasapi::CaptureProcessor,
        output: FragmentWriter,
    }
    impl Write for Sink<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert_eq!(
                self.ready.normalized_slots_in_use(),
                1,
                "writer-releases-slot-before-wire"
            );
            self.output.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut sink = Sink {
        ready: &processor,
        output: FragmentWriter {
            written: Vec::new(),
            limit: 23,
            fail_at: None,
        },
    };
    let mut writer = Writer::new(epoch);
    writer
        .audio(
            &mut sink,
            frame,
            &mut clock,
            Instant::now() + Duration::from_millis(100),
        )
        .expect("writer-exact-incremental");
    let header =
        Header::decode(sink.output.written[..44].try_into().unwrap()).expect("writer-pcm-header");
    assert_eq!(sink.output.written.len(), 704, "writer-full-size");
    assert!(
        header.kind == Kind::Audio && header.sequence == 0 && header.body == 660,
        "writer-mat2-audio"
    );
}

#[test]
fn partial_audio_write_is_never_continued_after_epoch_seal() {
    use audio_fixture::{Packet, input, origin_at, start};
    use matinier_desktop::audio::wasapi::begin_capture;
    use std::cell::Cell;
    let (control, ingress, mut processor) =
        begin_capture(start(8), input(48_000)).expect("writer-begin");
    let mut packet = Packet::f32(48_000, 0, 1440, |_| 0.1);
    let batch = ingress
        .read(&mut packet)
        .expect("writer-read")
        .expect("writer-batch");
    let mut clock = || Ok(origin_at(1440, 48_000));
    processor
        .process(batch, &mut clock)
        .expect("writer-convert");
    let frame = control
        .next_frame(&mut clock)
        .expect("writer-next")
        .expect("writer-frame");
    let admission = Cell::new(0);
    let mut sink = FragmentWriter {
        written: Vec::new(),
        limit: 18,
        fail_at: None,
    };
    let mut writer = Writer::new([8; 16]);
    let result = writer.audio_guarded(
        &mut sink,
        frame,
        &mut clock,
        Instant::now() + Duration::from_millis(100),
        || {
            admission.set(admission.get() + 1);
            admission.get() == 1
        },
    );
    assert_eq!(
        result.err(),
        Some(SidecarError::Pipe),
        "writer-epoch-sealed-after-partial"
    );
    assert_eq!(sink.written.len(), 18, "writer-no-next-fragment-or-retry");
    assert_eq!(
        processor.normalized_slots_in_use(),
        1,
        "writer-loan-released"
    );
}
