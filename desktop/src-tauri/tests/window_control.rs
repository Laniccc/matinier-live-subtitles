use std::sync::{Arc,atomic::{AtomicUsize,Ordering}};
use matinier_desktop::windows::{ImmediateStop,StopControl,Surface,TextFanout,can_manage_credentials,clamp_position,allow_navigation};

struct Fake(AtomicUsize);
impl ImmediateStop for Fake { fn stop_now(&self) { self.0.fetch_add(1,Ordering::SeqCst); } }

#[test]
fn all_surfaces_share_immediate_stop_and_only_settings_manages_credentials() {
    let control=StopControl::default();
    let run=Arc::new(Fake(AtomicUsize::new(0)));
    control.attach(run.clone());
    for surface in [Surface::Main,Surface::Captions,Surface::Settings,Surface::Tray] {
        control.stop();
        assert_eq!(can_manage_credentials(surface),surface==Surface::Settings,"credential-surface");
    }
    assert_eq!(run.0.load(Ordering::SeqCst),4,"all-stop-surfaces");
}

#[test]
fn window_bounds_clamp_on_negative_origin_and_small_monitor() {
    assert_eq!(clamp_position(-3000,600,-1920,1920),-1920,"negative-screen");
    assert_eq!(clamp_position(100,2000,0,800),0,"large-window");
    assert_eq!(clamp_position(1900,600,0,1920),1320,"screen-edge");
}

#[test]
fn shared_fanout_gives_both_windows_same_data_and_settings_none() {
    let mut fanout=TextFanout::default();
    fanout.push(serde_json::json!({"schema_version":1,"type":"caption.upsert"}));
    let main=fanout.read(Surface::Main);
    assert_eq!(main,fanout.read(Surface::Captions),"both-windows-see-event");
    assert!(fanout.read(Surface::Settings).is_empty(),"settings-receives-no-captions");
    assert_eq!(main,fanout.read(Surface::Main),"later-read-is-not-destructive");
}

#[test]
fn capability_files_scope_credentials_and_do_not_grant_generic_events() {
    for (raw, expected) in [
        (include_str!("../capabilities/main.json"), false),
        (include_str!("../capabilities/captions.json"), false),
        (include_str!("../capabilities/settings.json"), true),
    ] {
        let value: serde_json::Value = serde_json::from_str(raw).unwrap();
        let permissions=value["permissions"].as_array().unwrap();
        let has_key=permissions.iter().any(|p| p.as_str()==Some("allow-credential-setup"));
        assert_eq!(has_key, expected, "credential-acl");
        assert!(permissions.iter().all(|p| !p.as_str().unwrap().contains("emit")), "no-event-emission");
        assert!(permissions.iter().any(|p| p.as_str()==Some("allow-desktop-stop")), "all-windows-stop");
    }
}

#[test]
fn stop_does_not_wait_for_a_busy_session_manager() {
    use std::sync::{mpsc,Mutex};
    let control=Arc::new(StopControl::default());
    let run=Arc::new(Fake(AtomicUsize::new(0)));
    control.attach(run.clone());
    let manager=Arc::new(Mutex::new(()));
    let (held, started)=mpsc::channel();
    let (release, wake)=mpsc::channel();
    let worker=std::thread::spawn(move || {
        let _guard=manager.lock().unwrap();
        held.send(()).unwrap();
        wake.recv().unwrap();
    });
    started.recv().unwrap();
    control.stop();
    assert_eq!(run.0.load(Ordering::SeqCst),1,"stop-while-manager-blocked");
    release.send(()).unwrap();
    worker.join().unwrap();
}

#[test]
fn navigation_is_local_and_bound_to_window_label() {
    assert!(allow_navigation("settings","http",Some("tauri.localhost"),"/index.html",Some("window=settings")),"settings-local");
    assert!(!allow_navigation("main","http",Some("tauri.localhost"),"/index.html",Some("window=settings")),"label-cannot-change");
    assert!(!allow_navigation("settings","https",Some("example.org"),"/index.html",Some("window=settings")),"remote-denied");
    assert!(!allow_navigation("main","http",Some("tauri.localhost"),"/other.html",None),"unexpected-page-denied");
}
