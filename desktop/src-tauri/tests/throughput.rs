//! Real-time component measurement with an in-memory transport. The full
//! Python sidecar and provider path have a separate acceptance boundary.
#[cfg(all(windows, feature = "windows-runtime"))]
#[test]
#[ignore = "10 minute real-time measurement"]
fn realtime_credit_component_10_minutes() {
    use std::time::{Duration, Instant};
    use matinier_desktop::audio::clock::{AudioClock, QpcClock};
    use matinier_desktop::backend::protocol::{Credit,Header,Kind};

    let epoch = [7; 16];
    let mut clock = QpcClock::new().expect("w6-clock");
    let mut credit = Credit::new(epoch);
    let mut histogram = [0u64; 401];
    let mut warmup = [0u64; 401];
    let mut max_ticks = 0u64;
    let mut frame = [0u8; 704];
    let begin = Instant::now();
    for seq in 0..30_000_u64 {
        let due = begin + Duration::from_millis(seq * 20);
        let remaining = due.saturating_duration_since(Instant::now());
        if !remaining.is_zero() { std::thread::sleep(remaining); }
        let now = clock.now_100ns().expect("w6-clock-start");
        credit.reserve(epoch, seq, now, now).expect("w6-credit-reserve");
        Header { kind: Kind::Audio, epoch, sequence: seq, oldest: now, body: 660 }.encode(&mut frame[..44]);
        let header: &[u8;44] = frame[..44].try_into().expect("w6-header-size");
        let decoded = Header::decode(header).expect("w6-header-decode");
        assert_eq!(decoded.sequence, seq, "w6-sequence");
        frame.fill(0);
        let ack = clock.now_100ns().expect("w6-clock-end");
        credit.ack(epoch, seq, ack).expect("w6-credit-ack");
        let latency = ack - now;
        max_ticks = max_ticks.max(latency);
        let bucket = ((latency + 2499) / 2500).min(400) as usize;
        histogram[bucket] += 1;
        if seq < 250 { warmup[bucket] += 1; }
    }
    let percentile = |percent: u64| {
        let target = (30_000 * percent + 99) / 100;
        let mut count = 0;
        for (index, value) in histogram.iter().enumerate() {
            count += value;
            if count >= target { return index as f64 * 0.25; }
        }
        100.0
    };
    println!("w6-credit-component packets=30000 p50_ms={} p95_ms={} p99_ms={} max_ms={} overflow={} warmup_count={} elapsed_seconds={:.3}",
        percentile(50), percentile(95), percentile(99), max_ticks as f64 / 10_000.0,
        histogram[400], warmup.iter().sum::<u64>(), begin.elapsed().as_secs_f64());
    assert_eq!(histogram.iter().sum::<u64>(),30_000,"w6-no-missing-credit");
}
