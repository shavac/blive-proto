//! Strongly-typed data models for Bilibili live protocol events, rooms, and auth.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

/// Current Unix timestamp in milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Room context supplied to command parsers so current-room guard normalization
/// happens in a single pass without re-decoding Protobuf payloads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomContext<'a> {
    pub room_id: u64,
    pub anchor_uid: u64,
    pub room_uname: &'a str,
}

impl<'a> RoomContext<'a> {
    pub fn new(room_id: u64, anchor_uid: u64, room_uname: &'a str) -> Self {
        Self {
            room_id,
            anchor_uid,
            room_uname,
        }
    }
}

/// Bilibili live guard level (`1` = 总督, `2` = 提督, `3` = 舰长).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardLevel {
    Governor = 1,
    Admiral = 2,
    Captain = 3,
}

impl GuardLevel {
    pub fn from_u64(raw: u64) -> Option<Self> {
        match raw {
            1 => Some(Self::Governor),
            2 => Some(Self::Admiral),
            3 => Some(Self::Captain),
            _ => None,
        }
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Governor => "总督",
            Self::Admiral => "提督",
            Self::Captain => "舰长",
        }
    }
}

/// Gift currency type (`gold` paid seeds vs `silver` free seeds).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoinType {
    #[default]
    Gold,
    Silver,
}

impl CoinType {
    pub fn from_str_lossy(raw: &str) -> Self {
        if raw.eq_ignore_ascii_case("silver") {
            Self::Silver
        } else {
            Self::Gold
        }
    }
}

/// Viewer interaction type from `INTERACT_WORD` / `INTERACT_WORD_V2`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractType {
    Enter = 1,
    Follow = 2,
    Share = 3,
    SpecialFollow = 4,
    MutualFollow = 5,
}

impl InteractType {
    pub fn from_u64(raw: u64) -> Option<Self> {
        match raw {
            1 => Some(Self::Enter),
            2 => Some(Self::Follow),
            3 => Some(Self::Share),
            4 => Some(Self::SpecialFollow),
            5 => Some(Self::MutualFollow),
            _ => None,
        }
    }

    pub fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Fan medal metadata worn by a user.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FanMedal {
    pub name: String,
    pub level: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_uid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_level: Option<GuardLevel>,
}

/// Common sender/user identity carried by live events.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserBrief {
    pub uid: u64,
    pub uname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medal: Option<FanMedal>,
    /// Current-room guard level (normalized against `RoomContext` when anchor/room info is known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard_level: Option<GuardLevel>,
}

/// Complete room & anchor metadata snapshot.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomInfoSnapshot {
    pub room_id: u64,
    pub short_id: u64,
    pub uid: u64,
    pub uname: String,
    pub title: String,
    pub area_name: String,
    pub parent_area_name: String,
    /// `1` = live, `0` = offline, `2` = loop/round
    pub live_status: u8,
    /// Unix timestamp in seconds when the current live session started (`None` if offline)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<u64>,
}

impl RoomInfoSnapshot {
    pub fn is_live(&self) -> bool {
        self.live_status == 1
    }

    /// Wrap this snapshot in an [`EventEnvelope`] (`seq = 0`, `raw_cmd = "ROOM_INFO"`).
    pub fn to_envelope(&self, timestamp_ms: u64) -> EventEnvelope {
        EventEnvelope {
            seq: 0,
            timestamp_ms,
            room_id: self.room_id,
            room_uname: self.uname.clone(),
            raw_cmd: "ROOM_INFO".to_string(),
            event: BiliEvent::RoomInfo(self.clone()),
        }
    }
}

/// Danmaku (`DANMU_MSG`) event payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DanmuEvent {
    pub user: UserBrief,
    #[serde(default)]
    pub is_admin: bool,
    pub content: String,
    /// `0` = text, `1` = big sticker emote
    pub dm_type: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fontsize: Option<u32>,
    /// Big sticker emote URL (`DANMU_MSG info[0][13]`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emoticon: Option<String>,
    /// Inline text emotes map (`[name]` -> URL)
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub emots: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_mid: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_uname: Option<String>,
}

/// SuperChat (`SUPER_CHAT_MESSAGE`) event payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuperChatEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    pub user: UserBrief,
    pub message: String,
    /// Price in CNY (as reported by Bilibili `price` field).
    pub price_cny: u64,
    /// Price in gold seeds (`price_cny * 1000`).
    pub price_gold: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_time: Option<u64>,
}

/// Blind-box origin metadata for gifts opened from blind boxes (e.g. 心动盲盒 -> 浪漫城堡).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlindGiftInfo {
    pub config_id: u64,
    pub original_gift_id: u64,
    pub original_gift_name: String,
    pub original_gift_price: u64,
}

/// Optional gift image / animation asset URLs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GiftMedia {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub img_basic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gif: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_id: Option<u64>,
}

/// Gift (`SEND_GIFT` / `SEND_GIFT_V2`) event payload.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GiftEvent {
    pub user: UserBrief,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gift_id: Option<u32>,
    pub gift_name: String,
    pub num: u32,
    pub coin_type: CoinType,
    /// Unit price in seeds (`1000 = 1 CNY` for gold seeds).
    pub unit_price: u64,
    /// Total paid gold seeds (`0` for silver/free gifts).
    pub total_coin: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_combo_id: Option<String>,
    #[serde(default)]
    pub combo_stay_time: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blind_gift: Option<BlindGiftInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<GiftMedia>,
}

impl GiftEvent {
    pub fn is_paid(&self) -> bool {
        self.coin_type == CoinType::Gold && self.total_coin > 0
    }
}

/// Combo settlement signal (`COMBO_SEND` / `GIFT_COMBO`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComboEndEvent {
    pub user: UserBrief,
    pub batch_combo_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gift_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gift_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combo_num: Option<u32>,
    #[serde(default)]
    pub combo_total_coin: u64,
}

/// Guard subscription (`USER_TOAST_MSG` / `USER_TOAST_MSG_V2`) event payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardEvent {
    pub user: UserBrief,
    pub guard_level: GuardLevel,
    /// Subscription quantity (usually months).
    pub num: u32,
    /// Price in gold seeds (`1000 = 1 CNY`).
    pub price_gold: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payflow_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toast_msg: Option<String>,
    pub role_name: String,
}

/// Strongly-typed Bilibili live protocol event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BiliEvent {
    RoomInfo(RoomInfoSnapshot),
    Live {
        start_time: u64,
    },
    Preparing {
        is_round: bool,
    },
    RoomChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        area_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_area_name: Option<String>,
    },
    RoomSilent {
        enabled: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        silent_type: Option<String>,
        level: u64,
        second: u64,
    },
    RoomBlock {
        uid: u64,
        uname: String,
    },
    Warning {
        message: String,
    },
    CutOff {
        message: String,
    },
    Danmu(DanmuEvent),
    SuperChat(SuperChatEvent),
    SuperChatDelete {
        ids: Vec<u64>,
    },
    Gift(GiftEvent),
    ComboEnd(ComboEndEvent),
    Guard(GuardEvent),
    GuardEnter {
        user: UserBrief,
        copy_writing: String,
    },
    Interact {
        user: UserBrief,
        interact_type: InteractType,
    },
    LikeClick {
        user: UserBrief,
        like_text: String,
    },
    LikeUpdate {
        click_count: u64,
    },
    OnlineRankCount {
        count: u64,
        online_count: u64,
    },
}

/// Canonical event envelope pairing transport metadata with a strongly-typed [`BiliEvent`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEnvelope {
    /// Monotonic per-session sequence number (`0` for `RoomInfo` and `ComboEnd`, `1..` for live events).
    #[serde(default)]
    pub seq: u64,
    /// 13-digit Unix millisecond timestamp.
    pub timestamp_ms: u64,
    /// Bilibili room ID (numeric).
    pub room_id: u64,
    /// Streamer username / room name.
    pub room_uname: String,
    /// Original Bilibili command string (`DANMU_MSG`, `SEND_GIFT_V2`, etc.).
    pub raw_cmd: String,
    /// Strongly-typed event payload.
    pub event: BiliEvent,
}

impl EventEnvelope {
    /// Borrow the sender/user associated with this event, if any.
    pub fn user(&self) -> Option<&UserBrief> {
        match &self.event {
            BiliEvent::Danmu(e) => Some(&e.user),
            BiliEvent::SuperChat(e) => Some(&e.user),
            BiliEvent::Gift(e) => Some(&e.user),
            BiliEvent::ComboEnd(e) => Some(&e.user),
            BiliEvent::Guard(e) => Some(&e.user),
            BiliEvent::GuardEnter { user, .. }
            | BiliEvent::Interact { user, .. }
            | BiliEvent::LikeClick { user, .. } => Some(user),
            _ => None,
        }
    }

    /// Mutably borrow the sender/user associated with this event, if any.
    pub fn user_mut(&mut self) -> Option<&mut UserBrief> {
        match &mut self.event {
            BiliEvent::Danmu(e) => Some(&mut e.user),
            BiliEvent::SuperChat(e) => Some(&mut e.user),
            BiliEvent::Gift(e) => Some(&mut e.user),
            BiliEvent::ComboEnd(e) => Some(&mut e.user),
            BiliEvent::Guard(e) => Some(&mut e.user),
            BiliEvent::GuardEnter { user, .. }
            | BiliEvent::Interact { user, .. }
            | BiliEvent::LikeClick { user, .. } => Some(user),
            _ => None,
        }
    }
}

/// Bilibili account authentication state.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct AuthState {
    pub is_login: bool,
    pub uname: String,
    pub mid: u64,
    pub face: String,
}

/// Room summary item returned by user room & following-live Bilibili APIs.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoomQuickItem {
    pub room_id: u64,
    pub room_uname: String,
    pub title: String,
    pub is_live: bool,
}

/// Raw QR login payload returned by `passport.bilibili.com/x/passport-login/web/qrcode/generate`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct QrCodeInfo {
    pub url: String,
    pub qrcode_key: String,
}

/// Incremental room metadata change produced by live lifecycle packets (`LIVE`, `PREPARING`, `ROOM_CHANGE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoomMetaUpdate {
    None,
    LiveStarted { start_time: u64 },
    LiveStopped,
    InfoChanged,
}

/// Danmaku WebSocket server endpoint returned by `getDanmuInfo`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DanmuServer {
    pub host: String,
    pub port: u16,
    pub wss_port: u16,
    pub ws_port: u16,
}

impl Default for DanmuServer {
    fn default() -> Self {
        Self {
            host: String::from("broadcastlv.chat.bilibili.com"),
            port: 2243,
            wss_port: 443,
            ws_port: 2244,
        }
    }
}

/// Parsed response from `xlive/web-room/v1/index/getDanmuInfo`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DanmuInfo {
    pub token: String,
    pub host_list: Vec<DanmuServer>,
}

/// Gift metadata entry from Bilibili `giftConfig` / `roomGiftList`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GiftConfigItem {
    pub id: u32,
    pub name: String,
    pub price: u64,
    pub coin_type: CoinType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub img_basic: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webp: Option<String>,
}

/// 16-byte big-endian Bilibili WebSocket binary frame header.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MsgHead {
    pub pack_len: u32,
    pub raw_header_size: u16,
    pub ver: u16,
    pub operation: u32,
    pub seq_id: u32,
}

/// WebSocket AUTH packet body (`Operation::Auth`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMessage {
    pub uid: u64,
    pub roomid: u64,
    pub protover: i32,
    pub platform: String,
    #[serde(rename = "type")]
    pub type_: i32,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buvid: Option<String>,
}
