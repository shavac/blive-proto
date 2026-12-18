//! Stateless authentication, session cookie, QR login, danmaku send response, and WBI signing helpers.
//!
//! This module has zero network dependencies and works in `--no-default-features` offline mode.

use crate::commands::{extract_cookie_value, value_as_u64};
use crate::error::{BiliError, SendDanmakuError};
use crate::models::AuthState;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// Unified desktop browser User-Agent used across all Bilibili HTTP and handshake requests.
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub const UID_INIT_URL: &str = "https://api.bilibili.com/x/web-interface/nav";
pub const BUVID_INIT_URL: &str = "https://data.bilibili.com/v/";
pub const ROOM_INIT_URL: &str =
    "https://api.live.bilibili.com/xlive/web-room/v1/index/getInfoByRoom";
pub const DANMAKU_SERVER_CONF_URL: &str =
    "https://api.live.bilibili.com/xlive/web-room/v1/index/getDanmuInfo";

/// Bilibili session cookies (`SESSDATA`, `bili_jct`, `DedeUserID`, optional `buvid3`/`buvid4`)
/// and cached profile metadata.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SessionData {
    #[serde(rename = "SESSDATA", alias = "sessdata")]
    pub sessdata: String,
    #[serde(rename = "bili_jct", alias = "biliJct")]
    pub bili_jct: String,
    #[serde(rename = "DedeUserID", alias = "dede_user_id")]
    pub dede_user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buvid3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub buvid4: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uname: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub face: String,
}

impl SessionData {
    pub fn is_valid_format(&self) -> bool {
        !self.sessdata.trim().is_empty()
            && !self.bili_jct.trim().is_empty()
            && !self.dede_user_id.trim().is_empty()
    }

    pub fn to_cookie_header(&self) -> String {
        let mut parts = vec![
            format!("SESSDATA={}", self.sessdata.trim()),
            format!("bili_jct={}", self.bili_jct.trim()),
            format!("DedeUserID={}", self.dede_user_id.trim()),
        ];
        if let Some(b3) = self
            .buvid3
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("buvid3={}", b3));
        }
        if let Some(b4) = self
            .buvid4
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(format!("buvid4={}", b4));
        }
        parts.join("; ")
    }

    fn set_cookie_field(&mut self, key: &str, value: String) {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return;
        }
        match key.trim() {
            "SESSDATA" => self.sessdata = trimmed.to_string(),
            "bili_jct" => self.bili_jct = trimmed.to_string(),
            "DedeUserID" => self.dede_user_id = trimmed.to_string(),
            "buvid3" => self.buvid3 = Some(trimmed.to_string()),
            "buvid4" => self.buvid4 = Some(trimmed.to_string()),
            _ => {}
        }
    }

    /// Extract session cookies from HTTP `Set-Cookie` header values.
    pub fn from_set_cookie_headers(headers: &[String]) -> Option<Self> {
        let mut session = Self::default();
        for h in headers {
            if let Some(kv) = h.split(';').next()
                && let Some((k, v)) = kv.split_once('=')
            {
                session.set_cookie_field(k, v.to_string());
            }
        }
        session.is_valid_format().then_some(session)
    }

    /// Fallback extractor parsing `SESSDATA`, `bili_jct`, `DedeUserID` from QR poll `data.url` query params.
    pub fn from_login_url(login_url: &str) -> Option<Self> {
        let parsed = url::Url::parse(login_url).ok()?;
        let mut session = Self::default();
        for (k, v) in parsed.query_pairs() {
            session.set_cookie_field(&k, v.into_owned());
        }
        session.is_valid_format().then_some(session)
    }
}

/// QR login poll FSM states returned by `passport.bilibili.com/x/passport-login/web/qrcode/poll`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QrPollStatus {
    Waiting,
    Scanned,
    Expired,
    Success(SessionData),
    Error(String),
}

pub fn parse_qr_poll_response(
    code: i64,
    message: &str,
    set_cookies: &[String],
    fallback_url: Option<&str>,
) -> QrPollStatus {
    match code {
        0 => SessionData::from_set_cookie_headers(set_cookies)
            .or_else(|| fallback_url.and_then(SessionData::from_login_url))
            .map(QrPollStatus::Success)
            .unwrap_or_else(|| {
                QrPollStatus::Error(
                    "Missing SESSDATA/bili_jct/DedeUserID in Set-Cookie and login URL".to_string(),
                )
            }),
        86101 => QrPollStatus::Waiting,
        86090 => QrPollStatus::Scanned,
        86038 => QrPollStatus::Expired,
        other => QrPollStatus::Error(format!("Bilibili QR poll code {}: {}", other, message)),
    }
}

fn parse_auth_profile(data: &Value, id_key: &str, fallback_mid: u64) -> Option<AuthState> {
    let uname = data["uname"].as_str().unwrap_or("").trim().to_string();
    if uname.is_empty() {
        return None;
    }
    Some(AuthState {
        is_login: true,
        uname,
        mid: value_as_u64(&data[id_key]).unwrap_or(fallback_mid),
        face: data["face"].as_str().unwrap_or("").trim().to_string(),
    })
}

/// Parses `https://api.bilibili.com/x/web-interface/nav` JSON into an [`AuthState`].
/// Returns `None` on transient/risk-control errors (e.g. `-412`) so fallback APIs can run.
pub fn parse_nav_response(resp: &Value, fallback_mid: u64) -> Option<AuthState> {
    let code = resp["code"].as_i64().unwrap_or(-1);
    let is_login = resp["data"]["isLogin"].as_bool();
    if code == 0 && is_login == Some(true) {
        return parse_auth_profile(&resp["data"], "mid", fallback_mid);
    }
    if code == -101 || (code == 0 && is_login == Some(false)) {
        return Some(AuthState::default());
    }
    None
}

/// Parses `https://api.live.bilibili.com/xlive/web-ucenter/user/get_user_info` JSON into an [`AuthState`].
/// Returns `None` on transient/risk-control errors so cached auth state is preserved.
pub fn parse_live_user_info_response(resp: &Value, fallback_mid: u64) -> Option<AuthState> {
    match resp["code"].as_i64().unwrap_or(-1) {
        0 => parse_auth_profile(&resp["data"], "uid", fallback_mid),
        -101 => Some(AuthState::default()),
        _ => None,
    }
}

/// Maximum character count allowed per sent Bilibili live danmaku message.
pub const DANMAKU_MAX_CHARS: usize = 40;

/// Encode key-value pairs as `application/x-www-form-urlencoded` using `url::form_urlencoded`.
pub fn form_urlencode(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for &(k, v) in pairs {
        serializer.append_pair(k, v);
    }
    serializer.finish()
}

/// Parses `https://api.live.bilibili.com/msg/send` JSON into `Ok(())` or a typed [`SendDanmakuError`].
pub fn parse_send_danmaku_response(resp: &Value) -> Result<(), SendDanmakuError> {
    let code = resp["code"].as_i64().unwrap_or(-1);
    let msg_field = resp["msg"].as_str().unwrap_or("").trim();
    let message_field = resp["message"].as_str().unwrap_or("").trim();
    let detail = if !message_field.is_empty() {
        message_field
    } else {
        msg_field
    };

    match code {
        0 => {
            if msg_field.is_empty() {
                return Ok(());
            }
            match msg_field {
                "f" | "k" | "fire" => Err(SendDanmakuError::Rejected(format!(
                    "filtered ({})",
                    msg_field
                ))),
                "msg in 1s" | "max limit exceeded" => {
                    Err(SendDanmakuError::RateLimited(msg_field.to_string()))
                }
                other => Err(SendDanmakuError::Rejected(other.to_string())),
            }
        }
        -101 | -111 => Err(SendDanmakuError::AuthExpired(if detail.is_empty() {
            format!("code {}", code)
        } else {
            detail.to_string()
        })),
        10030 | 10031 => Err(SendDanmakuError::RateLimited(detail.to_string())),
        other => Err(SendDanmakuError::Rejected(if detail.is_empty() {
            format!("code {}", other)
        } else {
            detail.to_string()
        })),
    }
}

/// Validate explicit Bilibili cookies and fail with a typed error when missing.
pub fn resolve_cookies(provided_cookie: Option<&str>) -> Result<String, BiliError> {
    if let Some(cookie) = provided_cookie
        && extract_cookie_value(cookie, "SESSDATA").is_some_and(|v| v != "dummy_sessdata")
    {
        return Ok(cookie.to_string());
    }
    Err(BiliError::AuthRequired(
        "No valid explicit cookies supplied".to_string(),
    ))
}

/// WBI signing keys extracted from `x/web-interface/nav` (`data.wbi_img`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WbiKeys {
    pub img_key: String,
    pub sub_key: String,
}

const MIXIN_KEY_ENC_TAB: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

fn take_filename(url: &str) -> Option<String> {
    url.rsplit_once('/')
        .and_then(|(_, s)| s.rsplit_once('.'))
        .map(|(s, _)| s.to_string())
        .filter(|s| !s.is_empty())
}

/// Extract [`WbiKeys`] from a `/x/web-interface/nav` JSON response.
pub fn parse_wbi_keys_from_nav_json(nav: &Value) -> Option<WbiKeys> {
    let wbi = nav.get("data")?.get("wbi_img")?;
    let img_key = take_filename(wbi.get("img_url")?.as_str()?)?;
    let sub_key = take_filename(wbi.get("sub_url")?.as_str()?)?;
    if img_key.len() + sub_key.len() < 64 {
        return None;
    }
    Some(WbiKeys { img_key, sub_key })
}

fn get_mixin_key(orig: &[u8]) -> String {
    MIXIN_KEY_ENC_TAB
        .iter()
        .take(32)
        .filter_map(|&i| orig.get(i).map(|&b| b as char))
        .collect()
}

fn wbi_url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else if !"!'()*".contains(c) {
            for b in c.encode_utf8(&mut [0; 4]).bytes() {
                out.push_str(&format!("%{:02X}", b));
            }
        }
    }
    out
}

/// Sign query parameters with WBI (`wts` + `w_rid`) using the current Unix timestamp.
pub fn encode_wbi(params: Vec<(&str, String)>, keys: &WbiKeys) -> String {
    let cur_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|t| t.as_secs())
        .unwrap_or(0);
    encode_wbi_at(params, keys, cur_time)
}

/// Sign query parameters with WBI (`wts` + `w_rid`) at an explicit Unix timestamp.
pub fn encode_wbi_at(mut params: Vec<(&str, String)>, keys: &WbiKeys, timestamp: u64) -> String {
    let combined = format!("{}{}", keys.img_key, keys.sub_key);
    let mixin_key = get_mixin_key(combined.as_bytes());
    params.push(("wts", timestamp.to_string()));
    params.sort_by(|a, b| a.0.cmp(b.0));
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", wbi_url_encode(k), wbi_url_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let web_sign = format!("{:x}", md5::compute(format!("{}{}", query, mixin_key)));
    format!("{}&w_rid={}", query, web_sign)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_keys() -> WbiKeys {
        WbiKeys {
            img_key: "7cd084941338484aae1ad9425b84077c".to_string(),
            sub_key: "4932caff0ff746eab6f01bf08b70ac45".to_string(),
        }
    }

    #[test]
    fn test_encode_wbi_with_known_values() {
        let params = vec![
            ("foo", "114".to_string()),
            ("bar", "514".to_string()),
            ("zab", "1919810".to_string()),
        ];
        assert_eq!(
            encode_wbi_at(params, &sample_keys(), 1702204169),
            "bar=514&foo=114&wts=1702204169&zab=1919810&w_rid=8f6f2b5b3d485fe1886cec6a0be8c5d4"
        );
    }

    #[test]
    fn test_bilibili_danmu_url_signatures() {
        let cases = [
            (1751072897_u64, "d1e619744b4977f88ed67524a1f567cc"),
            (1748311635_u64, "fa20533eb27334ba6f2ec7263721319a"),
            (1748312554_u64, "30f250e8abd9effea1bcb88aab416507"),
        ];
        let keys = sample_keys();
        for (ts, expected_w_rid) in cases {
            let params = vec![
                ("id", "24779526".to_string()),
                ("type", "0".to_string()),
                ("web_location", "444.8".to_string()),
            ];
            let result = encode_wbi_at(params, &keys, ts);
            assert_eq!(
                result,
                format!(
                    "id=24779526&type=0&web_location=444.8&wts={}&w_rid={}",
                    ts, expected_w_rid
                )
            );
        }
    }

    #[test]
    fn test_session_data_cookies_with_buvid() {
        let cookies = vec![
            "SESSDATA=s123; Path=/; HttpOnly".to_string(),
            "bili_jct=j456; Path=/".to_string(),
            "DedeUserID=998877; Path=/".to_string(),
            "buvid3=B3-VAL; Path=/".to_string(),
        ];
        let s = SessionData::from_set_cookie_headers(&cookies).unwrap();
        assert_eq!(s.buvid3.as_deref(), Some("B3-VAL"));
        assert_eq!(
            s.to_cookie_header(),
            "SESSDATA=s123; bili_jct=j456; DedeUserID=998877; buvid3=B3-VAL"
        );

        let login_url = "https://passport.biligame.com/x/passport-login/web/crossDomain?DedeUserID=123456&SESSDATA=val1%2Cval2%2A&bili_jct=csrf999";
        let parsed = SessionData::from_login_url(login_url).unwrap();
        assert_eq!(parsed.sessdata, "val1,val2*");
        assert_eq!(parsed.bili_jct, "csrf999");
    }

    #[test]
    fn test_form_urlencode_and_send_danmaku_errors() {
        let encoded = form_urlencode(&[("msg", "hello 弹幕+100%&!"), ("csrf", "abc_123-XYZ.~")]);
        assert!(encoded.contains("msg=hello+%E5%BC%B9%E5%B9%95%2B100%25%26%21"));
        assert!(encoded.contains("csrf=abc_123-XYZ."));

        assert_eq!(
            parse_send_danmaku_response(&serde_json::json!({"code": 0, "msg": ""})),
            Ok(())
        );
        assert_eq!(
            parse_send_danmaku_response(&serde_json::json!({"code": -101, "message": "未登录"})),
            Err(SendDanmakuError::AuthExpired("未登录".to_string()))
        );
        assert_eq!(
            parse_send_danmaku_response(&serde_json::json!({"code": 10030, "message": "频率过快"})),
            Err(SendDanmakuError::RateLimited("频率过快".to_string()))
        );
    }
}
