//! Real cadence over W2 conversion, W3 writer and credit with a fake sink.
#![cfg(all(windows, feature = "windows-runtime"))]
use std::io::{self, Write};
use std::time::{Duration, Instant};
use matinier_desktop::audio::{AudioError,AudioResult,clock::{AudioClock,QpcClock},format::{InputFormat,SampleKind},wasapi::{begin_capture,PacketInfo,PacketSource,StartRequest,SILENT}};
use matinier_desktop::backend::protocol::{Credit,Header,Writer};

struct SilentPacket { info: Option<PacketInfo> }
impl PacketSource for SilentPacket {
    fn acquire(&mut self)->AudioResult<Option<PacketInfo>> { Ok(self.info.take()) }
    fn bytes(&self,_:usize)->AudioResult<&[u8]> { panic!("w6-silent-never-read"); }
    fn release(&mut self,frames:u32)->AudioResult<()> { assert_eq!(frames,960,"w6-release"); Ok(()) }
}
struct MemoryWire { data:[u8;704], used:usize }
impl Write for MemoryWire {
    fn write(&mut self, bytes:&[u8])->io::Result<usize> {
        let end=self.used+bytes.len();
        if end>self.data.len() { return Err(io::Error::other("w6-wire-capacity")); }
        self.data[self.used..end].copy_from_slice(bytes);
        self.used=end;
        Ok(bytes.len())
    }
    fn flush(&mut self)->io::Result<()> { Ok(()) }
}

#[test]
#[ignore = "10 minute real-time synthetic component measurement"]
fn cadence_w2_writer_credit_10_minutes() {
    let epoch=[8;16];
    let format=InputFormat::new(48000,1,SampleKind::Float32,0,4).expect("w6-format");
    let (control,ingress,mut processor)=begin_capture(StartRequest{epoch,user_started:true,source_ready:true},format).expect("w6-start");
    let mut clock=QpcClock::new().expect("w6-qpc");
    let origin=clock.now_100ns().expect("w6-qpc-start").saturating_sub(200_000);
    let begin=Instant::now();
    let mut credit=Credit::new(epoch);
    let mut writer=Writer::new(epoch);
    let mut wire=MemoryWire{data:[0;704],used:0};
    let mut histogram=[0u64;401];
    let mut maximum=0u64;
    let mut output=0u64;
    let mut previous_send=0u64;
    let mut worst_schedule=Duration::ZERO;
    let count=std::env::var("MATINIER_W6_PACKETS").ok().and_then(|v|v.parse().ok()).unwrap_or(30000u64);
    for input in 0..=count {
        let due=begin+Duration::from_millis(input*20);
        let remaining=due.saturating_duration_since(Instant::now());
        if !remaining.is_zero(){std::thread::sleep(remaining);}
        worst_schedule=worst_schedule.max(Instant::now().saturating_duration_since(due));
        let mut source=SilentPacket{info:Some(PacketInfo{frames:960,position:input*960,qpc_100ns:origin+input*200_000,flags:SILENT})};
        let batch=ingress.read(&mut source).expect("w6-read").expect("w6-packet");
        processor.process(batch,&mut clock).expect("w6-convert");
        while let Some(frame)=control.next_frame(&mut clock).expect("w6-frame") {
            let info=frame.info();
            let mut sent=clock.now_100ns().expect("w6-sent");
            while previous_send != 0 && sent < previous_send + 100_000 {
                std::thread::sleep(Duration::from_nanos((previous_send + 100_000 - sent) * 100));
                sent=clock.now_100ns().expect("w6-sent-paced");
            }
            credit.reserve(epoch,info.sequence,info.oldest_input_qpc_100ns,sent).expect("w6-reserve");
            previous_send=sent;
            writer.audio(&mut wire,frame,&mut clock,Instant::now()+Duration::from_millis(100)).expect("w6-write");
            assert_eq!(wire.used,704,"w6-full-frame");
            let header:&[u8;44]=wire.data[..44].try_into().expect("w6-header");
            assert_eq!(Header::decode(header).expect("w6-decode").sequence,output,"w6-order");
            wire.data.fill(0); wire.used=0;
            let ack=clock.now_100ns().expect("w6-ack");
            credit.ack(epoch,output,ack).expect("w6-credit");
            let latency=ack-sent; maximum=maximum.max(latency);
            histogram[((latency+2499)/2500).min(400) as usize]+=1;
            output+=1;
        }
    }
    let pct=|n:u64| { let target=(output*n+99)/100; let mut sum=0; for (i,c) in histogram.iter().enumerate() { sum+=c; if sum>=target { return i as f64*0.25; } } 100.0 };
    println!("w6-w2-writer packets={} p50_ms={} p95_ms={} p99_ms={} max_ms={} overflow={} schedule_lag_max_ms={:.3} credit_high={} elapsed_seconds={:.3}",output,pct(50),pct(95),pct(99),maximum as f64/10000.0,histogram[400],worst_schedule.as_secs_f64()*1000.0,credit.high_water,begin.elapsed().as_secs_f64());
    assert_eq!(output,count,"w6-output-count");
    control.invalidate(AudioError::EpochClosed);
}
