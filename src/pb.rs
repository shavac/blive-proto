//! Protobuf schemas generated from `event.proto` and schema-driven raw packet enrichment.

use crate::models::{FanMedal, GuardLevel};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use prost::Message as _;
use serde_json::{Map, Value};

#[cfg(feature = "codegen")]
pub mod schema {
    include!(concat!(env!("OUT_DIR"), "/bili.event.rs"));
}

#[cfg(not(feature = "codegen"))]
#[path = "pb_generated.rs"]
pub mod schema;

pub use schema::*;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PbExtractedUser {
    pub uid: Option<u64>,
    pub uname: Option<String>,
    pub face: Option<String>,
    pub medal: Option<FanMedal>,
    /// Direct guard level from `uinfo.guard.level` (current-room when present).
    pub room_guard_level: Option<GuardLevel>,
}

pub fn normalize_bili_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("https://{}", rest)
    } else {
        trimmed.to_string()
    }
}

pub fn decode_interact_word(bytes: &[u8]) -> Option<EventInteractWord> {
    EventInteractWord::decode(bytes).ok()
}

/// Keep valid siblings if an individual length-delimited gift item is malformed.
/// A corrupt envelope or truncated item boundary still invalidates the batch.
pub fn decode_send_gift(bytes: &[u8]) -> Option<EventSendGift> {
    match EventSendGift::decode(bytes) {
        Ok(gift) => Some(gift),
        Err(_err) => {
            #[cfg(feature = "commands")]
            log::warn!("SEND_GIFT_V2 decode failed, retrying individual items: {_err}");
            recover_gift_items(bytes)
        }
    }
}

fn recover_gift_items(mut bytes: &[u8]) -> Option<EventSendGift> {
    use prost::encoding::{WireType, decode_key};
    let mut gift = EventSendGift::default();
    while !bytes.is_empty() {
        let (tag, wire) = decode_key(&mut bytes).ok()?;
        if tag == 10 && wire == WireType::LengthDelimited {
            let len = prost::decode_length_delimiter(&mut bytes).ok()?;
            let (item, rest) = bytes.split_at_checked(len)?;
            bytes = rest;
            if let Ok(item) = EventGiftItem::decode(item) {
                gift.gift_items.push(item);
            }
        } else {
            gift.merge_field(tag, wire, &mut bytes, Default::default())
                .ok()?;
        }
    }
    (!gift.gift_items.is_empty()).then_some(gift)
}

pub fn decode_online_rank(bytes: &[u8]) -> Option<EventOnlineRank> {
    EventOnlineRank::decode(bytes).ok()
}

pub fn decode_dm(bytes: &[u8]) -> Option<EventDm> {
    EventDm::decode(bytes).ok()
}

pub fn extract_event_user_info(info: &EventUserInfo) -> PbExtractedUser {
    let (uname, face) = info
        .base
        .as_ref()
        .map(|b| {
            let name = (!b.name.trim().is_empty()).then(|| b.name.trim().to_string());
            let face = (!b.face.trim().is_empty()).then(|| normalize_bili_url(&b.face));
            (name, face)
        })
        .unwrap_or((None, None));

    let medal = info.medal.as_ref().and_then(|m| {
        let name = m.name.trim();
        if name.is_empty() {
            return None;
        }
        Some(FanMedal {
            name: name.to_string(),
            level: m.level,
            room_id: None,
            anchor_uid: (m.ruid > 0).then_some(m.ruid),
            guard_level: GuardLevel::from_u64(u64::from(m.guard_level)),
        })
    });

    let room_guard_level = info
        .guard
        .as_ref()
        .and_then(|g| GuardLevel::from_u64(u64::from(g.level)));

    PbExtractedUser {
        uid: (info.uid > 0).then_some(info.uid),
        uname,
        face,
        medal,
        room_guard_level,
    }
}

fn decode_proto_field_to_json(base_cmd: Option<&str>, key: &str, bytes: &[u8]) -> Option<Value> {
    if bytes.is_empty() {
        return None;
    }
    if key == "dm_v2" || base_cmd == Some("DANMU_MSG") {
        return serde_json::to_value(decode_dm(bytes)?).ok();
    }
    match base_cmd? {
        "INTERACT_WORD_V2" | "INTERACT_WORD" => {
            serde_json::to_value(decode_interact_word(bytes)?).ok()
        }
        "SEND_GIFT_V2" | "SEND_GIFT" => serde_json::to_value(decode_send_gift(bytes)?).ok(),
        "ONLINE_RANK_V2" | "ONLINE_RANK_V3" => {
            serde_json::to_value(decode_online_rank(bytes)?).ok()
        }
        _ => None,
    }
}

fn enrich_raw_value_with_cmd(val: &Value, parent_cmd: Option<&str>) -> Value {
    match val {
        Value::Object(obj) => {
            let own_cmd = obj
                .get("cmd")
                .and_then(|c| c.as_str())
                .map(|c| c.split(':').next().unwrap_or(c).trim())
                .filter(|c| !c.is_empty());
            let active_cmd = own_cmd.or(parent_cmd);

            let mut out = Map::with_capacity(obj.len() + 2);
            for (k, v) in obj {
                let enriched_v = enrich_raw_value_with_cmd(v, active_cmd);
                if (k == "pb" || k == "dm_v2")
                    && let Some(b64) = enriched_v.as_str().map(str::trim).filter(|s| !s.is_empty())
                    && let Ok(bytes) = BASE64_STANDARD.decode(b64)
                    && let Some(decoded) = decode_proto_field_to_json(active_cmd, k, &bytes)
                {
                    let decoded_key = format!("{}_decoded", k);
                    out.insert(decoded_key, decoded);
                }
                out.insert(k.clone(), enriched_v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| enrich_raw_value_with_cmd(item, parent_cmd))
                .collect(),
        ),
        _ => val.clone(),
    }
}

/// Recursively decode Base64 `"pb"` and `"dm_v2"` fields into sibling `"pb_decoded"` / `"dm_v2_decoded"`
/// JSON nodes using `event.proto` schemas for raw packet inspection.
pub fn enrich_raw_json_with_pb_decoded(val: &Value) -> Value {
    enrich_raw_value_with_cmd(val, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gift_batch_recovers_siblings_but_rejects_truncated_envelopes() {
        // Tag 10 repeated three times. The middle gift has a truncated name.
        let mut data = vec![
            0x08, 42, 0x52, 3, 0x12, 1, b'A', 0x52, 2, 0x12, 9, 0x52, 3, 0x12, 1, b'B', 0x12, 1,
            b'U',
        ];
        assert!(EventSendGift::decode(data.as_slice()).is_err());
        let gift = decode_send_gift(&data).unwrap();
        assert_eq!(gift.uid, 42);
        assert_eq!(gift.uname, "U");
        assert_eq!(gift.gift_items.len(), 2);
        assert_eq!(gift.gift_items[0].gift_name, "A");
        assert_eq!(gift.gift_items[1].gift_name, "B");
        data.extend([0x52, 4, 0x08]);
        assert!(decode_send_gift(&data).is_none());
        assert!(decode_send_gift(&[0x52, 2, 0x12, 9]).is_none());
    }
}
