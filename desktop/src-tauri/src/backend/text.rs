//! Bounded validated text mailbox, independent of the credit/Stop reply queue.
use super::{SidecarError as Error, SidecarResult as Result};
use crate::audio::Epoch;
use serde::Deserialize;
use std::collections::VecDeque;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    protocol_version: u8,
    epoch: String,
    sequence: u64,
    kind: String,
    data: serde_json::Value,
}

pub struct Message {
    pub kind: String,
    pub wire: Vec<u8>,
    lane: usize,
    draft: Option<String>,
}

fn closed(value: &serde_json::Value, keys: &[&str]) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.len() == keys.len() && keys.iter().all(|key| map.contains_key(*key)))
}

fn optional_number(value: &serde_json::Value) -> bool {
    value.is_null() || value.as_f64().is_some_and(|v| v.is_finite() && v >= 0.0)
}

fn short_string(value: &serde_json::Value, max: usize) -> bool {
    value
        .as_str()
        .is_some_and(|v| !v.is_empty() && v.len() <= max)
}

fn optional_string(value: &serde_json::Value, max: usize) -> bool {
    value.is_null() || value.as_str().is_some_and(|v| v.len() <= max)
}

pub fn receive(line: &[u8], epoch: Epoch, sequence: u64) -> Result<Option<Message>> {
    // Discriminator parsing stays bounded by the already enforced stdout cap.
    let value: serde_json::Value = serde_json::from_slice(line).map_err(|_| Error::Protocol)?;
    let kind = value
        .get("kind")
        .and_then(|v| v.as_str())
        .ok_or(Error::Protocol)?;
    if !matches!(kind, "caption_event" | "snapshot_page" | "text_chunk") {
        return Ok(None);
    }
    if line.len() > 12289 || line.last() != Some(&b'\n') {
        return Err(Error::Protocol);
    }
    let wire: Wire = serde_json::from_slice(line).map_err(|_| Error::Protocol)?;
    if wire.protocol_version != 2
        || wire.sequence != sequence
        || wire.epoch.as_bytes() != super::protocol::epoch_hex(epoch)
    {
        return Err(Error::Protocol);
    }
    let mut lane = 0;
    let mut draft = None;
    match wire.kind.as_str() {
        "caption_event" => {
            let data = &wire.data;
            if !closed(
                data,
                &[
                    "schema_version",
                    "topic",
                    "type",
                    "session_id",
                    "sent_at_ms",
                    "payload",
                ],
            ) || data["schema_version"] != 1
                || data["session_id"] != wire.epoch
                || data["sent_at_ms"].as_u64().is_none()
            {
                return Err(Error::Protocol);
            }
            let payload = &data["payload"];
            let fields: &[&str] = match (data["topic"].as_str(), data["type"].as_str()) {
                (Some("caption"), Some("caption.upsert")) => &[
                    "segment_id",
                    "revision",
                    "status",
                    "text",
                    "audio_start_ms",
                    "audio_end_ms",
                    "confidence",
                    "provider_event_id",
                    "received_at_ms",
                ],
                (Some("translation"), Some("translation.upsert")) => {
                    lane = 1;
                    &[
                        "segment_id",
                        "revision",
                        "status",
                        "text",
                        "source_language",
                        "target_language",
                        "audio_start_ms",
                        "audio_end_ms",
                        "source_segment_ids",
                        "provider_event_id",
                        "received_at_ms",
                    ]
                }
                (Some("session"), Some("session.status")) => &["status"],
                (Some("session"), Some("session.progress")) => &["audio_time_ms"],
                (Some("session"), Some("session.metrics")) => &[
                    "final_result_count",
                    "first_partial_latency_ms",
                    "average_final_latency_ms",
                    "provider_error_count",
                    "sent_audio_chunk_count",
                    "sent_audio_bytes",
                ],
                (Some("session"), Some("session.error")) => &["error_code", "message"],
                (Some("translation"), Some("translation.status")) => {
                    lane = 1;
                    &[
                        "status",
                        "source_language",
                        "target_language",
                        "error_code",
                        "message",
                    ]
                }
                _ => return Err(Error::Protocol),
            };
            if !closed(payload, fields) {
                return Err(Error::Protocol);
            }
            if data["type"]
                .as_str()
                .is_some_and(|s| s.ends_with(".upsert"))
            {
                if payload["text"].as_str().is_none()
                    || payload["segment_id"]
                        .as_str()
                        .is_none_or(|s| s.is_empty() || s.len() > 128)
                    || payload["revision"].as_u64().is_none_or(|n| n == 0)
                    || !matches!(payload["status"].as_str(), Some("draft" | "final"))
                    || !short_string(&payload["provider_event_id"], 128)
                    || payload["received_at_ms"].as_u64().is_none()
                    || ["audio_start_ms", "audio_end_ms"]
                        .iter()
                        .any(|key| !payload[key].is_null() && payload[key].as_u64().is_none())
                {
                    return Err(Error::Protocol);
                }
                if lane == 1
                    && (payload["source_segment_ids"]
                        .as_array()
                        .is_none_or(|a| a.len() > 64 || a.iter().any(|v| v.as_str().is_none()))
                        || payload["source_language"].as_str().is_none()
                        || payload["target_language"].as_str().is_none())
                {
                    return Err(Error::Protocol);
                }
                if lane == 0 && !optional_number(&payload["confidence"]) {
                    return Err(Error::Protocol);
                }
                if payload["status"] == "draft" {
                    draft = payload["segment_id"].as_str().map(str::to_owned);
                }
            } else {
                let valid = match data["type"].as_str() {
                    Some("session.status") => matches!(
                        payload["status"].as_str(),
                        Some(
                            "created"
                                | "starting"
                                | "running"
                                | "finalizing"
                                | "completed"
                                | "failed"
                                | "cancelled"
                        )
                    ),
                    Some("session.progress") => payload["audio_time_ms"].as_u64().is_some(),
                    Some("session.metrics") => {
                        [
                            "final_result_count",
                            "provider_error_count",
                            "sent_audio_chunk_count",
                            "sent_audio_bytes",
                        ]
                        .iter()
                        .all(|key| payload[key].as_u64().is_some())
                            && optional_number(&payload["first_partial_latency_ms"])
                            && optional_number(&payload["average_final_latency_ms"])
                    }
                    Some("session.error") => {
                        short_string(&payload["error_code"], 128)
                            && short_string(&payload["message"], 1000)
                    }
                    Some("translation.status") => {
                        matches!(
                            payload["status"].as_str(),
                            Some("starting" | "running" | "completed" | "failed")
                        ) && short_string(&payload["source_language"], 32)
                            && short_string(&payload["target_language"], 32)
                            && optional_string(&payload["error_code"], 128)
                            && optional_string(&payload["message"], 1000)
                    }
                    _ => false,
                };
                if !valid {
                    return Err(Error::Protocol);
                }
            }
        }
        "snapshot_page" => {
            if !closed(&wire.data, &["generation", "items", "cursor", "done"])
                || wire.data["generation"].as_u64().is_none()
                || wire.data["items"].as_array().is_none_or(|a| a.len() > 64)
                || wire.data["cursor"].as_str().is_none_or(|s| s.len() > 256)
                || !wire.data["done"].is_boolean()
            {
                return Err(Error::Protocol);
            }
            for item in wire.data["items"].as_array().unwrap() {
                let extra = if item.get("text").is_some() {
                    "text"
                } else {
                    "reference"
                };
                if !closed(
                    item,
                    &[
                        "lane",
                        "segment_id",
                        "target",
                        "revision",
                        "start_ms",
                        "end_ms",
                        "utf8_bytes",
                        extra,
                    ],
                ) || !matches!(item["lane"].as_u64(), Some(0 | 1))
                    || item[extra].as_str().is_none()
                    || item["segment_id"].as_str().is_none()
                    || item["target"].as_str().is_none()
                    || ["revision", "utf8_bytes"]
                        .iter()
                        .any(|key| item[key].as_u64().is_none())
                    || ["start_ms", "end_ms"].iter().any(|key| !item[key].is_null() && item[key].as_u64().is_none())
                {
                    return Err(Error::Protocol);
                }
            }
        }
        "text_chunk" => {
            if !closed(
                &wire.data,
                &[
                    "generation",
                    "reference",
                    "offset",
                    "text",
                    "next_offset",
                    "done",
                ],
            ) || wire.data["text"].as_str().is_none()
                || !wire.data["done"].is_boolean()
                || wire.data["generation"].as_u64().is_none()
                || wire.data["offset"].as_u64().is_none()
                || wire.data["next_offset"].as_u64().is_none()
                || wire.data["reference"]
                    .as_str()
                    .is_none_or(|s| s.len() > 256)
            {
                return Err(Error::Protocol);
            }
        }
        _ => return Err(Error::Protocol),
    }
    Ok(Some(Message {
        kind: wire.kind,
        wire: line.to_vec(),
        lane,
        draft,
    }))
}

#[derive(Default)]
pub struct Mailbox {
    queues: [VecDeque<Message>; 2],
    bytes: [usize; 2],
    pub snapshot_required: bool,
}

impl Mailbox {
    pub fn put(&mut self, message: Message) {
        let lane = message.lane;
        let queue = &mut self.queues[lane];
        if let Some(id) = message.draft.as_ref() {
            if let Some(index) = queue.iter().position(|old| old.draft.as_ref() == Some(id)) {
                self.bytes[lane] -= queue.remove(index).unwrap().wire.len();
            }
        }
        if queue.len() >= 64 || self.bytes[lane] + message.wire.len() > 512 * 1024 {
            if message.draft.is_none() {
                self.snapshot_required = true;
            }
            return;
        }
        self.bytes[lane] += message.wire.len();
        queue.push_back(message);
    }
    pub fn pop(&mut self) -> Option<Message> {
        for lane in 0..2 {
            if let Some(message) = self.queues[lane].pop_front() {
                self.bytes[lane] -= message.wire.len();
                return Some(message);
            }
        }
        None
    }
}
