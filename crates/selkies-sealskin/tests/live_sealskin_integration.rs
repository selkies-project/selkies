/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Live black-box integration tests driving `selkies-sealskin` + `selkies-client-core` against a
//! running SealSkin server over self-signed TOFU HTTPS.
//!
//! Run explicitly when a live SealSkin server is available:
//!
//! ```text
//! SEALSKIN_LIVE_URL=https://127.0.0.1:8443 \
//! SEALSKIN_LIVE_APP_KEY=ssk_... \
//! cargo test --offline -p selkies-sealskin --test live_sealskin_integration -- --ignored --nocapture
//! ```
//!
//! The test of home directories and files takes `SEALSKIN_LIVE_KEY_FILE` instead, the key file of a
//! user with storage, and two applications: `web`, which opens links, and `office`, which opens files.
//! The test of a room takes the key file of a user one of whose running sessions is a room.

use std::sync::Arc;
use std::time::Duration;

use selkies_client_core::decode::{AutoVideoDecoder, VideoDecoder as _};
use selkies_client_core::transport::NativeTransport as _;
use selkies_client_core::ws::WsTransport;
use selkies_client_core::{MemoryPinStore, TlsPinStore as _, TlsPolicy, TransportEvent};
use selkies_sealskin::homes::{Home, own_home};
use selkies_sealskin::room::{Permission, RoomLink, enter};
use selkies_sealskin::{
    ApplicationKey, LaunchFileRequest, LaunchRequest, LaunchSimpleRequest, ParsedKeyFile,
    SealSkinClient, SealSkinError, ServerProfile,
};

#[tokio::test]
#[ignore = "needs live SealSkin server (SEALSKIN_LIVE_URL and SEALSKIN_LIVE_APP_KEY)"]
async fn live_sealskin_app_key_catalog_launch_handoff_and_stream_decode() {
    let base_url = std::env::var("SEALSKIN_LIVE_URL").expect("SEALSKIN_LIVE_URL env var");
    let raw_key = std::env::var("SEALSKIN_LIVE_APP_KEY").expect("SEALSKIN_LIVE_APP_KEY env var");

    let app_key = ApplicationKey::parse(&raw_key).expect("parse SEALSKIN_LIVE_APP_KEY");
    let pin_store = Arc::new(MemoryPinStore::new());
    let mut profile = ServerProfile::from_application_key("LiveSealSkin", app_key, Some(&base_url))
        .expect("build ServerProfile");
    profile.tls_policy = TlsPolicy::Tofu {
        store: Arc::clone(&pin_store) as Arc<dyn selkies_client_core::TlsPinStore>,
    };

    let client = SealSkinClient::new(profile).expect("create SealSkinClient");

    let status = client.status().await.expect("POST /api/admin/status");
    println!(
        "SealSkin status: status={:?} version={:?} session_port={:?} session_host={:?} username={:?}",
        status.status, status.version, status.session_port, status.session_host, status.username
    );

    // Verify TOFU pinned the self-signed certificate.
    let pinned = pin_store
        .get_pin(client.host_key())
        .expect("TOFU should have pinned the SealSkin TLS leaf certificate");
    println!("TOFU pinned {} -> {pinned}", client.host_key());

    // Fetch catalog apps.
    let apps = client
        .list_applications()
        .await
        .expect("POST /api/applications");
    println!("SealSkin catalog ({} apps):", apps.len());
    for app in &apps {
        println!(
            "  - id={:?} name={:?} category={:?} logo={:?} nvenc={} dri3={} url={}",
            app.id,
            app.name,
            app.category,
            app.icon,
            app.nvidia_support,
            app.dri3_support,
            app.supports_url
        );
        if let Some(logo_path) = app.icon.as_deref() {
            let logo_bytes = client
                .fetch_asset(logo_path)
                .await
                .expect("fetch_asset for SealSkin app logo");
            assert!(
                !logo_bytes.is_empty(),
                "expected non-empty logo bytes for {}",
                app.name
            );
            println!("    fetched logo {logo_path}: {} bytes", logo_bytes.len());
        }
    }
    assert!(
        !apps.is_empty(),
        "expected at least one installed SealSkin application"
    );

    // Fetch icon for the first app.
    let first_app = &apps[0];
    match client.app_icon(&first_app.id).await {
        Ok(bytes) => println!("Fetched icon for {}: {} bytes", first_app.id, bytes.len()),
        Err(err) => println!("Icon fetch note for {}: {err}", first_app.id),
    }

    // List existing sessions.
    let existing = client.list_sessions().await.expect("GET /api/sessions");
    println!("Existing sessions before launch: {}", existing.len());

    // Pick a preferred app to launch (prefer webtop or chrome, else first).
    let target_app = apps
        .iter()
        .find(|a| {
            let id = a.id.to_ascii_lowercase();
            let name = a.name.to_ascii_lowercase();
            id.contains("chrome") || name.contains("chrome")
        })
        .unwrap_or(first_app);
    println!(
        "Launching SealSkin app {:?} ({:?})...",
        target_app.id, target_app.name
    );

    let launch_req = LaunchRequest::Simple(LaunchSimpleRequest {
        app_id: target_app.id.clone(),
        homedir: None,
        resolution: Some("1280x720".to_owned()),
        extra: serde_json::Map::new(),
    });
    let launch_result = client
        .launch_and_poll(
            &launch_req,
            Duration::from_millis(500),
            Duration::from_secs(60),
        )
        .await
        .expect("launch_and_poll");
    println!("Launch ready: {launch_result:?}");

    // Also inspect `/api/sessions` after launch to verify session metadata shape.
    let after = client
        .list_sessions()
        .await
        .expect("GET /api/sessions after launch");
    println!("Sessions after launch ({}): {:?}", after.len(), after);

    // Exchange the one-time `?access_token=...` URL for SealSkin's session cookie and verify
    // live WebSockets connection + real video frame decode through SealSkin's Caddy proxy!
    let mut handoff = client.launch_result_handoff(&launch_result, None);
    handoff.tls_policy = TlsPolicy::Tofu {
        store: Arc::clone(&pin_store) as Arc<dyn selkies_client_core::TlsPinStore>,
    };
    let ws_cfg = client
        .prepare_session_config(&handoff)
        .await
        .expect("prepare_session_config (exchange access_token for SealSkin session cookie)");
    println!(
        "Prepared ClientConfig: endpoint={} auth={:?}",
        ws_cfg.endpoint, ws_cfg.auth
    );

    // Fetch a live screenshot preview of the running session.
    match client.session_screenshot(&launch_result.session_id).await {
        Ok(shot) => {
            let is_jpeg = shot.starts_with(&[0xFF, 0xD8]);
            let is_png = shot.starts_with(b"\x89PNG");
            assert!(
                is_jpeg || is_png,
                "expected JPEG or PNG magic bytes for session screenshot {}, got {:?}",
                launch_result.session_id,
                &shot[..shot.len().min(16)]
            );
            println!(
                "Fetched live session screenshot ({}): {} bytes ({})",
                launch_result.session_id,
                shot.len(),
                if is_jpeg { "JPEG" } else { "PNG" }
            );
        }
        Err(err) => println!(
            "Session screenshot note ({}): {err}",
            launch_result.session_id
        ),
    }

    let stream_outcome = tokio::time::timeout(Duration::from_secs(25), async {
        let ws = WsTransport::connect(ws_cfg).await?;
        let mut decoder = AutoVideoDecoder::new();
        let mut decoded_count = 0u32;
        while let Some(ev) = ws.recv_event().await {
            match ev {
                TransportEvent::VideoFrame(frame) => {
                    let fid = frame.frame_id;
                    if let Ok(Some(decoded)) = decoder.decode_video(&frame) {
                        let _ = ws.send_frame_ack(fid, 1.5).await;
                        decoded_count += 1;
                        if decoded_count == 1 || decoded_count >= 5 {
                            println!(
                                "Decoded live SealSkin H.264/video frame #{decoded_count} {}x{} via {:?}",
                                decoded.width, decoded.height, decoded.backend
                            );
                        }
                        if decoded_count >= 5 {
                            ws.close().await?;
                            return Ok::<(), selkies_client_core::ClientCoreError>(());
                        }
                    }
                }
                TransportEvent::JpegStripe(stripe) => {
                    let fid = stripe.frame_id;
                    let drawn = decoder.draw_jpeg_stripe(&stripe);
                    if let Ok(decoded) = drawn.and_then(|()| decoder.jpeg_picture()) {
                        let _ = ws.send_frame_ack(fid, 1.0).await;
                        decoded_count += 1;
                        if decoded_count >= 5 {
                            println!(
                                "Decoded live SealSkin JPEG frame #{decoded_count} {}x{} (y={})",
                                decoded.width, decoded.height, stripe.stripe_y
                            );
                            ws.close().await?;
                            return Ok::<(), selkies_client_core::ClientCoreError>(());
                        }
                    }
                }
                _ => {}
            }
        }
        Err(selkies_client_core::ClientCoreError::Transport(
            "stream ended before decoding 5 frames".to_owned(),
        ))
    })
    .await;

    // Always clean up the launched container session before asserting stream outcome.
    let stop_res = client.stop_session(&launch_result.session_id).await;
    println!(
        "Cleanup stop_session({}): {:?}",
        launch_result.session_id, stop_res
    );

    match stream_outcome {
        Ok(Ok(())) => println!("LIVE SEALSKIN END-TO-END STREAM DECODE PASSED!"),
        Ok(Err(err)) => panic!("live SealSkin stream error: {err}"),
        Err(_) => panic!("timed out waiting for live SealSkin video frame"),
    }
}

/// The client of the user whose key file `SEALSKIN_LIVE_KEY_FILE` names, who trusts the certificate the
/// server shows.
async fn user() -> SealSkinClient {
    let path = std::env::var("SEALSKIN_LIVE_KEY_FILE").expect("SEALSKIN_LIVE_KEY_FILE env var");
    let raw = std::fs::read_to_string(path).expect("the key file");
    let ParsedKeyFile::KeyFile(key) = ParsedKeyFile::parse(&raw).expect("a key file") else {
        panic!("not the key file of a user");
    };
    let mut profile = ServerProfile::from_key_file("LiveSealSkin", *key);
    profile.tls_policy = TlsPolicy::Tofu {
        store: Arc::new(MemoryPinStore::new()),
    };
    let client = SealSkinClient::new(profile.clone()).expect("create SealSkinClient");
    let status = client.status().await;
    match status.as_ref().err().and_then(SealSkinError::untrusted) {
        Some(shown) => {
            profile.tls_policy = TlsPolicy::PinnedSha256(shown.fingerprint.clone());
            SealSkinClient::new(profile).expect("create SealSkinClient")
        }
        None => client,
    }
}

/// A session of one's own that others take part in shows its picture as any other does.
#[tokio::test]
#[ignore = "needs live SealSkin server (SEALSKIN_LIVE_KEY_FILE)"]
async fn live_sealskin_room_among_the_sessions_shows_its_picture() {
    let client = user().await;
    let sessions = client.list_sessions().await.expect("the sessions");
    let rooms = sessions.iter().filter(|session| {
        let url = session.url.as_deref().unwrap_or_default();
        url.contains("/room/")
    });
    let mut shown = 0;
    for room in rooms {
        let handoff = client.session_handoff(room, None);
        let config = client.prepare_session_config(&handoff).await;
        let config = config.expect("where it is");
        let link = RoomLink::parse(&config.endpoint).expect("the link of a room");
        let ticket = enter(&link, &config.tls_policy, config.reach).await;
        let ticket = ticket.expect("its owner is let in");
        assert_eq!(ticket.permission, Permission::Controller);
        let stream = WsTransport::connect(ticket.stream()).await;
        let stream = stream.expect("the stream of the room");
        let picture = async {
            while let Some(event) = stream.recv_event().await {
                if let TransportEvent::VideoFrame(_) | TransportEvent::JpegStripe(_) = event {
                    return;
                }
            }
            panic!("the stream ended without a picture");
        };
        let picture = tokio::time::timeout(Duration::from_secs(20), picture).await;
        picture.expect("a picture in time");
        stream.close().await.expect("closed");
        shown += 1;
    }
    assert!(shown > 0, "none of {} sessions is a room", sessions.len());
}

/// What the server takes and answers for home directories, links, and files, as it is.
#[tokio::test]
#[ignore = "needs live SealSkin server (SEALSKIN_LIVE_KEY_FILE)"]
async fn live_sealskin_homes_links_and_files() {
    let client = user().await;
    println!("status: {:?}", client.status().await.expect("status"));

    let home = "live-test-home";
    let _ = client.delete_homedir(home).await;
    let before = client.list_homedirs().await.expect("the homes");
    client.create_homedir(home).await.expect("a home");
    assert!(client.create_homedir(home).await.is_err(), "it is there");
    assert!(client.create_homedir("no blanks").await.is_err());
    let homes = client.list_homedirs().await.expect("the homes");
    assert!(homes.contains(&home.to_owned()), "{homes:?}");

    let wait = (Duration::from_millis(200), Duration::from_secs(60));
    let mut sessions = Vec::new();
    let simple = LaunchRequest::Simple(LaunchSimpleRequest {
        app_id: "web".to_owned(),
        homedir: Some(home.to_owned()),
        ..Default::default()
    });
    let web = client.launch_and_poll(&simple, wait.0, wait.1).await;
    sessions.push(web.expect("a session with the home").session_id);
    let there = client.list_sessions().await.expect("the sessions");
    let held = there.iter().find(|held| held.session_id == sessions[0]);
    let held = held.expect("the session");
    assert_eq!(held.homedir.as_deref(), Some(home), "{held:?}");
    println!(
        "open_url: {:?}",
        client
            .open_url_in_session(&sessions[0], "https://selkies.io")
            .await
    );

    // What a launch is given: the picked one, the application's own, a temporary one, or none.
    let settled = async |app: &str, pick: &str, shares| {
        client.home_for(app, pick, shares).await.expect("settled")
    };
    let Home::InUse(session) = settled("web", home, false).await else {
        panic!("a session has it");
    };
    assert_eq!(session.session_id, sessions[0]);
    let named = |home: &str| Home::Named(home.to_owned());
    assert_eq!(settled("web", home, true).await, named(home));
    assert_eq!(settled("web", "cleanroom", false).await, named("cleanroom"));
    assert_eq!(settled("plain", "auto", false).await, Home::Unkept);
    let own = own_home("Office", &[]);
    assert_eq!(settled("office", "gone", false).await, named(&own));
    let homes = client.kept_homes().await.expect("the homes");
    assert!(
        homes.expect("an account with storage").contains(&own),
        "it was made"
    );
    client.delete_homedir(&own).await.expect("deleted");

    for size in [0, 5, 2_500_000u32] {
        let file: Vec<u8> = (0..size).map(|at| (at % 251) as u8).collect();
        let name = format!("보고서 #{size}.txt");
        let upload = || client.upload(&name, size.into(), &file[..], |_| {});
        let sent = upload().await.expect("uploaded");
        println!("{size} bytes: {sent:?}");
        let taken = client.send_file_to_session(&sessions[0], &sent).await;
        taken.expect("the session takes it");
    }
    let file = client.upload("report.txt", 5, &b"hello"[..], |_| {});
    let launch = LaunchRequest::File(LaunchFileRequest {
        app_id: "office".to_owned(),
        file: file.await.expect("uploaded"),
        open_file_on_launch: true,
        ..Default::default()
    });
    let office = client.launch_and_poll(&launch, wait.0, wait.1).await;
    sessions.push(office.expect("a session with the file").session_id);
    let short = client.upload("report.txt", 9, &b"short"[..], |_| {}).await;
    assert!(
        matches!(short, Err(SealSkinError::Protocol(_))),
        "{short:?}"
    );

    for session in &sessions {
        client.stop_session(session).await.expect("stopped");
    }
    client.delete_homedir(home).await.expect("deleted");
    let mut after = client.list_homedirs().await.expect("the homes");
    // The server makes this one itself, for what is shared between the user's sessions.
    after.retain(|home| before.contains(home) || home != "_sealskin_shared_files");
    assert_eq!(after, before);
}
