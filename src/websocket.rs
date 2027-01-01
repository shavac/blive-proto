//! Managed Bilibili live WebSocket session over `rustls` + `tungstenite`.
//!
//! HTTP handshake (`buvid3`, WBI keys, `getDanmuInfo`) runs asynchronously via [`BiliApiClient`]
//! (no `reqwest::blocking`, safe inside Tokio runtimes), and WSS connections iterate through
//! the full `host_list` with automatic failover.

use crate::api::BiliApiClient;
use crate::auth::SessionData;
use crate::commands::append_cookie_kv;
use crate::error::{BiliError, FrameError};
use crate::frame::{
    FrameLimits, Operation, decode_bili_frames_with_limits, make_auth_packet, make_packet,
};
use crate::models::{AuthMessage, DanmuServer};
use rustls::{ClientConfig, ClientConnection, OwnedTrustAnchor, RootCertStore, StreamOwned};
use serde_json::Value;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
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

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

fn connect_single_server(
    server: &DanmuServer,
    tls_cfg: &Arc<ClientConfig>,
    handshake_timeout: Duration,
) -> Result<RustlsWs, BiliError> {
    let addr = format!("{}:{}", server.host, server.wss_port);
    let mut last_error = None;
    let tcp = (server.host.as_str(), server.wss_port)
        .to_socket_addrs()?
        .find_map(
            |address| match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
                Ok(tcp) => Some(tcp),
                Err(err) => {
                    last_error = Some(err);
                    None
                }
            },
        )
        .ok_or_else(|| {
            BiliError::WebSocket(format!(
                "TCP connect to {addr} failed: {}",
                last_error.map_or_else(|| "no addresses".into(), |err| err.to_string())
            ))
        })?;
    tcp.set_read_timeout(Some(handshake_timeout))?;
    tcp.set_write_timeout(Some(WRITE_TIMEOUT))?;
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
    with_host_list(host_list, HANDSHAKE_TIMEOUT, Ok)
}

fn with_host_list<T>(
    host_list: &[DanmuServer],
    handshake_timeout: Duration,
    mut finish: impl FnMut(RustlsWs) -> Result<T, BiliError>,
) -> Result<T, BiliError> {
    let tls_cfg = build_rustls_config();
    let fallback = [DanmuServer::default()];
    let candidates = if host_list.is_empty() {
        &fallback[..]
    } else {
        host_list
    };

    let mut last_err = None;
    for server in candidates {
        match connect_single_server(server, &tls_cfg, handshake_timeout).and_then(&mut finish) {
            Ok(session) => return Ok(session),
            // A definitive rejection applies to the same credentials on every server.
            Err(err @ BiliError::Frame(FrameError::AuthRejected { .. })) => return Err(err),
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

fn decode_message(
    bytes: &[u8],
    out: &mut Vec<Value>,
    limits: FrameLimits,
) -> Result<bool, BiliError> {
    let result = decode_bili_frames_with_limits(bytes, out, limits);
    if let Some(err) = result.errors.into_iter().next() {
        return Err(err.into());
    }
    Ok(result.auth_ack)
}

fn authenticate<S: std::io::Read + std::io::Write>(
    ws: &mut WebSocket<S>,
    socket: impl Fn(&S) -> &TcpStream,
    auth_pkt: Vec<u8>,
    limits: FrameLimits,
) -> Result<Vec<Value>, BiliError> {
    ws.send(Message::Binary(auth_pkt))
        .map_err(|e| BiliError::WebSocket(format!("Send AUTH failed: {e}")))?;
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(BiliError::WebSocket("AUTH timeout".into()));
        }
        socket(ws.get_ref()).set_read_timeout(Some(remaining))?;
        match ws
            .read()
            .map_err(|e| BiliError::WebSocket(format!("AUTH read failed: {e}")))?
        {
            Message::Binary(bytes) => {
                let mut pending = Vec::new();
                if !decode_message(&bytes, &mut pending, limits)? {
                    return Err(FrameError::InvalidAuthReply.into());
                }
                ws.send(Message::Binary(make_packet("{}", Operation::Heartbeat)))
                    .map_err(|e| {
                        BiliError::WebSocket(format!("Send initial HEARTBEAT failed: {e}"))
                    })?;
                return Ok(pending);
            }
            Message::Ping(_) | Message::Pong(_) => continue,
            _ => return Err(FrameError::InvalidAuthReply.into()),
        }
    }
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
/// `rustls` WSS transport with `host_list` failover, and 30-second heartbeats.
pub struct LiveWsSession {
    ws: RustlsWs,
    room_id: u64,
    cookie_str: String,
    read_timeout: Duration,
    last_heartbeat: Instant,
    has_buvid: bool,
    frame_limits: FrameLimits,
    pending: Vec<Value>,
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
        Self::establish(
            api,
            room_id,
            cookie_str,
            read_timeout,
            FrameLimits::default(),
        )
        .await
    }

    async fn establish(
        api: &BiliApiClient,
        room_id: u64,
        cookie_str: &str,
        read_timeout: Duration,
        frame_limits: FrameLimits,
    ) -> Result<Self, BiliError> {
        if read_timeout.is_zero() {
            return Err(BiliError::InvalidInput(
                "read_timeout must be positive".into(),
            ));
        }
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
        tokio::task::spawn_blocking(move || {
            let (ws, pending) =
                with_host_list(&danmu_info.host_list, HANDSHAKE_TIMEOUT, |mut ws| {
                    let pending = authenticate(
                        &mut ws,
                        StreamOwned::get_ref,
                        auth_pkt.clone(),
                        frame_limits,
                    )?;
                    ws.get_ref()
                        .get_ref()
                        .set_read_timeout(Some(read_timeout))?;
                    Ok((ws, pending))
                })?;
            Ok(Self {
                ws,
                room_id,
                cookie_str: effective_cookie,
                read_timeout,
                last_heartbeat: Instant::now(),
                has_buvid: buvid_opt.is_some(),
                frame_limits,
                pending,
            })
        })
        .await
        .map_err(|err| BiliError::WebSocket(format!("connection task failed: {err}")))?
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
        let next = Self::establish(
            api,
            self.room_id,
            &self.cookie_str,
            self.read_timeout,
            self.frame_limits,
        )
        .await?;
        let mut old = std::mem::replace(self, next);
        tokio::task::spawn_blocking(move || old.close());
        Ok(())
    }

    /// Blocking call. Maintain the 30-second heartbeat and read into `out_jsons`.
    /// On a frame error, valid messages decoded from the batch remain in `out_jsons`.
    pub fn poll_next(&mut self, out_jsons: &mut Vec<Value>) -> Result<LiveWsPoll, BiliError> {
        out_jsons.clear();
        if self.last_heartbeat.elapsed() >= Duration::from_secs(30) {
            self.ws
                .send(Message::Binary(make_packet("{}", Operation::Heartbeat)))
                .map_err(|e| BiliError::WebSocket(format!("Send HEARTBEAT failed: {}", e)))?;
            self.last_heartbeat = Instant::now();
        }

        if !self.pending.is_empty() {
            out_jsons.append(&mut self.pending);
            return Ok(LiveWsPoll::Packets);
        }
        match self.ws.read() {
            Ok(Message::Binary(bytes)) => {
                decode_message(&bytes, out_jsons, self.frame_limits)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use tungstenite::protocol::Role;

    #[test]
    fn stalled_tls_handshake_reaches_next_host() {
        let listeners = [0, 1].map(|_| TcpListener::bind("127.0.0.1:0").unwrap());
        let servers = listeners.each_ref().map(|listener| DanmuServer {
            host: "127.0.0.1".into(),
            wss_port: listener.local_addr().unwrap().port(),
            ..Default::default()
        });
        // Both listeners accept TCP in the OS backlog but never answer TLS.
        let (done, wait) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = with_host_list(&servers, Duration::from_millis(80), Ok);
            done.send(result.is_err()).unwrap();
        });
        assert!(wait.recv_timeout(Duration::from_secs(5)).unwrap());
        worker.join().unwrap();
        for listener in listeners {
            listener.set_nonblocking(true).unwrap();
            listener
                .accept()
                .expect("each host should have been attempted");
        }
    }

    #[test]
    fn only_successful_auth_sends_heartbeat_and_preserves_commands() {
        for code in [0, -101] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut server = WebSocket::from_raw_socket(peer, Role::Server, None);
            let mut client = WebSocket::from_raw_socket(tcp, Role::Client, None);
            let mut reply = make_packet(
                &serde_json::json!({"code":code}).to_string(),
                Operation::AuthReply,
            );
            let mut packet = make_packet(r#"{"cmd":"LIVE"}"#, Operation::Message);
            packet[7] = 0;
            reply.extend(packet);
            server.send(Message::Binary(reply)).unwrap();
            let auth = make_packet("{}", Operation::Auth);
            let result = authenticate(
                &mut client,
                |socket| socket,
                auth.clone(),
                FrameLimits::default(),
            );
            drop(client);
            assert_eq!(server.read().unwrap(), Message::Binary(auth));
            if code == 0 {
                assert_eq!(result.unwrap(), [serde_json::json!({"cmd":"LIVE"})]);
                assert_eq!(
                    server.read().unwrap(),
                    Message::Binary(make_packet("{}", Operation::Heartbeat))
                );
            } else {
                assert!(matches!(
                    result,
                    Err(BiliError::Frame(FrameError::AuthRejected { code: -101 }))
                ));
                assert!(server.read().is_err());
            }
        }
    }
}
