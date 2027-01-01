//! Stateless Bilibili live command, room metadata, SuperChat, gift config, and cookie parsers,
//! plus stateful [`EventNormalizer`].

use crate::error::BiliError;
use crate::models::{
    BiliEvent, BlindGiftInfo, CoinType, ComboEndEvent, DanmuEvent, DanmuInfo, DanmuServer,
    EventEnvelope, FanMedal, GiftConfigItem, GiftEvent, GiftMedia, GuardEvent, GuardLevel,
    InteractType, QrCodeInfo, RoomContext, RoomInfoSnapshot, RoomMetaUpdate, RoomQuickItem,
    SuperChatEvent, UserBrief, now_unix_ms,
};
use crate::pb::{
    EventDm, PbExtractedUser, decode_dm, decode_interact_word, decode_send_gift,
    extract_event_user_info, normalize_bili_url,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
#[cfg(feature = "normalizer")]
use clru::CLruCache;
use serde_json::Value;
use std::collections::BTreeMap;
#[cfg(feature = "normalizer")]
use std::num::NonZeroUsize;

/// Extract numeric Bilibili room ID from raw digits, live URLs (`https://live.bilibili.com/...`),
/// or display strings like `21452505 (主播A)`.
pub fn parse_room_input(input: &str) -> Option<u64> {
    let trimmed = input.trim();
    let digits_start = if let Some(idx) = trimmed.find("live.bilibili.com/") {
        let after = &trimmed[idx + "live.bilibili.com/".len()..];
        after.strip_prefix("h5/").unwrap_or(after)
    } else {
        trimmed
    };
    let digits: String = digits_start
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok().filter(|&id| id > 0)
}

/// Convert civil date (proleptic Gregorian) to days since 1970-01-01 (Howard Hinnant algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    if day > max_day {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe as i64 - 719468)
}

/// Parse Bilibili `live_time` (`"YYYY-MM-DD HH:MM:SS"` in Asia/Shanghai UTC+8) into Unix seconds
/// ONLY when `live_status == 1` and `live_time` is not `"0000-00-00 00:00:00"`.
pub fn parse_bili_live_time_to_unix_secs(live_status: u8, live_time: &str) -> Option<u64> {
    if live_status != 1 {
        return None;
    }
    let trimmed = live_time.trim();
    if trimmed.is_empty() || trimmed == "0000-00-00 00:00:00" {
        return None;
    }
    let (date_part, time_part) = trimmed.split_once(' ')?;
    let mut d_it = date_part.split('-');
    let year: i64 = d_it.next()?.parse().ok()?;
    let month: u32 = d_it.next()?.parse().ok()?;
    let day: u32 = d_it.next()?.parse().ok()?;
    if d_it.next().is_some() {
        return None;
    }
    let mut t_it = time_part.split(':');
    let hour: u32 = t_it.next()?.parse().ok()?;
    let minute: u32 = t_it.next()?.parse().ok()?;
    let second: u32 = t_it.next()?.parse().ok()?;
    if t_it.next().is_some() || hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    let utc_secs =
        days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)
            - 8 * 3600;
    u64::try_from(utc_secs).ok().filter(|&t| t > 0)
}

pub fn extract_cookie_value(cookie_str: &str, key: &str) -> Option<String> {
    cookie_str.split(';').map(str::trim).find_map(|part| {
        let (k, v) = part.split_once('=')?;
        if k.trim() == key {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
        None
    })
}

pub fn append_cookie_kv(cookie_str: &str, key: &str, val: &str) -> String {
    let trimmed_val = val.trim();
    if trimmed_val.is_empty() || extract_cookie_value(cookie_str, key).is_some() {
        return cookie_str.to_string();
    }
    let trimmed_cookie = cookie_str.trim().trim_end_matches(';').trim();
    if trimmed_cookie.is_empty() {
        format!("{}={}", key, trimmed_val)
    } else {
        format!("{}; {}={}", trimmed_cookie, key, trimmed_val)
    }
}

pub fn value_as_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().filter(|&n| n >= 0).map(|n| n as u64))
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}

pub fn non_empty_str(v: &Value) -> Option<String> {
    v.as_str()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn value_as_non_empty_string(v: &Value) -> Option<String> {
    non_empty_str(v).or_else(|| {
        v.as_u64()
            .filter(|&n| n > 0)
            .or_else(|| v.as_i64().filter(|&n| n > 0).map(|n| n as u64))
            .map(|n| n.to_string())
    })
}

fn medal_matches_room(medal: &FanMedal, ctx: &RoomContext<'_>) -> Option<bool> {
    if ctx.room_id > 0
        && let Some(mr) = medal.room_id
    {
        return Some(mr == ctx.room_id);
    }
    if ctx.anchor_uid > 0
        && let Some(ruid) = medal.anchor_uid
    {
        return Some(ruid == ctx.anchor_uid);
    }
    None
}

/// Resolve current-room guard level without leaking another room's worn-medal guard.
fn resolve_room_guard(
    direct_room_guard: Option<GuardLevel>,
    uinfo_room_guard: Option<GuardLevel>,
    medal: Option<&FanMedal>,
    ctx: &RoomContext<'_>,
) -> Option<GuardLevel> {
    if direct_room_guard.is_some() {
        return direct_room_guard;
    }
    if let Some(m) = medal {
        match medal_matches_room(m, ctx) {
            Some(false) => return None,
            Some(true) => return uinfo_room_guard.or(m.guard_level),
            None => {}
        }
    }
    uinfo_room_guard
}

/// Zero-copy JSON medal extraction (avoids cloning `serde_json::Value`).
fn extract_medal_from_obj(obj: &Value) -> Option<FanMedal> {
    let map = obj.as_object()?;
    let name = map
        .get("medal_name")
        .or_else(|| map.get("name"))
        .and_then(non_empty_str)?;
    let level = map
        .get("medal_level")
        .or_else(|| map.get("level"))
        .and_then(value_as_u64)
        .and_then(|l| u32::try_from(l).ok())
        .unwrap_or(0);
    let room_id = map
        .get("anchor_roomid")
        .or_else(|| map.get("room_id"))
        .or_else(|| map.get("medal_room_id"))
        .and_then(value_as_u64)
        .filter(|&id| id > 0);
    let anchor_uid = map
        .get("target_id")
        .or_else(|| map.get("ruid"))
        .and_then(value_as_u64)
        .filter(|&id| id > 0);
    let guard_level = map
        .get("guard_level")
        .and_then(value_as_u64)
        .and_then(GuardLevel::from_u64);
    Some(FanMedal {
        name,
        level,
        room_id,
        anchor_uid,
        guard_level,
    })
}

/// Zero-copy JSON `uinfo` / `sender_uinfo` extraction.
fn extract_uinfo_fields(uinfo: &Value) -> PbExtractedUser {
    let Some(map) = uinfo.as_object() else {
        return PbExtractedUser::default();
    };
    let base = map.get("base").and_then(Value::as_object);
    let uid = map.get("uid").and_then(value_as_u64).filter(|&u| u > 0);
    let uname = base
        .and_then(|b| b.get("name").or_else(|| b.get("uname")))
        .or_else(|| map.get("uname"))
        .or_else(|| map.get("name"))
        .and_then(non_empty_str);
    let face = base
        .and_then(|b| b.get("face"))
        .or_else(|| map.get("face"))
        .and_then(non_empty_str)
        .map(|u| normalize_bili_url(&u));
    let medal = map
        .get("medal")
        .or_else(|| map.get("fans_medal"))
        .or_else(|| map.get("medal_info"))
        .and_then(extract_medal_from_obj);
    let room_guard_level = map
        .get("guard")
        .and_then(|g| g.get("level"))
        .and_then(value_as_u64)
        .and_then(GuardLevel::from_u64);

    PbExtractedUser {
        uid,
        uname,
        face,
        medal,
        room_guard_level,
    }
}

fn merge_extracted_user(
    user: &mut UserBrief,
    extracted: PbExtractedUser,
    direct_room_guard: Option<GuardLevel>,
    ctx: &RoomContext<'_>,
) {
    if user.uid == 0
        && let Some(u) = extracted.uid
    {
        user.uid = u;
    }
    if user.uname.is_empty()
        && let Some(name) = extracted.uname
    {
        user.uname = name;
    }
    if user.face.is_none() {
        user.face = extracted.face;
    }
    if user.medal.is_none() {
        user.medal = extracted.medal;
    } else if let (Some(existing), Some(extra)) = (user.medal.as_mut(), extracted.medal) {
        if existing.room_id.is_none() {
            existing.room_id = extra.room_id;
        }
        if existing.anchor_uid.is_none() {
            existing.anchor_uid = extra.anchor_uid;
        }
        if existing.guard_level.is_none() {
            existing.guard_level = extra.guard_level;
        }
    }
    user.guard_level = resolve_room_guard(
        direct_room_guard.or(user.guard_level),
        extracted.room_guard_level,
        user.medal.as_ref(),
        ctx,
    );
}

fn extract_user_from_data(data: &Value, ctx: &RoomContext<'_>) -> UserBrief {
    let mut user = UserBrief {
        uid: data.get("uid").and_then(value_as_u64).unwrap_or(0),
        uname: data
            .get("uname")
            .or_else(|| data.get("username"))
            .and_then(non_empty_str)
            .unwrap_or_default(),
        face: data
            .get("face")
            .and_then(non_empty_str)
            .map(|u| normalize_bili_url(&u)),
        medal: data
            .get("medal_info")
            .or_else(|| data.get("fans_medal"))
            .and_then(extract_medal_from_obj),
        guard_level: None,
    };
    let direct_guard = data
        .get("guard_level")
        .and_then(value_as_u64)
        .and_then(GuardLevel::from_u64);
    if let Some(uinfo) = data.get("sender_uinfo").or_else(|| data.get("uinfo")) {
        merge_extracted_user(&mut user, extract_uinfo_fields(uinfo), direct_guard, ctx);
    } else {
        user.guard_level = resolve_room_guard(direct_guard, None, user.medal.as_ref(), ctx);
    }
    user
}

fn extract_danmu_emoticon(info: &[Value]) -> Option<String> {
    let raw = info.first()?.get(13)?;
    if let Some(url) = raw.get("url").and_then(non_empty_str) {
        return Some(normalize_bili_url(&url));
    }
    if let Some(s) = raw
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "{}")
        && let Ok(parsed) = serde_json::from_str::<Value>(s)
        && let Some(url) = parsed.get("url").and_then(non_empty_str)
    {
        return Some(normalize_bili_url(&url));
    }
    None
}

fn collect_emots_from_obj(obj: &Value, map: &mut BTreeMap<String, String>) {
    if let Some(entries) = obj.as_object() {
        for (k, v) in entries {
            let url_opt = v
                .get("url")
                .and_then(non_empty_str)
                .or_else(|| non_empty_str(v));
            if let Some(url) = url_opt {
                map.insert(k.clone(), normalize_bili_url(&url));
            }
        }
    }
}

fn extract_danmu_emots(info: &[Value], extra_val: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    if let Some(emots) = extra_val.and_then(|e| e.get("emots")) {
        collect_emots_from_obj(emots, &mut map);
    }
    if map.is_empty()
        && let Some(emots) = info
            .first()
            .and_then(|v| v.get(15))
            .and_then(|m| m.get("emots"))
    {
        collect_emots_from_obj(emots, &mut map);
    }
    map
}

/// Extract the sender's username from a `DANMU_MSG` `info` array using a 3-tier fallback:
/// 1. `info[0][15].user.base.name` (new nested struct with full unmasked nickname)
/// 2. `info[0][15].extra` JSON string (`user.base.name`, `uname`, `sender_name`, or `user` fields)
/// 3. `info[2][1]` (legacy field, which may be risk-control masked as "首字**")
pub fn extract_danmu_uname(info: &[Value]) -> Option<String> {
    let extra_val = info
        .first()
        .and_then(|v| v.get(15))
        .and_then(|m| m.get("extra"))
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    extract_danmu_uname_with_extra(info, extra_val.as_ref())
}

fn extract_danmu_uname_with_extra(info: &[Value], extra_val: Option<&Value>) -> Option<String> {
    if let Some(meta) = info.first().and_then(|v| v.get(15))
        && let Some(name) = meta
            .get("user")
            .and_then(|u| u.get("base"))
            .and_then(|b| b.get("name"))
            .and_then(non_empty_str)
    {
        return Some(name);
    }
    if let Some(extra) = extra_val
        && let Some(name) = extra
            .get("user")
            .and_then(|u| u.get("base"))
            .and_then(|b| b.get("name"))
            .and_then(non_empty_str)
            .or_else(|| extra.get("uname").and_then(non_empty_str))
            .or_else(|| extra.get("sender_name").and_then(non_empty_str))
            .or_else(|| {
                extra
                    .get("user")
                    .and_then(|u| extract_uinfo_fields(u).uname)
            })
    {
        return Some(name);
    }
    info.get(2)
        .and_then(Value::as_array)
        .and_then(|user_arr| user_arr.get(1))
        .and_then(non_empty_str)
}

fn extract_danmu_face_with_extra(info: &[Value], extra_val: Option<&Value>) -> Option<String> {
    if let Some(face) = info
        .first()
        .and_then(|v| v.get(15))
        .and_then(|m| m.get("user"))
        .and_then(|u| extract_uinfo_fields(u).face)
    {
        return Some(face);
    }
    if let Some(extra) = extra_val {
        if let Some(face) = extra.get("user").and_then(|u| extract_uinfo_fields(u).face) {
            return Some(face);
        }
        if let Some(face) = extra.get("face").and_then(non_empty_str) {
            return Some(normalize_bili_url(&face));
        }
    }
    None
}

fn normalize_bili_ts_ms(ts: u64, fallback_ms: u64) -> u64 {
    if ts >= 1_000_000_000_000_000_000 {
        ts / 1_000_000
    } else if ts >= 1_000_000_000_000_000 {
        ts / 1_000
    } else if ts >= 1_000_000_000_000 {
        ts
    } else if ts >= 1_000_000_000 {
        ts.saturating_mul(1000)
    } else {
        fallback_ms
    }
}

fn apply_dm_pb(
    dm_ev: &mut DanmuEvent,
    timestamp_ms: &mut u64,
    dm: &EventDm,
    has_explicit_guard: bool,
    ctx: &RoomContext<'_>,
) {
    if dm_ev.content.is_empty() && !dm.content.is_empty() {
        dm_ev.content = dm.content.clone();
    }
    if dm.ctime > 0 {
        let ts_ms = normalize_bili_ts_ms(dm.ctime as u64, 0);
        if ts_ms > 1_000_000_000_000 {
            *timestamp_ms = ts_ms;
        }
    }
    if dm_ev.color.is_none() && dm.color > 0 {
        dm_ev.color = Some(dm.color);
    }
    if dm_ev.fontsize.is_none() && dm.fontsize > 0 {
        dm_ev.fontsize = u32::try_from(dm.fontsize).ok();
    }
    if let Some(reply) = dm.reply.as_ref()
        && reply.show_reply
    {
        if dm_ev.reply_mid.is_none() && reply.reply_mid > 0 {
            dm_ev.reply_mid = Some(reply.reply_mid);
        }
        if dm_ev.reply_uname.is_none() && !reply.reply_uname.trim().is_empty() {
            dm_ev.reply_uname = Some(reply.reply_uname.trim().to_string());
        }
    }
    if let Some(user) = dm.user.as_ref() {
        if dm_ev.user.uid == 0 && user.uid > 0 {
            dm_ev.user.uid = user.uid;
        }
        if dm_ev.user.uname.is_empty() && !user.name.trim().is_empty() {
            dm_ev.user.uname = user.name.trim().to_string();
        }
        if dm_ev.user.face.is_none() && !user.face.trim().is_empty() {
            dm_ev.user.face = Some(normalize_bili_url(&user.face));
        }
        if dm_ev.user.medal.is_none()
            && let Some(medal) = user.medal.as_ref()
            && !medal.name.trim().is_empty()
        {
            dm_ev.user.medal = Some(FanMedal {
                name: medal.name.trim().to_string(),
                level: medal.level.max(0) as u32,
                room_id: None,
                anchor_uid: None,
                guard_level: None,
            });
        }
        if !has_explicit_guard
            && dm_ev.user.guard_level.is_none()
            && let Some(g) = user.guard.as_ref()
        {
            dm_ev.user.guard_level = resolve_room_guard(
                None,
                GuardLevel::from_u64(u64::from(g.level)),
                dm_ev.user.medal.as_ref(),
                ctx,
            );
        }
    }
    if dm_ev.emots.is_empty() && !dm.emoticons.is_empty() {
        for (k, v) in &dm.emoticons {
            let url = v.url.trim();
            if !url.is_empty() {
                dm_ev.emots.insert(k.clone(), normalize_bili_url(url));
            }
        }
    }
    if dm_ev.dm_type == 0
        && let Ok(t) = u8::try_from(dm.dm_type)
    {
        dm_ev.dm_type = if dm_ev.emoticon.is_some() { 1 } else { t };
    }
}

fn parse_blind_gift_json(obj: &Value) -> Option<BlindGiftInfo> {
    let map = obj.as_object()?;
    let original_gift_name = map.get("original_gift_name").and_then(non_empty_str)?;
    Some(BlindGiftInfo {
        config_id: map
            .get("blind_gift_config_id")
            .and_then(value_as_u64)
            .unwrap_or(0),
        original_gift_id: map
            .get("original_gift_id")
            .and_then(value_as_u64)
            .unwrap_or(0),
        original_gift_name,
        original_gift_price: map
            .get("original_gift_price")
            .and_then(value_as_u64)
            .unwrap_or(0),
    })
}

fn parse_gift_media_json(obj: &Value) -> Option<GiftMedia> {
    let map = obj.as_object()?;
    let media = GiftMedia {
        img_basic: map
            .get("img_basic")
            .and_then(non_empty_str)
            .map(|u| normalize_bili_url(&u)),
        webp: map
            .get("webp")
            .and_then(non_empty_str)
            .map(|u| normalize_bili_url(&u)),
        gif: map
            .get("gif")
            .and_then(non_empty_str)
            .map(|u| normalize_bili_url(&u)),
        effect_id: map.get("effect_id").and_then(value_as_u64),
    };
    if media.img_basic.is_some()
        || media.webp.is_some()
        || media.gif.is_some()
        || media.effect_id.is_some()
    {
        Some(media)
    } else {
        None
    }
}

fn parse_gift_json(data: &Value, ctx: &RoomContext<'_>) -> Option<GiftEvent> {
    let user = extract_user_from_data(data, ctx);
    let gift_info = data.get("gift_info");
    let gift_name = data
        .get("giftName")
        .or_else(|| data.get("gift_name"))
        .or_else(|| gift_info.and_then(|g| g.get("gift_name").or_else(|| g.get("giftName"))))
        .and_then(non_empty_str)?;

    let gift_id = data
        .get("giftId")
        .or_else(|| data.get("gift_id"))
        .or_else(|| gift_info.and_then(|g| g.get("gift_id")))
        .and_then(value_as_u64)
        .and_then(|id| u32::try_from(id).ok());

    let num_u64 = data
        .get("num")
        .or_else(|| data.get("gift_num"))
        .or_else(|| data.get("combo_num"))
        .or_else(|| gift_info.and_then(|g| g.get("num")))
        .and_then(value_as_u64)
        .unwrap_or(1)
        .max(1);
    let num = u32::try_from(num_u64).unwrap_or(u32::MAX);

    let batch_combo_id = data
        .get("batch_combo_id")
        .or_else(|| gift_info.and_then(|g| g.get("batch_combo_id")))
        .and_then(non_empty_str);
    let combo_stay_time = data
        .get("combo_stay_time")
        .or_else(|| gift_info.and_then(|g| g.get("combo_stay_time")))
        .and_then(value_as_u64)
        .unwrap_or(0);

    let coin_type_str = data
        .get("coin_type")
        .or_else(|| gift_info.and_then(|g| g.get("coin_type")))
        .and_then(Value::as_str)
        .unwrap_or("");
    let coin_type = CoinType::from_str_lossy(coin_type_str);

    let unit_price = data
        .get("price")
        .or_else(|| gift_info.and_then(|g| g.get("price")))
        .and_then(value_as_u64)
        .unwrap_or(0);
    let raw_total = data
        .get("total_coin")
        .and_then(value_as_u64)
        .filter(|&v| v > 0)
        .or_else(|| {
            let computed = unit_price.saturating_mul(num_u64);
            (computed > 0).then_some(computed)
        })
        .or_else(|| {
            data.get("combo_total_coin")
                .and_then(value_as_u64)
                .filter(|&v| v > 0)
        })
        .unwrap_or(0);
    let total_coin = if coin_type == CoinType::Silver {
        0
    } else {
        raw_total
    };

    let tid = data.get("tid").and_then(non_empty_str);
    let blind_gift = data.get("blind_gift").and_then(parse_blind_gift_json);
    let media = gift_info.and_then(parse_gift_media_json);

    Some(GiftEvent {
        user,
        gift_id,
        gift_name,
        num,
        coin_type,
        unit_price,
        total_coin,
        batch_combo_id,
        combo_stay_time,
        tid,
        blind_gift,
        media,
    })
}

fn parse_combo_end_json(data: &Value, ctx: &RoomContext<'_>) -> Option<ComboEndEvent> {
    let batch_combo_id = data
        .get("batch_combo_id")
        .or_else(|| data.get("combo_id"))
        .and_then(non_empty_str)?;
    let user = extract_user_from_data(data, ctx);
    let gift_id = data
        .get("gift_id")
        .or_else(|| data.get("giftId"))
        .and_then(value_as_u64)
        .and_then(|id| u32::try_from(id).ok());
    let gift_name = data
        .get("gift_name")
        .or_else(|| data.get("giftName"))
        .and_then(non_empty_str);
    let combo_num = data
        .get("combo_num")
        .or_else(|| data.get("batch_combo_num"))
        .and_then(value_as_u64)
        .and_then(|n| u32::try_from(n).ok());
    let combo_total_coin = data
        .get("combo_total_coin")
        .and_then(value_as_u64)
        .unwrap_or(0);

    Some(ComboEndEvent {
        user,
        batch_combo_id,
        gift_id,
        gift_name,
        combo_num,
        combo_total_coin,
    })
}

fn parse_user_toast_json(data: &Value, ctx: &RoomContext<'_>) -> Option<GuardEvent> {
    let inner_owned: Option<Value> =
        if data.get("guard_info").is_none() && data.get("guard_level").is_none() {
            data.get("data").and_then(|v| {
                if v.is_object() {
                    Some(v.clone())
                } else {
                    v.as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                }
            })
        } else {
            None
        };
    let d = inner_owned.as_ref().unwrap_or(data);

    let guard_info = d.get("guard_info");
    let pay_info = d.get("pay_info");
    let option = d.get("option");

    let level_raw = guard_info
        .and_then(|g| g.get("guard_level"))
        .or_else(|| d.get("guard_level"))
        .or_else(|| pay_info.and_then(|p| p.get("guard_level")))
        .and_then(value_as_u64)?;
    let guard_level = GuardLevel::from_u64(level_raw)?;

    let mut user = UserBrief {
        uid: guard_info
            .and_then(|g| g.get("uid"))
            .or_else(|| d.get("uid"))
            .or_else(|| data.get("uid"))
            .and_then(value_as_u64)
            .unwrap_or(0),
        uname: guard_info
            .and_then(|g| g.get("username").or_else(|| g.get("uname")))
            .or_else(|| d.get("username").or_else(|| d.get("uname")))
            .or_else(|| data.get("username").or_else(|| data.get("uname")))
            .and_then(non_empty_str)
            .unwrap_or_default(),
        face: d
            .get("face")
            .or_else(|| data.get("face"))
            .and_then(non_empty_str)
            .map(|u| normalize_bili_url(&u)),
        medal: d
            .get("medal_info")
            .or_else(|| data.get("medal_info"))
            .and_then(extract_medal_from_obj),
        guard_level: Some(guard_level),
    };
    if let Some(uinfo) = d
        .get("sender_uinfo")
        .or_else(|| d.get("uinfo"))
        .or_else(|| data.get("sender_uinfo"))
        .or_else(|| data.get("uinfo"))
    {
        merge_extracted_user(
            &mut user,
            extract_uinfo_fields(uinfo),
            Some(guard_level),
            ctx,
        );
    }

    let num_u64 = pay_info
        .and_then(|p| p.get("num"))
        .or_else(|| d.get("num"))
        .or_else(|| guard_info.and_then(|g| g.get("num")))
        .and_then(value_as_u64)
        .unwrap_or(1)
        .max(1);
    let num = u32::try_from(num_u64).unwrap_or(u32::MAX);

    let start_time = guard_info
        .and_then(|g| g.get("start_time"))
        .or_else(|| pay_info.and_then(|p| p.get("start_time")))
        .or_else(|| d.get("start_time"))
        .or_else(|| option.and_then(|o| o.get("start_time")))
        .or_else(|| data.get("start_time"))
        .and_then(value_as_u64)
        .filter(|&t| t > 0);
    let price_gold = pay_info
        .and_then(|p| p.get("price"))
        .or_else(|| d.get("price"))
        .or_else(|| guard_info.and_then(|g| g.get("price")))
        .and_then(value_as_u64)
        .unwrap_or(0);
    let payflow_id = pay_info
        .and_then(|p| p.get("payflow_id"))
        .or_else(|| d.get("payflow_id"))
        .or_else(|| guard_info.and_then(|g| g.get("payflow_id")))
        .or_else(|| option.and_then(|o| o.get("payflow_id")))
        .or_else(|| data.get("payflow_id"))
        .and_then(value_as_non_empty_string);

    let toast_msg = d
        .get("toast_msg")
        .or_else(|| option.and_then(|o| o.get("toast_msg")))
        .or_else(|| guard_info.and_then(|g| g.get("toast_msg")))
        .or_else(|| pay_info.and_then(|p| p.get("toast_msg")))
        .or_else(|| data.get("toast_msg"))
        .and_then(non_empty_str);
    let role_name = guard_info
        .and_then(|g| g.get("role_name").or_else(|| g.get("gift_name")))
        .or_else(|| d.get("role_name").or_else(|| d.get("gift_name")))
        .or_else(|| data.get("role_name").or_else(|| data.get("gift_name")))
        .and_then(non_empty_str)
        .unwrap_or_else(|| guard_level.display_name().to_string());

    Some(GuardEvent {
        user,
        guard_level,
        num,
        price_gold,
        payflow_id,
        start_time,
        toast_msg,
        role_name,
    })
}

fn parse_send_gift_v2_events(
    raw_cmd: &str,
    payload: &Value,
    ctx: &RoomContext<'_>,
) -> Vec<EventEnvelope> {
    let Some(data) = payload.get("data") else {
        return Vec::new();
    };
    let now = now_unix_ms();

    let Some(pb_b64) = data
        .get("pb")
        .or_else(|| data.get("data").and_then(|d| d.get("pb")))
        .and_then(Value::as_str)
    else {
        return Vec::new();
    };
    let Ok(bytes) = BASE64_STANDARD.decode(pb_b64.trim()) else {
        log::warn!("SEND_GIFT_V2 contains invalid base64");
        return Vec::new();
    };
    let Some(decoded) = decode_send_gift(bytes.as_slice()) else {
        return Vec::new();
    };

    let mut base_user = UserBrief {
        uid: decoded.uid,
        uname: decoded.uname.trim().to_string(),
        face: (!decoded.face.trim().is_empty()).then(|| normalize_bili_url(&decoded.face)),
        medal: decoded.medal_info.as_ref().and_then(|m| {
            let name = m.name.trim();
            (!name.is_empty()).then(|| FanMedal {
                name: name.to_string(),
                level: m.level,
                room_id: None,
                anchor_uid: (m.ruid > 0).then_some(m.ruid),
                guard_level: GuardLevel::from_u64(u64::from(m.guard_level)),
            })
        }),
        guard_level: None,
    };

    let direct_guard = GuardLevel::from_u64(decoded.guard_level);
    if let Some(uinfo) = decoded.sender_uinfo.as_ref() {
        merge_extracted_user(
            &mut base_user,
            extract_event_user_info(uinfo),
            direct_guard,
            ctx,
        );
    } else {
        base_user.guard_level =
            resolve_room_guard(direct_guard, None, base_user.medal.as_ref(), ctx);
    }

    let blind_gift = decoded.blind_gift.as_ref().and_then(|b| {
        let name = b.original_gift_name.trim();
        (!name.is_empty()).then(|| BlindGiftInfo {
            config_id: b.blind_gift_config_id,
            original_gift_id: b.original_gift_id,
            original_gift_name: name.to_string(),
            original_gift_price: b.original_gift_price,
        })
    });

    let outer_combo_id = data.get("batch_combo_id").and_then(non_empty_str);
    let outer_stay = data
        .get("combo_stay_time")
        .and_then(value_as_u64)
        .unwrap_or(0);

    let mut out = Vec::with_capacity(decoded.gift_items.len());
    for item in decoded.gift_items {
        let gift_name = item.gift_name.trim();
        if gift_name.is_empty() {
            continue;
        }
        let num_u64 = u64::from(item.num).max(1);
        let num = u32::try_from(num_u64).unwrap_or(u32::MAX);
        let coin_type = CoinType::from_str_lossy(&item.coin_type);
        let total_coin = if coin_type == CoinType::Silver {
            0
        } else if item.total_coin > 0 {
            item.total_coin
        } else {
            let computed = item.price.saturating_mul(num_u64);
            if computed > 0 {
                computed
            } else {
                item.combo_total_coin
            }
        };
        let item_combo_id = item.batch_combo_id.trim();
        let batch_combo_id = if !item_combo_id.is_empty() {
            Some(item_combo_id.to_string())
        } else {
            outer_combo_id.clone()
        };
        let combo_stay_time = if item.combo_stay_time > 0 {
            item.combo_stay_time
        } else {
            outer_stay
        };
        let media = item.gift_info.as_ref().and_then(|gi| {
            let m = GiftMedia {
                img_basic: (!gi.img_basic.trim().is_empty())
                    .then(|| normalize_bili_url(&gi.img_basic)),
                webp: (!gi.webp.trim().is_empty()).then(|| normalize_bili_url(&gi.webp)),
                gif: (!gi.gif.trim().is_empty()).then(|| normalize_bili_url(&gi.gif)),
                effect_id: gi.effect_id,
            };
            (m.img_basic.is_some() || m.webp.is_some() || m.gif.is_some() || m.effect_id.is_some())
                .then_some(m)
        });

        out.push(EventEnvelope {
            seq: 0,
            timestamp_ms: normalize_bili_ts_ms(item.timestamp, now),
            room_id: ctx.room_id,
            room_uname: ctx.room_uname.to_string(),
            raw_cmd: raw_cmd.to_string(),
            event: BiliEvent::Gift(GiftEvent {
                user: base_user.clone(),
                gift_id: (item.gift_id > 0).then_some(item.gift_id),
                gift_name: gift_name.to_string(),
                num,
                coin_type,
                unit_price: item.price,
                total_coin,
                batch_combo_id,
                combo_stay_time,
                tid: (!item.tid.trim().is_empty()).then(|| item.tid.trim().to_string()),
                blind_gift: blind_gift.clone(),
                media,
            }),
        });
    }
    out
}

fn extract_entry_effect_copy(raw: &str) -> (Option<String>, String) {
    let mut uname = None;
    if let Some(start) = raw.find("<%") {
        let after = &raw[start + 2..];
        if let Some(end) = after.find("%>") {
            let extracted = after[..end].trim();
            if !extracted.is_empty() {
                uname = Some(extracted.to_string());
            }
        }
    }
    let clean = raw.replace("<%", "").replace("%>", "").trim().to_string();
    (uname, clean)
}

fn extract_live_start_time(payload: &Value, now_ms: u64) -> u64 {
    payload
        .get("live_time")
        .or_else(|| payload.get("data").and_then(|d| d.get("live_time")))
        .and_then(|v| {
            value_as_u64(v).or_else(|| {
                v.as_str()
                    .and_then(|s| parse_bili_live_time_to_unix_secs(1, s))
            })
        })
        .filter(|&t| t > 0)
        .unwrap_or(now_ms / 1000)
}

fn is_preparing_round(payload: &Value) -> bool {
    payload
        .get("round")
        .or_else(|| payload.get("data").and_then(|d| d.get("round")))
        .and_then(value_as_u64)
        == Some(1)
}

fn extract_superchat_user(item: &Value, ctx: &RoomContext<'_>) -> UserBrief {
    let mut user = UserBrief {
        uid: item.get("uid").and_then(value_as_u64).unwrap_or(0),
        uname: item
            .get("user_info")
            .and_then(|u| u.get("uname"))
            .and_then(non_empty_str)
            .unwrap_or_default(),
        face: item
            .get("user_info")
            .and_then(|u| u.get("face"))
            .and_then(non_empty_str)
            .map(|f| normalize_bili_url(&f)),
        medal: item.get("medal_info").and_then(extract_medal_from_obj),
        guard_level: None,
    };
    let direct_guard = item
        .get("user_info")
        .and_then(|u| u.get("guard_level"))
        .and_then(value_as_u64)
        .and_then(GuardLevel::from_u64);
    if let Some(uinfo) = item.get("uinfo").or_else(|| item.get("sender_uinfo")) {
        merge_extracted_user(&mut user, extract_uinfo_fields(uinfo), direct_guard, ctx);
    } else {
        user.guard_level = resolve_room_guard(direct_guard, None, user.medal.as_ref(), ctx);
    }
    user
}

/// Convert a Bilibili command packet into zero or more strongly-typed [`EventEnvelope`]s.
pub fn parse_bili_cmd_events(
    cmd: &str,
    payload: &Value,
    ctx: &RoomContext<'_>,
) -> Vec<EventEnvelope> {
    let raw_cmd = payload.get("cmd").and_then(Value::as_str).unwrap_or(cmd);
    let base_cmd = raw_cmd.split(':').next().unwrap_or(raw_cmd);
    if base_cmd == "SEND_GIFT_V2" {
        return parse_send_gift_v2_events(raw_cmd, payload, ctx);
    }
    parse_single_bili_cmd_json(cmd, payload, ctx)
        .into_iter()
        .collect()
}

fn parse_single_bili_cmd_json(
    cmd: &str,
    payload: &Value,
    ctx: &RoomContext<'_>,
) -> Option<EventEnvelope> {
    let raw_cmd = payload
        .get("cmd")
        .and_then(Value::as_str)
        .unwrap_or(cmd)
        .trim()
        .to_string();
    if raw_cmd.is_empty() {
        return None;
    }
    let base_cmd = raw_cmd.split(':').next().unwrap_or(&raw_cmd);
    let now = now_unix_ms();
    let mut timestamp_ms = now;

    let event = match base_cmd {
        "LIVE" => BiliEvent::Live {
            start_time: extract_live_start_time(payload, now),
        },
        "PREPARING" => BiliEvent::Preparing {
            is_round: is_preparing_round(payload),
        },
        "ROOM_CHANGE" => {
            let data = payload.get("data").unwrap_or(payload);
            BiliEvent::RoomChange {
                title: data
                    .get("title")
                    .or_else(|| payload.get("title"))
                    .and_then(non_empty_str),
                area_name: data
                    .get("area_name")
                    .or_else(|| payload.get("area_name"))
                    .and_then(non_empty_str),
                parent_area_name: data
                    .get("parent_area_name")
                    .or_else(|| payload.get("parent_area_name"))
                    .and_then(non_empty_str),
            }
        }
        "ROOM_SILENT_ON" | "ROOM_SILENT_OFF" => {
            let data = payload.get("data").unwrap_or(payload);
            let silent_type = data.get("type").and_then(non_empty_str);
            let level = data.get("level").and_then(value_as_u64).unwrap_or(0);
            let second = data.get("second").and_then(value_as_u64).unwrap_or(0);
            let enabled = base_cmd != "ROOM_SILENT_OFF" && silent_type.as_deref() != Some("off");
            BiliEvent::RoomSilent {
                enabled,
                silent_type,
                level,
                second,
            }
        }
        "ROOM_BLOCK_MSG" => {
            let data = payload.get("data").unwrap_or(payload);
            BiliEvent::RoomBlock {
                uid: data
                    .get("uid")
                    .or_else(|| payload.get("uid"))
                    .and_then(value_as_u64)
                    .unwrap_or(0),
                uname: data
                    .get("uname")
                    .or_else(|| payload.get("uname"))
                    .and_then(non_empty_str)
                    .unwrap_or_default(),
            }
        }
        "WARNING" => BiliEvent::Warning {
            message: payload
                .get("msg")
                .or_else(|| payload.get("data").and_then(|d| d.get("msg")))
                .and_then(non_empty_str)
                .unwrap_or_else(|| "超管警告".to_string()),
        },
        "CUT_OFF" => BiliEvent::CutOff {
            message: payload
                .get("msg")
                .or_else(|| payload.get("data").and_then(|d| d.get("msg")))
                .and_then(non_empty_str)
                .unwrap_or_else(|| "超管切断直播".to_string()),
        },
        "DANMU_MSG" => {
            let info_opt = payload.get("info").and_then(Value::as_array);
            let dm_pb = payload
                .get("dm_v2")
                .or_else(|| payload.get("data").and_then(|d| d.get("dm_v2")))
                .and_then(Value::as_str)
                .and_then(|b64| BASE64_STANDARD.decode(b64.trim()).ok())
                .and_then(|bytes| decode_dm(bytes.as_slice()));
            if info_opt.is_none() && dm_pb.is_none() {
                return None;
            }
            let mut dm_ev = DanmuEvent::default();
            let mut has_explicit_guard = false;

            if let Some(info) = info_opt {
                if let Some(ts) = info.first().and_then(|v| v.get(4)).and_then(value_as_u64)
                    && ts > 1_000_000_000_000
                {
                    timestamp_ms = ts;
                }
                dm_ev.fontsize = info
                    .first()
                    .and_then(|v| v.get(2))
                    .and_then(value_as_u64)
                    .and_then(|v| u32::try_from(v).ok())
                    .filter(|&v| v > 0);
                dm_ev.color = info
                    .first()
                    .and_then(|v| v.get(3))
                    .and_then(value_as_u64)
                    .and_then(|v| u32::try_from(v).ok());
                dm_ev.content = info
                    .get(1)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();

                if let Some(user_arr) = info.get(2).and_then(Value::as_array) {
                    dm_ev.user.uid = user_arr.first().and_then(value_as_u64).unwrap_or(0);
                    dm_ev.is_admin = user_arr.get(2).and_then(value_as_u64) == Some(1);
                }

                let meta = info.first().and_then(|v| v.get(15));
                let extra_val = meta
                    .and_then(|m| m.get("extra"))
                    .and_then(Value::as_str)
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());

                if dm_ev.user.uid == 0
                    && let Some(uid) = meta
                        .and_then(|m| m.get("user"))
                        .and_then(|u| u.get("uid"))
                        .and_then(value_as_u64)
                        .filter(|&u| u > 0)
                {
                    dm_ev.user.uid = uid;
                }
                dm_ev.user.uname =
                    extract_danmu_uname_with_extra(info, extra_val.as_ref()).unwrap_or_default();
                dm_ev.user.face = extract_danmu_face_with_extra(info, extra_val.as_ref());

                if let Some(medal_arr) = info.get(3).and_then(Value::as_array)
                    && medal_arr.len() >= 2
                    && let Some(name) = medal_arr.get(1).and_then(non_empty_str)
                {
                    dm_ev.user.medal = Some(FanMedal {
                        name,
                        level: medal_arr
                            .first()
                            .and_then(value_as_u64)
                            .and_then(|l| u32::try_from(l).ok())
                            .unwrap_or(0),
                        room_id: medal_arr.get(3).and_then(value_as_u64).filter(|&id| id > 0),
                        anchor_uid: medal_arr
                            .get(12)
                            .and_then(value_as_u64)
                            .filter(|&id| id > 0),
                        guard_level: medal_arr
                            .get(10)
                            .and_then(value_as_u64)
                            .and_then(GuardLevel::from_u64),
                    });
                }

                // Authoritative current-room guard level in DANMU_MSG (`info[7]`).
                if let Some(raw_guard) = info.get(7).and_then(value_as_u64) {
                    has_explicit_guard = true;
                    dm_ev.user.guard_level = GuardLevel::from_u64(raw_guard);
                } else {
                    let uinfo_guard = meta
                        .and_then(|m| m.get("user"))
                        .and_then(|u| extract_uinfo_fields(u).room_guard_level)
                        .or_else(|| {
                            extra_val
                                .as_ref()
                                .and_then(|e| e.get("user"))
                                .and_then(|u| extract_uinfo_fields(u).room_guard_level)
                        });
                    dm_ev.user.guard_level =
                        resolve_room_guard(None, uinfo_guard, dm_ev.user.medal.as_ref(), ctx);
                }

                if let Some(extra) = extra_val.as_ref() {
                    dm_ev.reply_mid = extra
                        .get("reply_mid")
                        .and_then(value_as_u64)
                        .filter(|&id| id > 0);
                    dm_ev.reply_uname = extra.get("reply_uname").and_then(non_empty_str);
                }

                dm_ev.emoticon = extract_danmu_emoticon(info);
                dm_ev.emots = extract_danmu_emots(info, extra_val.as_ref());
                let raw_dm_type = info
                    .first()
                    .and_then(|v| v.get(12))
                    .and_then(value_as_u64)
                    .and_then(|n| u8::try_from(n).ok())
                    .unwrap_or(0);
                dm_ev.dm_type = if dm_ev.emoticon.is_some() {
                    1
                } else {
                    raw_dm_type
                };
            }

            if let Some(dm) = dm_pb.as_ref() {
                apply_dm_pb(&mut dm_ev, &mut timestamp_ms, dm, has_explicit_guard, ctx);
            }

            BiliEvent::Danmu(dm_ev)
        }
        "SUPER_CHAT_MESSAGE" => {
            let data = payload.get("data")?;
            let user = extract_superchat_user(data, ctx);
            let price_cny = data.get("price").and_then(value_as_u64).unwrap_or(0);
            BiliEvent::SuperChat(SuperChatEvent {
                id: data.get("id").and_then(value_as_u64).filter(|&id| id > 0),
                user,
                message: data
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                price_cny,
                price_gold: price_cny.saturating_mul(1000),
                start_time: data
                    .get("start_time")
                    .and_then(value_as_u64)
                    .filter(|&t| t > 0),
                end_time: data
                    .get("end_time")
                    .and_then(value_as_u64)
                    .filter(|&t| t > 0),
            })
        }
        "SUPER_CHAT_MESSAGE_DELETE" => {
            let data = payload.get("data")?;
            let ids: Vec<u64> = data
                .get("ids")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(value_as_u64).collect())
                .unwrap_or_default();
            if ids.is_empty() {
                return None;
            }
            BiliEvent::SuperChatDelete { ids }
        }
        "SEND_GIFT" => {
            let data = payload.get("data")?;
            BiliEvent::Gift(parse_gift_json(data, ctx)?)
        }
        "COMBO_SEND" | "GIFT_COMBO" => {
            let data = payload.get("data")?;
            BiliEvent::ComboEnd(parse_combo_end_json(data, ctx)?)
        }
        "GUARD_BUY" => {
            // Single-source guard dedup: ignore redundant GUARD_BUY; rely on USER_TOAST_MSG(/V2)
            return None;
        }
        "USER_TOAST_MSG" | "USER_TOAST_MSG_V2" => {
            let data = payload.get("data")?;
            BiliEvent::Guard(parse_user_toast_json(data, ctx)?)
        }
        "INTERACT_WORD" => {
            let data = payload.get("data")?;
            let msg_type = data.get("msg_type").and_then(value_as_u64).unwrap_or(1);
            let interact_type = InteractType::from_u64(msg_type)?;
            let trigger_ms = data
                .get("trigger_time")
                .and_then(value_as_u64)
                .map(|t| normalize_bili_ts_ms(t, 0))
                .unwrap_or(0);
            timestamp_ms = if trigger_ms > 0 {
                trigger_ms
            } else if let Some(ts) = data.get("timestamp").and_then(value_as_u64) {
                normalize_bili_ts_ms(ts, now)
            } else {
                now
            };
            let user = extract_user_from_data(data, ctx);
            BiliEvent::Interact {
                user,
                interact_type,
            }
        }
        "INTERACT_WORD_V2" => {
            let data = payload.get("data")?;
            let pb_b64 = data.get("pb")?.as_str()?;
            let bytes = BASE64_STANDARD.decode(pb_b64).ok()?;
            let decoded = decode_interact_word(bytes.as_slice())?;
            let interact_type = InteractType::from_u64(u64::from(decoded.msg_type))?;

            let trigger_ms = if decoded.trigger_time > 0 {
                normalize_bili_ts_ms(decoded.trigger_time, 0)
            } else {
                0
            };
            timestamp_ms = if trigger_ms > 0 {
                trigger_ms
            } else if decoded.timestamp > 0 {
                normalize_bili_ts_ms(u64::from(decoded.timestamp), now)
            } else {
                now
            };

            let mut user = UserBrief {
                uid: decoded.uid,
                uname: decoded.username.trim().to_string(),
                face: None,
                medal: decoded.medal.as_ref().and_then(|m| {
                    let name = m.name.trim();
                    (!name.is_empty()).then(|| FanMedal {
                        name: name.to_string(),
                        level: m.level,
                        room_id: (m.room_id > 0).then_some(u64::from(m.room_id)),
                        anchor_uid: (m.ruid > 0).then_some(m.ruid),
                        guard_level: GuardLevel::from_u64(u64::from(m.guard_level)),
                    })
                }),
                guard_level: None,
            };
            let direct_guard = GuardLevel::from_u64(u64::from(decoded.guard_type))
                .or_else(|| GuardLevel::from_u64(u64::from(decoded.privilege_type)));
            if let Some(uinfo) = decoded.uinfo.as_ref() {
                merge_extracted_user(&mut user, extract_event_user_info(uinfo), direct_guard, ctx);
            } else {
                user.guard_level = resolve_room_guard(direct_guard, None, user.medal.as_ref(), ctx);
            }

            BiliEvent::Interact {
                user,
                interact_type,
            }
        }
        "ENTRY_EFFECT" => {
            let data = payload.get("data")?;
            let direct_guard = data
                .get("privilege_type")
                .and_then(value_as_u64)
                .and_then(GuardLevel::from_u64);
            let mut user = UserBrief {
                uid: data.get("uid").and_then(value_as_u64).unwrap_or(0),
                uname: String::new(),
                face: data
                    .get("face")
                    .and_then(non_empty_str)
                    .map(|u| normalize_bili_url(&u)),
                medal: None,
                guard_level: direct_guard,
            };
            if let Some(uinfo) = data.get("uinfo") {
                merge_extracted_user(&mut user, extract_uinfo_fields(uinfo), direct_guard, ctx);
            }
            let copy = data
                .get("copy_writing")
                .and_then(Value::as_str)
                .unwrap_or("");
            let (parsed_uname, clean_copy) = extract_entry_effect_copy(copy);
            if user.uname.is_empty()
                && let Some(name) = parsed_uname
            {
                user.uname = name;
            }
            let copy_writing = if clean_copy.is_empty() {
                format!("欢迎 {} 进入直播间", user.uname)
            } else {
                clean_copy
            };
            BiliEvent::GuardEnter { user, copy_writing }
        }
        "LIKE_INFO_V3_CLICK" => {
            let data = payload.get("data")?;
            let user = extract_user_from_data(data, ctx);
            let like_text = data
                .get("like_text")
                .and_then(non_empty_str)
                .unwrap_or_else(|| "为主播点赞了".to_string());
            BiliEvent::LikeClick { user, like_text }
        }
        "LIKE_INFO_V3_UPDATE" => {
            let click_count = payload
                .get("data")
                .and_then(|d| d.get("click_count"))
                .and_then(value_as_u64)?;
            BiliEvent::LikeUpdate { click_count }
        }
        "ONLINE_RANK_COUNT" => {
            let data = payload.get("data")?;
            BiliEvent::OnlineRankCount {
                count: data.get("count").and_then(value_as_u64).unwrap_or(0),
                online_count: data.get("online_count").and_then(value_as_u64).unwrap_or(0),
            }
        }
        _ => return None,
    };

    Some(EventEnvelope {
        seq: 0,
        timestamp_ms,
        room_id: ctx.room_id,
        room_uname: ctx.room_uname.to_string(),
        raw_cmd,
        event,
    })
}

/// Parse `xlive/web-room/v1/index/getDanmuInfo` JSON into [`DanmuInfo`].
pub fn parse_danmu_info_json(json: &Value) -> Result<DanmuInfo, BiliError> {
    let code = json["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        return Err(BiliError::Api {
            endpoint: "getDanmuInfo",
            code,
            message: json["message"].as_str().unwrap_or("unknown").to_string(),
        });
    }
    let data = &json["data"];
    let token = data["token"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| BiliError::Json {
            context: "getDanmuInfo",
            message: "missing data.token".to_string(),
        })?
        .to_string();

    let mut host_list: Vec<DanmuServer> = data["host_list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let host = s["host"]
                .as_str()
                .map(str::trim)
                .filter(|h| !h.is_empty())?;
            Some(DanmuServer {
                host: host.to_string(),
                port: s["port"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .unwrap_or(2243),
                wss_port: s["wss_port"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .unwrap_or(443),
                ws_port: s["ws_port"]
                    .as_u64()
                    .and_then(|v| u16::try_from(v).ok())
                    .unwrap_or(2244),
            })
        })
        .collect();
    if host_list.is_empty() {
        host_list.push(DanmuServer::default());
    }

    Ok(DanmuInfo { token, host_list })
}

/// Parse Bilibili `giftConfig` or `roomGiftList` JSON into [`GiftConfigItem`]s.
pub fn parse_gift_config_json(json: &Value) -> Result<Vec<GiftConfigItem>, BiliError> {
    let code = json["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        return Err(BiliError::Api {
            endpoint: "giftConfig",
            code,
            message: json["message"].as_str().unwrap_or("unknown").to_string(),
        });
    }
    let data = &json["data"];
    // Preserve display order while allowing room-specific data to override the base entry.
    let mut positions = BTreeMap::new();
    let mut items = Vec::new();
    let lists = [
        &data["global_gift"]["list"],
        &data["list"],
        &data["gift_config"]["base_config"]["list"],
        &data["gift_config"]["room_config"],
    ];
    let configs = lists
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|item| {
            let id = item
                .get("id")
                .or_else(|| item.get("gift_id"))
                .and_then(value_as_u64)
                .and_then(|v| u32::try_from(v).ok())?;
            let name = item.get("name").and_then(non_empty_str)?;
            let price = item.get("price").and_then(value_as_u64).unwrap_or(0);
            let coin_type = CoinType::from_str_lossy(
                item.get("coin_type")
                    .and_then(Value::as_str)
                    .unwrap_or("gold"),
            );
            let img_basic = item
                .get("img_basic")
                .and_then(non_empty_str)
                .map(|u| normalize_bili_url(&u));
            let webp = item
                .get("webp")
                .and_then(non_empty_str)
                .map(|u| normalize_bili_url(&u));
            Some(GiftConfigItem {
                id,
                name,
                price,
                coin_type,
                img_basic,
                webp,
            })
        });
    for config in configs {
        if let Some(&index) = positions.get(&config.id) {
            items[index] = config;
        } else {
            positions.insert(config.id, items.len());
            items.push(config);
        }
    }
    Ok(items)
}

/// Parse cumulative room total likes from `xlive/web-room/v1/index/getInfoByRoom` JSON.
pub fn parse_room_like_total_json(json: &Value) -> Option<u64> {
    if json.get("code").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    json.get("data")?
        .get("like_info_v3")?
        .get("total_likes")
        .and_then(value_as_u64)
}

/// Parse `https://api.live.bilibili.com/room/v1/Room/get_info` JSON response into [`RoomInfoSnapshot`].
pub fn parse_room_get_info_json(
    json: &Value,
    uname_override: Option<&str>,
) -> Option<RoomInfoSnapshot> {
    if json["code"].as_i64() != Some(0) {
        return None;
    }
    let data = &json["data"];
    let room_id = value_as_u64(&data["room_id"]).filter(|&id| id > 0)?;
    let short_id = value_as_u64(&data["short_id"]).unwrap_or(0);
    let uid = value_as_u64(&data["uid"]).unwrap_or(0);
    let title = data["title"].as_str().unwrap_or("").trim().to_string();
    let area_name = data["area_name"].as_str().unwrap_or("").trim().to_string();
    let parent_area_name = data["parent_area_name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let live_status = value_as_u64(&data["live_status"])
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(0);
    let start_time = data["live_time"]
        .as_str()
        .and_then(|s| parse_bili_live_time_to_unix_secs(live_status, s));
    let uname = uname_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            data["uname"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_default();

    Some(RoomInfoSnapshot {
        room_id,
        short_id,
        uid,
        uname,
        title,
        area_name,
        parent_area_name,
        live_status,
        start_time,
    })
}

/// Parse currently active SuperChats returned by `av/v1/SuperChat/getMessageList`.
pub fn parse_active_super_chats_json(
    json: &Value,
    ctx: &RoomContext<'_>,
    now_ms: u64,
) -> Vec<EventEnvelope> {
    if json["code"].as_i64() != Some(0) {
        return Vec::new();
    }
    let Some(list) = json["data"]["list"].as_array() else {
        return Vec::new();
    };

    let mut events = Vec::new();
    for item in list {
        let end_time_sec = item.get("end_time").and_then(value_as_u64).unwrap_or(0);
        if end_time_sec > 0 && end_time_sec.saturating_mul(1000) <= now_ms {
            continue;
        }
        let Some(message) = item
            .get("message")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let start_sec = item
            .get("start_time")
            .or_else(|| item.get("ts"))
            .and_then(value_as_u64)
            .unwrap_or(0);
        let timestamp_ms = if start_sec > 1_000_000_000 {
            start_sec.saturating_mul(1000)
        } else {
            now_ms
        };

        let price_cny = item.get("price").and_then(value_as_u64).unwrap_or(0);
        let user = extract_superchat_user(item, ctx);

        events.push(EventEnvelope {
            seq: 0,
            timestamp_ms,
            room_id: ctx.room_id,
            room_uname: ctx.room_uname.to_string(),
            raw_cmd: "SUPER_CHAT_MESSAGE".to_string(),
            event: BiliEvent::SuperChat(SuperChatEvent {
                id: item.get("id").and_then(value_as_u64).filter(|&id| id > 0),
                user,
                message,
                price_cny,
                price_gold: price_cny.saturating_mul(1000),
                start_time: item
                    .get("start_time")
                    .and_then(value_as_u64)
                    .filter(|&t| t > 0),
                end_time: (end_time_sec > 0).then_some(end_time_sec),
            }),
        });
    }

    events.sort_by_key(|e| e.timestamp_ms);
    events
}

/// Parse anchor username from `https://api.live.bilibili.com/live_user/v1/Master/info`.
pub fn parse_master_info_uname(json: &Value) -> Option<String> {
    if json["code"].as_i64() != Some(0) {
        return None;
    }
    json["data"]["info"]["uname"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parse room metadata from `https://api.live.bilibili.com/xlive/web-room/v1/index/getInfoByRoom`.
pub fn parse_get_info_by_room_json(
    json: &Value,
    fallback_room_id: u64,
) -> Option<RoomInfoSnapshot> {
    if json["code"].as_i64() != Some(0) {
        return None;
    }
    let data = &json["data"];
    let room_info = &data["room_info"];
    let long_id = value_as_u64(&room_info["room_id"]).unwrap_or(fallback_room_id);
    if long_id == 0 {
        return None;
    }
    let short_id = value_as_u64(&room_info["short_id"]).unwrap_or(0);
    let uid = value_as_u64(&room_info["uid"]).unwrap_or(0);
    let live_status = value_as_u64(&room_info["live_status"])
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(0);
    let start_time =
        value_as_u64(&room_info["live_start_time"]).filter(|&t| live_status == 1 && t > 0);
    let title = room_info["title"].as_str().unwrap_or("").trim().to_string();
    let area_name = room_info["area_name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let parent_area_name = room_info["parent_area_name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    let uname = data["anchor_info"]["base_info"]["uname"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();
    Some(RoomInfoSnapshot {
        room_id: long_id,
        short_id,
        uid,
        uname,
        title,
        area_name,
        parent_area_name,
        live_status,
        start_time,
    })
}

/// Parse fallback room metadata from `https://api.live.bilibili.com/room/v1/Room/room_init`.
pub fn parse_room_init_json(
    json: &Value,
    fallback_room_id: u64,
) -> Result<RoomInfoSnapshot, BiliError> {
    let code = json["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        return Err(BiliError::Api {
            endpoint: "room_init",
            code,
            message: json["message"].as_str().unwrap_or("unknown").to_string(),
        });
    }
    let data = &json["data"];
    let long_id = value_as_u64(&data["room_id"]).unwrap_or(fallback_room_id);
    let short_id = value_as_u64(&data["short_id"]).unwrap_or(0);
    let uid = value_as_u64(&data["uid"]).unwrap_or(0);
    let live_status = value_as_u64(&data["live_status"])
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(0);
    let start_time = value_as_u64(&data["live_time"]).filter(|&t| live_status == 1 && t > 0);
    Ok(RoomInfoSnapshot {
        room_id: long_id,
        short_id,
        uid,
        live_status,
        start_time,
        ..Default::default()
    })
}

/// Extract `buvid3` (`data.b_3`) from `https://api.bilibili.com/x/frontend/finger/spi`.
pub fn parse_buvid3_spi_json(json: &Value) -> Option<String> {
    json["data"]["b_3"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extract `buvid3` from HTTP `Set-Cookie` headers returned by `https://data.bilibili.com/v/`.
pub fn parse_set_cookie_buvid3(set_cookies: &[String]) -> Option<String> {
    set_cookies
        .iter()
        .find_map(|hdr| extract_cookie_value(hdr.split(';').next()?, "buvid3"))
}

/// Parse `https://passport.bilibili.com/x/passport-login/web/qrcode/generate` JSON.
pub fn parse_qr_generate_response(resp: &Value) -> Result<QrCodeInfo, BiliError> {
    let code = resp["code"].as_i64().unwrap_or(-1);
    if code != 0 {
        return Err(BiliError::Api {
            endpoint: "qrcode/generate",
            code,
            message: resp["message"].as_str().unwrap_or("unknown").to_string(),
        });
    }
    let url = resp["data"]["url"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BiliError::Json {
            context: "qrcode/generate",
            message: "missing data.url".to_string(),
        })?
        .to_string();
    let qrcode_key = resp["data"]["qrcode_key"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BiliError::Json {
            context: "qrcode/generate",
            message: "missing data.qrcode_key".to_string(),
        })?
        .to_string();
    Ok(QrCodeInfo { url, qrcode_key })
}

/// Parse `https://api.live.bilibili.com/room/v1/Room/getRoomInfoOld` JSON into the user's room item.
pub fn parse_my_room_response(resp: &Value, room_uname: &str) -> Option<RoomQuickItem> {
    if resp["code"].as_i64() != Some(0) {
        return None;
    }
    let data = &resp["data"];
    let room_status = data["roomStatus"].as_i64().unwrap_or(0);
    let room_id = value_as_u64(&data["roomid"]).unwrap_or(0);
    (room_status == 1 && room_id > 0).then(|| RoomQuickItem {
        room_id,
        room_uname: room_uname.to_string(),
        title: data["title"].as_str().unwrap_or("").to_string(),
        is_live: data["liveStatus"].as_i64() == Some(1),
    })
}

fn parse_room_quick_item(item: &Value) -> Option<RoomQuickItem> {
    let room_id = value_as_u64(&item["roomid"]).filter(|&id| id > 0)?;
    Some(RoomQuickItem {
        room_id,
        room_uname: item["uname"].as_str().unwrap_or("").to_string(),
        title: item["title"].as_str().unwrap_or("").to_string(),
        is_live: true,
    })
}

/// Parse `https://api.live.bilibili.com/relation/v1/feed/feed_list` JSON into live followed rooms.
pub fn parse_following_feed_list_response(json: &Value) -> Option<Vec<RoomQuickItem>> {
    if json["code"].as_i64() != Some(0) {
        return None;
    }
    let arr = json["data"]["list"].as_array()?;
    Some(arr.iter().filter_map(parse_room_quick_item).collect())
}

/// Parse `https://api.live.bilibili.com/xlive/web-ucenter/user/following` JSON into currently live rooms.
pub fn parse_following_live_response(resp: &Value) -> Vec<RoomQuickItem> {
    if resp["code"].as_i64() != Some(0) {
        return Vec::new();
    }
    resp["data"]["list"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|item| item["live_status"].as_i64() == Some(1))
                .filter_map(parse_room_quick_item)
                .collect()
        })
        .unwrap_or_default()
}

/// Apply live room lifecycle/metadata packets (`LIVE`, `PREPARING`, `ROOM_CHANGE`) to `meta`.
pub fn apply_room_meta_cmd(
    meta: &mut RoomInfoSnapshot,
    payload: &Value,
    now_ms: u64,
) -> RoomMetaUpdate {
    let cmd = payload.get("cmd").and_then(Value::as_str).unwrap_or("");
    let base_cmd = cmd.split(':').next().unwrap_or(cmd);
    match base_cmd {
        "LIVE" => {
            let start_sec = extract_live_start_time(payload, now_ms);
            meta.live_status = 1;
            meta.start_time = Some(start_sec);
            RoomMetaUpdate::LiveStarted {
                start_time: start_sec,
            }
        }
        "PREPARING" => {
            meta.live_status = if is_preparing_round(payload) { 2 } else { 0 };
            meta.start_time = None;
            RoomMetaUpdate::LiveStopped
        }
        "ROOM_CHANGE" => {
            let data = payload.get("data").unwrap_or(payload);
            if let Some(new_title) = data.get("title").and_then(non_empty_str) {
                meta.title = new_title;
            }
            if let Some(area) = data.get("area_name").and_then(non_empty_str) {
                meta.area_name = area;
            }
            if let Some(parent_area) = data.get("parent_area_name").and_then(non_empty_str) {
                meta.parent_area_name = parent_area;
            }
            RoomMetaUpdate::InfoChanged
        }
        _ => RoomMetaUpdate::None,
    }
}

/// Guard live stream event timestamps against zero or runaway future clock skew (> 60s ahead of `now_ms`).
pub fn sanitize_live_timestamp(timestamp_ms: u64, now_ms: u64) -> u64 {
    if timestamp_ms == 0 || timestamp_ms > now_ms.saturating_add(60_000) {
        now_ms
    } else {
        timestamp_ms
    }
}

#[cfg(feature = "normalizer")]
const GUARD_DEDUP_CACHE_SIZE: usize = 256;

/// Stateful per-session normalizer:
/// assigns monotonic `seq`, caches & backfills avatars via LRU, skips `GUARD_BUY`
/// (while warming avatar cache), and deduplicates `USER_TOAST_MSG(/V2)` by `payflow_id`.
#[cfg(feature = "normalizer")]
pub struct EventNormalizer {
    seq: u64,
    guard_payflow_cache: CLruCache<String, ()>,
    avatar_cache: CLruCache<u64, String>,
}

#[cfg(feature = "normalizer")]
impl EventNormalizer {
    pub fn new(avatar_cache_size: usize) -> Self {
        let avatar_cap = NonZeroUsize::new(avatar_cache_size.max(1)).expect("non-zero capacity");
        let guard_cap = NonZeroUsize::new(GUARD_DEDUP_CACHE_SIZE).expect("non-zero capacity");
        Self {
            seq: 0,
            guard_payflow_cache: CLruCache::new(guard_cap),
            avatar_cache: CLruCache::new(avatar_cap),
        }
    }

    pub fn current_seq(&self) -> u64 {
        self.seq
    }

    /// Start a new session. Keep the existing normalizer unchanged on a transient reconnect.
    pub fn reset_session(&mut self) {
        self.seq = 0;
        self.avatar_cache.clear();
        self.guard_payflow_cache.clear();
    }

    pub fn next_seq(&mut self) -> u64 {
        self.seq = self.seq.saturating_add(1);
        self.seq
    }

    fn warm_or_backfill_avatar(&mut self, user: &mut UserBrief) {
        if user.uid == 0 {
            return;
        }
        if let Some(existing) = user.face.as_ref().filter(|s| !s.is_empty()) {
            self.avatar_cache.put(user.uid, existing.clone());
        } else if let Some(cached) = self.avatar_cache.get(&user.uid) {
            user.face = Some(cached.clone());
        } else {
            user.face = None;
        }
    }

    /// Process a command payload in a single pass with current-room guard normalization.
    pub fn process_payload(
        &mut self,
        cmd: &str,
        payload: &Value,
        ctx: &RoomContext<'_>,
    ) -> Vec<EventEnvelope> {
        let raw_cmd = payload.get("cmd").and_then(Value::as_str).unwrap_or(cmd);
        let base_cmd = raw_cmd.split(':').next().unwrap_or(raw_cmd);

        // Warm avatar cache from GUARD_BUY even though GUARD_BUY itself is skipped downstream
        if base_cmd == "GUARD_BUY" {
            if let Some(data) = payload.get("data") {
                let mut user = extract_user_from_data(data, ctx);
                self.warm_or_backfill_avatar(&mut user);
            }
            return Vec::new();
        }

        let events = parse_bili_cmd_events(cmd, payload, ctx);
        let mut out = Vec::with_capacity(events.len());
        for mut env in events {
            if let Some(user) = env.user_mut() {
                self.warm_or_backfill_avatar(user);
            }

            if let BiliEvent::Guard(ref g) = env.event {
                if !matches!(base_cmd, "USER_TOAST_MSG" | "USER_TOAST_MSG_V2") {
                    continue;
                }
                if let Some(pf) = g
                    .payflow_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if self.guard_payflow_cache.get(pf).is_some() {
                        continue;
                    }
                    self.guard_payflow_cache.put(pf.to_string(), ());
                }
            }

            if matches!(env.event, BiliEvent::ComboEnd(_)) {
                env.seq = 0;
            } else {
                env.seq = self.next_seq();
            }
            out.push(env);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pb::{
        EventBlindGift, EventDm, EventDmEmoticon, EventDmReply, EventDmUser, EventGiftInfo,
        EventGiftItem, EventGuard, EventInteractMedal, EventInteractWord, EventSendGift,
        EventUserBase, EventUserInfo, EventUserMedal,
    };
    use prost::Message as _;
    use serde_json::json;

    fn test_ctx() -> RoomContext<'static> {
        RoomContext::new(21465419, 10001, "主播A")
    }

    #[test]
    fn test_parse_room_input_and_live_time_variants() {
        assert_eq!(parse_room_input("21465419"), Some(21465419));
        assert_eq!(
            parse_room_input("https://live.bilibili.com/21465419?from=search"),
            Some(21465419)
        );
        assert_eq!(
            parse_room_input("https://live.bilibili.com/h5/7734200"),
            Some(7734200)
        );
        assert_eq!(parse_room_input("0"), None);
        assert_eq!(parse_room_input("not-a-room"), None);

        assert_eq!(
            parse_bili_live_time_to_unix_secs(1, "2026-01-01 08:00:00"),
            Some(1767225600)
        );
        assert_eq!(
            parse_bili_live_time_to_unix_secs(0, "2026-01-01 08:00:00"),
            None
        );
        assert_eq!(
            parse_bili_live_time_to_unix_secs(1, "0000-00-00 00:00:00"),
            None
        );
    }

    #[test]
    fn test_danmu_parsing_and_dm_v2_enrichment() {
        let ctx = test_ctx();
        let dm_pb = EventDm {
            content: "pb fallback".to_string(),
            color: 16777215,
            fontsize: 25,
            ctime: 1734500000000,
            emoticons: [(
                "[dog]".to_string(),
                EventDmEmoticon {
                    url: "http://i0.hdslb.com/dog.png".to_string(),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            user: Some(EventDmUser {
                uid: 42,
                name: "PBUser".to_string(),
                face: "http://i0.hdslb.com/face.jpg".to_string(),
                ..Default::default()
            }),
            reply: Some(EventDmReply {
                show_reply: true,
                reply_mid: 99,
                reply_uname: "被回复者".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let payload = json!({
            "cmd": "DANMU_MSG",
            "dm_v2": BASE64_STANDARD.encode(dm_pb.encode_to_vec()),
            "info": [
                [0, 1, 25, 16777215, 1734500000123_u64, 0, 0, "", 0, 0, 0, "", 0, "{}", "", {
                    "user": {
                        "uid": 42,
                        "base": { "name": "完整昵称", "face": "http://i0.hdslb.com/u.jpg" }
                    }
                }],
                "你好 [dog]",
                [42, "完**", 1],
                [20, "牌子", "主播A", 21465419, 0, "", 0, 0, 0, 0, 3, 1, 10001],
                [], [], [], 3
            ]
        });

        let env = parse_bili_cmd_events("DANMU_MSG", &payload, &ctx)
            .into_iter()
            .next()
            .unwrap();
        match env.event {
            BiliEvent::Danmu(d) => {
                assert_eq!(d.user.uid, 42);
                assert_eq!(d.user.uname, "完整昵称");
                assert_eq!(d.user.face.as_deref(), Some("https://i0.hdslb.com/u.jpg"));
                assert_eq!(d.user.guard_level, Some(GuardLevel::Captain));
                assert!(d.is_admin);
                assert_eq!(d.content, "你好 [dog]");
                assert_eq!(d.color, Some(16777215));
                assert_eq!(d.fontsize, Some(25));
                assert_eq!(
                    d.emots.get("[dog]").map(String::as_str),
                    Some("https://i0.hdslb.com/dog.png")
                );
                assert_eq!(d.reply_mid, Some(99));
                assert_eq!(d.reply_uname.as_deref(), Some("被回复者"));
            }
            other => panic!("unexpected event: {:?}", other),
        }
    }

    #[test]
    fn danmu_guard_fallback_respects_room_and_explicit_zero() {
        let dm = EventDm {
            user: Some(EventDmUser {
                guard: Some(EventGuard {
                    level: 3,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut packet = json!({"info":[[], "hi", [42,"Alice"], [2,"fan","other",888]],
            "dm_v2": BASE64_STANDARD.encode(dm.encode_to_vec())});
        let level = |packet: &Value| {
            parse_bili_cmd_events("DANMU_MSG", packet, &test_ctx())[0]
                .user()
                .unwrap()
                .guard_level
        };
        assert_eq!(level(&packet), None);
        packet["info"][3][3] = json!(test_ctx().room_id);
        assert_eq!(level(&packet), Some(GuardLevel::Captain));
        packet["info"]
            .as_array_mut()
            .unwrap()
            .extend([json!([]), json!([]), json!([]), json!(0)]);
        assert_eq!(level(&packet), None);
    }

    #[test]
    fn gift_v2_animation_varint_from_capture() {
        // Minimized capture, independent of the generated encoder. Item field 35
        // contains 0x20 0x01 (gift_info field 4, varint 1).
        let pb = "UiUIwZUCEgzlv4Pliqjml7bliLsYASiIJziIJ0IEZ29sZJoCAiAB";
        let decoded = decode_send_gift(&BASE64_STANDARD.decode(pb).unwrap()).unwrap();
        assert_eq!(
            decoded.gift_items[0]
                .gift_info
                .as_ref()
                .unwrap()
                .frame_animation,
            1
        );
        let packet = json!({"cmd":"SEND_GIFT_V2","data":{"pb":pb}});
        let events = parse_bili_cmd_events("SEND_GIFT_V2", &packet, &test_ctx());
        let BiliEvent::Gift(gift) = &events[0].event else {
            panic!("expected gift")
        };
        assert_eq!(gift.gift_id, Some(35521));
        assert_eq!(gift.gift_name, "心动时刻");
        assert_eq!(gift.total_coin, 5000);
        assert!(gift.is_paid());
    }

    #[test]
    fn gift_config_merges_room_overrides_by_id() {
        let cfg = json!({"code":0, "data":{"gift_config":{
            "base_config":{"list":[{"id":1,"name":"base"},{"id":2,"name":"keep"}]},
            "room_config":[{"id":1,"name":"override","price":5000},{"id":3,"name":"extra"}]
        }}});
        let items = parse_gift_config_json(&cfg).unwrap();
        assert_eq!(
            items.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
            ["override", "keep", "extra"]
        );
        assert_eq!(items[0].price, 5000);
        let legacy =
            json!({"code":0,"data":{"global_gift":{"list":[{"gift_id":4,"name":"legacy"}]}}});
        assert_eq!(parse_gift_config_json(&legacy).unwrap()[0].id, 4);
    }

    #[test]
    fn test_castle_gift_v2_preserves_id_blind_box_and_media() {
        let ctx = test_ctx();
        let pb_gift = EventSendGift {
            uid: 888,
            uname: "欧皇".to_string(),
            face: "http://i0.hdslb.com/rich.jpg".to_string(),
            blind_gift: Some(EventBlindGift {
                blind_gift_config_id: 101,
                original_gift_id: 32251,
                original_gift_name: "心动盲盒".to_string(),
                original_gift_price: 15000,
                ..Default::default()
            }),
            gift_items: vec![EventGiftItem {
                gift_id: 32609,
                gift_name: "浪漫城堡".to_string(),
                num: 1,
                price: 2233000,
                total_coin: 2233000,
                coin_type: "gold".to_string(),
                tid: "tid-1".to_string(),
                timestamp: 1734500000,
                batch_combo_id: "combo-1".to_string(),
                combo_stay_time: 10,
                gift_info: Some(EventGiftInfo {
                    img_basic: "http://s1.hdslb.com/castle.png".to_string(),
                    effect_id: Some(777),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let payload = json!({
            "cmd": "SEND_GIFT_V2",
            "data": { "pb": BASE64_STANDARD.encode(pb_gift.encode_to_vec()) }
        });

        let env = parse_bili_cmd_events("SEND_GIFT_V2", &payload, &ctx)
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(env.timestamp_ms, 1734500000000);
        match env.event {
            BiliEvent::Gift(g) => {
                assert_eq!(g.gift_id, Some(32609));
                assert_eq!(g.gift_name, "浪漫城堡");
                assert_eq!(g.num, 1);
                assert_eq!(g.coin_type, CoinType::Gold);
                assert_eq!(g.total_coin, 2233000);
                assert!(g.is_paid());
                assert_eq!(g.tid.as_deref(), Some("tid-1"));
                let blind = g.blind_gift.expect("blind_gift preserved");
                assert_eq!(blind.original_gift_name, "心动盲盒");
                assert_eq!(blind.original_gift_price, 15000);
                let media = g.media.expect("media preserved");
                assert_eq!(
                    media.img_basic.as_deref(),
                    Some("https://s1.hdslb.com/castle.png")
                );
                assert_eq!(media.effect_id, Some(777));
            }
            other => panic!("unexpected event: {:?}", other),
        }
    }

    #[test]
    fn test_superchat_preserves_id_and_end_time() {
        let ctx = test_ctx();
        let sc = json!({
            "cmd": "SUPER_CHAT_MESSAGE",
            "data": {
                "id": 987654,
                "uid": 55,
                "price": 30,
                "message": "加油",
                "start_time": 1700000000,
                "end_time": 1700000060,
                "user_info": { "uname": "SC用户", "face": "http://i0.hdslb.com/sc.jpg" }
            }
        });
        let env = parse_bili_cmd_events("SUPER_CHAT_MESSAGE", &sc, &ctx)
            .into_iter()
            .next()
            .unwrap();
        match env.event {
            BiliEvent::SuperChat(s) => {
                assert_eq!(s.id, Some(987654));
                assert_eq!(s.price_cny, 30);
                assert_eq!(s.price_gold, 30000);
                assert_eq!(s.start_time, Some(1700000000));
                assert_eq!(s.end_time, Some(1700000060));
                assert_eq!(s.user.uname, "SC用户");
            }
            other => panic!("unexpected event: {:?}", other),
        }
    }

    #[test]
    fn test_cross_room_medal_guard_does_not_leak_in_single_pass() {
        let ctx = test_ctx();
        let iw = EventInteractWord {
            uid: 123,
            username: "跨房舰长".to_string(),
            msg_type: 1,
            timestamp: 1734500000,
            score: 9999999999999,
            medal: Some(EventInteractMedal {
                ruid: 99999,
                room_id: 88888,
                name: "别房牌".to_string(),
                level: 22,
                guard_level: 3,
                ..Default::default()
            }),
            uinfo: Some(EventUserInfo {
                uid: 123,
                base: Some(EventUserBase {
                    name: "跨房舰长".to_string(),
                    ..Default::default()
                }),
                medal: Some(EventUserMedal {
                    ruid: 99999,
                    name: "别房牌".to_string(),
                    level: 22,
                    guard_level: 3,
                    ..Default::default()
                }),
                guard: Some(EventGuard {
                    level: 3,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let payload = json!({
            "cmd": "INTERACT_WORD_V2",
            "data": { "pb": BASE64_STANDARD.encode(iw.encode_to_vec()) }
        });
        let env = parse_bili_cmd_events("INTERACT_WORD_V2", &payload, &ctx)
            .into_iter()
            .next()
            .unwrap();
        match env.event {
            BiliEvent::Interact {
                user,
                interact_type,
            } => {
                assert_eq!(interact_type, InteractType::Enter);
                assert_eq!(user.guard_level, None);
                assert_eq!(user.medal.as_ref().unwrap().room_id, Some(88888));
            }
            other => panic!("unexpected event: {:?}", other),
        }
    }

    #[cfg(feature = "normalizer")]
    #[test]
    fn test_event_normalizer_seq_avatar_and_guard_dedup() {
        let ctx = test_ctx();
        let mut norm = EventNormalizer::new(16);

        // GUARD_BUY warms avatar cache without emitting an event
        let guard_buy = json!({
            "cmd": "GUARD_BUY",
            "data": { "uid": 7, "username": "舰长A", "face": "http://i0.hdslb.com/g.jpg" }
        });
        assert!(
            norm.process_payload("GUARD_BUY", &guard_buy, &ctx)
                .is_empty()
        );

        // USER_TOAST_MSG inherits cached avatar and deduplicates by payflow_id
        let toast = json!({
            "cmd": "USER_TOAST_MSG",
            "data": {
                "uid": 7,
                "username": "舰长A",
                "guard_level": 3,
                "num": 1,
                "price": 198000,
                "payflow_id": "pf-001",
                "role_name": "舰长"
            }
        });
        let first = norm.process_payload("USER_TOAST_MSG", &toast, &ctx);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].seq, 1);
        assert_eq!(
            first[0].user().unwrap().face.as_deref(),
            Some("https://i0.hdslb.com/g.jpg")
        );
        // Duplicate payflow_id skipped
        assert!(
            norm.process_payload("USER_TOAST_MSG", &toast, &ctx)
                .is_empty()
        );

        norm.reset_session();
        let replay = norm.process_payload("USER_TOAST_MSG", &toast, &ctx);
        assert_eq!(replay[0].seq, 1);
        assert_eq!(replay[0].user().unwrap().face, None);

        // COMBO_SEND gets seq = 0
        let combo = json!({
            "cmd": "COMBO_SEND",
            "data": { "uid": 7, "uname": "舰长A", "batch_combo_id": "c-1" }
        });
        let combo_evs = norm.process_payload("COMBO_SEND", &combo, &ctx);
        assert_eq!(combo_evs.len(), 1);
        assert_eq!(combo_evs[0].seq, 0);
    }

    #[test]
    fn test_parse_danmu_info_and_gift_config() {
        let danmu_json = json!({
            "code": 0,
            "data": {
                "token": "abc",
                "host_list": [
                    { "host": "h1.example.com", "port": 2243, "wss_port": 443, "ws_port": 2244 }
                ]
            }
        });
        let info = parse_danmu_info_json(&danmu_json).unwrap();
        assert_eq!(info.token, "abc");
        assert_eq!(info.host_list.len(), 1);
        assert_eq!(info.host_list[0].host, "h1.example.com");

        let gift_cfg = json!({
            "code": 0,
            "data": {
                "list": [
                    { "id": 32609, "name": "浪漫城堡", "price": 2233000, "coin_type": "gold" }
                ]
            }
        });
        let items = parse_gift_config_json(&gift_cfg).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, 32609);
        assert_eq!(items[0].name, "浪漫城堡");
        assert_eq!(items[0].price, 2233000);
    }
}
