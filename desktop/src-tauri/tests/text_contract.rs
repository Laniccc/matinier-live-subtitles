use matinier_desktop::backend::text::{self, Mailbox};

fn line(sequence: u64) -> Vec<u8> {
    let mut result = serde_json::to_vec(&serde_json::json!({"protocol_version":2,"epoch":"01010101010101010101010101010101","sequence":sequence,
        "kind":"caption_event","data":{"schema_version":1,"topic":"caption","type":"caption.upsert","session_id":"01010101010101010101010101010101","sent_at_ms":0,
        "payload":{"segment_id":"one","revision":1,"status":"final","text":"text","audio_start_ms":0,"audio_end_ms":1,"confidence":null,"provider_event_id":"event","received_at_ms":0}}})).unwrap();
    result.push(b'\n');
    result
}

#[test]
fn rejects_invalid_status_types_and_accepts_json_size_boundary() {
    let mut value: serde_json::Value = serde_json::from_slice(&line(0)).unwrap();
    value["data"]["topic"] = "session".into();
    value["data"]["type"] = "session.status".into();
    value["data"]["payload"] = serde_json::json!({"status": 42});
    let mut wire = serde_json::to_vec(&value).unwrap();
    wire.push(b'\n');
    assert!(
        text::receive(&wire, [1; 16], 0).is_err(),
        "status-invalid-type"
    );
    value["data"]["topic"] = "caption".into();
    value["data"]["type"] = "caption.upsert".into();
    value["data"]["payload"] = serde_json::json!({"segment_id":"one","revision":1,"status":"final","text":"","audio_start_ms":0,"audio_end_ms":1,"confidence":null,"provider_event_id":"event","received_at_ms":0});
    let base = serde_json::to_vec(&value).unwrap().len();
    value["data"]["payload"]["text"] = "x".repeat(12288 - base).into();
    let mut wire = serde_json::to_vec(&value).unwrap();
    wire.push(b'\n');
    assert_eq!(wire.len(), 12289, "wire-boundary-size");
    assert!(
        text::receive(&wire, [1; 16], 0).is_ok(),
        "wire-boundary-accepted"
    );
    wire.insert(wire.len() - 2, b'x');
    assert!(
        text::receive(&wire, [1; 16], 0).is_err(),
        "wire-over-boundary"
    );
}

#[test]
fn snapshot_accepts_absent_time_and_rejects_non_numeric_time() {
    let mut value = serde_json::json!({"protocol_version":2,"epoch":"01010101010101010101010101010101","sequence":0,"kind":"snapshot_page",
        "data":{"generation":1,"cursor":"","done":true,"items":[{"lane":0,"segment_id":"segment","target":"","revision":1,
        "start_ms":null,"end_ms":null,"utf8_bytes":1,"text":"x"}]}});
    let mut wire=serde_json::to_vec(&value).unwrap(); wire.push(b'\n');
    assert!(text::receive(&wire,[1;16],0).is_ok(),"snapshot-null-time");
    value["data"]["items"][0]["start_ms"] = "bad".into();
    let mut invalid=serde_json::to_vec(&value).unwrap(); invalid.push(b'\n');
    assert!(text::receive(&invalid,[1;16],0).is_err(),"snapshot-invalid-time");
}

#[test]
fn rejects_secret_or_audio_fields_at_webview_boundary() {
    use matinier_desktop::windows::{Surface, TextFanout};
    let mut fanout = TextFanout::default();
    let mut value: serde_json::Value = serde_json::from_slice(&line(0)).unwrap();
    for field in ["audio", "key", "raw_response"] {
        value["data"]["payload"][field] = serde_json::json!("sentinel");
        let mut wire=serde_json::to_vec(&value).unwrap(); wire.push(b'\n');
        if let Ok(Some(message)) = text::receive(&wire,[1;16],0) {
            let parsed: serde_json::Value = serde_json::from_slice(&message.wire).unwrap();
            fanout.push(parsed["data"].clone());
        }
        assert!(fanout.read(Surface::Main).is_empty(), "unexpected-sensitive-field-rejected");
        assert!(fanout.read(Surface::Captions).is_empty(), "unexpected-sensitive-field-caption");
        assert!(fanout.read(Surface::Settings).is_empty(), "unexpected-sensitive-field-settings");
        value["data"]["payload"].as_object_mut().unwrap().remove(field);
    }
}

#[test]
fn bounded_text_queue_preserves_control_admission_and_requests_snapshot_on_final_overflow() {
    let mut mailbox = Mailbox::default();
    for index in 0..65 {
        mailbox.put(
            text::receive(&line(index), [1; 16], index)
                .unwrap()
                .unwrap(),
        );
    }
    assert!(mailbox.snapshot_required, "text-final-recovery");
    let mut count = 0;
    while mailbox.pop().is_some() {
        count += 1;
    }
    assert_eq!(count, 64, "text-queue-bound");
    assert!(
        text::receive(&line(0), [2; 16], 0).is_err(),
        "text-old-epoch"
    );
    assert!(
        text::receive(&line(1), [1; 16], 0).is_err(),
        "text-old-sequence"
    );
}
