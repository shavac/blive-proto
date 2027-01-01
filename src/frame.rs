//! Bilibili live binary WebSocket frame encoder & panic-free bounded decoder.
//!
//! Uses pure-Rust `flate2` (`miniz_oxide`) and `brotli-decompressor` with zero C/native
//! dependencies and works in `--no-default-features` offline mode.

use crate::error::{BiliError, FrameError};
use crate::models::{AuthMessage, MsgHead};
use brotli_decompressor::Decompressor as BrotliDecompressor;
use flate2::read::ZlibDecoder;
use serde_json::Value;
use std::io::Read as _;

/// Default maximum decompressed bytes per decode call (16 MiB).
pub const DEFAULT_MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum nested frame recursion depth.
pub const DEFAULT_MAX_RECURSION_DEPTH: usize = 8;

/// Maximum number of frames across all layers of one decode call.
pub const MAX_FRAMES_PER_DECODE: usize = 16_384;

/// Safety bounds applied during binary frame decompression and recursive unpacking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameLimits {
    /// Shared across sibling and nested compressed frames.
    pub max_decompressed_bytes: usize,
    pub max_recursion_depth: usize,
}

impl Default for FrameLimits {
    fn default() -> Self {
        Self {
            max_decompressed_bytes: DEFAULT_MAX_DECOMPRESSED_BYTES,
            max_recursion_depth: DEFAULT_MAX_RECURSION_DEPTH,
        }
    }
}

/// Bilibili live WebSocket binary protocol operation codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Operation {
    Heartbeat = 2,
    HeartbeatReply = 3,
    Message = 5,
    Auth = 7,
    AuthReply = 8,
}

/// Summary produced by [`decode_bili_raw_frames`] and [`decode_bili_frames`].
#[derive(Default, Debug, PartialEq, Eq)]
pub struct FrameDecodeResult {
    pub auth_ack: bool,
    pub popularity: Option<u32>,
    /// Decode errors. Structural errors stop the batch and preserve earlier payloads.
    pub errors: Vec<FrameError>,
}

/// Encode a Bilibili binary WebSocket packet with a 16-byte big-endian header.
pub fn make_packet(body: &str, op: Operation) -> Vec<u8> {
    let serialized = serde_json::from_str::<Value>(body)
        .map(|json| json.to_string())
        .unwrap_or_else(|_| body.to_string());
    let body_content = serialized.as_bytes();
    let pack_len = (16 + body_content.len()) as u32;
    let mut res = Vec::with_capacity(pack_len as usize);
    res.extend_from_slice(&pack_len.to_be_bytes());
    res.extend_from_slice(&16_u16.to_be_bytes());
    res.extend_from_slice(&1_u16.to_be_bytes());
    res.extend_from_slice(&(op as u32).to_be_bytes());
    res.extend_from_slice(&1_u32.to_be_bytes());
    res.extend_from_slice(body_content);
    res
}

/// Serialize an [`AuthMessage`] into a Bilibili `Operation::Auth` binary packet.
pub fn make_auth_packet(auth: &AuthMessage) -> Result<Vec<u8>, BiliError> {
    let body = serde_json::to_string(auth).map_err(|e| BiliError::Json {
        context: "auth packet serialize",
        message: e.to_string(),
    })?;
    Ok(make_packet(&body, Operation::Auth))
}

/// Parse the 16-byte big-endian Bilibili frame header.
pub fn get_msg_header(buf: &[u8]) -> MsgHead {
    let mut hdr = [0u8; 16];
    let len = buf.len().min(16);
    hdr[..len].copy_from_slice(&buf[..len]);
    MsgHead {
        pack_len: u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]),
        raw_header_size: u16::from_be_bytes([hdr[4], hdr[5]]),
        ver: u16::from_be_bytes([hdr[6], hdr[7]]),
        operation: u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]),
        seq_id: u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]),
    }
}

fn read_bounded<R: std::io::Read>(
    reader: R,
    remaining: usize,
    limit: usize,
) -> Result<Vec<u8>, FrameError> {
    let mut out = Vec::new();
    let cap = (remaining as u64).saturating_add(1);
    reader
        .take(cap)
        .read_to_end(&mut out)
        .map_err(|e| FrameError::DecompressFailed(e.to_string()))?;
    if out.len() > remaining {
        return Err(FrameError::DecompressLimitExceeded { limit });
    }
    Ok(out)
}

/// Decompress a Brotli-compressed (`ver == 3`) Bilibili frame body using pure-Rust `brotli-decompressor`.
pub fn decompress_brotli(body: &[u8], limit: usize) -> Result<Vec<u8>, FrameError> {
    read_bounded(BrotliDecompressor::new(body, 4096), limit, limit)
}

/// Decompress a Zlib-compressed (`ver == 2`) Bilibili frame body using pure-Rust `flate2`/`miniz_oxide`.
pub fn decompress_zlib(body: &[u8], limit: usize) -> Result<Vec<u8>, FrameError> {
    read_bounded(ZlibDecoder::new(body), limit, limit)
}

#[derive(serde::Deserialize)]
struct AuthReply {
    code: i64,
}

struct DecodeBudget {
    bytes: usize,
    frames: usize,
}

fn decode_raw_frames_recursive(
    mut buf: &[u8],
    out_payloads: &mut Vec<Vec<u8>>,
    limits: FrameLimits,
    depth: usize,
    budget: &mut DecodeBudget,
    result: &mut FrameDecodeResult,
) -> Result<(), FrameError> {
    while !buf.is_empty() {
        budget.frames = budget
            .frames
            .checked_sub(1)
            .ok_or(FrameError::FrameCountExceeded {
                limit: MAX_FRAMES_PER_DECODE,
            })?;
        let head = get_msg_header(buf.get(..16).ok_or(FrameError::InvalidFrame)?);
        let hdr_len = usize::from(head.raw_header_size);
        let len = head.pack_len as usize;
        if hdr_len < 16 || len < hdr_len || len > buf.len() {
            return Err(FrameError::InvalidFrame);
        }
        let body = &buf[hdr_len..len];
        buf = &buf[len..];
        match head.operation {
            8 => {
                if !is_object(body) {
                    return Err(FrameError::InvalidAuthReply);
                }
                let reply: AuthReply =
                    serde_json::from_slice(body).map_err(|_| FrameError::InvalidAuthReply)?;
                if reply.code != 0 {
                    return Err(FrameError::AuthRejected { code: reply.code });
                }
                result.auth_ack = true;
            }
            3 => {
                let bytes = body.first_chunk::<4>().ok_or(FrameError::InvalidFrame)?;
                result.popularity = Some(u32::from_be_bytes(*bytes));
            }
            5 => match head.ver {
                2 | 3 => {
                    if depth >= limits.max_recursion_depth {
                        return Err(FrameError::MaxRecursionDepthExceeded {
                            max_depth: limits.max_recursion_depth,
                        });
                    }
                    let limit = limits.max_decompressed_bytes;
                    let bytes = if head.ver == 3 {
                        read_bounded(BrotliDecompressor::new(body, 4096), budget.bytes, limit)?
                    } else {
                        read_bounded(ZlibDecoder::new(body), budget.bytes, limit)?
                    };
                    budget.bytes -= bytes.len();
                    decode_raw_frames_recursive(
                        &bytes,
                        out_payloads,
                        limits,
                        depth + 1,
                        budget,
                        result,
                    )?;
                }
                0 => out_payloads.push(body.to_vec()),
                other => result.errors.push(FrameError::UnsupportedVersion(other)),
            },
            _ => {}
        }
    }
    Ok(())
}

/// Zero-`serde_json::Value` binary frame decoder that emits raw JSON payload byte buffers.
///
/// Combine with [`peek_cmd`] to skip uninteresting commands before deserializing in hot paths.
pub fn decode_bili_raw_frames(buf: &[u8], out_payloads: &mut Vec<Vec<u8>>) -> FrameDecodeResult {
    decode_bili_raw_frames_with_limits(buf, out_payloads, FrameLimits::default())
}

/// Decode raw JSON payload byte buffers with custom decompression & recursion safety bounds.
pub fn decode_bili_raw_frames_with_limits(
    buf: &[u8],
    out_payloads: &mut Vec<Vec<u8>>,
    limits: FrameLimits,
) -> FrameDecodeResult {
    let mut result = FrameDecodeResult::default();
    let mut budget = DecodeBudget {
        bytes: limits.max_decompressed_bytes,
        frames: MAX_FRAMES_PER_DECODE,
    };
    if let Err(err) =
        decode_raw_frames_recursive(buf, out_payloads, limits, 0, &mut budget, &mut result)
    {
        if matches!(
            err,
            FrameError::InvalidAuthReply | FrameError::AuthRejected { .. }
        ) {
            result.auth_ack = false;
        }
        result.errors.push(err);
    }
    result
}

fn is_object(bytes: &[u8]) -> bool {
    bytes.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{')
}

/// Borrow the top-level command without building a JSON DOM.
/// Escaped command values cannot be borrowed and return `None`.
pub fn peek_cmd(raw_json: &[u8]) -> Option<&str> {
    #[derive(serde::Deserialize)]
    struct Command<'a> {
        cmd: &'a str,
    }
    if !is_object(raw_json) {
        return None;
    }
    serde_json::from_slice::<Command<'_>>(raw_json)
        .ok()
        .map(|v| v.cmd)
}

/// Panic-free, bounded Bilibili binary WebSocket packet decoder supporting plain JSON (`ver == 0`),
/// Zlib (`ver == 2`), and Brotli (`ver == 3`).
pub fn decode_bili_frames(buf: &[u8], out_jsons: &mut Vec<Value>) -> FrameDecodeResult {
    decode_bili_frames_with_limits(buf, out_jsons, FrameLimits::default())
}

/// Decode Bilibili binary frames into `serde_json::Value` with custom decompression & recursion bounds.
pub fn decode_bili_frames_with_limits(
    buf: &[u8],
    out_jsons: &mut Vec<Value>,
    limits: FrameLimits,
) -> FrameDecodeResult {
    let mut raw_payloads = Vec::new();
    let mut result = decode_bili_raw_frames_with_limits(buf, &mut raw_payloads, limits);
    for raw in raw_payloads {
        if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
            out_jsons.push(val);
        } else {
            result.errors.push(FrameError::InvalidJson);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write as _;

    fn build_raw_frame(ver: u16, op: u32, body: &[u8]) -> Vec<u8> {
        let pack_len = (16 + body.len()) as u32;
        let mut out = Vec::with_capacity(pack_len as usize);
        out.extend_from_slice(&pack_len.to_be_bytes());
        out.extend_from_slice(&16u16.to_be_bytes());
        out.extend_from_slice(&ver.to_be_bytes());
        out.extend_from_slice(&op.to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn test_make_packet_and_auth_packet() {
        let pkt = make_packet("{ \"uid\": 123 }", Operation::Auth);
        let head = get_msg_header(&pkt[..16]);
        assert_eq!(head.pack_len as usize, pkt.len());
        assert_eq!(head.operation, Operation::Auth as u32);

        let auth = AuthMessage {
            uid: 100,
            roomid: 24779526,
            protover: 3,
            platform: "web".to_string(),
            type_: 2,
            key: "tok".to_string(),
            buvid: Some("buvid3-val".to_string()),
        };
        let auth_pkt = make_auth_packet(&auth).unwrap();
        let body: Value = serde_json::from_slice(&auth_pkt[16..]).unwrap();
        assert_eq!(body["type"], 2);
        assert!(body.get("type_").is_none());
        assert_eq!(body["buvid"], "buvid3-val");
    }

    #[test]
    fn test_decode_raw_frames_and_peek_cmd() {
        let plain1 = build_raw_frame(0, 5, br#"{"cmd":"DANMU_MSG","info":[]}"#);
        let plain2 = build_raw_frame(0, 5, br#"{"data":{},"cmd": "SEND_GIFT_V2"}"#);
        let inner = build_raw_frame(0, 5, br#"{"cmd":"LIVE"}"#);
        let zlib_frame = build_raw_frame(2, 5, &zlib_compress(&inner));

        let mut combined = Vec::new();
        combined.extend_from_slice(&plain1);
        combined.extend_from_slice(&plain2);
        combined.extend_from_slice(&zlib_frame);

        let mut raw_out = Vec::new();
        let res = decode_bili_raw_frames(&combined, &mut raw_out);
        assert!(res.errors.is_empty());
        assert_eq!(raw_out.len(), 3);
        assert_eq!(peek_cmd(&raw_out[0]), Some("DANMU_MSG"));
        assert_eq!(peek_cmd(&raw_out[1]), Some("SEND_GIFT_V2"));
        assert_eq!(peek_cmd(&raw_out[2]), Some("LIVE"));
        assert_eq!(peek_cmd(br#"{"no_cmd":1}"#), None);
    }

    #[test]
    fn test_decode_bili_frames_guards_bomb_and_recursion_depth() {
        let payload = vec![b'A'; 4096];
        let bomb_frame = build_raw_frame(2, 5, &zlib_compress(&payload));
        let mut out = Vec::new();
        let res = decode_bili_frames_with_limits(
            &bomb_frame,
            &mut out,
            FrameLimits {
                max_decompressed_bytes: 1024,
                max_recursion_depth: 4,
            },
        );
        assert!(out.is_empty());
        assert_eq!(
            res.errors,
            vec![FrameError::DecompressLimitExceeded { limit: 1024 }]
        );

        let mut nested = build_raw_frame(0, 5, br#"{"cmd":"LIVE"}"#);
        for _ in 0..4 {
            nested = build_raw_frame(2, 5, &zlib_compress(&nested));
        }
        let mut out_deep = Vec::new();
        let res_deep = decode_bili_frames_with_limits(
            &nested,
            &mut out_deep,
            FrameLimits {
                max_decompressed_bytes: 65536,
                max_recursion_depth: 2,
            },
        );
        assert!(out_deep.is_empty());
        assert_eq!(
            res_deep.errors,
            vec![FrameError::MaxRecursionDepthExceeded { max_depth: 2 }]
        );
    }

    #[test]
    fn only_top_level_commands_are_routed() {
        assert_eq!(
            peek_cmd(br#"{"data":{"cmd":"INNER"},"cmd":"LIVE"}"#),
            Some("LIVE")
        );
        assert_eq!(peek_cmd(br#"{"data":{"cmd":"INNER"}}"#), None);
        assert_eq!(peek_cmd(br#"["LIVE"]"#), None);
        assert_eq!(peek_cmd(br#"{"cmd":"LIVE","cmd":"OTHER"}"#), None);
    }

    #[test]
    fn auth_requires_a_success_code() {
        let decode = |body| {
            decode_bili_raw_frames(&make_packet(body, Operation::AuthReply), &mut Vec::new())
        };
        assert!(decode(r#"{"code":0}"#).auth_ack);
        let rejected = decode(r#"{"code":-101}"#);
        assert!(!rejected.auth_ack);
        assert_eq!(rejected.errors, [FrameError::AuthRejected { code: -101 }]);
        for body in ["{}", "[0]", "broken", r#"{"code":"0"}"#] {
            let malformed = decode(body);
            assert!(!malformed.auth_ack);
            assert_eq!(malformed.errors, [FrameError::InvalidAuthReply]);
        }
    }

    #[test]
    fn partial_batches_report_errors_and_keep_valid_payloads() {
        let good = build_raw_frame(0, 5, b"{}");
        let mut out = Vec::new();
        let bytes = [
            good.clone(),
            build_raw_frame(0, 5, b"{"),
            good[..12].to_vec(),
        ]
        .concat();
        let result = decode_bili_frames(&bytes, &mut out);
        assert_eq!(out, [serde_json::json!({})]);
        assert!(result.errors.contains(&FrameError::InvalidFrame));
        assert!(result.errors.contains(&FrameError::InvalidJson));
        assert_eq!(
            decode_bili_frames(&good[..17], &mut out).errors,
            [FrameError::InvalidFrame]
        );
    }

    #[test]
    fn siblings_and_nested_frames_share_one_budget() {
        let inner = build_raw_frame(0, 5, b"{}");
        let compressed = build_raw_frame(2, 5, &zlib_compress(&inner));
        let nested = build_raw_frame(2, 5, &zlib_compress(&compressed));
        for (bytes, total) in [
            (compressed.repeat(2), inner.len() * 2),
            (nested, inner.len() + compressed.len()),
        ] {
            let decode = |max_decompressed_bytes| {
                decode_bili_raw_frames_with_limits(
                    &bytes,
                    &mut Vec::new(),
                    FrameLimits {
                        max_decompressed_bytes,
                        ..Default::default()
                    },
                )
            };
            assert!(decode(total).errors.is_empty());
            assert_eq!(
                decode(total - 1).errors,
                [FrameError::DecompressLimitExceeded { limit: total - 1 }]
            );
        }
        let many = build_raw_frame(1, 3, &[0; 4]).repeat(MAX_FRAMES_PER_DECODE + 1);
        assert_eq!(
            decode_bili_raw_frames(&many, &mut Vec::new()).errors,
            [FrameError::FrameCountExceeded {
                limit: MAX_FRAMES_PER_DECODE
            }]
        );
    }
}
