# blive-proto

Bilibili live room danmaku WebSocket, Protobuf, command, and authentication protocol library in Rust.

## Features

- **Modular Cargo Features**:
  - `default = ["http", "ws"]`
  - `http`: Async REST client ([`api::BiliApiClient`](src/api.rs)) with `rustls-tls`, connection pooling, and TTL-cached WBI signing keys.
  - `ws`: Managed WebSocket session ([`websocket::LiveWsSession`](src/websocket.rs)) over pure `rustls` + `tungstenite` with `host_list` failover (implies `http`, no `native-tls` or `reqwest::blocking`).
  - `--no-default-features`: Pure offline protocol library (strongly-typed models, bounded frame codec, Protobuf schemas, command & auth parsers) with zero network dependencies.
- **Strongly-Typed Event Model** ([`models`](src/models.rs)): [`EventEnvelope`] + tagged [`BiliEvent`] enum preserving full protocol metadata (e.g. `gift_id`, `blind_gift`, `GiftMedia`, SuperChat `id`/`end_time`, danmaku `color`/`reply_mid`, `GuardLevel`, `CoinType`, `InteractType`).
- **Bounded Binary Frame Codec** ([`frame`](src/frame.rs)): Panic-free plain JSON (`ver=0`), Zlib (`ver=2`), and Brotli (`ver=3`) decoder with configurable decompression byte ceiling and recursion depth limits.
- **Schema-Driven Protobuf Decoding** ([`pb`](src/pb.rs)): Compile-time code generation from [`proto/event.proto`](proto/event.proto) via `prost-build` and `protoc-bin-vendored`.
- **Single-Pass Parsers & Stateful Normalizer** ([`commands`](src/commands.rs)): Zero-clone JSON extraction, single-pass current-room guard normalization via [`RoomContext`], and [`EventNormalizer`] (monotonic `seq`, LRU avatar backfill, `GUARD_BUY` dedup, `payflow_id` dedup).
- **Typed Error Hierarchy** ([`error`](src/error.rs)): Structured [`BiliError`], [`FrameError`], and [`SendDanmakuError`] via `thiserror`.

## Installation

```toml
[dependencies]
blive-proto = "0.3"
```

For offline log/packet parsing without network dependencies:

```toml
[dependencies]
blive-proto = { version = "0.3", default-features = false }
```

## Quick Example

```rust
use blive_proto::commands::{parse_bili_cmd_events, parse_room_input};
use blive_proto::frame::decode_bili_frames;
use blive_proto::models::{BiliEvent, RoomContext};
use serde_json::Value;

let room_id = parse_room_input("https://live.bilibili.com/21465419").unwrap();
let ctx = RoomContext::new(room_id, 0, "Streamer");

let mut packets: Vec<Value> = Vec::new();
let ws_bytes: &[u8] = &[];
let _frame_res = decode_bili_frames(ws_bytes, &mut packets);

for pkt in &packets {
    let cmd = pkt["cmd"].as_str().unwrap_or("");
    for env in parse_bili_cmd_events(cmd, pkt, &ctx) {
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
