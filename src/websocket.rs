//! Managed Bilibili live WebSocket session over pure `rustls` + `tungstenite`.
//!
//! HTTP handshake (`buvid3`, WBI keys, `getDanmuInfo`) runs asynchronously via [`BiliApiClient`]
//! (no `reqwest::blocking`, safe inside Tokio runtimes), and WSS connections iterate through
//! the full `host_list` with automatic failover.

pub use crate::frame::{
    FrameDecodeResult, FrameLimits, Operation, decode_bili_frames, decode_bili_frames_with_limits,
    get_msg_header, make_auth_packet, make_packet,
};

use crate::api::BiliApiClient;
use crate::auth::SessionData;
use crate::commands::append_cookie_kv;
use crate::error::BiliError;
use crate::models::{AuthMessage, DanmuServer};
use rustls::{ClientConfig, ClientConnection, OwnedTrustAnchor, RootCertStore, StreamOwned};
use serde_json::Value;
use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket, client};
use url::Url;

type RustlsWs = WebSocket<StreamOwned<ClientConnection, TcpStream>>;

fn build_rustls_config() -> Arc<ClientConfig> {
    let mut root_store = RootCertStore::empty();
    root_store.add_trust_anchors(webpki_roots::TLS_SERVER_ROOTS.iter().map(|ta| {
        OwnedTrustAnchor::from_subject_spki_name_constraints(
            ta.subject,
            ta.spki,
            ta.name_constraints,
        )
    }));
    let config = ClientConfig::builder()
        .with_safe_defaults()
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Arc::new(config)
}

fn connect_single_server(
    server: &DanmuServer,
    tls_cfg: &Arc<ClientConfig>,
) -> Result<RustlsWs, BiliError> {
    let addr = format!("{}:{}", server.host, server.wss_port);
    let tcp = TcpStream::connect(&addr)
        .map_err(|e| BiliError::WebSocket(format!("TCP connect to {} failed: {}", addr, e)))?;
    let server_name = rustls::ServerName::try_from(server.host.as_str())
        .map_err(|_| BiliError::Tls(format!("invalid TLS server name '{}'", server.host)))?;
    let conn = ClientConnection::new(Arc::clone(tls_cfg), server_name)
        .map_err(|e| BiliError::Tls(format!("TLS init failed for {}: {}", server.host, e)))?;
    let tls_stream = StreamOwned::new(conn, tcp);
    let ws_url = Url::parse(&format!("wss://{}:{}/sub", server.host, server.wss_port))
        .map_err(|e| BiliError::InvalidInput(format!("invalid websocket url: {}", e)))?;
    let (ws, _resp) = client(ws_url, tls_stream)
        .map_err(|e| BiliError::WebSocket(format!("WS handshake to {} failed: {}", addr, e)))?;
    Ok(ws)
}

/// Connect to the first reachable server in `host_list`, failing over through all entries.
pub fn connect_host_list(host_list: &[DanmuServer]) -> Result<RustlsWs, BiliError> {
    let tls_cfg = build_rustls_config();
    let fallback = [DanmuServer::default()];
    let candidates = if host_list.is_empty() {
        &fallback[..]
    } else {
        host_list
    };

    let mut last_err = None;
    for server in candidates {
        match connect_single_server(server, &tls_cfg) {
            Ok(ws) => return Ok(ws),
            Err(err) => {
                log::warn!(
                    "Failed to connect to Bilibili danmaku host {}:{}: {}",
                    server.host,
                    server.wss_port,
                    err
                );
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| BiliError::WebSocket("no danmaku host available".to_string())))
}

/// Outcome of polling a managed [`LiveWsSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveWsPoll {
    /// Decoded one or more JSON command packets into `out_jsons` (or processed a control frame).
    Packets,
    /// Socket read timed out without new frames; caller may check cancellation and poll again.
    Timeout,
    /// Remote peer closed the WebSocket connection cleanly.
    Closed,
}

/// Managed Bilibili live WebSocket session using async HTTP handshake ([`BiliApiClient`]),
/// pure `rustls` WSS transport with `host_list` failover, and 30-second heartbeats.
pub struct LiveWsSession {
    ws: RustlsWs,
    room_id: u64,
    cookie_str: String,
    read_timeout: Duration,
    last_heartbeat: Instant,
    has_buvid: bool,
    frame_limits: FrameLimits,
}

impl LiveWsSession {
    /// Connect and authenticate to `room_id` using the async [`BiliApiClient`] for HTTP handshake.
    pub async fn connect(
        api: &BiliApiClient,
        room_id: u64,
        session: Option<&SessionData>,
        read_timeout: Duration,
    ) -> Result<Self, BiliError> {
        let cookie_str = session
            .map(SessionData::to_cookie_header)
            .unwrap_or_default();
        Self::connect_with_cookie(api, room_id, &cookie_str, read_timeout).await
    }

    /// Connect and authenticate to `room_id` with a raw cookie header string.
    pub async fn connect_with_cookie(
        api: &BiliApiClient,
        room_id: u64,
        cookie_str: &str,
        read_timeout: Duration,
    ) -> Result<Self, BiliError> {
        let (ws, has_buvid, effective_cookie) =
            Self::establish(api, room_id, cookie_str, read_timeout).await?;
        Ok(Self {
            ws,
            room_id,
            cookie_str: effective_cookie,
            read_timeout,
            last_heartbeat: Instant::now(),
            has_buvid,
            frame_limits: FrameLimits::default(),
        })
    }

    async fn establish(
        api: &BiliApiClient,
        room_id: u64,
        cookie_str: &str,
        read_timeout: Duration,
    ) -> Result<(RustlsWs, bool, String), BiliError> {
        if room_id == 0 {
            return Err(BiliError::InvalidInput("room_id must be > 0".to_string()));
        }

        let resolved_buvid = api.fetch_buvid3(cookie_str).await;
        let effective_cookie = append_cookie_kv(cookie_str, "buvid3", &resolved_buvid);
        let cookie_opt = (!effective_cookie.trim().is_empty()).then_some(effective_cookie.as_str());

        let (uid, wbi_keys) = api.fetch_uid_and_wbi(cookie_opt).await?;
        let danmu_info = api
            .get_danmu_info_with_wbi(room_id, cookie_opt, &wbi_keys)
            .await?;

        let mut ws = connect_host_list(&danmu_info.host_list)?;
        if let Err(e) = ws.get_ref().get_ref().set_read_timeout(Some(read_timeout)) {
            log::warn!("Failed to set read timeout on Bilibili WS socket: {}", e);
        }

        let buvid_opt = (!resolved_buvid.is_empty()).then_some(resolved_buvid);
        let auth_msg = AuthMessage {
            uid,
            roomid: room_id,
            protover: 3,
            platform: "web".to_string(),
            type_: 2,
            key: danmu_info.token,
            buvid: buvid_opt.clone(),
        };
        let auth_pkt = make_auth_packet(&auth_msg)?;
        ws.send(Message::Binary(auth_pkt))
            .map_err(|e| BiliError::WebSocket(format!("Send AUTH failed: {}", e)))?;

        Ok((ws, buvid_opt.is_some(), effective_cookie))
    }

    /// Override frame decompression and recursion safety bounds.
    pub fn set_frame_limits(&mut self, limits: FrameLimits) {
        self.frame_limits = limits;
    }

    /// Whether a non-empty `buvid3` token was included in the WebSocket AUTH handshake.
    pub fn has_buvid(&self) -> bool {
        self.has_buvid
    }

    /// Re-authenticate and reconnect using a fresh `getDanmuInfo` token and `host_list` failover.
    pub async fn reconnect(&mut self, api: &BiliApiClient) -> Result<(), BiliError> {
        let _ = self.ws.close(None);
        let (ws, has_buvid, effective_cookie) =
            Self::establish(api, self.room_id, &self.cookie_str, self.read_timeout).await?;
        self.ws = ws;
        self.has_buvid = has_buvid;
        self.cookie_str = effective_cookie;
        self.last_heartbeat = Instant::now();
        Ok(())
    }

    /// Maintain the 30-second heartbeat and read the next frame into `out_jsons`.
    pub fn poll_next(&mut self, out_jsons: &mut Vec<Value>) -> Result<LiveWsPoll, BiliError> {
        out_jsons.clear();
        if self.last_heartbeat.elapsed() >= Duration::from_secs(30) {
            self.ws
                .send(Message::Binary(make_packet("{}", Operation::Heartbeat)))
                .map_err(|e| BiliError::WebSocket(format!("Send HEARTBEAT failed: {}", e)))?;
            self.last_heartbeat = Instant::now();
        }

        match self.ws.read() {
            Ok(Message::Binary(bytes)) => {
                let res = decode_bili_frames_with_limits(&bytes, out_jsons, self.frame_limits);
                if res.auth_ack {
                    self.ws
                        .send(Message::Binary(make_packet("{}", Operation::Heartbeat)))
                        .map_err(|e| {
                            BiliError::WebSocket(format!("Send initial HEARTBEAT failed: {}", e))
                        })?;
                    self.last_heartbeat = Instant::now();
                }
                Ok(LiveWsPoll::Packets)
            }
            Ok(Message::Close(_)) => Ok(LiveWsPoll::Closed),
            Ok(_) => Ok(LiveWsPoll::Timeout),
            Err(tungstenite::Error::Io(ref e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                Ok(LiveWsPoll::Timeout)
            }
            Err(e) => Err(BiliError::WebSocket(format!("WS read error: {}", e))),
        }
    }

    /// Gracefully close the underlying WebSocket stream.
    pub fn close(&mut self) {
        let _ = self.ws.close(None);
    }
}
