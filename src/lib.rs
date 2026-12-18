//! Bilibili live room danmaku WebSocket, Protobuf, command, and authentication protocol library.
//!
//! # Feature flags
//! - `default = ["http", "ws"]`
//! - `http`: enables async REST client ([`api::BiliApiClient`]) via `reqwest` (`rustls-tls`).
//! - `ws`: enables [`websocket::LiveWsSession`] over `rustls` + `tungstenite` (implies `http`).
//! - `--no-default-features`: offline protocol library (models, errors, frame codec, protobuf, command & auth parsers) with zero network dependencies.

#[cfg(feature = "http")]
pub mod api;
pub mod auth;
pub mod commands;
pub mod error;
pub mod frame;
pub mod models;
pub mod pb;
#[cfg(feature = "ws")]
pub mod websocket;
