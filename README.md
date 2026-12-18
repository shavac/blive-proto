# blive-proto

Pure-Rust Bilibili live room danmaku WebSocket, Protobuf, command, and authentication protocol library.

## Features

- **100% Pure Rust (Zero C/Native Dependencies)**:
  - Binary decompression uses pure-Rust `flate2` (`miniz_oxide`) and `brotli-decompressor >= 6.2` (no `brotlic-sys` / C compiler).
  - TLS uses pure-Rust `rustls` + `webpki-roots` (no `native-tls` / OpenSSL).
  - Protobuf schemas are pre-generated in [`src/pb_generated.rs`](src/pb_generated.rs); `prost-build` + `protoc-bin-vendored` are behind the optional `codegen` feature.
- **Fine-Grained Cargo Features**:
  - `default = ["commands", "normalizer", "auth", "http", "ws"]`
  - `--no-default-features`: minimal stateless protocol core (`models`, `error`, `frame`, pre-generated `pb`) with zero network/stateful/C dependencies.
  - `commands`: stateless Bilibili JSON/Protobuf command & REST response parsers (zero `chrono` / `regex`).
  - `normalizer`: stateful [`commands::EventNormalizer`] with LRU avatar & guard dedup caches (`clru`).
  - `auth`: session cookies, QR login FSM, danmaku send response parsers, and WBI signing.
  - `http`: async REST client ([`api::BiliApiClient`](src/api.rs)) via `reqwest` (`rustls-tls`) with TTL-cached WBI keys.
  - `ws`: managed WebSocket session ([`websocket::LiveWsSession`](src/websocket.rs)) over pure `rustls` + `tungstenite` with `host_list` failover.
  - `codegen`: regenerate `bili.event.rs` from [`proto/event.proto`](proto/event.proto) at build time.
- **Zero-`Value` Hot-Path Frame Decoding** ([`frame`](src/frame.rs)):
  - [`decode_bili_raw_frames`] + [`peek_cmd`] let high-throughput consumers route or drop packets before paying `serde_json::Value` allocation cost.
  - Bounded decompression (default 16 MiB) and recursion depth (default 8) protect against compression bombs.
- **Strongly-Typed Event Model** ([`models`](src/models.rs)): [`EventEnvelope`] + tagged [`BiliEvent`] preserving `gift_id`, `blind_gift`, `GiftMedia`, SuperChat `id`/`end_time`, danmaku `color`/`reply_mid`, `GuardLevel`, `CoinType`, `InteractType`.
- **Typed Error Hierarchy** ([`error`](src/error.rs)): Structured [`BiliError`], [`FrameError`], and [`SendDanmakuError`] via `thiserror`.

## Installation

```toml
[dependencies]
blive-proto = "0.3"
```

Minimal pure-Rust frame + Protobuf core (no network, no LRU state, no `protoc`):

```toml
[dependencies]
blive-proto = { version = "0.3", default-features = false }
```

## Quick Example

```rust
use blive_proto::commands::{parse_bili_cmd_events, parse_room_input};
use blive_proto::frame::{decode_bili_raw_frames, peek_cmd};
use blive_proto::models::{BiliEvent, RoomContext};
use serde_json::Value;

let room_id = parse_room_input("https://live.bilibili.com/21465419").unwrap();
let ctx = RoomContext::new(room_id, 0, "Streamer");

let mut raw_packets: Vec<Vec<u8>> = Vec::new();
let ws_bytes: &[u8] = &[];
let _frame_res = decode_bili_raw_frames(ws_bytes, &mut raw_packets);

for raw in &raw_packets {
    let Some(cmd) = peek_cmd(raw) else { continue };
    if cmd != "DANMU_MSG" && cmd != "SEND_GIFT" && cmd != "SEND_GIFT_V2" {
        continue;
    }
    let Ok(pkt) = serde_json::from_slice::<Value>(raw) else { continue };
    for env in parse_bili_cmd_events(cmd, &pkt, &ctx) {
        match env.event {
            BiliEvent::Danmu(d) => println!("[danmu] {}: {}", d.user.uname, d.content),
            BiliEvent::Gift(g) => println!("[gift] {}: {} x{} ({} gold)", g.user.uname, g.gift_name, g.num, g.total_coin),
            _ => {}
        }
    }
}
```

## License

Licensed under the [MIT License](LICENSE).
