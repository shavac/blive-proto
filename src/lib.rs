//! Bilibili live room danmaku WebSocket, Protobuf, command, and authentication protocol library.
//!
//! # Feature flags
//! - `default = ["commands", "normalizer", "auth", "http", "ws"]`
//! - `--no-default-features`: minimal pure-Rust core (`models`, `error`, `frame`, pre-generated `pb`) with zero C/network/stateful dependencies.
//! - `commands`: stateless Bilibili JSON/Protobuf command & REST response parsers.
//! - `normalizer`: stateful [`commands::EventNormalizer`] with LRU avatar & guard dedup caches (implies `commands`).
//! - `auth`: session cookies, QR login FSM, danmaku send response parsers, and WBI signing.
//! - `http`: async REST client ([`api::BiliApiClient`]) via `reqwest` (`rustls-tls`, implies `commands` + `auth`).
//! - `ws`: managed WebSocket session ([`websocket::LiveWsSession`]) over pure `rustls` + `tungstenite` (implies `http`).
//! - `codegen`: regenerate `bili.event.rs` from `proto/event.proto` at build time via `prost-build` + `protoc-bin-vendored`.

#[cfg(feature = "http")]
pub mod api;
#[cfg(feature = "auth")]
pub mod auth;
#[cfg(feature = "commands")]
pub mod commands;
pub mod error;
pub mod frame;
pub mod models;
pub mod pb;
#[cfg(feature = "ws")]
pub mod websocket;
