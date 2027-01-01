//! Async HTTP client for Bilibili live, authentication, room metadata, WBI signing,
//! gift config, and danmaku send APIs.

use crate::auth::{
    DANMAKU_MAX_CHARS, QrPollStatus, SessionData, USER_AGENT, WbiKeys, encode_wbi, form_urlencode,
    parse_live_user_info_response, parse_nav_response, parse_qr_poll_response,
    parse_send_danmaku_response, parse_wbi_keys_from_nav_json,
};
use crate::commands::{
    extract_cookie_value, parse_active_super_chats_json, parse_buvid3_spi_json,
    parse_danmu_info_json, parse_following_feed_list_response, parse_following_live_response,
    parse_get_info_by_room_json, parse_gift_config_json, parse_master_info_uname,
    parse_my_room_response, parse_qr_generate_response, parse_room_get_info_json,
    parse_room_init_json, parse_room_like_total_json, parse_set_cookie_buvid3, value_as_u64,
};
use crate::error::{BiliError, SendDanmakuError};
use crate::models::{
    AuthState, DanmuInfo, EventEnvelope, GiftConfigItem, QrCodeInfo, RoomContext, RoomInfoSnapshot,
    RoomQuickItem, now_unix_ms,
};
use reqwest::header::{CONTENT_TYPE, COOKIE, HeaderMap, ORIGIN, REFERER, SET_COOKIE};
use serde_json::Value;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";
pub const LIVE_USER_INFO_URL: &str =
    "https://api.live.bilibili.com/xlive/web-ucenter/user/get_user_info";
pub const QR_GENERATE_URL: &str =
    "https://passport.bilibili.com/x/passport-login/web/qrcode/generate";
pub const QR_POLL_URL: &str = "https://passport.bilibili.com/x/passport-login/web/qrcode/poll";
pub const MSG_SEND_URL: &str = "https://api.live.bilibili.com/msg/send";
pub const ROOM_INFO_OLD_URL: &str = "https://api.live.bilibili.com/room/v1/Room/getRoomInfoOld";
pub const FOLLOWING_FEED_LIST_URL: &str =
    "https://api.live.bilibili.com/relation/v1/feed/feed_list";
pub const FOLLOWING_LIVE_URL: &str =
    "https://api.live.bilibili.com/xlive/web-ucenter/user/following";
pub const MASTER_INFO_URL: &str = "https://api.live.bilibili.com/live_user/v1/Master/info";
pub const ROOM_GET_INFO_URL: &str = "https://api.live.bilibili.com/room/v1/Room/get_info";
pub const GET_INFO_BY_ROOM_URL: &str =
    "https://api.live.bilibili.com/xlive/web-room/v1/index/getInfoByRoom";
pub const ROOM_INIT_API_URL: &str = "https://api.live.bilibili.com/room/v1/Room/room_init";
pub const DANMAKU_SERVER_CONF_URL: &str =
    "https://api.live.bilibili.com/xlive/web-room/v1/index/getDanmuInfo";
pub const FINGER_SPI_URL: &str = "https://api.bilibili.com/x/frontend/finger/spi";
pub const BUVID_FALLBACK_URL: &str = "https://data.bilibili.com/v/";
pub const ACTIVE_SUPER_CHAT_URL: &str =
    "https://api.live.bilibili.com/av/v1/SuperChat/getMessageList";
pub const GIFT_CONFIG_URL: &str =
    "https://api.live.bilibili.com/xlive/web-room/v1/giftPanel/giftConfig";
pub const ROOM_GIFT_LIST_URL: &str =
    "https://api.live.bilibili.com/xlive/web-room/v1/giftPanel/roomGiftList";

const LIVE_REFERER: &str = "https://live.bilibili.com/";
const WBI_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);

fn collect_set_cookies(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|hv| hv.to_str().ok().map(str::to_string))
        .collect()
}

/// Async HTTP client encapsulating all Bilibili Web / Live REST endpoints,
/// connection pooling, and TTL-cached WBI signing keys.
#[derive(Clone)]
pub struct BiliApiClient {
    http: reqwest::Client,
    wbi_cache: Arc<RwLock<Option<(WbiKeys, Instant)>>>,
}

impl Default for BiliApiClient {
    fn default() -> Self {
        Self::new()
    }
}

impl BiliApiClient {
    /// Create a client configured with the unified desktop User-Agent and a 15-second timeout.
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .https_only(true)
            .timeout(Duration::from_secs(15))
            .build()
            .expect("Failed to construct BiliApiClient HTTP client");
        Self {
            http,
            wbi_cache: Arc::new(RwLock::new(None)),
        }
    }

    fn live_get(&self, url: &str, cookie: Option<&str>) -> reqwest::RequestBuilder {
        let req = self.http.get(url).header(REFERER, LIVE_REFERER);
        match cookie.map(str::trim).filter(|s| !s.is_empty()) {
            Some(c) => req.header(COOKIE, c),
            None => req,
        }
    }

    fn cached_wbi_keys(&self) -> Option<WbiKeys> {
        let guard = self.wbi_cache.read().ok()?;
        let (keys, fetched_at) = guard.as_ref()?;
        (fetched_at.elapsed() < WBI_CACHE_TTL).then(|| keys.clone())
    }

    fn store_wbi_keys(&self, keys: WbiKeys) {
        if let Ok(mut guard) = self.wbi_cache.write() {
            *guard = Some((keys, Instant::now()));
        }
    }

    async fn fetch_nav_json(&self, cookie: Option<&str>) -> Result<Value, BiliError> {
        let mut req = self
            .http
            .get(NAV_URL)
            .header(REFERER, "https://www.bilibili.com/");
        if let Some(c) = cookie.map(str::trim).filter(|s| !s.is_empty()) {
            req = req.header(COOKIE, c);
        }
        req.send()
            .await
            .map_err(|e| BiliError::Http {
                context: "nav",
                message: e.to_string(),
            })?
            .json::<Value>()
            .await
            .map_err(|e| BiliError::Json {
                context: "nav",
                message: e.to_string(),
            })
    }

    /// Fetch WBI signing keys, serving from the 6-hour in-memory cache when warm.
    pub async fn fetch_wbi_keys(&self, cookie: Option<&str>) -> Result<WbiKeys, BiliError> {
        if let Some(cached) = self.cached_wbi_keys() {
            return Ok(cached);
        }
        let json = self.fetch_nav_json(cookie).await?;
        self.resolve_nav_keys(&json)
    }

    /// Fetch authenticated `uid` (0 if unauthenticated) and fresh/cached [`WbiKeys`]
    /// in at most one `/x/web-interface/nav` request.
    pub async fn fetch_uid_and_wbi(
        &self,
        cookie: Option<&str>,
    ) -> Result<(u64, WbiKeys), BiliError> {
        let has_sess = cookie
            .and_then(|c| extract_cookie_value(c, "SESSDATA"))
            .is_some();
        if !has_sess && let Some(cached) = self.cached_wbi_keys() {
            return Ok((0, cached));
        }

        let json = self.fetch_nav_json(cookie).await?;
        let uid = if has_sess {
            value_as_u64(&json["data"]["mid"]).unwrap_or(0)
        } else {
            0
        };
        Ok((uid, self.resolve_nav_keys(&json)?))
    }

    fn resolve_nav_keys(&self, json: &Value) -> Result<WbiKeys, BiliError> {
        if let Some(keys) = parse_wbi_keys_from_nav_json(json) {
            self.store_wbi_keys(keys.clone());
            return Ok(keys);
        }
        self.cached_wbi_keys().ok_or_else(|| BiliError::Json {
            context: "nav wbi_img",
            message: "missing or invalid wbi_img keys".to_string(),
        })
    }

    /// Fetch danmaku WebSocket token and server `host_list` using WBI-signed `getDanmuInfo`.
    pub async fn get_danmu_info(
        &self,
        room_id: u64,
        cookie: Option<&str>,
    ) -> Result<DanmuInfo, BiliError> {
        if room_id == 0 {
            return Err(BiliError::InvalidInput("room_id must be > 0".to_string()));
        }
        let wbi_keys = self.fetch_wbi_keys(cookie).await?;
        self.get_danmu_info_with_wbi(room_id, cookie, &wbi_keys)
            .await
    }

    /// Fetch `getDanmuInfo` using already-resolved [`WbiKeys`].
    pub async fn get_danmu_info_with_wbi(
        &self,
        room_id: u64,
        cookie: Option<&str>,
        wbi_keys: &WbiKeys,
    ) -> Result<DanmuInfo, BiliError> {
        let params = vec![
            ("id", room_id.to_string()),
            ("type", "0".to_string()),
            ("web_location", "444.8".to_string()),
        ];
        let signed_query = encode_wbi(params, wbi_keys);
        let url = format!("{}?{}", DANMAKU_SERVER_CONF_URL, signed_query);
        let json: Value = self
            .live_get(&url, cookie)
            .send()
            .await
            .map_err(|e| BiliError::Http {
                context: "getDanmuInfo",
                message: e.to_string(),
            })?
            .json()
            .await
            .map_err(|e| BiliError::Json {
                context: "getDanmuInfo",
                message: e.to_string(),
            })?;
        parse_danmu_info_json(&json)
    }

    /// Fetch live gift configuration (global `giftConfig` when `room_id` is `None`,
    /// or room-specific `roomGiftList` when `Some(room_id)`).
    pub async fn fetch_gift_config(
        &self,
        room_id: Option<u64>,
        cookie: Option<&str>,
    ) -> Result<Vec<GiftConfigItem>, BiliError> {
        let req = match room_id {
            Some(rid) => self.room_gift_request(rid, cookie),
            None => self
                .live_get(GIFT_CONFIG_URL, cookie)
                .query(&[("platform", "pc")]),
        };
        Self::load_gift_config(req).await
    }

    fn room_gift_request(&self, room_id: u64, cookie: Option<&str>) -> reqwest::RequestBuilder {
        self.live_get(ROOM_GIFT_LIST_URL, cookie)
            .query(&[("platform", "pc")])
            .query(&[("room_id", room_id)])
    }

    /// Include the current parent and child area for activity-specific gifts.
    pub async fn fetch_room_gift_config_for_area(
        &self,
        room_id: u64,
        area_parent_id: u64,
        area_id: u64,
        cookie: Option<&str>,
    ) -> Result<Vec<GiftConfigItem>, BiliError> {
        let req = self
            .room_gift_request(room_id, cookie)
            .query(&[("area_parent_id", area_parent_id), ("area_id", area_id)]);
        Self::load_gift_config(req).await
    }

    async fn load_gift_config(
        req: reqwest::RequestBuilder,
    ) -> Result<Vec<GiftConfigItem>, BiliError> {
        let json: Value = req
            .send()
            .await
            .map_err(|e| BiliError::Http {
                context: "giftConfig",
                message: e.to_string(),
            })?
            .json()
            .await
            .map_err(|e| BiliError::Json {
                context: "giftConfig",
                message: e.to_string(),
            })?;
        parse_gift_config_json(&json)
    }

    async fn fetch_auth_endpoint(
        &self,
        url: &str,
        referer: &str,
        cookie: &str,
        endpoint: &'static str,
        fallback_mid: u64,
        parser: fn(&Value, u64) -> Option<AuthState>,
    ) -> Result<AuthState, BiliError> {
        let resp = self
            .http
            .get(url)
            .header(COOKIE, cookie)
            .header(REFERER, referer)
            .send()
            .await
            .map_err(|e| BiliError::Http {
                context: endpoint,
                message: e.to_string(),
            })?;
        let json: Value = resp.json().await.map_err(|e| BiliError::Json {
            context: endpoint,
            message: e.to_string(),
        })?;
        parser(&json, fallback_mid).ok_or_else(|| BiliError::Api {
            endpoint,
            code: json["code"].as_i64().unwrap_or(-1),
            message: json["message"]
                .as_str()
                .unwrap_or("unexpected payload")
                .to_string(),
        })
    }

    /// Send a live danmaku text message to `room_id` via `POST /msg/send`.
    pub async fn send_danmaku(
        &self,
        session: &SessionData,
        room_id: u64,
        msg: &str,
    ) -> Result<(), SendDanmakuError> {
        if room_id == 0 {
            return Err(SendDanmakuError::NotConnected);
        }
        if !session.is_valid_format() {
            return Err(SendDanmakuError::NotLoggedIn);
        }

        let trimmed = msg.trim();
        if trimmed.is_empty() {
            return Err(SendDanmakuError::EmptyMessage);
        }
        if trimmed.chars().count() > DANMAKU_MAX_CHARS {
            return Err(SendDanmakuError::MessageTooLong {
                max: DANMAKU_MAX_CHARS,
            });
        }

        let rnd = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            .to_string();
        let room_str = room_id.to_string();
        let csrf = session.bili_jct.trim();
        let body = form_urlencode(&[
            ("bubble", "0"),
            ("msg", trimmed),
            ("color", "16777215"),
            ("mode", "1"),
            ("fontsize", "25"),
            ("rnd", &rnd),
            ("roomid", &room_str),
            ("csrf", csrf),
            ("csrf_token", csrf),
        ]);

        let resp = self
            .http
            .post(MSG_SEND_URL)
            .header(COOKIE, session.to_cookie_header())
            .header(REFERER, format!("https://live.bilibili.com/{}", room_id))
            .header(ORIGIN, "https://live.bilibili.com")
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|e| SendDanmakuError::Network(e.to_string()))?;

        let json: Value = resp
            .json()
            .await
            .map_err(|e| SendDanmakuError::Network(e.to_string()))?;

        parse_send_danmaku_response(&json)
    }

    /// Validate cookies against `x/web-interface/nav`, falling back to `xlive/web-ucenter/user/get_user_info`.
    pub async fn validate_session(&self, session: &SessionData) -> Result<AuthState, BiliError> {
        if !session.is_valid_format() {
            return Ok(AuthState::default());
        }

        let cookie = session.to_cookie_header();
        let fallback_mid = session.dede_user_id.parse().unwrap_or(0);

        match self
            .fetch_auth_endpoint(
                NAV_URL,
                "https://www.bilibili.com/",
                &cookie,
                "nav",
                fallback_mid,
                parse_nav_response,
            )
            .await
        {
            Ok(state) => return Ok(state),
            Err(nav_err) => {
                log::warn!(
                    "Primary Bilibili nav API unavailable ({}), falling back to live user info API",
                    nav_err
                );
            }
        }

        self.fetch_auth_endpoint(
            LIVE_USER_INFO_URL,
            LIVE_REFERER,
            &cookie,
            "live_user_info",
            fallback_mid,
            parse_live_user_info_response,
        )
        .await
    }

    /// Request a fresh QR login URL and key from `passport.bilibili.com`.
    pub async fn generate_qr(&self) -> Result<QrCodeInfo, BiliError> {
        let resp: Value = self
            .http
            .get(QR_GENERATE_URL)
            .header(REFERER, "https://passport.bilibili.com/login")
            .send()
            .await
            .map_err(|e| BiliError::Http {
                context: "qrcode/generate",
                message: e.to_string(),
            })?
            .json()
            .await
            .map_err(|e| BiliError::Json {
                context: "qrcode/generate",
                message: e.to_string(),
            })?;

        parse_qr_generate_response(&resp)
    }

    /// Poll QR scan confirmation status.
    pub async fn poll_qr(&self, qrcode_key: &str) -> Result<QrPollStatus, BiliError> {
        let response = self
            .http
            .get(QR_POLL_URL)
            .query(&[("qrcode_key", qrcode_key)])
            .header(REFERER, "https://passport.bilibili.com/login")
            .send()
            .await
            .map_err(|e| BiliError::Http {
                context: "qrcode/poll",
                message: e.to_string(),
            })?;

        let set_cookies = collect_set_cookies(response.headers());
        let body: Value = response.json().await.map_err(|e| BiliError::Json {
            context: "qrcode/poll",
            message: e.to_string(),
        })?;

        let data = &body["data"];
        Ok(parse_qr_poll_response(
            data["code"].as_i64().unwrap_or(-1),
            data["message"].as_str().unwrap_or(""),
            &set_cookies,
            data["url"].as_str(),
        ))
    }

    /// Fetch the logged-in user's own live room via `Room/getRoomInfoOld`.
    pub async fn fetch_my_room(
        &self,
        session: &SessionData,
        room_uname: &str,
    ) -> Result<Option<RoomQuickItem>, BiliError> {
        let mid = session.dede_user_id.trim();
        if mid.is_empty() {
            return Ok(None);
        }

        let cookie = session.to_cookie_header();
        let resp: Value = self
            .live_get(ROOM_INFO_OLD_URL, Some(&cookie))
            .query(&[("mid", mid)])
            .send()
            .await
            .map_err(|e| BiliError::Http {
                context: "getRoomInfoOld",
                message: e.to_string(),
            })?
            .json()
            .await
            .map_err(|e| BiliError::Json {
                context: "getRoomInfoOld",
                message: e.to_string(),
            })?;

        Ok(parse_my_room_response(&resp, room_uname))
    }

    /// Fetch followed streamers that are currently live.
    pub async fn fetch_following_live(
        &self,
        session: &SessionData,
    ) -> Result<Vec<RoomQuickItem>, BiliError> {
        let cookie = session.to_cookie_header();

        if let Ok(resp) = self
            .live_get(FOLLOWING_FEED_LIST_URL, Some(&cookie))
            .query(&[("page", "1"), ("pagesize", "30")])
            .send()
            .await
            && let Ok(json) = resp.json::<Value>().await
            && let Some(items) = parse_following_feed_list_response(&json)
        {
            return Ok(items);
        }

        let fallback_resp: Value = self
            .live_get(FOLLOWING_LIVE_URL, Some(&cookie))
            .query(&[("page", "1"), ("page_size", "29")])
            .send()
            .await
            .map_err(|e| BiliError::Http {
                context: "following",
                message: e.to_string(),
            })?
            .json()
            .await
            .map_err(|e| BiliError::Json {
                context: "following",
                message: e.to_string(),
            })?;

        Ok(parse_following_live_response(&fallback_resp))
    }

    /// Resolve anchor username from `Master/info` with `getInfoByRoom` fallback.
    pub async fn fetch_anchor_uname(&self, uid: u64, room_id: u64, cookie: Option<&str>) -> String {
        if uid > 0
            && let Ok(resp) = self
                .live_get(MASTER_INFO_URL, cookie)
                .query(&[("uid", uid.to_string())])
                .send()
                .await
            && let Ok(json) = resp.json::<Value>().await
            && let Some(uname) = parse_master_info_uname(&json)
        {
            return uname;
        }

        if let Ok(resp) = self
            .live_get(GET_INFO_BY_ROOM_URL, cookie)
            .query(&[("room_id", room_id.to_string())])
            .send()
            .await
            && let Ok(json) = resp.json::<Value>().await
            && let Some(snap) = parse_get_info_by_room_json(&json, room_id)
            && !snap.uname.is_empty()
        {
            return snap.uname;
        }

        String::new()
    }

    /// Resolve room metadata via `Room/get_info` + anchor `uname`, with `getInfoByRoom` and `room_init` fallbacks.
    pub async fn fetch_room_meta(
        &self,
        input_room_id: u64,
        cookie: Option<&str>,
    ) -> Result<RoomInfoSnapshot, BiliError> {
        let room_str = input_room_id.to_string();

        if let Ok(resp) = self
            .live_get(ROOM_GET_INFO_URL, cookie)
            .query(&[("room_id", &room_str)])
            .send()
            .await
            && let Ok(json) = resp.json::<Value>().await
            && let Some(mut snap) = parse_room_get_info_json(&json, None)
        {
            if snap.uname.is_empty() {
                snap.uname = self
                    .fetch_anchor_uname(snap.uid, snap.room_id, cookie)
                    .await;
            }
            return Ok(snap);
        }

        if let Ok(resp) = self
            .live_get(GET_INFO_BY_ROOM_URL, cookie)
            .query(&[("room_id", &room_str)])
            .send()
            .await
            && let Ok(json) = resp.json::<Value>().await
            && let Some(snap) = parse_get_info_by_room_json(&json, input_room_id)
        {
            return Ok(snap);
        }

        let init_json: Value = self
            .live_get(ROOM_INIT_API_URL, cookie)
            .query(&[("id", &room_str)])
            .send()
            .await
            .map_err(|e| BiliError::Http {
                context: "room_init",
                message: e.to_string(),
            })?
            .json()
            .await
            .map_err(|e| BiliError::Json {
                context: "room_init",
                message: e.to_string(),
            })?;

        parse_room_init_json(&init_json, input_room_id)
    }

    /// Resolve `buvid3` from existing cookies, `x/frontend/finger/spi`, or `data.bilibili.com/v/` `Set-Cookie`.
    pub async fn fetch_buvid3(&self, cookie_str: &str) -> String {
        if let Some(existing) = extract_cookie_value(cookie_str, "buvid3") {
            return existing;
        }

        if let Ok(resp) = self
            .live_get(FINGER_SPI_URL, Some(cookie_str))
            .timeout(Duration::from_secs(3))
            .send()
            .await
            && let Ok(json) = resp.json::<Value>().await
            && let Some(b3) = parse_buvid3_spi_json(&json)
        {
            return b3;
        }

        if let Ok(resp) = self
            .http
            .get(BUVID_FALLBACK_URL)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            && let Some(val) = parse_set_cookie_buvid3(&collect_set_cookies(resp.headers()))
        {
            return val;
        }

        String::new()
    }

    /// Fetch cumulative room total likes via `xlive/web-room/v1/index/getInfoByRoom`.
    pub async fn fetch_room_like_total(&self, room_id: u64, cookie: Option<&str>) -> Option<u64> {
        let req = self
            .live_get(GET_INFO_BY_ROOM_URL, cookie)
            .query(&[("room_id", room_id.to_string())])
            .timeout(Duration::from_secs(3));
        let resp = req.send().await.ok()?;
        let json = resp.json::<Value>().await.ok()?;
        parse_room_like_total_json(&json)
    }

    /// Fetch currently active SuperChats via `av/v1/SuperChat/getMessageList`.
    pub async fn fetch_active_super_chats(
        &self,
        ctx: &RoomContext<'_>,
        cookie: Option<&str>,
    ) -> Vec<EventEnvelope> {
        let req = self
            .live_get(ACTIVE_SUPER_CHAT_URL, cookie)
            .query(&[("room_id", ctx.room_id.to_string())])
            .timeout(Duration::from_secs(3));
        match req.send().await {
            Ok(resp) => match resp.json::<Value>().await {
                Ok(json) => parse_active_super_chats_json(&json, ctx, now_unix_ms()),
                Err(e) => {
                    log::debug!(
                        "Failed to decode active SC list for room {}: {}",
                        ctx.room_id,
                        e
                    );
                    Vec::new()
                }
            },
            Err(e) => {
                log::debug!(
                    "Failed to fetch active SC list for room {}: {}",
                    ctx.room_id,
                    e
                );
                Vec::new()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_does_not_renew_wbi_ttl() {
        let api = BiliApiClient::new();
        let keys = WbiKeys {
            img_key: "a".repeat(32),
            sub_key: "b".repeat(32),
        };
        let original = Instant::now() - Duration::from_secs(1);
        *api.wbi_cache.write().unwrap() = Some((keys.clone(), original));
        assert_eq!(api.resolve_nav_keys(&Value::Null).unwrap(), keys);
        assert_eq!(api.wbi_cache.read().unwrap().as_ref().unwrap().1, original);
        assert!(
            api.resolve_nav_keys(&serde_json::json!({"data":{"wbi_img":{
                "img_url":format!("https://example.org/{}.png",keys.img_key),
                "sub_url":format!("https://example.org/{}.png",keys.sub_key)
            }}}))
            .is_ok()
        );
        assert!(api.wbi_cache.read().unwrap().as_ref().unwrap().1 > original);
    }
}
