# blive-proto

Rust Bilibili live room danmaku WebSocket, Protobuf, command, and authentication protocol library.

## Features

- **Build requirements**
  - Binary decompression uses pure-Rust `flate2` (`miniz_oxide`) and `brotli-decompressor >= 6.2` (no `brotlic-sys` / C compiler).
  - The default HTTP and WebSocket features use `rustls` and `webpki-roots`. Their `ring` dependency builds native code and may require a C toolchain.
  - Protobuf schemas are pre-generated in [`src/pb_generated.rs`](src/pb_generated.rs); `prost-build` + `protoc-bin-vendored` are behind the optional `codegen` feature.
- **Fine-Grained Cargo Features**:
  - `default = ["commands", "normalizer", "auth", "http", "ws"]`
  - `--no-default-features`: minimal stateless protocol core (`models`, `error`, `frame`, pre-generated `pb`) with zero network/stateful/C dependencies.
  - `commands`: stateless Bilibili JSON/Protobuf command & REST response parsers (zero `chrono` / `regex`).
  - `normalizer`: stateful [`commands::EventNormalizer`] with LRU avatar & guard dedup caches (`clru`).
  - `auth`: session cookies, QR login FSM, danmaku send response parsers, and WBI signing.
  - `http`: async REST client ([`api::BiliApiClient`](src/api.rs)) via `reqwest` (`rustls-tls`) with TTL-cached WBI keys.
  - `ws`: managed WebSocket session ([`websocket::LiveWsSession`](src/websocket.rs)) over `rustls` + `tungstenite` with `host_list` failover.
  - `codegen`: regenerate `bili.event.rs` from [`proto/event.proto`](proto/event.proto) at build time.
- **Zero-`Value` Hot-Path Frame Decoding** ([`frame`](src/frame.rs)):
  - [`decode_bili_raw_frames`] + [`peek_cmd`] let high-throughput consumers route or drop packets before paying `serde_json::Value` allocation cost.
  - Each decode call shares a 16 MiB decompression budget across all layers by default. The default nesting limit is 8. The fixed frame count limit is 16,384.
- **Strongly-Typed Event Model** ([`models`](src/models.rs)): [`EventEnvelope`] + tagged [`BiliEvent`] preserving `gift_id`, `blind_gift`, `GiftMedia`, SuperChat `id`/`end_time`, danmaku `color`/`reply_mid`, `GuardLevel`, `CoinType`, `InteractType`.
- **Typed Error Hierarchy** ([`error`](src/error.rs)): Structured [`BiliError`], [`FrameError`], and [`SendDanmakuError`] via `thiserror`.

## Gift compatibility

`SEND_GIFT_V2` carries a numeric animation field. In the generated WebSocket schema, `EventGiftInfo.frame_animation` changed from `String` to `u64`. The REST field with the same name can contain a URL. If an individual gift item fails to decode, the decoder retains valid items from the same batch when the surrounding message is intact.

`fetch_gift_config(Some(room_id), cookie)` combines base and room-specific gifts by ID, giving room entries priority. Use `fetch_room_gift_config_for_area(room_id, area_parent_id, area_id, cookie)` to request activity gifts for a specific area.

## Session behavior

`LiveWsSession::connect` and `reconnect` require a Tokio runtime. They offload blocking socket work and wait for a successful AUTH reply before returning. Connection attempts use a 5-second TCP timeout per address, a 10-second handshake read timeout and a 5-second write timeout. The caller supplies a positive read timeout for subsequent polling. Run synchronous `poll_next` and `close` on a blocking worker.

Authentication refusals surface as `BiliError::Frame(FrameError::AuthRejected { code })`. Check `FrameDecodeResult.errors` when decoding directly. Structural failures stop the batch. Earlier valid messages remain in the output buffer even when `poll_next` returns a frame error.

`EventNormalizer::reset_session` clears the sequence, avatar cache and guard deduplication cache. Keep the normalizer unchanged to preserve state across a transient reconnect.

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
let result = decode_bili_raw_frames(ws_bytes, &mut raw_packets);
for error in result.errors { eprintln!("{error}"); }

for raw in &raw_packets {
    let Some(cmd) = peek_cmd(raw) else { continue };
    if !matches!(cmd.split(':').next(), Some("DANMU_MSG" | "SEND_GIFT" | "SEND_GIFT_V2")) {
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
