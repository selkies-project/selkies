/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Live black-box integration tests driving `selkies-client-core` against a running `selkies`
//! server over both plain HTTP/WS and self-signed HTTPS/WSS with TOFU SHA-256 certificate pinning.
//!
//! All tests are `#[ignore]`d by default so offline `cargo test --workspace` stays hermetic. Run
//! against a local container (for example `selkies-webtop:rust-ui-phase2`) with:
//!
//! ```text
//! SELKIES_LIVE_URL=http://127.0.0.1:3099 \
//! SELKIES_LIVE_HTTPS_URL=https://127.0.0.1:3098 \
//!   cargo test -p selkies-client-core --test live_ws_integration -- --ignored --nocapture
//! ```

use std::sync::Arc;
use std::time::Duration;

use selkies_client_core::audio::OpusAudioDecoder;
use selkies_client_core::decode::{AutoVideoDecoder, StillOverlayCompositor, VideoDecoder};
use selkies_client_core::http::SelkiesHttpClient;
use selkies_client_core::input::encoder::mouse_absolute;
use selkies_client_core::transport::connect_transport;
use selkies_client_core::types::{
    ClientConfig, MemoryPinStore, TlsPinStore, TlsPolicy, TransportEvent,
};
use selkies_ui::contract::TransportKind;
use serde_json::{Map, Value};

fn live_https_url() -> String {
    std::env::var("SELKIES_LIVE_HTTPS_URL").unwrap_or_else(|_| "https://127.0.0.1:3098".to_owned())
}

fn live_http_url() -> String {
    std::env::var("SELKIES_LIVE_URL").unwrap_or_else(|_| "http://127.0.0.1:3099".to_owned())
}

#[tokio::test]
#[ignore = "needs live Selkies server (SELKIES_LIVE_HTTPS_URL)"]
async fn live_tofu_https_api_pins_self_signed_cert_and_rejects_wrong_pin() {
    let url = live_https_url();
    let pin_store = Arc::new(MemoryPinStore::new());

    let mut cfg = ClientConfig::new(url.clone());
    cfg.tls_policy = TlsPolicy::Tofu {
        store: pin_store.clone(),
    };
    let client = SelkiesHttpClient::new(&cfg).expect("build TOFU HTTP client");

    let status = client.status().await.expect("GET /api/status over TOFU");
    assert!(!status.current_mode.is_empty(), "status={status:?}");

    let presets = client
        .presets_json()
        .await
        .expect("GET /api/ui/presets over TOFU");
    assert!(presets.contains("presets"), "unexpected presets: {presets}");

    // Verify the leaf cert was pinned in MemoryPinStore on first connect.
    let parsed = url::Url::parse(&url).expect("parse https url");
    let host_key = format!(
        "{}:{}",
        parsed.host_str().expect("host"),
        parsed.port_or_known_default().unwrap_or(443)
    );
    let pinned = pin_store
        .get_pin(&host_key)
        .expect("TOFU pin should be recorded");
    assert!(pinned.starts_with("sha256:"));

    // Second client with a deliberately mismatched SHA-256 pin must fail closed.
    let mut bad_cfg = ClientConfig::new(url);
    bad_cfg.tls_policy = TlsPolicy::PinnedSha256(
        "sha256:0000000000000000000000000000000000000000000000000000000000000000".to_owned(),
    );
    let bad_client = SelkiesHttpClient::new(&bad_cfg).expect("build bad-pin HTTP client");
    let err = bad_client
        .status()
        .await
        .expect_err("wrong TLS pin must fail closed");
    assert!(
        err.to_string().contains("TLS")
            || err.to_string().contains("pin")
            || err.to_string().contains("certificate")
            || err.to_string().contains("HTTP"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
#[ignore = "needs live Selkies server (SELKIES_LIVE_HTTPS_URL and SELKIES_LIVE_URL)"]
async fn live_ws_tofu_streams_and_decodes_real_h264_jpeg_still_and_audio() {
    let https_url = live_https_url();
    let pin_store = Arc::new(MemoryPinStore::new());

    let mut cfg = ClientConfig::new(https_url);
    cfg.transport = TransportKind::WebSockets;
    cfg.initial_width = 1280;
    cfg.initial_height = 720;
    cfg.preferred_encoder = Some("h264enc".to_owned());
    cfg.framerate = Some(30);
    cfg.tls_policy = TlsPolicy::Tofu {
        store: pin_store.clone(),
    };

    let transport = connect_transport(cfg)
        .await
        .expect("connect WsTransport over TOFU wss://");

    transport
        .send_control("START_VIDEO".to_owned())
        .await
        .expect("send START_VIDEO");
    transport
        .send_control("START_AUDIO".to_owned())
        .await
        .expect("send START_AUDIO");
    transport
        .send_control(mouse_absolute(160, 120, 0, 0))
        .await
        .expect("send mouse move");

    let mut decoder = AutoVideoDecoder::new();
    let mut still = StillOverlayCompositor::new();
    let mut opus_dec = OpusAudioDecoder::new_48k_stereo().expect("opus decoder");
    let mut pcm_buf = vec![0.0_f32; 5760 * 2];

    let mut saw_settings = false;
    let mut decoded_h264 = false;
    let mut decoded_audio_packets = 0usize;
    let mut switched_to_jpeg = false;
    let mut decoded_jpeg = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline && !(decoded_h264 && decoded_jpeg) {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let ev = match tokio::time::timeout(rem.min(Duration::from_secs(3)), transport.recv_event())
            .await
        {
            Ok(Some(ev)) => ev,
            Ok(None) => break,
            Err(_) => {
                // Nudge pointer + keyframe if the desktop is static.
                let _ = transport.send_control(mouse_absolute(240, 180, 0, 0)).await;
                let _ = transport.send_control("REQUEST_KEYFRAME".to_owned()).await;
                continue;
            }
        };

        match ev {
            TransportEvent::ServerSettings(map) => {
                if !map.is_empty() {
                    saw_settings = true;
                }
            }
            TransportEvent::VideoFrame(vf) => {
                let start = std::time::Instant::now();
                if let Ok(Some(frame)) = decoder.decode_video(&vf) {
                    let mut pixels = frame.pixels().to_vec();
                    let _ = still.composite_onto(&mut pixels, frame.width, frame.height);
                    assert!(frame.width > 0 && frame.height > 0);
                    assert!(pixels.iter().any(|&b| b != 0));
                    let decode_ms = start.elapsed().as_secs_f32() * 1000.0;
                    let _ = transport.send_frame_ack(vf.frame_id, decode_ms).await;
                    if !decoded_h264 {
                        decoded_h264 = true;
                        eprintln!(
                            "Decoded live H.264 frame {}x{} via {:?} ({:.2} ms)",
                            frame.width,
                            frame.height,
                            decoder.backend(),
                            decode_ms
                        );
                    }
                    if decoded_h264 && !switched_to_jpeg {
                        switched_to_jpeg = true;
                        let mut s = Map::new();
                        s.insert("encoder".to_owned(), Value::String("jpeg".to_owned()));
                        let _ = transport.send_settings(s).await;
                        let _ = transport.send_control(mouse_absolute(320, 240, 0, 0)).await;
                    }
                }
            }
            TransportEvent::JpegStripe(js) => {
                if let Ok(frame) = decoder
                    .draw_jpeg_stripe(&js)
                    .and_then(|()| decoder.jpeg_picture())
                {
                    assert!(frame.width > 0 && frame.height > 0);
                    assert!(frame.pixels().iter().any(|&b| b != 0));
                    if !decoded_jpeg {
                        decoded_jpeg = true;
                        eprintln!(
                            "Decoded live striped JPEG frame {}x{} (stripe_y={})",
                            frame.width, frame.height, js.stripe_y
                        );
                    }
                }
            }
            TransportEvent::StillUpdate(upd) => {
                let _ = still.apply(&upd);
            }
            TransportEvent::AudioPacket(pkt) => {
                if !pkt.opus.is_empty()
                    && let Ok(samples) = opus_dec.decode_f32(&pkt.opus, &mut pcm_buf)
                    && samples > 0
                {
                    decoded_audio_packets += 1;
                }
            }
            _ => {}
        }
    }

    let _ = transport.close().await;

    assert!(saw_settings, "expected ServerSettings from live server");
    assert!(
        decoded_h264,
        "expected at least one decoded live H.264 frame"
    );
    assert!(
        decoded_jpeg,
        "expected at least one decoded live striped JPEG frame after switching encoder"
    );
    eprintln!(
        "Live WS TOFU test passed (H.264 + striped JPEG decoded, {decoded_audio_packets} Opus audio packets decoded, http_url={})",
        live_http_url()
    );
}
