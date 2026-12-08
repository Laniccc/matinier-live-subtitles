//! Count requested Rust heap bytes during the production W2 core lifecycle.
use std::{alloc::{GlobalAlloc, Layout, System}, sync::atomic::{AtomicBool,AtomicI64,AtomicUsize,Ordering}};
use matinier_desktop::audio::{AudioError,AudioResult,format::{InputFormat,SampleKind},timeline::NormalizedFrame,wasapi::{begin_capture,AcquiredBatch,CaptureControl,CaptureIngress,CaptureProcessor,PacketInfo,PacketSource,StartRequest,SILENT}};
use matinier_desktop::backend::{child::{Controller,Controls},protocol::{Control,Credit,Writer}};

struct Counting;
static LIVE:AtomicI64=AtomicI64::new(0);
static PEAK:AtomicI64=AtomicI64::new(0);
#[cfg(windows)]
static TRACK:AtomicBool=AtomicBool::new(false);
#[cfg(windows)]
static HEAP:AtomicUsize=AtomicUsize::new(0);
#[cfg(windows)]
static HEAP_CHECKS:AtomicUsize=AtomicUsize::new(0);
#[cfg(windows)]
static HEAP_UNKNOWN:AtomicUsize=AtomicUsize::new(0);
#[cfg(windows)]
static HEAP_UNKNOWN_BYTES:AtomicUsize=AtomicUsize::new(0);
#[cfg(windows)]
static HEAP_UNKNOWN_ALIGN:AtomicUsize=AtomicUsize::new(0);
#[cfg(windows)]
static HEAP_PADDING:AtomicUsize=AtomicUsize::new(0);
#[cfg(windows)]
struct Record {ptr:AtomicUsize,size:AtomicUsize,align:AtomicUsize}
#[cfg(windows)]
impl Record {const fn new()->Self{Self{ptr:AtomicUsize::new(0),size:AtomicUsize::new(0),align:AtomicUsize::new(0)}}}
#[cfg(windows)]
static RECORDS:[Record;128]=[const{Record::new()};128];
#[cfg(windows)]
static RECORD_OVERFLOW:AtomicUsize=AtomicUsize::new(0);
#[cfg(windows)]
fn remember(p:*mut u8,size:usize,align:usize) {
    if !TRACK.load(Ordering::Relaxed){return}
    for record in &RECORDS {
        if record.ptr.compare_exchange(0,usize::MAX,Ordering::AcqRel,Ordering::Relaxed).is_ok(){
            record.size.store(size,Ordering::Relaxed);record.align.store(align,Ordering::Relaxed);record.ptr.store(p as usize,Ordering::Release);return
        }
    }
    RECORD_OVERFLOW.fetch_add(1,Ordering::Relaxed);
}
#[cfg(not(windows))]
fn remember(_p:*mut u8,_size:usize,_align:usize){}
#[cfg(windows)]
fn forget(p:*mut u8) {for record in &RECORDS {if record.ptr.compare_exchange(p as usize,0,Ordering::AcqRel,Ordering::Relaxed).is_ok(){break}}}
#[cfg(not(windows))]
fn forget(_p:*mut u8){}
#[cfg(windows)]
#[link(name="kernel32")]
unsafe extern "system" {
    fn GetProcessHeap()->*mut std::ffi::c_void;
    fn HeapValidate(heap:*mut std::ffi::c_void, flags:u32, ptr:*const std::ffi::c_void)->i32;
    fn HeapSize(heap:*mut std::ffi::c_void, flags:u32, ptr:*const std::ffi::c_void)->usize;
    fn HeapLock(heap:*mut std::ffi::c_void)->i32;
    fn HeapUnlock(heap:*mut std::ffi::c_void)->i32;
    fn HeapWalk(heap:*mut std::ffi::c_void,entry:*mut HeapEntry)->i32;
    fn GetLastError()->u32;
}
#[cfg(windows)]
#[repr(C)]
struct HeapEntry {data:*mut std::ffi::c_void,size:u32,overhead:u8,region:u8,flags:u16,detail:[usize;3]}
#[cfg(windows)]
fn walk_own_allocations()->(usize,usize,usize,usize,usize,usize,u32) {
    let heap=HEAP.load(Ordering::Relaxed) as *mut std::ffi::c_void;
    let mut records=[(0usize,0usize,0usize);128];
    let mut seen=[false;128]; let mut n=0usize; let mut matched=0usize; let mut data=0usize; let mut overhead=0usize;
    let mut aligned_data=0usize; let mut aligned_overhead=0usize; let mut error=0u32;
    if unsafe{HeapLock(heap)}==0{return (0,0,0,0,0,0,1)}
    for record in &RECORDS {
        let ptr=record.ptr.load(Ordering::Acquire);
        if ptr!=0 && ptr!=usize::MAX {records[n]=(ptr,record.size.load(Ordering::Relaxed),record.align.load(Ordering::Relaxed));n+=1}
    }
    let mut entry=HeapEntry{data:std::ptr::null_mut(),size:0,overhead:0,region:0,flags:0,detail:[0;3]};
    loop {
        if unsafe{HeapWalk(heap,&mut entry)}==0 {let e=unsafe{GetLastError()};if e!=259{error=e;}break}
        if entry.flags & 4 == 0 {continue}
        let start=entry.data as usize;
        let Some(end)=start.checked_add(entry.size as usize) else {error=2;break};
        for (index,(ptr,size,align)) in records[..n].iter().copied().enumerate() {
            if !seen[index] && ptr>=start && ptr.checked_add(size).is_some_and(|last|last<=end) {
                seen[index]=true;matched+=1;data+=entry.size as usize;overhead+=entry.overhead as usize;
                if align>16 {aligned_data+=entry.size as usize;aligned_overhead+=entry.overhead as usize;}
            }
        }
    }
    if unsafe{HeapUnlock(heap)}==0 {error=3}
    (n,matched,data,overhead,aligned_data,aligned_overhead,error)
}
#[cfg(windows)]
fn inspect_heap(ptr:*mut u8,requested:usize,align:usize) {
    if !TRACK.load(Ordering::Relaxed) {return}
    HEAP_CHECKS.fetch_add(1,Ordering::Relaxed);
    let heap=HEAP.load(Ordering::Relaxed) as *mut std::ffi::c_void;
    if heap.is_null() || unsafe{HeapValidate(heap,0,ptr.cast())}==0 {HEAP_UNKNOWN.fetch_add(1,Ordering::Relaxed);HEAP_UNKNOWN_BYTES.fetch_add(requested,Ordering::Relaxed);HEAP_UNKNOWN_ALIGN.fetch_max(align,Ordering::Relaxed);return}
    let usable=unsafe{HeapSize(heap,0,ptr.cast())};
    if usable==usize::MAX || usable<requested {HEAP_UNKNOWN.fetch_add(1,Ordering::Relaxed);HEAP_UNKNOWN_BYTES.fetch_add(requested,Ordering::Relaxed);HEAP_UNKNOWN_ALIGN.fetch_max(align,Ordering::Relaxed);return}
    HEAP_PADDING.fetch_add(usable-requested,Ordering::Relaxed);
}
#[cfg(not(windows))]
fn inspect_heap(_ptr:*mut u8,_requested:usize,_align:usize) {}
fn add(n:i64) {let value=LIVE.fetch_add(n,Ordering::SeqCst)+n; PEAK.fetch_max(value,Ordering::SeqCst);}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self,l:Layout)->*mut u8 {let p=unsafe{System.alloc(l)}; if !p.is_null(){add(l.size() as i64);remember(p,l.size(),l.align());inspect_heap(p,l.size(),l.align())} p}
    unsafe fn alloc_zeroed(&self,l:Layout)->*mut u8 {let p=unsafe{System.alloc_zeroed(l)}; if !p.is_null(){add(l.size() as i64);remember(p,l.size(),l.align());inspect_heap(p,l.size(),l.align())} p}
    unsafe fn dealloc(&self,p:*mut u8,l:Layout) {forget(p);add(-(l.size() as i64)); unsafe{System.dealloc(p,l)}}
    unsafe fn realloc(&self,p:*mut u8,l:Layout,n:usize)->*mut u8 {let q=unsafe{System.realloc(p,l,n)}; if !q.is_null(){forget(p);add(n as i64-l.size() as i64);remember(q,n,l.align());inspect_heap(q,n,l.align())} q}
}
#[global_allocator] static ALLOC:Counting=Counting;
struct Packet(Option<PacketInfo>);
impl PacketSource for Packet {
    fn acquire(&mut self)->AudioResult<Option<PacketInfo>>{Ok(self.0.take())}
    fn bytes(&self,_:usize)->AudioResult<&[u8]>{Err(AudioError::EpochClosed)}
    fn release(&mut self,n:u32)->AudioResult<()>{if n==960 {Ok(())}else{Err(AudioError::EpochClosed)}}
}
#[test]
fn core_heap_request_peak_and_release() {
    let format=InputFormat::new(48000,1,SampleKind::Float32,0,4).expect("budget-format");
    #[cfg(windows)] { HEAP.store(unsafe{GetProcessHeap()} as usize,Ordering::Relaxed); TRACK.store(true,Ordering::Relaxed); }
    let baseline=LIVE.load(Ordering::SeqCst); PEAK.store(baseline,Ordering::SeqCst);
    let (control,ingress,mut processor)=begin_capture(StartRequest{epoch:[7;16],user_started:true,source_ready:true},format).expect("budget-start");
    let _writer=Writer::new([7;16]); let _credit=Credit::new([7;16]);
    let controls=Controls::<Control>::default();
    let (tx,rx)=std::sync::mpsc::sync_channel::<AcquiredBatch>(10);
    for index in 0..10u64 {
        let qpc=10_000_000+index*200_000;
        let mut p=Packet(Some(PacketInfo{frames:960,position:index*960,qpc_100ns:qpc,flags:SILENT}));
        let batch=ingress.read(&mut p).expect("budget-read").expect("budget-batch");
        if tx.try_send(batch).is_err(){panic!("budget-channel")}
    }
    for index in 0..10u64 {
        let batch=rx.try_recv().expect("budget-channel-receive");
        let mut clock=|| Ok(10_000_000+index*200_000+2_000_000);
        processor.process(batch,&mut clock).expect("budget-process");
        while let Some(frame)=control.next_frame(&mut clock).expect("budget-frame") {drop(frame)}
    }
    let peak=PEAK.load(Ordering::SeqCst)-baseline;
    let live=LIVE.load(Ordering::SeqCst)-baseline;
    #[cfg(windows)] let walked=walk_own_allocations();
    control.invalidate(AudioError::EpochClosed); drop(processor); drop(ingress); drop(control); drop(tx); drop(rx); drop(controls);
    let after=LIVE.load(Ordering::SeqCst)-baseline;
    #[cfg(windows)] {TRACK.store(false,Ordering::Relaxed);println!("w6-rust-heap-usable checked={} unknown={} unknown_requested={} unknown_align={} cumulative_padding={}",HEAP_CHECKS.load(Ordering::Relaxed),HEAP_UNKNOWN.load(Ordering::Relaxed),HEAP_UNKNOWN_BYTES.load(Ordering::Relaxed),HEAP_UNKNOWN_ALIGN.load(Ordering::Relaxed),HEAP_PADDING.load(Ordering::Relaxed));}
    #[cfg(windows)] println!("w6-rust-heap-walk tracked={} matched={} data={} overhead={} aligned_data={} aligned_overhead={} error={} overflow={}",walked.0,walked.1,walked.2,walked.3,walked.4,walked.5,walked.6,RECORD_OVERFLOW.load(Ordering::Relaxed));
    println!("w6-rust-heap peak_requested={} live_requested={} after_requested={} writer_stack={} credit_stack={} control_stack={} ingress_stack={} processor_stack={} controller_stack={} batch_descriptor={} normalized_descriptor={}",peak,live,after,std::mem::size_of::<Writer>(),std::mem::size_of::<Credit>(),std::mem::size_of::<CaptureControl>(),std::mem::size_of::<CaptureIngress>(),std::mem::size_of::<CaptureProcessor>(),std::mem::size_of::<Controller>(),std::mem::size_of::<AcquiredBatch>(),std::mem::size_of::<NormalizedFrame>());
    assert!(peak < 819_264,"budget-rust-requested-cap");
    #[cfg(windows)] {
        assert_eq!(walked.6,0,"budget-heap-walk-error");
        assert_eq!(RECORD_OVERFLOW.load(Ordering::Relaxed),0,"budget-heap-record-capacity");
        assert_eq!(walked.0,walked.1,"budget-heap-matched");
    }
    assert_eq!(after,0,"budget-rust-release");
}
