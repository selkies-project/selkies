/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The service over stand-ins for what it drives: the handshake, the verbs, the owner model,
//! the fan-out, and the teardown.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use pixelflux::CodedFrame;
use serde_json::{Value as Json, json};

use crate::audio::AudioDecodes;
use crate::core::PRIMARY_DISPLAY;
use crate::input::InputHost;
use crate::places::{self, Limits, Places};
use crate::session_screens::SessionScreens;
#[cfg(target_os = "linux")]
use crate::ws::app::PushAudioHost;
use crate::ws::client::Frame;
use crate::ws::client::testing::{FakeSocket, Page};
use crate::ws::clock_tests::{advance, reset_clock};
use crate::ws::handler::Handshake;
use crate::ws::host::{CaptureHandle, KeyFrameCause, TokenEntry};
use crate::ws::protocol::{gzip_frame, still_message};
use crate::ws::relay::RelayHost;
use crate::ws::server::Timings;
use crate::ws::steer::CongestionSteer;
use crate::ws::testkit::*;
use crate::ws::trains::{PathTrains, TrainTick};
use crate::ws::wiring::WsInputHost;

async fn settle() {
    tokio::time::sleep(Duration::from_millis(10)).await;
}

/// Wait for `page` to have `count` frames without sleeping: a pong noted after a timer comes back
/// as late as the timer fires, 16 ms apart on Windows, where a train reads one by 10 ms.
async fn page_has(page: &Page, count: usize) {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while page.sent.lock().len() < count && std::time::Instant::now() < end {
        tokio::task::yield_now().await;
    }
}

/// Whether `capture` is given `call` within a second: a call a timer makes.
async fn given(capture: &FakeCapture, call: &str) -> bool {
    for _ in 0..100 {
        if capture.has(call) {
            return true;
        }
        settle().await;
    }
    false
}

fn entry(role: &str, slot: Json) -> TokenEntry {
    TokenEntry {
        role: role.into(),
        slot,
    }
}

#[tokio::test]
async fn the_handshake_pushes_in_order() {
    let rig = Rig::new();
    let page = rig.controller().await;
    let texts = page.texts().await;
    assert_eq!(texts[0], "MODE websockets");
    assert!(
        texts[1].starts_with("DISPLAY_CONFIG_UPDATE,"),
        "{}",
        texts[1]
    );
    let payload: Json =
        serde_json::from_str(texts[1].strip_prefix("DISPLAY_CONFIG_UPDATE,").unwrap()).unwrap();
    assert_eq!(payload["type"], json!("display_config_update"));
    assert_eq!(payload["wayland"], json!(false));
    assert!(
        payload.get("layouts").is_none(),
        "layouts only where one exists"
    );
    let settings = typed(&texts, "server_settings").expect("server_settings");
    assert_eq!(
        settings["settings"]["ws_max_message_bytes"]["value"],
        json!(8 * 1024 * 1024)
    );
    assert!(
        settings.get("displayId").is_none(),
        "the handshake's is built for the primary and names none"
    );
}

#[tokio::test]
async fn secure_mode_authenticates_first() {
    let rig = Rig::new();
    *rig.tokens.table.lock() = Some(vec![("good".into(), entry("controller", Json::Null))]);
    rig.service.st.lock().last_connections.clear();
    assert!(
        rig.connect("bad", "", None).await.is_none(),
        "an unknown token ends the connection"
    );
    let page = rig
        .connect("good", "viewer", Some("3"))
        .await
        .expect("a provisioned token connects");
    let texts = page.texts().await;
    assert_eq!(
        texts[0],
        r#"AUTH_SUCCESS,{"role":"controller","slot":null}"#
    );
    assert_eq!(texts[1], "MODE websockets");
    assert_eq!(texts[2], "MK_ACCESS,1");
    assert_eq!(
        page.client().perms().role,
        "controller",
        "the token governs, not the query"
    );
}

#[tokio::test]
async fn a_second_connection_from_one_address_is_debounced() {
    let rig = Rig::new();
    let first = rig.connect("", "", None).await;
    assert!(first.is_some());
    assert!(rig.connect("", "", None).await.is_none(), "closed 4029");
    advance(0.6);
    assert!(
        rig.connect("", "", None).await.is_some(),
        "past the 500 ms debounce"
    );
    reset_clock();
}

/// A switch of the link sends every page to connect anew: each passes once, whatever their number
/// behind one address, and none after them or once the time for it is over.
#[tokio::test]
async fn pages_a_switch_moves_are_not_debounced() {
    let rig = Rig::new();
    let (_owner, _viewer) = (rig.owner("a").await, rig.viewer().await);
    rig.service.expect_back();
    for _ in 0..2 {
        assert!(rig.connect("", "", None).await.is_some());
    }
    assert!(rig.connect("", "", None).await.is_none(), "one too many");
    rig.service.expect_back();
    advance(0.04);
    assert!(rig.connect("", "", None).await.is_some(), "in time");
    advance(0.02);
    assert!(rig.connect("", "", None).await.is_none(), "too late");
    reset_clock();
}

#[tokio::test]
async fn gz_is_echoed_and_a_gzip_frame_dispatches_as_text() {
    let rig = Rig::new();
    let mut page = rig.owner("a").await;
    page.clear().await;
    page.say("_gz,1").await;
    assert!(page.has("_gz,1").await);
    assert!(page.client().gz());
    let _ = page.conn.handle_binary(gzip_frame(b"kd,65")).await;
    settle().await;
    assert!(
        rig.input.messages.lock().iter().any(|m| m.0 == "kd,65"),
        "inflated into the input dialect"
    );
    let before = rig.input.messages.lock().len();
    let _ = page
        .conn
        .handle_binary(Bytes::from_static(&[0x05, 1, 2, 3]))
        .await;
    let _ = page.conn.handle_binary(Bytes::new()).await;
    assert_eq!(
        rig.input.messages.lock().len(),
        before,
        "an undecodable or empty frame is dropped"
    );
}

#[tokio::test]
async fn a_sent_probe_is_echoed_to_any_role() {
    let rig = Rig::new();
    let mut page = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    page.clear().await;
    viewer.clear().await;
    page.say("_sent,7").await;
    viewer.say("_sent,8").await;
    assert!(page.has("_sent,7").await);
    assert!(viewer.has("_sent,8").await);
    page.clear().await;
    page.say("_sent,x").await;
    page.say("_sent,-1").await;
    settle().await;
    assert!(
        !page.texts().await.iter().any(|t| t.starts_with("_sent,")),
        "only a counter is echoed"
    );
    assert!(rig.input.messages.lock().is_empty());
}

#[tokio::test]
async fn a_viewer_sends_only_what_it_may() {
    let rig = Rig::new();
    let mut viewer = rig.viewer().await;
    for verb in [
        "kd,65",
        "m,1,2,0,0",
        "cw,aGk=",
        "cmd,xterm",
        "kr",
        "cr",
        "_pointer_echo,1",
        "vb,100",
    ] {
        viewer.say(verb).await;
    }
    assert!(
        rig.input.messages.lock().is_empty(),
        "{:?}",
        rig.input.messages.lock()
    );
    viewer.say("js,b,0,1,1").await;
    assert!(rig.input.messages.lock().is_empty(), "no slot, no gamepad");
    viewer.say("REQUEST_KEYFRAME").await;
    let _ = viewer
        .conn
        .handle_binary(Bytes::from_static(&[0x02, 9, 9]))
        .await;
    assert!(viewer.has("MICROPHONE_DISABLED").await);
    let _ = viewer
        .conn
        .handle_binary(Bytes::from_static(&[0x06, 0, 0, 9]))
        .await;
    assert!(viewer.has("WEBCAM_DISABLED").await);
    viewer.clear().await;
    let _ = viewer
        .conn
        .handle_binary(Bytes::from_static(&[0x02, 9, 9]))
        .await;
    assert!(
        !viewer.has("MICROPHONE_DISABLED").await,
        "told once per connection"
    );
}

#[tokio::test]
async fn a_controllers_first_settings_lays_the_display_out_and_starts_it() {
    let rig = Rig::new();
    let page = rig.owner("a").await;
    settle().await;
    assert_eq!(
        rig.layout(PRIMARY_DISPLAY).map(|l| (l.w, l.h)),
        Some((1280, 720))
    );
    let capture = rig.primary_capture();
    assert!(capture.has("start 1280x720"), "{:?}", capture.calls.lock());
    let texts = page.texts().await;
    assert!(texts.iter().any(|t| t == "PAGE_VISIBILITY"));
    let resolution = typed(&texts, "stream_resolution").expect("stream_resolution");
    assert_eq!(
        resolution,
        json!({"type": "stream_resolution", "width": 1280, "height": 720, "displayId": "primary"})
    );
    assert!(
        texts
            .iter()
            .any(|t| t.starts_with("DISPLAY_CONFIG_UPDATE,") && t.contains("\"layouts\""))
    );
    assert!(
        rig.display
            .calls
            .lock()
            .iter()
            .any(|c| c == "layout 1280x720"),
        "the total is framebuffer aligned by 8"
    );
    let summary = rig
        .service
        .settings_applied_summary("peer", PRIMARY_DISPLAY);
    assert!(
        summary.contains("settings applied for 'primary': 1280x720, h264enc"),
        "{summary}"
    );
}

#[tokio::test]
async fn resizes_wait_for_a_display_and_dimensions_are_made_even() {
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say("r,800x600").await;
    assert!(
        rig.input.messages.lock().is_empty(),
        "a page on no display has nothing to resize"
    );
    page.say(r#"SETTINGS,{"initialClientWidth":1281,"initialClientHeight":721,"tabId":"a"}"#)
        .await;
    assert_eq!(
        rig.layout(PRIMARY_DISPLAY).map(|l| (l.w, l.h)),
        Some((1280, 720))
    );
    rig.service.handle_resize("1024x768", PRIMARY_DISPLAY).await;
    assert_eq!(
        rig.layout(PRIMARY_DISPLAY).map(|l| (l.w, l.h)),
        Some((1024, 768))
    );
    rig.service
        .handle_resize("not a size", PRIMARY_DISPLAY)
        .await;
    assert_eq!(
        rig.layout(PRIMARY_DISPLAY).map(|l| (l.w, l.h)),
        Some((1024, 768))
    );
}

#[tokio::test]
async fn frames_fan_out_as_pixelflux_framed_them_and_acks_measure_the_owner() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say("SETTINGS,{}").await;
    settle().await;
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    capture.deliver(2, 1, false);
    settle().await;
    for page in [&owner, &viewer] {
        let frames = page.binaries();
        assert_eq!(frames.len(), 2, "one message per frame");
        assert_eq!(&frames[0][..4], &[0x04, 0x11, 0, 1]);
        assert_eq!(&frames[1][..4], &[0x04, 0x10, 0, 2]);
        assert_eq!(
            frames[1].len(),
            112,
            "the header is pixelflux's, sent as is"
        );
    }
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    assert_eq!(
        link.lock().last_sent_frame_id,
        2,
        "the owner's relay stamps"
    );
    viewer.say("CLIENT_FRAME_ACK 2").await;
    assert_eq!(
        link.lock().acknowledged_frame_id,
        -1,
        "a viewer's ack is not the owner's"
    );
    owner.say("CLIENT_FRAME_ACK 2 1.5").await;
    assert_eq!(link.lock().acknowledged_frame_id, 2);
    assert!(link.lock().rtt_floor_ms.is_some());
    // The page's clock as the ack left and its count ride behind the hold, and an ack is one
    // without them, with one of them, or with ones that say nothing.
    for ack in [
        "CLIENT_FRAME_ACK 2 40 1763700000123.4 5000",
        "CLIENT_FRAME_ACK 2 40 1763700000123.4",
        "CLIENT_FRAME_ACK 2 40 x 5000",
        "CLIENT_FRAME_ACK 2 40 1763700000123.4 -1",
    ] {
        link.lock().acknowledged_frame_id = -1;
        owner.say(ack).await;
        assert_eq!(link.lock().acknowledged_frame_id, 2, "{ack}");
    }
    for bad in [
        "CLIENT_FRAME_ACK",
        "CLIENT_FRAME_ACK -1",
        "CLIENT_FRAME_ACK 65536",
        "CLIENT_FRAME_ACK x",
    ] {
        owner.say(bad).await;
        assert_eq!(link.lock().acknowledged_frame_id, 2, "{bad} is refused");
    }
}

/// A clock's ping goes to a page that answers them itself as text, past a proxy that would
/// answer a protocol ping, and its answer is the clock's round trip but no word of the page's.
#[tokio::test]
async fn a_page_that_says_so_answers_the_clocks_pings_itself() {
    let rig = Rig::new();
    let mut owner = rig.written("a").await;
    let pings = |page: &RigPage| {
        let sent = page.page.sent.lock();
        let protocol = sent.iter().filter(|f| matches!(f, Frame::Ping(_))).count();
        (protocol, sent.len())
    };
    owner.clear().await;
    owner.client().ping_behind();
    settle().await;
    assert_eq!(pings(&owner).0, 1, "a page that said nothing");
    owner.say("_ping,1").await;
    settle().await;
    owner.clear().await;
    let counter = owner.client().ping_behind();
    owner.client().fire_ahead(Frame::Ping(Bytes::new()));
    settle().await;
    assert!(owner.has(&format!("_ping,{counter}")).await);
    assert_eq!(pings(&owner).0, 1, "the heartbeat stays the socket's");
    assert!(owner.client().uplink.lock().ping_outstanding(counter));
    owner.say(&format!("_pong,{counter}")).await;
    assert!(!owner.client().uplink.lock().ping_outstanding(counter));
}

/// The opening ping's answer is a proxy's until the page says it answers pings itself: that
/// reading goes, and the page's own takes its place.
#[tokio::test]
async fn a_page_that_answers_pings_replaces_the_openings_round_trip() {
    let rig = Rig::new();
    let mut owner = rig.written("a").await;
    let client = owner.client().clone();
    client.ping_opening(|_| {});
    let proxied = client.uplink.lock().next_ping - 1;
    client.note_pong(&proxied.to_be_bytes());
    assert!(client.opening_rtt_ms().is_some());
    let late = client.ping_behind();
    client.uplink.lock().observe_floor(250, 1.0);
    owner.say("_ping,1").await;
    assert_eq!(client.opening_rtt_ms(), None);
    client.note_pong(&proxied.to_be_bytes());
    client.note_pong(&late.to_be_bytes());
    assert_eq!(client.uplink.lock().rtt_us, None, "nor in the ping clock");
    assert_eq!(
        client.uplink.lock().observe_floor(42_000, 2.0),
        42_000,
        "nor in its floor"
    );
    assert_eq!(
        client.opening_rtt_ms(),
        None,
        "a late answer of the proxy's"
    );
    let own = client.uplink.lock().next_ping - 1;
    assert!(own > proxied);
    owner.say("_ping,1").await;
    assert_eq!(
        client.uplink.lock().next_ping - 1,
        own,
        "said again, it pings no more"
    );
    owner.say(&format!("_pong,{own}")).await;
    assert!(client.opening_rtt_ms().is_some());
}

/// An encoder that restarts numbers its frames from the start again, and the page's acks of the
/// frames before it are still on their way: none of them answers the new frame of its id.
#[tokio::test]
async fn an_ack_from_before_a_restart_is_no_round_trip_of_the_new_frames() {
    let rig = Rig::new();
    let mut owner = rig.written("a").await;
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    let counted = |page: &RigPage| page.binaries().iter().map(Bytes::len).sum::<usize>();
    let before = counted(&owner);
    let viewer = rig.viewer().await;
    settle().await;
    rig.service
        .reset_frame_ids_and_notify(PRIMARY_DISPLAY)
        .await;
    assert!(
        viewer.client().names_an_earlier_frame(0),
        "a viewer may own the display by its next ack"
    );
    capture.deliver(1, 1, true);
    settle().await;
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    owner
        .say(&format!("CLIENT_FRAME_ACK 1 0 1763700000123.4 {before}"))
        .await;
    assert_eq!(link.lock().rtt_floor_ms, None, "the frame 1 before");
    let after = counted(&owner);
    assert!(after > before, "the new frame 1 went out");
    owner
        .say(&format!("CLIENT_FRAME_ACK 1 0 1763700000173.4 {after}"))
        .await;
    assert!(link.lock().rtt_floor_ms.is_some(), "the new frame 1");
}

#[tokio::test]
async fn still_updates_reach_the_pages_that_lay_them_over_their_video_ahead_of_their_frame() {
    use pixelflux::sink::StillUpdate;
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say("SETTINGS,{}").await;
    owner.say("_still,1").await;
    settle().await;
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    let tile = StillUpdate::Tile {
        stamp: 2,
        width: 1280,
        height: 720,
        rect: [0, 0, 16, 16],
        png: vec![1, 2, 3],
        more: false,
    };
    let clear = StillUpdate::Clear {
        stamp: 3,
        width: 1280,
        height: 720,
        rects: vec![[0, 0, 16, 16]],
    };
    // The tile waits for room on the path; the clear behind it does not.
    capture.deliver_still(vec![tile.clone(), clear.clone()]);
    capture.deliver(2, 1, false);
    settle().await;
    let sent = owner.binaries();
    let at = |m: &Bytes| sent.iter().position(|b| b == m);
    let (tile_at, clear_at) = (at(&still_message(&tile)), at(&still_message(&clear)));
    let frame_at = sent.iter().position(|b| b[..4] == [0x04, 0x10, 0, 2]);
    assert!(clear_at.is_some() && tile_at.is_some(), "{sent:?}");
    assert!(clear_at < tile_at && clear_at < frame_at, "{sent:?}");
    assert!(
        viewer.binaries().iter().all(|b| b[0] != 0x08),
        "a page that did not ask is sent none"
    );
}

#[tokio::test]
async fn a_still_tile_goes_in_parts_to_a_page_that_joins_them() {
    use pixelflux::sink::StillUpdate;
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    owner.say("_stillparts,1").await;
    owner.say("_still,1").await;
    settle().await;
    let capture = rig.primary_capture();
    let tile = StillUpdate::Tile {
        stamp: 2,
        width: 1280,
        height: 720,
        rect: [0, 0, 64, 16],
        png: vec![7; 2000],
        more: false,
    };
    capture.deliver_still(vec![tile.clone()]);
    settle().await;
    let sent = owner.binaries();
    let parts: Vec<&Bytes> = sent.iter().filter(|b| b[..2] == [0x08, 4]).collect();
    assert!(parts.len() > 1, "{sent:?}");
    assert_eq!((parts[0][2], parts[parts.len() - 1][2]), (1, 2));
    let whole: Vec<u8> = parts.iter().flat_map(|p| p[3..].to_vec()).collect();
    assert_eq!(whole, still_message(&tile));
}

#[tokio::test]
async fn unchanged_still_tiles_behind_a_change_stay_off_the_socket() {
    use pixelflux::sink::StillUpdate;
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    owner.say("_stillparts,1").await;
    owner.say("_still,1").await;
    settle().await;
    let capture = rig.primary_capture();
    let tile = |stamp, y| StillUpdate::Tile {
        stamp,
        width: 1280,
        height: 720,
        rect: [0, y, 64, 16],
        png: vec![7; 100],
        more: false,
    };
    let reset = StillUpdate::Reset {
        stamp: 1,
        width: 1280,
        height: 720,
    };
    capture.deliver_still(vec![reset]);
    capture.deliver_still(vec![tile(2, 0), tile(3, 16)]);
    settle().await;
    let sent = owner.binaries();
    let parts: Vec<&Bytes> = sent.iter().filter(|b| b[..2] == [0x08, 4]).collect();
    assert_eq!(parts.len(), 1, "{sent:?}");
    assert_eq!(parts[0][3..], still_message(&tile(2, 0))[..]);
}

/// A page's relay asks for its key frame at the first delta after the page connected, which can be
/// before the page's `_still,1`: the tiles that start over with that key frame pass the page by, so
/// they are asked for again as it joins the display, or the next page's would clear its own.
#[tokio::test]
async fn a_page_joining_behind_its_relays_key_frame_is_sent_the_still_tiles_again() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    let mut page = rig.controller().await;
    capture.deliver(2, 1, false);
    settle().await;
    let key_frames = capture.count("idr");
    page.say("_still,1").await;
    assert_eq!(capture.count("still"), 0);
    page.say(
        r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"b","encoder":"h264enc"}"#,
    )
    .await;
    settle().await;
    assert_eq!(
        (capture.count("idr"), capture.count("still")),
        (key_frames, 1),
        "the relay's key frame serves the page, and its tiles come behind it"
    );
}

/// A page that follows the still screen is not reset when the tiles start over, as it holds them all:
/// one whose browser took the canvas they lay on says so, and is sent all of them again with no key
/// frame, a viewer once a second.
#[tokio::test]
async fn a_page_that_lost_its_still_tiles_is_sent_them_again_without_a_key_frame() {
    use pixelflux::sink::StillUpdate;
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    owner.say("_still,1").await;
    settle().await;
    let capture = rig.primary_capture();
    let (width, height) = (1280, 720);
    capture.deliver_still(vec![StillUpdate::Reset {
        stamp: 1,
        width,
        height,
    }]);
    let restart = |stamp| StillUpdate::Restart {
        stamp,
        width,
        height,
    };
    capture.deliver_still(vec![restart(2)]);
    settle().await;
    let key_frames = capture.count("idr");
    let told =
        |page: &RigPage, update: &StillUpdate| page.binaries().contains(&still_message(update));
    assert!(!told(&owner, &restart(2)), "the page holds its tiles");
    owner.say("_still,lost").await;
    capture.deliver_still(vec![restart(3)]);
    settle().await;
    assert_eq!(
        (capture.count("idr"), capture.count("still")),
        (key_frames, 1)
    );
    assert!(told(&owner, &restart(3)), "{:?}", owner.binaries());

    let mut viewer = rig.viewer().await;
    viewer.say("SETTINGS,{}").await;
    viewer.say("_still,lost").await;
    assert_eq!(capture.count("still"), 1, "it lays none over its video");
    viewer.say("_still,1").await;
    for _ in 0..3 {
        viewer.say("_still,lost").await;
    }
    assert_eq!(capture.count("still"), 2);
}

/// The bytes of the binary messages a page was sent: its count, having got them all.
fn counted(page: &RigPage) -> u64 {
    page.binaries().iter().map(|b| b.len() as u64).sum()
}

/// An ack of frame `id` that leaves now, the page's clock an hour from this one, with
/// `received` bytes counted.
fn stamped(id: u16, received: u64) -> String {
    let stamp = (crate::ws::now() + 3600.0) * 1000.0;
    format!("CLIENT_FRAME_ACK {id} 0 {stamp:.1} {received}")
}

#[tokio::test]
async fn only_the_displays_own_page_has_its_video_held() {
    let rig = Rig::new();
    let mut owner = rig.written("a").await;
    let mut beside = rig.written("b").await;
    settle().await;
    {
        let reg = rig.service.reg.lock();
        assert!(reg.owns(owner.id(), PRIMARY_DISPLAY) && reg.is_beside(beside.id()));
    }
    let capture = rig.primary_capture();
    // Both take two frames and ack each with their clock and their count on it.
    for id in 1..=2u16 {
        capture.deliver(id, 1, id == 1);
        tokio::time::sleep(Duration::from_millis(40)).await;
        owner.say(&stamped(id, counted(&owner))).await;
        beside.say(&stamped(id, counted(&beside))).await;
    }
    assert_eq!((owner.binaries().len(), beside.binaries().len()), (2, 2));
    // The third stands out past the bound, by either page's word of an ack it repeats. The
    // second tab's ack is not its display's: nothing counts the frames a writer would hold
    // for it, so its word paces nothing.
    let had = (counted(&owner), counted(&beside));
    capture.deliver(3, 1, false);
    tokio::time::sleep(Duration::from_millis(160)).await;
    owner.say(&stamped(2, had.0)).await;
    beside.say(&stamped(2, had.1)).await;
    capture.deliver(4, 1, false);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!((owner.binaries().len(), beside.binaries().len()), (3, 4));
    assert!(owner.client().paced() && !beside.client().paced());
}

/// The pings of the socket's round-trip clock a page was sent (`ws::uplink`'s, by their
/// counters), the ones a pong of which acks bytes for the steer.
fn clock_pings(page: &RigPage) -> usize {
    page.page
        .sent
        .lock()
        .iter()
        .filter(
            |f| matches!(f, crate::ws::client::Frame::Ping(p) if p.len() == 8 && p[0] >> 6 == 2),
        )
        .count()
}

#[tokio::test]
async fn padding_is_pinged_only_with_no_frame_awaiting_its_ack() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    capture.deliver(1, 1, true);
    settle().await;
    owner.say("CLIENT_FRAME_ACK 1 0").await;
    capture.deliver(2, 1, false);
    settle().await;
    // The page repeats frame 1's ack on its next tick: it is alive, and frame 2 is still
    // out. A ping behind padding now would have its pong ack bytes past frame 2 first.
    owner.say("CLIENT_FRAME_ACK 1 30").await;
    {
        let l = link.lock();
        assert!(l.unacked_since.is_none() && l.awaits_ack());
    }
    let relay = {
        let reg = rig.service.reg.lock();
        reg.relays
            .get(PRIMARY_DISPLAY)
            .and_then(|group| group.get(&owner.id()).cloned())
            .expect("the owner's relay")
    };
    let padding = |page: &RigPage| page.binaries().iter().filter(|b| b[0] == 0x07).count();
    let before = clock_pings(&owner);
    relay.set_padding(800_000.0, crate::ws::now() + 10.0);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(padding(&owner) >= 3, "{} chunks", padding(&owner));
    assert_eq!(clock_pings(&owner), before, "frame 2 awaits its ack");
    owner.say("CLIENT_FRAME_ACK 2 0").await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        clock_pings(&owner) > before,
        "nothing awaits an ack any more"
    );
    relay.set_padding(0.0, 0.0);
}

/// A train goes out between two pings, whose pongs tell the link how far the path spread it, and
/// the run's next follows them.
#[tokio::test]
async fn a_train_is_read_by_the_pongs_around_it() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    rig.primary_capture().deliver(1, 1, true);
    settle().await;
    owner.say("CLIENT_FRAME_ACK 1 0").await;
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    let relay = {
        let reg = rig.service.reg.lock();
        reg.relays
            .get(PRIMARY_DISPLAY)
            .and_then(|group| group.get(&owner.id()).cloned())
            .expect("the owner's relay")
    };
    let mut steer = CongestionSteer::default();
    let tick = TrainTick {
        target_kbps: 800.0,
        ceiling_kbps: 8000.0,
        content_bps: Some(0.0),
        queue_s: 0.0,
        padded: false,
        back_s: 0.0,
        arrivals: false,
        least: 1200,
        most: 11_584,
        now: 1.0,
    };
    let run = PathTrains::default().tick(&mut steer, tick).0;
    link.lock().link_trains.run = run;
    let counted = |link: &crate::ws::link::DisplayLink| (link.sent_bytes, link.pad_bytes);
    let before = counted(&link.lock());
    let had = owner.page.sent.lock().len();
    relay.send_train(run.unwrap().bytes);
    page_has(&owner.page, had + 3).await;
    let sent: Vec<_> = owner.page.sent.lock()[had..].to_vec();
    let [
        Frame::Ping(ahead),
        Frame::Binary(train),
        Frame::Ping(behind),
    ] = &sent[..]
    else {
        panic!("a ping, the train, a ping: {sent:?}");
    };
    assert!(train.len() == 2000 && train[0] == 0x07);
    let counter = u64::from_be_bytes(ahead[..].try_into().unwrap());
    assert!(
        !owner.client().uplink.lock().ping_outstanding(counter),
        "its pings are no lag of the frames'"
    );
    owner.client().note_pong(ahead);
    owner.client().note_pong(behind);
    page_has(&owner.page, had + 6).await;
    let sent: Vec<_> = owner.page.sent.lock()[had + 3..].to_vec();
    let [
        Frame::Ping(ahead),
        Frame::Binary(train),
        Frame::Ping(behind),
    ] = &sent[..]
    else {
        panic!("the next train between two pings: {sent:?}");
    };
    assert_eq!(train.len(), 4000);
    owner.client().note_pong(ahead);
    tokio::time::sleep(Duration::from_millis(60)).await;
    owner.client().note_pong(behind);
    settle().await;
    assert!(
        link.lock().link_trains.ended.is_some(),
        "spread, the run ends"
    );
    assert_eq!(
        counted(&link.lock()),
        before,
        "the next frame's ack claims none of it"
    );
    assert_eq!(owner.page.sent.lock().len(), had + 6);
}

#[tokio::test]
async fn an_ack_held_on_its_way_back_is_no_longer_a_round_trip_for_it() {
    let rig = Rig::new();
    let mut owner = rig.written("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    for id in 1..=2u16 {
        capture.deliver(id, 1, id == 1);
        tokio::time::sleep(Duration::from_millis(40)).await;
        owner.say(&stamped(id, counted(&owner))).await;
    }
    let before = link.lock().smoothed_rtt;
    assert!(before < 80.0, "{before}");
    // The third frame's ack left the page as promptly, by its stamp, and took 300 ms to
    // come back behind an upload: the round trip the steer reads is the path's still.
    capture.deliver(3, 1, false);
    tokio::time::sleep(Duration::from_millis(40)).await;
    let ack = stamped(3, counted(&owner));
    tokio::time::sleep(Duration::from_millis(300)).await;
    owner.say(&ack).await;
    let after = link.lock().smoothed_rtt;
    assert!(after < before + 40.0, "{before} {after}");
}

/// The screen is read for the next frame though the path of its page has no room for it.
#[tokio::test]
async fn no_frame_waits_for_a_path_before_it_is_captured() {
    let rig = Rig::new();
    let mut owner = rig.written("a").await;
    settle().await;
    let capture = rig.primary_capture();
    for id in 1..=2u16 {
        capture.deliver(id, 1, id == 1);
        tokio::time::sleep(Duration::from_millis(40)).await;
        owner.say(&stamped(id, counted(&owner))).await;
    }
    let had = counted(&owner);
    capture.deliver(3, 1, false);
    tokio::time::sleep(Duration::from_millis(160)).await;
    owner.say(&stamped(2, had)).await;
    for id in 4..=34u16 {
        capture.deliver(id, 1, false);
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(owner.client().paced());
    let last = CodedFrame {
        frame_id: 34,
        bytes: 400_000,
        took: 0.0,
        ahead: 0,
    };
    let relay = {
        let reg = rig.service.reg.lock();
        reg.relays
            .get(PRIMARY_DISPLAY)
            .and_then(|group| group.get(&owner.id()).cloned())
            .expect("the owner's relay")
    };
    assert!(!relay.frame_room(last, false), "the path has no room");
    assert!(rig.service.frame_room(PRIMARY_DISPLAY, last));
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    link.lock().backpressure_enabled = false;
    assert!(
        rig.service.frame_room(PRIMARY_DISPLAY, last),
        "nor at a shut gate"
    );
}

#[tokio::test]
async fn the_gate_counts_the_frames_the_writer_holds_back_from_a_late_path() {
    let rig = Rig::new();
    let mut owner = rig.written("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    // The page takes two frames and acks each with its clock and its count on it.
    for id in 1..=2u16 {
        capture.deliver(id, 1, id == 1);
        tokio::time::sleep(Duration::from_millis(40)).await;
        owner.say(&stamped(id, counted(&owner))).await;
    }
    assert_eq!(owner.binaries().len(), 2);
    // The third stands out past the bound, by the page's word of an ack it repeats.
    let had = counted(&owner);
    capture.deliver(3, 1, false);
    tokio::time::sleep(Duration::from_millis(160)).await;
    owner.say(&stamped(2, had)).await;
    // The writer holds the next back, and thirty more wait behind it with the relay.
    for id in 4..=34u16 {
        capture.deliver(id, 1, false);
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(owner.binaries().len(), 3, "held back from the late path");
    assert!(owner.client().paced());
    assert!(link.lock().backpressure_enabled);
    // Two frames are out past the newest acked, far under what the gate allows: it shuts
    // for the frames that wait, which only the writer's pacing has it count.
    let at = crate::ws::now() + 2.0;
    for k in 0..2 {
        rig.service
            .backpressure_check(PRIMARY_DISPLAY, &link, at + f64::from(k) * 0.5, 0.0)
            .await;
    }
    let l = link.lock();
    assert!(
        !l.backpressure_enabled && l.gate_counts.triggered == 1,
        "{:?}",
        l.gate_counts
    );
}

#[tokio::test]
async fn a_paused_or_secondary_socket_leaves_the_primary_fan_out() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say("SETTINGS,{}").await;
    viewer.say("STOP_VIDEO").await;
    assert!(viewer.has("VIDEO_STOPPED").await);
    let capture = rig.primary_capture();
    assert!(capture.is_capturing_now(), "the owner still consumes it");
    capture.deliver(1, 1, true);
    settle().await;
    assert!(viewer.binaries().is_empty());
}

#[tokio::test]
async fn the_last_unpaused_consumer_stops_the_capture_and_the_reset_is_sent_once() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    owner.clear().await;
    owner.say("STOP_VIDEO").await;
    let texts = owner.texts().await;
    assert_eq!(
        texts
            .iter()
            .filter(|t| *t == "PIPELINE_RESETTING primary")
            .count(),
        1,
        "{texts:?}"
    );
    assert!(texts.iter().any(|t| t == "VIDEO_STOPPED"));
    assert!(!rig.primary_capture().is_capturing_now());
    owner.clear().await;
    owner.say("START_VIDEO").await;
    assert!(owner.has("VIDEO_STARTED").await);
    assert!(rig.primary_capture().is_capturing_now());
}

/// A page that opens hidden pauses on the server's settings, which can reach it before it has
/// sent its own.
#[tokio::test]
async fn a_page_paused_before_its_settings_starts_with_video_off() {
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say("STOP_VIDEO").await;
    page.say(r#"SETTINGS,{"tabId":"a","initialClientWidth":640,"initialClientHeight":480}"#)
        .await;
    settle().await;
    assert!(rig.service.reg.lock().owns(page.id(), PRIMARY_DISPLAY));
    assert!(
        !rig.service.st.lock().displays[PRIMARY_DISPLAY].video_active,
        "the pause holds for the display the page now owns"
    );
    assert!(
        !rig.service.reg.lock().running.contains(PRIMARY_DISPLAY),
        "nothing is encoded for a page nobody sees"
    );
    page.clear().await;
    page.say("START_VIDEO").await;
    settle().await;
    assert!(page.has("VIDEO_STARTED").await);
    assert!(rig.primary_capture().is_capturing_now());
}

#[tokio::test]
async fn a_page_paused_before_its_settings_stops_the_capture_it_takes_over() {
    let rig = Rig::new();
    let mut old = rig.owner("a").await;
    settle().await;
    old.client().set_closed(Some(1000));
    old.conn.teardown().await;
    assert!(
        rig.primary_capture().is_capturing_now(),
        "kept warm through the grace"
    );
    let mut page = rig.controller().await;
    page.say("STOP_VIDEO").await;
    page.say(r#"SETTINGS,{"tabId":"a","initialClientWidth":1280,"initialClientHeight":720,"encoder":"h264enc"}"#)
        .await;
    settle().await;
    assert!(rig.service.reg.lock().owns(page.id(), PRIMARY_DISPLAY));
    assert!(!rig.primary_capture().is_capturing_now());
    page.clear().await;
    page.say("START_VIDEO").await;
    settle().await;
    assert!(page.has("VIDEO_STARTED").await);
    assert!(rig.primary_capture().is_capturing_now());
}

#[tokio::test]
async fn a_viewers_start_video_is_throttled_and_a_resume_deferred() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say("SETTINGS,{}").await;
    viewer.clear().await;
    viewer.say("START_VIDEO").await;
    assert!(
        viewer.has("PIPELINE_RESETTING primary").await,
        "a shared client needs a decode entry point"
    );
    viewer.clear().await;
    viewer.say("START_VIDEO").await;
    assert!(
        !viewer.has("PIPELINE_RESETTING primary").await,
        "throttled within five seconds"
    );
    viewer.say("STOP_VIDEO").await;
    viewer.clear().await;
    viewer.say("START_VIDEO").await;
    assert!(
        rig.service.reg.lock().video_paused.contains(&viewer.id()),
        "a rapid resume stays paused this cycle"
    );
    assert!(
        rig.service.reg.lock().waking.contains(&viewer.id()),
        "and counts as a consumer while it wakes"
    );
    assert!(!viewer.has("PIPELINE_RESETTING primary").await);
}

/// A viewer that has its first key frame and the delta after it, beside an owner; its capture.
async fn a_viewer_watching(rig: &Rig) -> (RigPage, RigPage, Arc<FakeCapture>) {
    let owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say("START_VIDEO").await;
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    capture.deliver(2, 1, false);
    settle().await;
    viewer.clear().await;
    (owner, viewer, capture)
}

/// Says `START_VIDEO` past the throttle, and returns whether the page was told to start its
/// decoders over and how many key frames and lost frames the encoder was told of.
async fn asks_again(page: &mut RigPage, capture: &FakeCapture) -> (bool, usize, usize) {
    let told = || (capture.count("idr"), capture.count("invalidate"));
    let before = told();
    page.clear().await;
    advance(6.0);
    page.say("START_VIDEO").await;
    settle().await;
    let after = told();
    (
        page.has("PIPELINE_RESETTING primary").await,
        after.0 - before.0,
        after.1 - before.1,
    )
}

/// A page hears nothing from a still screen. Asking for its stream then, it holds every frame
/// there is, and a key frame would throw away the picture every page had refined.
#[tokio::test]
async fn a_viewer_of_a_still_screen_that_asks_again_costs_no_key_frame() {
    let rig = Rig::new();
    let (_owner, mut viewer, capture) = a_viewer_watching(&rig).await;
    for _ in 0..3 {
        assert_eq!(asks_again(&mut viewer, &capture).await, (false, 0, 0));
    }
    reset_clock();
}

/// A page that joins late has no picture, whatever the pages before it hold.
#[tokio::test]
async fn a_viewer_joining_a_still_screen_is_given_its_key_frame() {
    let rig = Rig::new();
    let (_owner, _viewer, capture) = a_viewer_watching(&rig).await;
    let mut late = rig.viewer().await;
    assert_eq!(asks_again(&mut late, &capture).await, (true, 1, 0));
    assert_eq!(
        asks_again(&mut late, &capture).await,
        (true, 1, 0),
        "and again while none came"
    );
    capture.deliver(3, 3, true);
    settle().await;
    assert_eq!(asks_again(&mut late, &capture).await, (false, 0, 0));
    let mut early = rig.viewer().await;
    capture.deliver(4, 4, true);
    settle().await;
    assert_eq!(
        asks_again(&mut early, &capture).await,
        (true, 1, 0),
        "one whose first frames came before it asked was not ready for them"
    );
    reset_clock();
}

/// A page that lost the last frame before the screen stood still is given a key frame as it asks
/// again, unless one that decodes without the lost frame came since.
#[tokio::test]
async fn a_viewer_that_lost_the_last_frame_is_given_a_key_frame() {
    let rig = Rig::new();
    let (_owner, mut viewer, capture) = a_viewer_watching(&rig).await;
    viewer.say("LOST_FRAME 2").await;
    settle().await;
    assert_eq!(asks_again(&mut viewer, &capture).await, (true, 1, 0));
    capture.deliver(3, 3, true);
    capture.deliver(4, 3, false);
    settle().await;
    viewer.say("LOST_FRAME 4").await;
    capture.deliver(5, 4, false);
    settle().await;
    assert!(asks_again(&mut viewer, &capture).await.0, "5 needs 4");
    capture.deliver(6, 6, true);
    capture.deliver(7, 6, false);
    settle().await;
    viewer.say("LOST_FRAME 7").await;
    capture.deliver(8, 6, false);
    settle().await;
    assert_eq!(
        asks_again(&mut viewer, &capture).await,
        (false, 0, 0),
        "8 goes past 7"
    );
    reset_clock();
}

/// Nor does it wait to ask: nothing follows the last frame that would show the page what it lacks,
/// so it is given the key frame a second on, one for all it lost, and none where a frame that goes
/// past the lost one came by then.
#[tokio::test(start_paused = true)]
async fn a_viewers_lost_last_frame_is_made_good_unasked() {
    let rig = Rig::new();
    let (_owner, mut viewer, capture) = a_viewer_watching(&rig).await;
    let idrs = capture.count("idr");
    viewer.say("LOST_FRAME 2").await;
    viewer.say("LOST_FRAME 2").await;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(capture.count("idr"), idrs, "a frame may yet go past it");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(capture.count("idr"), idrs + 1);
    capture.deliver(3, 3, true);
    capture.deliver(4, 3, false);
    settle().await;
    advance(6.0);
    viewer.say("LOST_FRAME 4").await;
    capture.deliver(5, 3, false);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(capture.count("idr"), idrs + 1);
    reset_clock();
}

/// A page back from the background starts its decoders over: a key frame at once, and another as it
/// asks again while none came, though its relay sent it frames before it went.
#[tokio::test]
async fn a_viewer_back_from_the_background_is_given_its_key_frame() {
    let rig = Rig::new();
    let (_owner, mut viewer, capture) = a_viewer_watching(&rig).await;
    viewer.say("STOP_VIDEO").await;
    assert_eq!(asks_again(&mut viewer, &capture).await, (true, 1, 0));
    assert_eq!(asks_again(&mut viewer, &capture).await, (true, 1, 0));
    capture.deliver(3, 3, true);
    settle().await;
    assert_eq!(asks_again(&mut viewer, &capture).await, (false, 0, 0));
    viewer.say("REQUEST_KEYFRAME").await;
    assert!(
        asks_again(&mut viewer, &capture).await.0,
        "nor does one whose decoder waits for a key frame go without"
    );
    reset_clock();
}

/// The settings a viewer sends start its own view and nothing else, however often it does.
#[tokio::test]
async fn a_viewers_settings_said_again_reach_nobody_else() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say("SETTINGS,{}").await;
    settle().await;
    advance(5.0);
    let capture = rig.primary_capture();
    let idrs = capture.count("idr");
    owner.clear().await;
    viewer.clear().await;
    for _ in 0..50 {
        viewer.say("SETTINGS,{}").await;
        advance(0.01);
    }
    settle().await;
    let told = owner.texts().await;
    let own = viewer.texts().await;
    reset_clock();
    assert!(told.is_empty(), "the owner is told {} times", told.len());
    assert!(typed(&own, "stream_resolution").is_some(), "{own:?}");
    let asked = capture.count("idr") - idrs;
    assert!(asked <= 1, "{asked} key frames in half a second");
}

#[tokio::test]
async fn lost_frames_and_key_frames_are_floored() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    settle().await;
    let capture = rig.primary_capture();
    owner.say("LOST_FRAME 70000").await;
    assert!(capture.has(&format!("invalidate {} false", 70000 & 0xFFFF)));
    owner.say("LOST_FRAME 71").await;
    assert!(
        !capture.has("invalidate 71 false"),
        "one invalidation per display per 5 ms"
    );
    advance(0.01);
    owner.say("LOST_FRAME 72").await;
    assert!(capture.has("invalidate 72 false"));
    owner.say("LOST_FRAME nope").await;
    let idrs = capture.count("idr");
    owner.say("REQUEST_KEYFRAME").await;
    owner.say("REQUEST_KEYFRAME").await;
    assert_eq!(capture.count("idr"), idrs + 1, "one per display per 250 ms");
    advance(0.3);
    owner.say("REQUEST_KEYFRAME").await;
    assert_eq!(capture.count("idr"), idrs + 2);
    advance(0.3);
    viewer.say("REQUEST_KEYFRAME").await;
    advance(0.3);
    viewer.say("REQUEST_KEYFRAME").await;
    assert_eq!(
        capture.count("idr"),
        idrs + 3,
        "a page that does not own the display repairs once a second"
    );
    reset_clock();
}

/// A lost frame a floor holds back reaches the encoder once the floor ends, the oldest of those
/// held back standing for the rest: the encoder predicts past a frame and every frame after it,
/// so the later reports alone would leave it predicting from the first, which the page dropped.
#[tokio::test]
async fn a_lost_frame_held_back_by_the_floor_is_told_when_it_ends() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    owner.say("LOST_FRAME 10").await;
    owner.say("LOST_FRAME 20").await;
    owner.say("LOST_FRAME 21").await;
    assert!(capture.has("invalidate 10 false"));
    assert!(
        !capture.has("invalidate 20 false"),
        "one invalidation per display per 5 ms"
    );
    assert!(
        given(&capture, "invalidate 20 false").await,
        "the first frame held back is told once the floor ends"
    );
    assert!(
        !capture.has("invalidate 21 false"),
        "the first stands for the frames after it"
    );
}

/// With tokens, another person's page joins beside the owner also where its browser keeps no tab's
/// name, and the owner's own page takes its display back without one.
#[tokio::test]
async fn a_page_of_another_token_never_takes_the_display_over() {
    let rig = Rig::new();
    let controller = |name: &str| (name.to_string(), entry("controller", Json::Null));
    *rig.tokens.table.lock() = Some(vec![controller("own"), controller("other")]);
    let settings = r#"SETTINGS,{"tabId":TAB,"initialClientWidth":640,"initialClientHeight":480}"#;
    let mut pages = Vec::new();
    for (token, tab) in [("own", r#""a""#), ("other", "null"), ("own", "null")] {
        advance(1.0);
        let mut page = rig.connect(token, "", None).await.unwrap();
        page.say(&settings.replace("TAB", tab)).await;
        settle().await;
        pages.push(page.id());
    }
    let reg = rig.service.reg.lock();
    assert!(reg.is_beside(pages[1]));
    assert!(reg.owns(pages[2], PRIMARY_DISPLAY));
}

/// A report from a page beside the owner that the display's floor holds back, another page
/// having just reported, is told once that floor ends, and spends the page's own floor only then.
#[tokio::test]
async fn a_page_beside_the_owner_held_back_by_the_display_floor_is_told_when_it_ends() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut beside = rig.controller().await;
    beside
        .say(r#"SETTINGS,{"tabId":"b","initialClientWidth":640,"initialClientHeight":480}"#)
        .await;
    settle().await;
    assert!(rig.service.reg.lock().is_beside(beside.id()));
    let capture = rig.primary_capture();
    owner.say("LOST_FRAME 50").await;
    beside.say("LOST_FRAME 48").await;
    assert!(capture.has("invalidate 50 false"));
    assert!(
        !capture.has("invalidate 48 false"),
        "one invalidation per display per 5 ms"
    );
    assert!(
        given(&capture, "invalidate 48 false").await,
        "the page's report is told once the display's floor ends"
    );
}

/// A report a page's own floor holds back is dropped and leaves that floor where it was: most
/// such reports name frames encoded before the page's last report reached the encoder, which
/// that report already covers, so the next run the page reports past the floor is told at once.
#[tokio::test]
async fn a_report_the_pages_own_floor_holds_back_does_not_extend_it() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let mut beside = rig.controller().await;
    beside
        .say(r#"SETTINGS,{"tabId":"b","initialClientWidth":640,"initialClientHeight":480}"#)
        .await;
    settle().await;
    assert!(rig.service.reg.lock().is_beside(beside.id()));
    let capture = rig.primary_capture();
    beside.say("LOST_FRAME 30").await;
    assert!(capture.has("invalidate 30 false"));
    advance(0.99);
    beside.say("LOST_FRAME 31").await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    advance(0.2);
    beside.say("LOST_FRAME 50").await;
    assert!(
        capture.has("invalidate 50 false"),
        "the run past the floor is told at once"
    );
    assert!(!capture.has("invalidate 31 false"));
    reset_clock();
}

/// A page asking for a key frame holds none of the frames sent before the one it asked for:
/// its decoder waits for that one, so the encoder is told of no frame until the page holds it.
#[tokio::test]
async fn a_page_asking_for_a_key_frame_holds_nothing_until_it_takes_one() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    capture.deliver(2, 1, false);
    settle().await;
    assert!(
        capture.has("acknowledge 2 true"),
        "the page holds what its relay wrote"
    );
    owner.say("REQUEST_KEYFRAME").await;
    capture.deliver(3, 2, false);
    settle().await;
    assert!(
        !capture.has("acknowledge 3 true"),
        "nor what its relay writes while it waits for the key frame"
    );
    assert!(!capture.has("acknowledge 3 false"));
    capture.deliver(4, 4, true);
    settle().await;
    capture.deliver(5, 4, false);
    settle().await;
    assert!(
        capture.has("acknowledge 5 true"),
        "the key frame starts its holdings afresh"
    );
}

/// A key frame request the floors refuse leaves the page counted as holding what its relay
/// writes: only a request taken brings the key frame that counts the page again.
#[tokio::test]
async fn a_key_frame_request_the_floor_refuses_leaves_the_page_counted() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut beside = rig.controller().await;
    beside
        .say(r#"SETTINGS,{"tabId":"b","initialClientWidth":640,"initialClientHeight":480}"#)
        .await;
    settle().await;
    assert!(rig.service.reg.lock().is_beside(beside.id()));
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    owner.say("REQUEST_KEYFRAME").await;
    capture.deliver(2, 2, true);
    settle().await;
    let idrs = capture.count("idr");
    beside.say("REQUEST_KEYFRAME").await;
    assert_eq!(
        capture.count("idr"),
        idrs,
        "one request per display per 250 ms"
    );
    capture.deliver(3, 2, false);
    settle().await;
    let pages = rig
        .service
        .reg
        .lock()
        .common
        .get(&(PRIMARY_DISPLAY.to_string(), true))
        .map(|common| common.pages());
    assert_eq!(
        pages,
        Some(2),
        "both pages hold the frames they were sent since the key frame"
    );
}

#[tokio::test]
async fn every_key_frame_request_is_counted_by_its_cause() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    settle().await;
    let capture = rig.primary_capture();
    let metrics = &rig.metrics;
    let pages = metrics.keyframe_requests(PRIMARY_DISPLAY, "page");
    rig.service
        .schedule_idr_for_page(owner.id(), PRIMARY_DISPLAY);
    assert_eq!(
        metrics.keyframe_requests(PRIMARY_DISPLAY, "page"),
        pages + 1,
        "a page starting on the display decodes from one"
    );
    assert_eq!(
        metrics.all_keyframe_requests(PRIMARY_DISPLAY),
        capture.count("idr"),
        "every request that reached the encoder is counted, and nothing else"
    );
    owner.say("REQUEST_KEYFRAME").await;
    owner.say("REQUEST_KEYFRAME").await;
    assert_eq!(
        metrics.keyframe_requests(PRIMARY_DISPLAY, "client"),
        1,
        "a request the floor thins is not counted"
    );
    advance(0.3);
    viewer.say("REQUEST_KEYFRAME").await;
    rig.service
        .schedule_idr(PRIMARY_DISPLAY, KeyFrameCause::FanoutLag);
    rig.service
        .schedule_idr(PRIMARY_DISPLAY, KeyFrameCause::Restart);
    assert_eq!(
        (
            metrics.keyframe_requests(PRIMARY_DISPLAY, "client"),
            metrics.keyframe_requests(PRIMARY_DISPLAY, "fanout_lag"),
            metrics.keyframe_requests(PRIMARY_DISPLAY, "restart"),
        ),
        (2, 1, 1)
    );
    assert_eq!(
        metrics.all_keyframe_requests(PRIMARY_DISPLAY),
        capture.count("idr")
    );
    reset_clock();
}

#[test]
fn the_invalidation_line_names_who_lost_the_frame_and_not_the_encoders_answer() {
    assert_eq!(
        crate::ws::server::invalidation_line(PRIMARY_DISPLAY, 71, false, 0),
        "Display 'primary': frame 71 lost by a client; the encoder stops predicting from it."
    );
    assert_eq!(
        crate::ws::server::invalidation_line(PRIMARY_DISPLAY, 72, true, 3),
        "Display 'primary': frame 72 left out by a relay; the encoder stops predicting from it. \
         (+3 more in the last 5 s)"
    );
}

#[tokio::test]
async fn a_relays_invalidations_are_logged_apart_from_a_clients() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let logged = |rig: &Rig, withheld: bool| {
        rig.service
            .reg
            .lock()
            .invalidation_log
            .get(&(PRIMARY_DISPLAY.to_string(), withheld))
            .map(|e| e.1)
    };
    rig.service
        .schedule_invalidation(PRIMARY_DISPLAY, 70, false);
    rig.service.schedule_invalidation(PRIMARY_DISPLAY, 71, true);
    assert_eq!(
        (logged(&rig, false), logged(&rig, true)),
        (Some(0), Some(0)),
        "a relay's first report within five seconds of a client's has a line of its own"
    );
    rig.service
        .schedule_invalidation(PRIMARY_DISPLAY, 72, false);
    assert_eq!(
        (logged(&rig, false), logged(&rig, true)),
        (Some(1), Some(0)),
        "a second report of the same cause is counted into the next line"
    );
    advance(5.0);
    rig.service
        .schedule_invalidation(PRIMARY_DISPLAY, 73, false);
    assert_eq!(logged(&rig, false), Some(0), "and logged five seconds on");
    reset_clock();
}

#[tokio::test]
async fn a_rate_change_during_a_layout_pass_is_the_refresh_the_display_keeps() {
    let rig = Rig::new();
    let _page = rig.owner("a").await;
    settle().await;
    rig.service.handle_opcode_fps(144.0, PRIMARY_DISPLAY).await;
    assert_eq!(*rig.display.refresh.lock(), Some(144.0));
    // A pass that read 144 fps is setting the modes of a new size when the rate changes.
    let layouts = |rig: &Rig| {
        let calls = rig.display.calls.lock();
        calls.iter().filter(|c| c.starts_with("layout")).count()
    };
    let before = layouts(&rig);
    let hold = Arc::new(tokio::sync::Notify::new());
    *rig.display.hold_layout.lock() = Some(hold.clone());
    let service = rig.service.clone();
    let pass =
        tokio::spawn(async move { service.handle_resize("1600x900", PRIMARY_DISPLAY).await });
    while layouts(&rig) == before {
        settle().await;
    }
    rig.service.handle_opcode_fps(90.0, PRIMARY_DISPLAY).await;
    assert!(
        rig.primary_capture().has("framerate 90"),
        "the capture takes the rate without waiting for the pass"
    );
    hold.notify_one();
    pass.await.unwrap();
    for _ in 0..100 {
        if *rig.display.refresh.lock() == Some(90.0) {
            break;
        }
        settle().await;
    }
    assert_eq!(
        *rig.display.refresh.lock(),
        Some(90.0),
        "the pass's mode-set cannot leave the display at the rate it read before the change"
    );
}

#[tokio::test]
async fn a_capture_still_starting_takes_the_live_requests() {
    let rig = Rig::new();
    let mut page = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    // The display's capture mid-start: its module takes requests, its settings are registered after.
    {
        let cs = rig
            .service
            .st
            .lock()
            .instances
            .remove(PRIMARY_DISPLAY)
            .map(|i| i.settings)
            .unwrap();
        rig.service
            .st
            .lock()
            .starting
            .insert(PRIMARY_DISPLAY.to_string(), cs);
        rig.service.reg.lock().running.remove(PRIMARY_DISPLAY);
    }
    rig.service
        .handle_opcode_video_bitrate(4000.0, PRIMARY_DISPLAY)
        .await;
    assert!(
        capture.has("bitrate 4000"),
        "a bitrate set while the capture starts reaches its encoder"
    );
    assert_eq!(
        rig.service.st.lock().starting[PRIMARY_DISPLAY].video_bitrate_kbps,
        4000,
        "and is what it is registered with"
    );
    rig.service.handle_opcode_fps(30.0, PRIMARY_DISPLAY).await;
    assert!(capture.has("framerate 30"));
    assert_eq!(
        rig.service.st.lock().starting[PRIMARY_DISPLAY].target_fps,
        30.0
    );
    let idrs = capture.count("idr");
    rig.service
        .schedule_idr(PRIMARY_DISPLAY, KeyFrameCause::Restart);
    assert_eq!(capture.count("idr"), idrs + 1);
    rig.service
        .schedule_invalidation(PRIMARY_DISPLAY, 70000, false);
    assert!(capture.has(&format!("invalidate {} false", 70000 & 0xFFFF)));
    assert!(
        rig.service
            .relay_lost(page.id(), PRIMARY_DISPLAY, 71, true, false)
    );
    assert!(
        capture.has("invalidate 71 true"),
        "a frame a relay left out reaches it as withheld"
    );
    {
        rig.service.reg.lock().captures.remove(PRIMARY_DISPLAY);
        rig.service.st.lock().starting.clear();
    }
    let calls = capture.calls.lock().len();
    rig.service
        .handle_opcode_video_bitrate(3000.0, PRIMARY_DISPLAY)
        .await;
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].video_bitrate,
        3000.0,
        "with no capture the rate is stored"
    );
    assert_eq!(capture.calls.lock().len(), calls, "and nothing is called");
    page.say("_stats,0").await;
}

#[tokio::test]
async fn the_decode_pace_holds_the_capture_and_never_outlives_its_page() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    settle().await;
    let capture = rig.primary_capture();
    owner.say(r#"SETTINGS,{"framerate":60}"#).await;
    settle().await;
    viewer.say("DECODE_PACE 41").await;
    assert!(
        !capture.has("framerate 41"),
        "a viewer's is its own gate's to answer"
    );
    owner.say("DECODE_PACE 41").await;
    assert!(capture.has("framerate 41"));
    assert!(
        !capture.has("display rate"),
        "the display keeps its refresh, so its applications keep drawing at it"
    );
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].framerate,
        60.0,
        "the chosen rate stays stored"
    );
    let n = capture.count("framerate");
    owner.say("DECODE_PACE 41").await;
    assert_eq!(
        capture.count("framerate"),
        n,
        "the same pace again changes nothing"
    );
    owner.say("DECODE_PACE 0").await;
    assert!(
        capture.has("framerate 60"),
        "lifting the pace puts the chosen rate back"
    );
    owner.say("DECODE_PACE 36").await;
    let mut successor = rig.controller().await;
    successor
        .say(r#"SETTINGS,{"tabId":"a","initialClientWidth":1280,"initialClientHeight":720}"#)
        .await;
    settle().await;
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].decode_pace,
        None,
        "a new connection starts unpaced"
    );
    assert!(
        owner
            .has("KILL a new primary client connected connection killed")
            .await
    );
    successor.say("DECODE_PACE 38").await;
    settle().await;
    assert!(
        capture.has("framerate 38"),
        "a reconnecting owner asserting its remembered pace holds capture immediately"
    );
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].framerate,
        60.0,
        "without overwriting the rate the page asked for"
    );
    successor.say(r#"SETTINGS,{"video_crf":28}"#).await;
    settle().await;
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].decode_pace,
        Some(38.0),
        "a live SETTINGS update from the same owner must not wipe its decode pace"
    );
    successor.say(r#"SETTINGS,{"framerate":30}"#).await;
    settle().await;
    assert!(
        capture.has("framerate 30"),
        "a lower chosen framerate is never raised by a higher remembered pace"
    );
    assert!(
        capture.has("display rate 30"),
        "a chosen framerate is the display's refresh as well"
    );
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].capture_fps(),
        30.0
    );
}

#[tokio::test]
async fn a_page_that_speaks_late_takes_nothing_from_the_newer_one_of_its_tab() {
    let rig = Rig::new();
    let first = r#"SETTINGS,{"tabId":"a","initialClientWidth":1280,"initialClientHeight":720}"#;
    let mut late = rig.controller().await;
    let mut other = rig.controller().await;
    let mut owner = rig.owner("a").await;
    settle().await;
    late.say(first).await;
    settle().await;
    assert!(rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY));
    assert!(!owner.client().closed());
    assert!(!owner.has("KILL").await);
    assert!(late.client().closed(), "nobody is at that end any more");

    // An older page of another tab is somebody else, whoever opened first.
    other.say(&first.replace(r#""a""#, r#""b""#)).await;
    settle().await;
    assert!(!other.client().closed());
    // The owner goes on as it was.
    owner.say(r#"SETTINGS,{"framerate":30}"#).await;
    settle().await;
    assert!(!owner.client().closed());
}

#[tokio::test]
async fn the_same_tab_takes_the_display_over_warm() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let starts = capture.count("start");
    let idrs = capture.count("idr");
    let mut next = rig.controller().await;
    next.say(r#"SETTINGS,{"tabId":"a","initialClientWidth":1280,"initialClientHeight":720,"encoder":"h264enc"}"#).await;
    settle().await;
    assert!(
        owner
            .has("KILL a new primary client connected connection killed")
            .await
    );
    assert!(owner.client().closed(), "closed 1000");
    assert!(rig.service.reg.lock().owns(next.id(), PRIMARY_DISPLAY));
    assert!(next.has("PIPELINE_RESETTING primary").await);
    assert_eq!(capture.count("start"), starts, "the capture is kept");
    assert!(capture.count("idr") > idrs);
    assert_eq!(
        rig.service
            .link(PRIMARY_DISPLAY)
            .unwrap()
            .lock()
            .acknowledged_frame_id,
        -1,
        "its acks start over"
    );
}

#[tokio::test]
async fn another_tab_joins_beside_the_owner() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let mut beside = rig.controller().await;
    beside
        .say(r#"SETTINGS,{"tabId":"b","initialClientWidth":640,"initialClientHeight":480}"#)
        .await;
    settle().await;
    assert!(rig.service.reg.lock().is_beside(beside.id()));
    assert!(
        rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY),
        "the owner keeps the display"
    );
    assert_eq!(
        rig.layout(PRIMARY_DISPLAY).map(|l| l.w),
        Some(1280),
        "and its size"
    );
    let texts = beside.texts().await;
    assert!(texts.iter().any(|t| t == "PIPELINE_RESETTING primary"));
    assert_eq!(
        typed(&texts, "display_settings").expect("told what it streams with")["settings"]["encoder"],
        json!("h264enc")
    );
    assert_eq!(
        typed(&texts, "stream_resolution").unwrap()["width"],
        json!(1280)
    );
    beside.say("r,640x480").await;
    beside.say("s,144").await;
    assert!(
        rig.input.messages.lock().is_empty(),
        "the owner sizes the display and sets its density"
    );
    beside.say("kd,65").await;
    assert_eq!(
        rig.input.messages.lock()[0].0,
        "kd,65",
        "its input is a controller's"
    );

    // What it changed on its own follows the owner, and it is told so.
    beside.clear().await;
    beside
        .say(r#"SETTINGS,{"tabId":"b","encoder":"vp8enc","framerate":144}"#)
        .await;
    settle().await;
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].encoder,
        "h264enc"
    );
    assert!(typed(&beside.texts().await, "display_settings").is_some());

    // A pick of the display's size or density is the owner's.
    beside.say(r#"SETTINGS,{"tabId":"b","scaling_dpi":144,"picked":["scaling_dpi","manual_resolution"]}"#).await;
    assert!(rig.display.calls.lock().iter().all(|c| c != "dpi 144"));

    // What its user picked applies, with nothing it did not pick; both pages are told.
    owner.clear().await;
    beside.say(r#"SETTINGS,{"tabId":"b","encoder":"h264enc","video_crf":18,"manual_resolution":true,"picked":["video_crf"]}"#).await;
    settle().await;
    let st_crf = rig.service.st.lock().displays[PRIMARY_DISPLAY].video_crf;
    assert_eq!(st_crf, 18);
    assert_eq!(
        rig.layout(PRIMARY_DISPLAY).map(|l| l.w),
        Some(1280),
        "with nothing it did not pick, the display's geometry among it"
    );
    assert_eq!(
        typed(&owner.texts().await, "display_settings").expect("the owner is told")["settings"]["video_crf"],
        json!(18)
    );
    assert!(rig.primary_capture().has("tunables"), "a crf applies live");
}

/// A page beside the owner that comes back while its old connection lingers takes that one's
/// place; pages of other tabs, the owner's among them, stay.
#[tokio::test]
async fn a_tab_joining_beside_again_replaces_the_page_it_left() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    let mut pages = Vec::new();
    for tab in ["b", "c", "b"] {
        let mut page = rig.controller().await;
        page.say(&format!(
            r#"SETTINGS,{{"tabId":"{tab}","initialClientWidth":640,"initialClientHeight":480}}"#
        ))
        .await;
        settle().await;
        pages.push(page);
    }
    let killed = |texts: Vec<String>| texts.iter().any(|t| t.starts_with("KILL "));
    assert!(killed(pages[0].texts().await), "the page it left is closed");
    assert!(!killed(pages[1].texts().await), "another tab's stays");
    assert!(!killed(pages[2].texts().await));
    assert!(!killed(owner.texts().await), "and so does the owner's");
    let reg = rig.service.reg.lock();
    assert!(reg.owns(owner.id(), PRIMARY_DISPLAY) && reg.is_beside(pages[2].id()));
}

/// A page joining beside the owner is sent one key frame: its relay asks for one at the first
/// delta it drops, and the join asks only where the relay has not.
#[tokio::test]
async fn a_page_joining_beside_is_asked_one_key_frame() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    let mut beside = rig.controller().await;
    settle().await;
    let idrs = capture.count("idr");
    // The page's relay, made at the first frame since it connected, drops the delta and asks.
    capture.deliver(2, 1, false);
    settle().await;
    assert_eq!(
        capture.count("idr"),
        idrs + 1,
        "the relay asks for the page's key frame"
    );
    beside
        .say(r#"SETTINGS,{"tabId":"b","initialClientWidth":640,"initialClientHeight":480}"#)
        .await;
    settle().await;
    assert!(rig.service.reg.lock().is_beside(beside.id()));
    assert_eq!(
        capture.count("idr"),
        idrs + 1,
        "the join adds no second one"
    );
}

#[tokio::test]
async fn a_pick_needs_full_permissions_on_both_pages() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let mut beside = rig.controller().await;
    beside.say(r#"SETTINGS,{"tabId":"b"}"#).await;
    *rig.tokens.mk.lock() = Some("someone".into());
    beside
        .say(r#"SETTINGS,{"tabId":"b","video_crf":40,"picked":["video_crf"]}"#)
        .await;
    assert_ne!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].video_crf,
        40,
        "another token holds keyboard and mouse"
    );
    *rig.tokens.mk.lock() = None;
}

/// The coding and the packet duration a page picks reach the capture together, sanitized, and are
/// what the display's pages are told it runs with; a later payload that repeats them sends none.
#[tokio::test]
async fn a_picked_audio_format_reaches_the_capture_once() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    assert!(
        rig.audio.formats.lock().is_empty(),
        "a page that picked none changes none"
    );
    let picks = r#"SETTINGS,{"tabId":"a","audio_codec":"pcm","audio_frame_duration_ms":"2.5"}"#;
    owner.say(picks).await;
    owner.say(picks).await;
    settle().await;
    let formats = || rig.audio.formats.lock().clone();
    assert_eq!(formats(), [(Some("pcm".into()), Some("2.5".into()))]);
    {
        let st = rig.service.st.lock();
        assert_eq!(st.seeds.audio_codec, "pcm");
        assert_eq!(st.seeds.audio_frame_duration_ms, "2.5");
    }
    owner
        .say(r#"SETTINGS,{"tabId":"a","audio_codec":"pcm","audio_frame_duration_ms":"3"}"#)
        .await;
    settle().await;
    assert_eq!(
        formats().last(),
        Some(&(None, Some("10".into()))),
        "a duration Opus lacks falls back to the server's"
    );
    owner
        .say(r#"SETTINGS,{"tabId":"a","audio_codec":"pcm","audio_frame_duration_ms":"5"}"#)
        .await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","audio_codec":"pcm","audio_frame_duration_ms":"40"}"#)
        .await;
    settle().await;
    assert_eq!(
        rig.service.st.lock().seeds.audio_frame_duration_ms,
        "10",
        "a packet no buffer size runs with is not taken"
    );
}

/// Over WebTransport the capture sends Opus whatever is picked, in packets of the duration picked,
/// and the codec picked is in force again once the mode is WebSockets.
#[tokio::test]
async fn a_picked_audio_codec_holds_over_the_websocket_alone() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","audio_codec":"pcm","audio_frame_duration_ms":"2.5"}"#)
        .await;
    settle().await;
    let last = || rig.audio.formats.lock().last().cloned();
    let codec = |codec: &str| Some((Some(codec.to_string()), None));
    rig.service.follow_codec_picks(false);
    assert_eq!(last(), codec("opus"), "the packets stay as picked");
    owner
        .say(r#"SETTINGS,{"tabId":"a","audio_codec":"pcm","audio_frame_duration_ms":"5"}"#)
        .await;
    settle().await;
    assert_eq!(
        last(),
        Some((None, Some("5".into()))),
        "of a pick meanwhile the codec waits"
    );
    rig.service.follow_codec_picks(true);
    assert_eq!(last(), codec("pcm"));
}

/// A page's first word on the audio it takes stands: a payload that says nothing of it, as the
/// late keyboard layout's, takes nothing back, and no page can have the capture restarted over
/// and over. An older page says it in its first `SETTINGS`.
#[tokio::test]
async fn the_first_word_on_the_audio_a_page_takes_stands() {
    let rig = Rig::new();
    let said = || rig.audio.decodes.lock().clone();
    let mut page = rig.controller().await;
    page.say("_audio,red,pcm").await;
    let both = AudioDecodes {
        red: true,
        pcm: true,
    };
    assert_eq!(said(), [(page.id(), both)], "before any SETTINGS");
    page.say(r#"SETTINGS,{"tabId":"a","audioRedundancy":true}"#)
        .await;
    page.say(r#"SETTINGS,{"keyboardLayout":"se"}"#).await;
    page.say("_audio,red").await;
    settle().await;
    assert_eq!(said(), [(page.id(), both)]);

    let mut older = rig.controller().await;
    older
        .say(r#"SETTINGS,{"tabId":"a","audioRedundancy":true}"#)
        .await;
    let red = AudioDecodes {
        red: true,
        pcm: false,
    };
    assert_eq!(said().last(), Some(&(older.id(), red)));
}

/// A second display's page plays no sound, so the picks its browser stored change no audio.
#[tokio::test]
async fn a_second_display_leaves_the_audio_format_alone() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let mut second = rig.controller().await;
    second
        .say(r#"SETTINGS,{"tabId":"b","displayId":"display2","initialClientWidth":640,"initialClientHeight":480,"audio_codec":"pcm","audio_frame_duration_ms":"2.5"}"#)
        .await;
    settle().await;
    assert!(rig.service.st.lock().displays.contains_key("display2"));
    assert!(rig.audio.formats.lock().is_empty());
    assert_eq!(rig.service.st.lock().seeds.audio_codec, "opus");
}

/// An embedding application's encoder keeps its coding and packets, so its pages are offered those
/// alone and a pick their browser stored for another server is not shown as taken.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_application_s_audio_format_is_the_only_one_offered() {
    let audio = PushAudioHost::new(pcmflux::AudioCaptureSettings {
        frame_duration_ms: 20.0,
        ..Default::default()
    })
    .expect("an encoder");
    let rig = Rig::with(
        Timings::default(),
        |deps| deps.audio = audio,
        |_, fake| fake,
    );
    let mut owner = rig.owner("a").await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","audio_codec":"pcm","audio_frame_duration_ms":"2.5"}"#)
        .await;
    settle().await;
    let payload = rig.service.settings_payload_for_display(PRIMARY_DISPLAY);
    for (key, only) in [("audio_codec", "opus"), ("audio_frame_duration_ms", "20")] {
        assert_eq!(payload[key]["value"], json!(only));
        assert_eq!(payload[key]["allowed"], json!([only]));
    }
}

#[tokio::test]
async fn a_hidden_owner_hands_the_display_to_the_page_that_shows() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let mut beside = rig.controller().await;
    beside.say(r#"SETTINGS,{"tabId":"b"}"#).await;
    owner.say("PAGE_HIDDEN").await;
    settle().await;
    assert!(
        rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY),
        "beside a page that never said it shows"
    );
    beside.say("PAGE_SHOWN").await;
    assert!(
        rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY),
        "an owner just hidden keeps it a moment"
    );
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(rig.service.reg.lock().owns(beside.id(), PRIMARY_DISPLAY));
    assert!(beside.has("DISPLAY_OWNER primary").await);
    assert!(
        rig.service.reg.lock().is_beside(owner.id()),
        "the owner stays beside it"
    );
    assert!(
        rig.service.reg.lock().video_paused.contains(&owner.id()),
        "paused while hidden"
    );
    assert_eq!(
        rig.service
            .link(PRIMARY_DISPLAY)
            .unwrap()
            .lock()
            .rtt_floor_ms,
        None,
        "the link state starts over"
    );
}

#[tokio::test]
async fn an_idle_owner_hands_the_display_to_the_page_in_use() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let mut beside = rig.controller().await;
    beside.say(r#"SETTINGS,{"tabId":"b"}"#).await;
    beside.say("PAGE_SHOWN").await;
    beside.say("m,1,1,0,0").await;
    assert!(
        rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY),
        "an idle owner that never said it shows keeps it"
    );
    owner.say("PAGE_SHOWN").await;
    beside.say("m,2,2,0,0").await;
    assert!(
        rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY),
        "an owner just seated is in use"
    );
    advance(4.0);
    beside.say("ku,65").await;
    assert!(
        rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY),
        "a key's release is no use of a page"
    );
    beside.say("js,a,0,1,0.2").await;
    assert!(
        rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY),
        "nor a gamepad's axis"
    );
    beside.say("m,3,3,1,0").await;
    assert!(
        rig.service.reg.lock().owns(beside.id(), PRIMARY_DISPLAY),
        "an owner gone unused hands the display to the page in use"
    );
    assert!(
        !rig.service.reg.lock().video_paused.contains(&owner.id()),
        "the owner, in view, stays beside it and streams"
    );
    assert!(
        rig.input.messages.lock().iter().any(|m| m.0 == "m,3,3,1,0"),
        "its input taken first"
    );
    reset_clock();
}

#[tokio::test]
async fn audio_is_the_owners_for_itself_and_the_viewers_and_each_beside_pages_own() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let mut beside = rig.controller().await;
    beside.say(r#"SETTINGS,{"tabId":"b"}"#).await;
    let viewer = rig.viewer().await;
    owner.clear().await;
    beside.clear().await;
    viewer.clear().await;
    owner.say("START_AUDIO").await;
    settle().await;
    assert!(owner.has("AUDIO_STARTED").await && viewer.has("AUDIO_STARTED").await);
    assert!(
        !beside.has("AUDIO_STARTED").await,
        "the owner's start is not the page beside it"
    );
    assert_eq!(rig.service.reg.lock().session_audio, Some(true));
    assert!(!rig.service.reg.lock().hears_audio(beside.id()));
    beside.say("START_AUDIO").await;
    settle().await;
    assert!(beside.has("AUDIO_STARTED").await);
    assert!(rig.service.reg.lock().hears_audio(beside.id()));
    owner.say("STOP_AUDIO").await;
    settle().await;
    assert!(
        rig.service.audio_wanted(),
        "the capture runs for the page beside it"
    );
    assert!(*rig.audio.capturing.lock());
    beside.say("STOP_AUDIO").await;
    settle().await;
    assert!(!*rig.audio.capturing.lock(), "nobody hearing, it stops");
    assert!(beside.has("AUDIO_STOPPED").await);
}

/// The page asks for its audio before it sends its settings.
#[tokio::test]
async fn audio_asked_for_before_the_settings_is_the_pages_own() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let viewer = rig.viewer().await;
    owner.say("STOP_AUDIO").await;
    settle().await;
    owner.clear().await;
    viewer.clear().await;
    let mut beside = rig.controller().await;
    beside.say("START_AUDIO").await;
    settle().await;
    beside.say(r#"SETTINGS,{"tabId":"b"}"#).await;
    settle().await;
    assert!(beside.has("AUDIO_STARTED").await);
    assert!(rig.service.reg.lock().hears_audio(beside.id()));
    assert!(*rig.audio.capturing.lock());
    assert!(
        !owner.has("AUDIO_STARTED").await && !viewer.has("AUDIO_STARTED").await,
        "the owner switched the session's off"
    );
    assert!(!rig.service.reg.lock().hears_audio(viewer.id()));
    // The owner's tab, loaded again, takes its display and the session's audio with it.
    let mut again = rig.controller().await;
    again.say("START_AUDIO").await;
    settle().await;
    assert!(!viewer.has("AUDIO_STARTED").await);
    again.say(r#"SETTINGS,{"tabId":"a"}"#).await;
    settle().await;
    assert!(viewer.has("AUDIO_STARTED").await);
    assert!(rig.service.reg.lock().hears_audio(viewer.id()));
    assert!(rig.service.reg.lock().hears_audio(again.id()));
}

#[tokio::test]
async fn the_reconnect_grace_holds_the_display_then_tears_it_down() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    owner.client().set_closed(Some(1006));
    owner.conn.teardown().await;
    assert_eq!(
        *rig.input.released.lock(),
        0,
        "a cut leaves the keys held through the grace"
    );
    assert!(
        rig.service.st.lock().displays.contains_key(PRIMARY_DISPLAY),
        "the entry waits"
    );
    assert!(
        rig.primary_capture().is_capturing_now(),
        "and its capture runs warm"
    );
    assert_eq!(
        rig.input.gamepads.lock().clone(),
        vec![owner.id()],
        "gamepads go at once"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        *rig.input.released.lock(),
        1,
        "released once the page did not come back"
    );
    assert!(!rig.service.st.lock().displays.contains_key(PRIMARY_DISPLAY));
    assert!(!rig.primary_capture().is_capturing_now());
}

/// A page that closes its connection as the link is switched goes over with its keys held; a tab
/// shut then, a role changed, and a page that closes later let them go.
#[tokio::test]
async fn a_page_a_switch_moves_keeps_its_keys_held() {
    for (code, after, released) in [
        (1005, 0.0, 0),
        (1000, 0.04, 0),
        (1001, 0.0, 1),
        (4002, 0.0, 1),
        (1005, 0.06, 1),
    ] {
        let rig = Rig::new();
        let mut owner = rig.owner("a").await;
        settle().await;
        rig.service.expect_back();
        advance(after);
        owner.client().set_closed(Some(code));
        owner.conn.teardown().await;
        assert_eq!(
            *rig.input.released.lock(),
            released,
            "closed with {code} after {after} s"
        );
        reset_clock();
    }
}

#[tokio::test]
async fn a_page_back_within_the_grace_claims_the_display_warm() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let starts = rig.primary_capture().count("start");
    owner.client().set_closed(Some(1000));
    owner.conn.teardown().await;
    assert_eq!(
        *rig.input.released.lock(),
        1,
        "a clean close lets go at once"
    );
    let mut back = rig.controller().await;
    back.say(r#"SETTINGS,{"tabId":"a","initialClientWidth":1280,"initialClientHeight":720,"encoder":"h264enc"}"#).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(rig.service.reg.lock().owns(back.id(), PRIMARY_DISPLAY));
    assert!(
        rig.service.st.lock().displays.contains_key(PRIMARY_DISPLAY),
        "claimed: teardown skipped"
    );
    assert_eq!(
        rig.primary_capture().count("start"),
        starts,
        "on the capture it left running"
    );
}

/// A network's blink takes every page at once: a viewer that went last ends nothing the owner may
/// come back to, its sound and its rate control among it, and all of it ends where neither does.
#[tokio::test]
async fn a_viewer_gone_after_the_owner_leaves_the_grace_to_run() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    settle().await;
    *rig.audio.capturing.lock() = true;
    let paced = || {
        let st = rig.service.st.lock();
        st.backpressure_tasks.contains_key(PRIMARY_DISPLAY)
    };
    assert!(paced());
    for page in [&mut owner, &mut viewer] {
        page.client().set_closed(Some(1006));
        page.conn.teardown().await;
    }
    assert!(rig.primary_capture().is_capturing_now());
    assert!(*rig.audio.capturing.lock(), "the sound runs on");
    assert!(paced(), "and the control of its rate");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!rig.primary_capture().is_capturing_now(), "nobody came");
    assert!(!*rig.audio.capturing.lock() && !paced());
}

/// The page of a second display leaves a moment after the first one's, as with their windows: its
/// grace ends while the shutdown for the first stops the sound, and the pass it asks for is that
/// shutdown's to run.
#[tokio::test]
async fn a_display_left_during_the_shutdown_ends_its_capture() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    let capture = rig.captures.of("display2").unwrap();
    assert!(capture.is_capturing_now());
    let hold = Arc::new(tokio::sync::Notify::new());
    *rig.audio.hold_stop.lock() = Some(hold.clone());
    for page in [&mut owner, &mut second] {
        page.client().set_closed(Some(1006));
        page.conn.teardown().await;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    while !rig.service.st.lock().displays.is_empty() {
        settle().await;
    }
    settle().await;
    hold.notify_one();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!capture.is_capturing_now(), "nobody is left to watch it");
}

#[tokio::test]
async fn an_owner_gone_for_good_promotes_the_page_beside_it() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let mut first = rig.controller().await;
    first.say(r#"SETTINGS,{"tabId":"b"}"#).await;
    let mut second = rig.controller().await;
    second.say(r#"SETTINGS,{"tabId":"c"}"#).await;
    *rig.tokens.mk.lock() = Some("c".into());
    let mut perms = second.client().perms();
    perms.token = Some("c".into());
    second.client().set_perms(perms);
    owner.client().set_closed(Some(1000));
    owner.conn.teardown().await;
    // It claims the display as soon as it is told, or the next page would be: a wait by the clock is
    // longer than that on a busy machine.
    let told = async {
        while !second.has("DISPLAY_OWNER primary").await {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let told = tokio::time::timeout(Duration::from_secs(10), told).await;
    assert!(told.is_ok(), "the oldest with full permissions");
    second.say(r#"SETTINGS,{"tabId":"c"}"#).await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        rig.service.reg.lock().owns(second.id(), PRIMARY_DISPLAY),
        "its settings claim the entry"
    );
    assert!(
        !first.has("DISPLAY_OWNER primary").await,
        "and no one else is promoted"
    );
    assert!(
        rig.service.reg.lock().is_beside(first.id()),
        "the other stays beside it"
    );
    *rig.tokens.mk.lock() = None;
}

#[tokio::test]
async fn a_revoked_page_is_heard_no_more_though_its_socket_stays_open() {
    let rig = Rig::new();
    let entry = |role: &str| TokenEntry {
        role: role.into(),
        slot: Json::Null,
    };
    *rig.tokens.table.lock() = Some(vec![
        ("gone".into(), entry("controller")),
        ("demoted".into(), entry("controller")),
        ("watching".into(), entry("guest")),
    ]);
    let mut pages = Vec::new();
    for token in ["gone", "demoted", "watching"] {
        rig.service.st.lock().last_connections.clear();
        pages.push(rig.connect(token, "", None).await.unwrap());
    }
    *rig.tokens.table.lock() = Some(vec![
        ("demoted".into(), entry("viewer")),
        ("watching".into(), entry("guest")),
    ]);
    rig.service.reconcile_clients().await;
    assert!(
        !pages[2].client().revoked(),
        "a role that reads as a viewer's is unchanged"
    );
    rig.input.messages.lock().clear();
    for page in &mut pages[..2] {
        page.say("kd,97").await;
        let _ = page.conn.handle_binary(gzip_frame(b"kd,98")).await;
        assert_eq!(page.client().close_code(), Some(4002));
    }
    assert!(rig.input.messages.lock().is_empty());
}

/// The table changes while the handshake waits on its first text, when no reconciliation can
/// find the socket yet.
#[tokio::test]
async fn a_token_revoked_during_its_handshake_opens_no_session() {
    let entry = |role: &str| TokenEntry {
        role: role.into(),
        slot: Json::Null,
    };
    for left in [vec![], vec![("t".to_string(), entry("viewer"))]] {
        let rig = Rig::new();
        *rig.tokens.table.lock() = Some(vec![("t".into(), entry("controller"))]);
        rig.service.st.lock().last_connections.clear();
        let mut connecting = Box::pin(rig.connect("t", "", None));
        assert!(futures::poll!(&mut connecting).is_pending());
        *rig.tokens.table.lock() = Some(left);
        rig.service.reconcile_clients().await;
        if let Some(mut page) = connecting.await {
            page.say("kd,97").await;
        }
        assert!(rig.input.messages.lock().is_empty(), "its input is taken");
        assert!(rig.service.clients().is_empty(), "its socket is served");
    }
}

#[tokio::test]
async fn a_token_table_change_reaches_live_sockets() {
    let rig = Rig::new();
    let table = |entries: Vec<(&str, TokenEntry)>| {
        Some(
            entries
                .into_iter()
                .map(|(t, e)| (t.to_string(), e))
                .collect::<Vec<_>>(),
        )
    };
    *rig.tokens.table.lock() = table(vec![
        ("gone", entry("controller", Json::Null)),
        ("role", entry("controller", Json::Null)),
        ("slot", entry("viewer", json!([1, 2]))),
    ]);
    rig.service.st.lock().last_connections.clear();
    let gone = rig.connect("gone", "", None).await.unwrap();
    rig.service.st.lock().last_connections.clear();
    let role = rig.connect("role", "", None).await.unwrap();
    rig.service.st.lock().last_connections.clear();
    let slot = rig.connect("slot", "", None).await.unwrap();
    slot.clear().await;
    *rig.tokens.table.lock() = table(vec![
        ("role", entry("viewer", Json::Null)),
        ("slot", entry("viewer", json!(2))),
    ]);
    rig.service.reconcile_clients().await;
    assert_eq!(gone.client().close_code(), Some(4002), "token revoked");
    assert_eq!(
        role.client().close_code(),
        Some(4002),
        "permissions changed significantly"
    );
    let texts = slot.texts().await;
    assert_eq!(texts[0], r#"ROLE_UPDATE,{"role":"viewer","slot":2}"#);
    assert_eq!(texts[1], "MK_ACCESS,0");
    assert_eq!(slot.client().perms().slot, json!(2));
    assert_eq!(
        rig.input.lost_slots.lock().clone(),
        vec![(slot.id(), vec![1])],
        "the lost slot is released"
    );
}

#[tokio::test]
async fn secure_input_needs_authority() {
    let rig = Rig::new();
    *rig.tokens.table.lock() = Some(vec![
        ("a".into(), entry("controller", Json::Null)),
        ("b".into(), entry("controller", Json::Null)),
    ]);
    *rig.tokens.mk.lock() = Some("a".into());
    rig.service.st.lock().last_connections.clear();
    let mut holder = rig.connect("a", "", None).await.unwrap();
    rig.service.st.lock().last_connections.clear();
    let mut outranked = rig.connect("b", "", None).await.unwrap();
    assert!(outranked.has("MK_ACCESS,0").await);
    outranked.say("kd,65").await;
    outranked.say("cmd,xterm").await;
    assert!(rig.input.messages.lock().is_empty());
    outranked.say("vb,2000").await;
    assert_eq!(
        rig.input.messages.lock().len(),
        1,
        "what is not input still reaches the dialect"
    );
    holder.say("kd,65").await;
    assert_eq!(rig.input.messages.lock().len(), 2);
}

#[tokio::test]
async fn input_handed_on_lets_go_of_its_holder_s_midi() {
    let rig = Rig::new();
    *rig.tokens.table.lock() = Some(vec![
        ("a".into(), entry("controller", Json::Null)),
        ("b".into(), entry("controller", Json::Null)),
    ]);
    *rig.tokens.mk.lock() = Some("a".into());
    rig.service.st.lock().last_connections.clear();
    let holder = rig.connect("a", "", None).await.unwrap();
    rig.service.st.lock().last_connections.clear();
    let _next = rig.connect("b", "", None).await.unwrap();
    *rig.tokens.mk.lock() = Some("b".into());
    rig.service.reconcile_clients().await;
    assert_eq!(*rig.input.lost_midi.lock(), [holder.id()]);
}

/// The session's windows are for who controls it: a page that is made a viewer, whose token goes,
/// that hands the input on, or whose display another takes is told no more of them at once.
#[tokio::test]
async fn who_controls_the_session_no_more_loses_its_windows() {
    let rig = Rig::new();
    let controller = |token: &str| (token.to_owned(), entry("controller", Json::Null));
    let tokens = ["demoted", "gone", "holder", "next"];
    *rig.tokens.table.lock() = Some(tokens.map(controller).to_vec());
    *rig.tokens.mk.lock() = Some("holder".into());
    let mut pages = Vec::new();
    for token in tokens {
        rig.service.st.lock().last_connections.clear();
        pages.push(rig.connect(token, "", None).await.unwrap());
    }
    let [demoted, gone, holder, next] = &pages[..] else {
        unreachable!("four pages")
    };
    for page in [demoted, gone, holder] {
        page.client().set_chop(true);
    }
    let lost = || std::mem::take(&mut *rig.input.lost_windows.lock());
    rig.service.reconcile_clients().await;
    let others = [demoted.id(), gone.id(), next.id()];
    assert_eq!(lost(), others, "the holder of the input keeps them");

    *rig.tokens.table.lock() = Some(vec![
        ("demoted".into(), entry("viewer", Json::Null)),
        controller("holder"),
        controller("next"),
    ]);
    *rig.tokens.mk.lock() = Some("next".into());
    rig.service.reconcile_clients().await;
    assert_eq!(lost(), [demoted.id(), gone.id(), holder.id()]);
    for page in [demoted, gone] {
        let is_masked = page.client().wants_chop();
        assert!(!is_masked, "nor while its socket is being closed");
    }
}

#[tokio::test]
async fn a_page_whose_display_another_takes_loses_its_windows() {
    let rig = Rig::new();
    let mut old = rig.controller().await;
    old.say(r#"SETTINGS,{"displayId":"display2","tabId":"a"}"#)
        .await;
    settle().await;
    let mut new = rig.controller().await;
    new.say(r#"SETTINGS,{"displayId":"display2","tabId":"b"}"#)
        .await;
    settle().await;
    assert!(rig.service.reg.lock().owns(new.id(), "display2"));
    assert_eq!(*rig.input.lost_windows.lock(), [old.id()]);
}

#[tokio::test]
async fn stats_go_only_to_a_page_that_asked() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    settle().await;
    owner.clear().await;
    viewer.clear().await;
    rig.service.send_stream_stats();
    settle().await;
    assert!(
        typed(&owner.texts().await, "stream_stats").is_none(),
        "nothing periodic while nobody looks"
    );
    owner.say("_stats,1").await;
    viewer.say("_stats,1").await;
    rig.service.send_stream_stats();
    settle().await;
    let stats = typed(&owner.texts().await, "stream_stats").expect("the controller that asked");
    assert_eq!(stats["displayId"], json!("primary"));
    assert_eq!(stats["stats"]["cpu_percent"], json!(12.5));
    assert_eq!(stats["stats"]["throttled"], json!(false));
    assert!(stats["stats"].get("rtt_ms").is_some());
    assert!(
        typed(&viewer.texts().await, "stream_stats").is_none(),
        "a shared viewer is sent neither"
    );
    owner.clear().await;
    owner.say("_stats,0").await;
    rig.service.send_stream_stats();
    settle().await;
    assert!(typed(&owner.texts().await, "stream_stats").is_none());
    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, Default::default())
        .await;
    assert!(typed(&owner.texts().await, "stream_info").is_some());
}

/// The frames before a picture stood may have waited in a queue, and nothing else is acked until it
/// moves again.
#[tokio::test]
async fn a_picture_that_stands_is_told_the_round_trip_of_the_line() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    owner.say("_stats,1").await;
    settle().await;
    let link = rig.service.link(PRIMARY_DISPLAY).expect("a link");
    let acked = |ago: f64| {
        let mut link = link.lock();
        (link.smoothed_rtt, link.acked_at) = (4_900.0, crate::ws::now() - ago);
    };
    acked(0.0);
    let pinged = pings(&owner).len();
    owner.clear().await;
    rig.service.send_stream_stats();
    settle().await;
    let told = typed(&owner.texts().await, "stream_stats").expect("figures");
    assert_eq!(told["stats"]["rtt_ms"], json!(4_900.0));
    assert!(pings(&owner).is_empty(), "{pinged} pings before");

    acked(60.0);
    rig.service.send_stream_stats();
    settle().await;
    let ping = pings(&owner).last().cloned().expect("a ping");
    owner.client().note_pong(&ping);
    owner.clear().await;
    rig.service.send_stream_stats();
    settle().await;
    let told = typed(&owner.texts().await, "stream_stats").expect("figures");
    let line = told["stats"]["rtt_ms"].as_f64().expect("a figure");
    assert!(line < 4_000.0, "{line}");
}

#[tokio::test]
async fn reconciliation_waits_for_publication_and_leaves_the_send_set_clean() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let actual = settled_encoder("x264", false);
    *capture.info.lock() = Some(actual.clone());
    *capture.info_delay.lock() = Duration::ZERO;
    rig.service
        .st
        .lock()
        .instances
        .get_mut(PRIMARY_DISPLAY)
        .unwrap()
        .settings
        .video_reference_frames = 0;
    let starts = capture.count("start");
    let socket = FakeSocket::new(owner.id(), 0.0, 0, crate::ws::client::Liveness::default());
    socket
        .hold_stream_info
        .store(true, std::sync::atomic::Ordering::Relaxed);
    rig.service
        .reg
        .lock()
        .clients
        .insert(owner.id(), socket.client.clone());
    let service = rig.service.clone();
    let socket_client = socket.client.clone();
    let publication = tokio::spawn(async move {
        service
            .send_stream_message(
                socket_client,
                json!({"type": "stream_info", "displayId": PRIMARY_DISPLAY}),
            )
            .await;
    });
    for _ in 0..20 {
        if rig.service.reg.lock().stats_sending.contains(&owner.id()) {
            break;
        }
        settle().await;
    }
    assert!(rig.service.reg.lock().stats_sending.contains(&owner.id()));
    publication.abort();
    let _ = publication.await;
    socket
        .hold_stream_info
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(
        !rig.service.reg.lock().stats_sending.contains(&owner.id()),
        "cancelling an in-flight publication releases its send-set membership"
    );

    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, crate::stats::stream_info_message(&actual))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(capture.count("start"), starts + 1);
    let writes = socket.writes.lock().len();
    rig.service
        .send_stream_message(
            socket.client.clone(),
            json!({"type": "stream_info", "probe": true}),
        )
        .await;
    assert!(socket.writes.lock().len() > writes);
    socket.stop();
}

#[tokio::test]
async fn a_stream_box_is_rebroadcast_with_the_layout() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    owner.clear().await;
    rig.service
        .set_client_stream_box("nowhere", 1.0, 2.0, 1.0, 1.0)
        .await;
    rig.service
        .set_client_stream_box(PRIMARY_DISPLAY, 1.0, 2.0, 0.01, 1.0)
        .await;
    rig.service
        .set_client_stream_box(PRIMARY_DISPLAY, 1.0e6, 2.0, 1.0, 1.0)
        .await;
    assert!(
        owner.texts().await.is_empty(),
        "an unknown display or an impossible box is ignored"
    );
    rig.service
        .set_client_stream_box(PRIMARY_DISPLAY, 10.0, 20.0, 1.5, 2.0)
        .await;
    let texts = owner.texts().await;
    let payload: Json =
        serde_json::from_str(texts[0].strip_prefix("DISPLAY_CONFIG_UPDATE,").unwrap()).unwrap();
    let layout = &payload["layouts"]["primary"];
    assert_eq!(
        (&layout["originX"], &layout["originY"]),
        (&json!(10.0), &json!(20.0))
    );
    assert_eq!(
        (&layout["scaleX"], &layout["scaleY"]),
        (&json!(1.5), &json!(2.0))
    );
    owner.clear().await;
    rig.service
        .set_client_stream_box(PRIMARY_DISPLAY, 11.0, 20.0, 1.5, 2.0)
        .await;
    assert!(owner.texts().await.is_empty(), "floored at 0.2 s");
    advance(0.3);
    rig.service
        .set_client_stream_box(PRIMARY_DISPLAY, 10.0, 20.0, 1.5, 2.0)
        .await;
    assert!(owner.texts().await.is_empty(), "the same box is no change");
    reset_clock();
}

#[tokio::test]
async fn a_page_payload_carries_what_its_display_streams_with() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    owner.say(r#"SETTINGS,{"tabId":"a","framerate":24,"video_crf":33,"rate_control_mode":"crf","encoder":"jpeg"}"#).await;
    settle().await;
    let payload = rig.service.settings_payload_for_display(PRIMARY_DISPLAY);
    assert_eq!(payload["framerate"]["default"], json!(24));
    assert_eq!(payload["rate_control_mode"]["value"], json!("crf"));
    assert_eq!(payload["video_crf"]["default"], json!(33));
    assert_eq!(payload["encoder"]["value"], json!("jpeg"));
    let session = rig.service.st.lock().seeds.encoder.clone();
    let other = rig.service.settings_payload_for_display("display2");
    assert_eq!(
        other["encoder"]["value"],
        json!(session),
        "a display holding no picks gets the session encoder"
    );
}

#[tokio::test]
async fn a_structural_switch_restarts_the_capture_and_re_announces_it() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    let viewer = rig.viewer().await;
    settle().await;
    let capture = rig.primary_capture();
    let starts = capture.count("start");
    owner.clear().await;
    viewer.clear().await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","encoder":"vp8enc"}"#)
        .await;
    settle().await;
    assert_eq!(capture.count("start"), starts + 1);
    assert_eq!(capture.count("stop"), 1);
    assert_eq!(
        typed(&viewer.texts().await, "server_settings").expect("viewers re-key their demux")["settings"]
            ["encoder"]["value"],
        json!("vp8enc")
    );
    assert!(owner.has("PIPELINE_RESETTING primary").await);
    assert!(
        !rig.service.st.lock().displays[PRIMARY_DISPLAY].cpu_encode_threading,
        "unset, a vp8enc session runs one thread"
    );
    let tunables = capture.count("tunables");
    owner
        .say(r#"SETTINGS,{"tabId":"a","encoder":"vp8enc","video_crf":21}"#)
        .await;
    settle().await;
    assert_eq!(
        capture.count("start"),
        starts + 1,
        "a repeated encoder is no switch"
    );
    assert_eq!(
        capture.count("tunables"),
        tunables + 1,
        "and a tunable applies live"
    );
}

#[tokio::test]
async fn software_encoding_does_not_outlive_a_cpu_only_encoder() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let use_cpu = |rig: &Rig| rig.service.st.lock().displays[PRIMARY_DISPLAY].use_cpu;
    assert!(!use_cpu(&rig));
    owner
        .say(r#"SETTINGS,{"tabId":"a","encoder":"jpeg"}"#)
        .await;
    settle().await;
    assert!(use_cpu(&rig), "jpeg switches to software");
    owner
        .say(r#"SETTINGS,{"tabId":"a","encoder":"h264enc"}"#)
        .await;
    settle().await;
    assert!(!use_cpu(&rig), "returning to h264enc restores hardware");
}

#[tokio::test]
async fn a_demoted_codec_reaches_the_pages() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","encoder":"av1enc"}"#)
        .await;
    settle().await;
    owner.clear().await;
    *rig.primary_capture().active.lock() = None;
    rig.service.settle_active_codec(PRIMARY_DISPLAY, 9).await;
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].encoder,
        "av1enc",
        "an undecided capture changes nothing"
    );
    *rig.primary_capture().active.lock() = Some("av1".into());
    rig.service.settle_active_codec(PRIMARY_DISPLAY, 0).await;
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].encoder,
        "av1enc",
        "the requested codec changes nothing"
    );
    assert!(typed(&owner.texts().await, "server_settings").is_none());
    *rig.primary_capture().active.lock() = Some("h264".into());
    rig.service.settle_active_codec(PRIMARY_DISPLAY, 0).await;
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].encoder,
        "h264enc"
    );
    assert_eq!(
        typed(&owner.texts().await, "server_settings").unwrap()["settings"]["encoder"]["value"],
        json!("h264enc")
    );
}

#[tokio::test(start_paused = true)]
async fn the_codec_of_a_capture_that_waits_is_read_once_it_streams() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","encoder":"av1enc"}"#)
        .await;
    let capture = rig.primary_capture();
    *capture.state.lock() = ("running".into(), Some("the computer is locked".into()));
    tokio::time::sleep(Duration::from_secs(60)).await;
    *capture.active.lock() = Some("h264".into());
    *capture.state.lock() = ("running".into(), None);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].encoder,
        "h264enc"
    );
}

fn settled_encoder(name: &str, hardware: bool) -> pixelflux::StreamInfo {
    pixelflux::StreamInfo {
        info: pixelflux::report::StreamInfo {
            encoder: name.into(),
            hardware,
            codec: "h264",
            ..Default::default()
        },
        renderer: None,
    }
}

/// Resizes the primary, has its capture tell which encoder it came to, and returns the starts since
/// `before` and whether the display is on hardware.
async fn resized_on(rig: &Rig, size: &str) -> (usize, bool) {
    let capture = rig.primary_capture();
    let before = capture.count("start");
    rig.service.handle_resize(size, PRIMARY_DISPLAY).await;
    settle().await;
    for _ in 0..2 {
        let info = capture.info.lock().clone().unwrap();
        rig.service
            .publish_stream_info(PRIMARY_DISPLAY, crate::stats::stream_info_message(&info))
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let hardware = capture.info.lock().as_ref().unwrap().info.hardware;
    (capture.count("start") - before, hardware)
}

#[tokio::test]
async fn a_resize_asks_for_the_hardware_encoder_a_size_was_refused() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    *capture.reselect_backend.lock() = true;
    *capture.hardware_refuses.lock() = |w, _| w == 1600;
    *capture.info.lock() = Some(settled_encoder("x264", false));
    let refused = crate::stats::stream_info_message(&settled_encoder("x264", false));
    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, refused)
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!capture.info.lock().as_ref().unwrap().info.hardware);

    assert!(resized_on(&rig, "1400x800").await.1, "another size");
    assert_eq!(resized_on(&rig, "1200x800").await, (0, true), "in place");

    // One that refuses throughout is asked three times in a row, then once a minute.
    *capture.hardware_refuses.lock() = |_, _| true;
    *capture.info.lock() = Some(settled_encoder("x264", false));
    let mut starts = Vec::new();
    for size in ["1300x800", "1320x800", "1340x800", "1360x800", "1380x800"] {
        let (more, hardware) = resized_on(&rig, size).await;
        assert!(!hardware);
        starts.push(more);
    }
    assert_eq!(starts, [1, 2, 2, 0, 0]);
    advance(crate::ws::server::HARDWARE_AGAIN_S);
    *capture.hardware_refuses.lock() = |_, _| false;
    // The second start is for the reference depth, which no probe foretold here.
    assert_eq!(resized_on(&rig, "1420x800").await, (2, true), "a minute on");
    assert!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY]
            .fell_back
            .is_none()
    );
    reset_clock();
}

#[tokio::test]
async fn an_nvenc_planned_capture_that_settles_on_software_restores_one_reference() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    {
        let mut st = rig.service.st.lock();
        st.displays.get_mut(PRIMARY_DISPLAY).unwrap().framerate = 8.0;
        let instance = st.instances.get_mut(PRIMARY_DISPLAY).unwrap();
        instance.opened_references = 0;
        instance.settings.video_reference_frames = 0;
        instance.settings.target_fps = 8.0;
    }
    *capture.reselect_backend.lock() = true;
    let nvenc = settled_encoder("NVENC", true);
    *capture.info.lock() = Some(nvenc.clone());
    let starts = capture.count("start");
    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, crate::stats::stream_info_message(&nvenc))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(capture.count("start"), starts);

    *capture.info.lock() = Some(settled_encoder("", false));
    rig.service
        .reconcile_reference_frames(PRIMARY_DISPLAY)
        .await;
    assert_eq!(capture.count("start"), starts, "encoder still pending");

    // Mid-stream failure demotion reports the same actual software encoder as startup fallback.
    let actual = settled_encoder("x264", false);
    *capture.info.lock() = Some(actual.clone());
    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, crate::stats::stream_info_message(&actual))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    {
        let starts_now = capture.starts.lock();
        assert_eq!(
            starts_now.len(),
            starts + 1,
            "the actual software session is reopened with the WebSocket cap"
        );
        assert_eq!(starts_now.last().unwrap().video_reference_frames, 1);
        assert_eq!(starts_now.last().unwrap().encode_node_index, -1);
        assert_eq!(starts_now.last().unwrap().target_fps, 8.0);
        assert_eq!(
            capture.info.lock().as_ref().unwrap().info.encoder,
            "x264",
            "the corrected reopen stays on the actual software backend"
        );
        assert_eq!(
            rig.service.st.lock().instances[PRIMARY_DISPLAY]
                .settings
                .video_reference_frames,
            1
        );
        assert_eq!(
            rig.service
                .capture_settings(PRIMARY_DISPLAY, rig.layout(PRIMARY_DISPLAY).unwrap())
                .unwrap()
                .video_reference_frames,
            1,
            "a later live settings refresh does not reapply the startup hint"
        );
        assert_eq!(
            rig.service
                .capture_settings(PRIMARY_DISPLAY, rig.layout(PRIMARY_DISPLAY).unwrap())
                .unwrap()
                .encode_node_index,
            -1,
            "later settings retain the software demotion"
        );
    }
    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, crate::stats::stream_info_message(&actual))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        capture.count("start"),
        starts + 1,
        "the software report does not start an NVENC/software restart cycle"
    );
}

#[tokio::test]
async fn an_actual_nvenc_session_keeps_its_reference_window_without_a_restart() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    {
        let mut st = rig.service.st.lock();
        let instance = st.instances.get_mut(PRIMARY_DISPLAY).unwrap();
        instance.opened_references = 0;
        instance.settings.video_reference_frames = 0;
    }
    let actual = settled_encoder("NVENC", true);
    *capture.info.lock() = Some(actual.clone());
    let starts = capture.count("start");

    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, crate::stats::stream_info_message(&actual))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(capture.count("start"), starts);
    assert_eq!(
        rig.service.st.lock().instances[PRIMARY_DISPLAY]
            .settings
            .video_reference_frames,
        0
    );
}

#[tokio::test]
async fn actual_non_nvenc_sessions_keep_their_existing_reference_cap() {
    for (encoder, hardware) in [
        ("x264", false),
        ("VAAPI", true),
        ("V4L2M2M", true),
        ("TEGRA", true),
    ] {
        let rig = Rig::new();
        let _owner = rig.owner("a").await;
        settle().await;
        let capture = rig.primary_capture();
        assert_eq!(
            rig.service.st.lock().instances[PRIMARY_DISPLAY]
                .settings
                .video_reference_frames,
            1
        );
        if !hardware {
            rig.service
                .st
                .lock()
                .instances
                .get_mut(PRIMARY_DISPLAY)
                .unwrap()
                .settings
                .encode_node_index = -1;
        }
        let actual = settled_encoder(encoder, hardware);
        *capture.info.lock() = Some(actual.clone());
        let starts = capture.count("start");

        rig.service
            .publish_stream_info(PRIMARY_DISPLAY, crate::stats::stream_info_message(&actual))
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        assert_eq!(capture.count("start"), starts, "{encoder}");
        assert_eq!(
            rig.service.st.lock().instances[PRIMARY_DISPLAY]
                .settings
                .video_reference_frames,
            1,
            "{encoder}"
        );
    }
}

/// A page taking and releasing pointer lock switches the cursor between its overlay and the
/// captured picture as a live tunable and nothing else: a reconfiguration would follow the
/// layout again, which on Wayland starts the capture over and sets its encoder up again.
#[tokio::test]
async fn native_cursor_rendering_switches_live() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let composited = |rig: &Rig| {
        rig.service.st.lock().instances[PRIMARY_DISPLAY]
            .settings
            .capture_cursor
    };
    let since = |n: usize| capture.calls.lock()[n..].to_vec();
    assert!(!composited(&rig));

    let before = capture.calls.lock().len();
    owner.say("SET_NATIVE_CURSOR_RENDERING,1").await;
    settle().await;
    assert!(composited(&rig), "the cursor goes into the picture");
    assert_eq!(since(before), ["tunables"], "as a live tunable alone");

    let before = capture.calls.lock().len();
    owner.say("SET_NATIVE_CURSOR_RENDERING,0").await;
    settle().await;
    assert!(!composited(&rig), "and back to the page's overlay");
    assert_eq!(since(before), ["tunables"], "as a live tunable alone");
}

/// The cursor a page had composited goes back to the overlay with its socket, since the next page
/// says nothing of one it draws itself; a page that already asked again on a new socket keeps it.
#[tokio::test]
async fn a_composited_cursor_ends_with_the_page_that_asked() {
    let rig = Rig::new();
    let mut phone = rig.owner("a").await;
    settle().await;
    phone.say("SET_NATIVE_CURSOR_RENDERING,1").await;
    phone.client().set_closed(Some(1000));
    phone.conn.teardown().await;
    assert!(!rig.service.st.lock().capture_cursor, "ended with its page");

    let mut old = rig.owner("a").await;
    old.say("SET_NATIVE_CURSOR_RENDERING,1").await;
    let mut new = rig.owner("a").await;
    new.say("SET_NATIVE_CURSOR_RENDERING,1").await;
    old.client().set_closed(Some(1006));
    old.conn.teardown().await;
    assert!(rig.service.st.lock().capture_cursor, "asked for again");
}

/// `p,N` asks for the same cursor and ends the same way, and a page that takes its request back or
/// goes leaves the cursor to another that still asks.
#[tokio::test]
async fn a_composited_cursor_stays_while_any_page_asks() {
    let rig = Rig::new();
    let mut locked = rig.owner("a").await;
    let mut other = rig.owner("a").await;
    settle().await;
    let input = WsInputHost {
        service: rig.service.clone(),
        screens: SessionScreens::new(None, false, None),
    };
    let composited = || rig.service.st.lock().capture_cursor;
    input.pointer_visible(Some(locked.client().id), true).await;
    other.say("SET_NATIVE_CURSOR_RENDERING,1").await;
    other.say("SET_NATIVE_CURSOR_RENDERING,0").await;
    assert!(composited(), "one page still asks");
    other.say("SET_NATIVE_CURSOR_RENDERING,1").await;
    other.client().set_closed(Some(1000));
    other.conn.teardown().await;
    assert!(composited(), "one page still asks");
    locked.client().set_closed(Some(1006));
    locked.conn.teardown().await;
    assert!(!composited(), "the last one is gone");
}

/// A second page on a display whose encoder keeps one reference has the encoder take its own
/// depth in place, as a live tunable with no capture restart, on the CPU and on a GPU. The depth
/// stays once the display is down to one page, through a reconcile, until the capture next starts.
#[tokio::test]
async fn a_second_page_takes_the_encoders_own_reference_depth() {
    for (encoder, hardware) in [("x264", false), ("VAAPI", true)] {
        let rig = Rig::new();
        let _owner = rig.owner("a").await;
        settle().await;
        let capture = rig.primary_capture();
        let frames = |rig: &Rig| {
            rig.service.st.lock().instances[PRIMARY_DISPLAY]
                .settings
                .video_reference_frames
        };
        if !hardware {
            rig.service
                .st
                .lock()
                .instances
                .get_mut(PRIMARY_DISPLAY)
                .unwrap()
                .settings
                .encode_node_index = -1;
        }
        assert_eq!(frames(&rig), 1, "{encoder}: one page, one reference");
        let (starts, tunables) = (capture.count("start"), capture.count("tunables"));

        let mut viewer = rig.viewer().await;
        viewer.say("SETTINGS,{}").await;
        settle().await;
        assert_eq!(frames(&rig), 0, "{encoder}: two pages, its own depth");
        assert!(
            capture.count("tunables") > tunables,
            "{encoder}: taken live"
        );
        let actual = settled_encoder(encoder, hardware);
        *capture.info.lock() = Some(actual.clone());
        for pages in [2, 1] {
            if pages == 1 {
                viewer.say("STOP_VIDEO").await;
                settle().await;
            }
            rig.service
                .publish_stream_info(PRIMARY_DISPLAY, crate::stats::stream_info_message(&actual))
                .await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                frames(&rig),
                0,
                "{encoder}: {pages} page(s), the depth stays"
            );
            assert_eq!(
                capture.count("start"),
                starts,
                "{encoder}: {pages} page(s), nothing restarts for it"
            );
        }

        let layout = rig.layout(PRIMARY_DISPLAY).unwrap();
        rig.service.stop_capture_for_display(PRIMARY_DISPLAY).await;
        rig.service
            .start_capture_for_display(PRIMARY_DISPLAY, layout)
            .await;
        assert_eq!(
            capture.starts.lock().last().unwrap().video_reference_frames,
            1,
            "{encoder}: its next start takes one reference again"
        );
    }
}

/// NVENC takes no depth as it runs. One that opened under the cap, because the startup probe did
/// not name it, is opened again with its own, once, also where a second page had the setting
/// changed before the capture described its encoder.
#[tokio::test]
async fn nvenc_under_the_cap_is_opened_again_for_its_own_depth() {
    for early in [false, true] {
        let rig = Rig::new();
        let _owner = rig.owner("a").await;
        settle().await;
        let capture = rig.primary_capture();
        let opened = || capture.starts.lock().last().unwrap().video_reference_frames;
        assert_eq!(opened(), 1, "one page, one reference");
        let starts = capture.count("start");
        let mut viewer = rig.viewer().await;
        if early {
            viewer.say("SETTINGS,{}").await;
            settle().await;
        }

        let actual = settled_encoder("NVENC", true);
        *capture.info.lock() = Some(actual.clone());
        for _ in 0..2 {
            rig.service
                .reconcile_reference_frames(PRIMARY_DISPLAY)
                .await;
            assert_eq!(capture.count("start"), starts + 1, "a page early: {early}");
            assert_eq!(opened(), 0, "a page early: {early}");
        }
    }
}

/// Have the primary's capture describe its encoder as `name`, as its stream watch reads it.
/// Whether the build carries x264 (pixelflux's `gpl`), whose buffer the server reads a session's
/// references off (`h264_session_references`); a build with OpenH264 in its place has none, and
/// a display described as x264 there predicts past no run.
fn x264_built() -> bool {
    pixelflux::encoders::software::h264_session_references(&pixelflux::CaptureSettings {
        video_reference_frames: 1,
        ..Default::default()
    }) > 0
}

fn describe_encoder(rig: &Rig, name: &str, hardware: bool) {
    let actual = settled_encoder(name, hardware);
    *rig.primary_capture().info.lock() = Some(actual.clone());
    let watch = rig.service.reg.lock().watches.get(PRIMARY_DISPLAY).cloned();
    watch
        .expect("the primary's stream watch")
        .describe(crate::stats::stream_info_message(&actual));
}

/// A page alone on a display whose software encoder keeps one reference has the encoder take its
/// own depth in place at the first run its paced path is left, the reopen's key frame answering
/// the run; with one reference every such run would be a key frame. The depth stays through a
/// reconcile.
#[tokio::test]
async fn a_paced_paths_first_run_has_a_one_reference_encoder_take_its_own_depth() {
    let rig = Rig::new();
    let mut owner = rig.written("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let frames = |rig: &Rig| {
        rig.service.st.lock().instances[PRIMARY_DISPLAY]
            .settings
            .video_reference_frames
    };
    rig.service
        .st
        .lock()
        .instances
        .get_mut(PRIMARY_DISPLAY)
        .unwrap()
        .settings
        .encode_node_index = -1;
    assert_eq!(frames(&rig), 1, "one page, one reference");
    describe_encoder(&rig, "x264", false);
    for id in 1..=2u16 {
        capture.deliver(id, id - 1, id == 1);
        tokio::time::sleep(Duration::from_millis(40)).await;
        owner.say(&stamped(id, counted(&owner))).await;
    }
    // The third stands out past the bound: the path is paced from the next frame on, and the
    // frames it has no room for, each predicting from the one before, are left out.
    let had = counted(&owner);
    capture.deliver(3, 2, false);
    tokio::time::sleep(Duration::from_millis(160)).await;
    owner.say(&stamped(2, had)).await;
    let (starts, tunables) = (capture.count("start"), capture.count("tunables"));
    for id in 4..=8u16 {
        capture.deliver(id, id - 1, false);
        settle().await;
    }
    assert!(owner.client().paced());
    let written = owner.binaries().len();
    assert!(written < 8, "frames were left out: {written} written");
    // The path delivers what it holds: the run is told with the next frame.
    let mut id = 9u16;
    while id < 14 && capture.count("tunables") == tunables && capture.count("invalidate") == 0 {
        owner.say(&stamped(id - 1, counted(&owner))).await;
        capture.deliver(id, id - 1, false);
        settle().await;
        id += 1;
    }
    assert_eq!(frames(&rig), 0, "the encoder's own depth");
    assert_eq!(capture.count("tunables"), tunables + 1, "taken live");
    assert_eq!(capture.count("start"), starts, "with no restart");
    assert_eq!(
        capture.count("invalidate"),
        0,
        "the reopen's key frame answers the run"
    );

    let actual = settled_encoder("x264", false);
    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, crate::stats::stream_info_message(&actual))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(frames(&rig), 0, "the depth stays");
    assert_eq!(
        capture.count("start"),
        starts,
        "and nothing restarts for it"
    );
}

/// An x264 session that took its own depth for its page's paced path keeps one reference again
/// once the path has stayed on time for the hold, which each return doubles, where the steer no
/// longer holds the display below its target; a path that narrows again and again leaves the
/// depth for good once the hold passes its most.
#[tokio::test]
async fn a_paced_paths_depth_is_given_back_once_the_path_stays_on_time() {
    use crate::ws::server::{PACED_DEPTH_HOLD_MAX_S, PACED_DEPTH_HOLD_S};
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    let frames = |rig: &Rig| {
        rig.service.st.lock().instances[PRIMARY_DISPLAY]
            .settings
            .video_reference_frames
    };
    rig.service
        .st
        .lock()
        .instances
        .get_mut(PRIMARY_DISPLAY)
        .unwrap()
        .settings
        .encode_node_index = -1;
    describe_encoder(&rig, "x264", false);
    // A path congestion control no longer holds the display below its target on.
    link.lock().link_kbps = Some(1_000_000.0);
    let mut hold = PACED_DEPTH_HOLD_S;
    let mut returns = 0;
    while hold <= PACED_DEPTH_HOLD_MAX_S {
        assert!(
            rig.service
                .relay_lost(owner.id(), PRIMARY_DISPLAY, 10, true, true)
        );
        assert_eq!(frames(&rig), 0, "deep for the paced path");
        let tunables = capture.count("tunables");
        let deepened = crate::ws::now();
        rig.service
            .backpressure_check(PRIMARY_DISPLAY, &link, deepened + hold - 1.0, 0.0)
            .await;
        assert_eq!(frames(&rig), 0, "within the hold of {hold} s");
        rig.service
            .backpressure_check(PRIMARY_DISPLAY, &link, deepened + hold + 0.5, 0.0)
            .await;
        assert_eq!(frames(&rig), 1, "after a hold of {hold} s on time");
        assert_eq!(capture.count("tunables"), tunables + 1, "taken live");
        returns += 1;
        hold *= 2.0;
    }
    assert_eq!(returns, 4);
    assert!(
        rig.service
            .relay_lost(owner.id(), PRIMARY_DISPLAY, 20, true, true)
    );
    rig.service
        .backpressure_check(PRIMARY_DISPLAY, &link, crate::ws::now() + 1000.0, 0.0)
        .await;
    assert_eq!(
        frames(&rig),
        0,
        "a path that kept narrowing keeps the depth"
    );
}

/// A paced path's depth stays, however long the path is on time, while congestion control
/// holds the display below its target; once it no longer does, the depth is given back. Only
/// the session that keeps its own depth predicts past a run at its reach.
#[tokio::test]
async fn a_paced_paths_depth_stays_while_the_steer_holds_the_display_below_its_target() {
    use crate::ws::server::PACED_DEPTH_HOLD_S;
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    let frames = |rig: &Rig| {
        rig.service.st.lock().instances[PRIMARY_DISPLAY]
            .settings
            .video_reference_frames
    };
    rig.service
        .st
        .lock()
        .instances
        .get_mut(PRIMARY_DISPLAY)
        .unwrap()
        .settings
        .encode_node_index = -1;
    rig.service
        .st
        .lock()
        .displays
        .get_mut(PRIMARY_DISPLAY)
        .unwrap()
        .rate_control_mode = "cbr".into();
    describe_encoder(&rig, "x264", false);
    assert!(!rig.service.predicts_past(PRIMARY_DISPLAY), "one reference");
    assert!(
        rig.service
            .relay_lost(owner.id(), PRIMARY_DISPLAY, 10, true, true)
    );
    assert_eq!(frames(&rig), 0, "deep for the paced path");
    assert_eq!(
        rig.service.predicts_past(PRIMARY_DISPLAY),
        x264_built(),
        "its own depth, in a build with x264"
    );
    let deepened = crate::ws::now();
    link.lock().link_kbps = Some(2_000.0);
    for late in [1.0, 10.0, 100.0] {
        rig.service
            .backpressure_check(
                PRIMARY_DISPLAY,
                &link,
                deepened + PACED_DEPTH_HOLD_S + late,
                0.0,
            )
            .await;
        assert_eq!(
            frames(&rig),
            0,
            "held at 2 Mbit/s: kept {late} s past the hold"
        );
    }
    link.lock().link_kbps = Some(1_000_000.0);
    rig.service
        .backpressure_check(
            PRIMARY_DISPLAY,
            &link,
            deepened + PACED_DEPTH_HOLD_S + 101.0,
            0.0,
        )
        .await;
    assert_eq!(frames(&rig), 1, "no longer held: given back");
    assert!(!rig.service.predicts_past(PRIMARY_DISPLAY));
}

/// A capped CRF display is held below what its own frames asked for over the last 10 to 20 s:
/// light frames on a path that carries what they ask for give a paced path's depth back after
/// the hold; frames asking for more than the path carries keep it however long the path is on
/// time, as a CBR display held below its target does; and the path widening to the target, or
/// a burst of such frames ending on a still screen, gives it back, though the peak its steer
/// reads keeps the burst's largest frame a minute longer.
#[tokio::test]
async fn a_capped_displays_depth_stays_while_its_frames_ask_for_more_than_its_path_carries() {
    use crate::ws::server::PACED_DEPTH_HOLD_S;
    use crate::ws::steer::START_KBPS;
    let rig = Rig::new();
    if !crate::settings::settings().congestion_control().on {
        return;
    }
    let owner = rig.owner("a").await;
    settle().await;
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    let frames = |rig: &Rig| {
        rig.service.st.lock().instances[PRIMARY_DISPLAY]
            .settings
            .video_reference_frames
    };
    let fps = {
        let mut st = rig.service.st.lock();
        st.instances
            .get_mut(PRIMARY_DISPLAY)
            .unwrap()
            .settings
            .encode_node_index = -1;
        let display = st.displays.get_mut(PRIMARY_DISPLAY).unwrap();
        display.rate_control_mode = "crf".into();
        display.capture_fps()
    };
    // x264 reads the peak a capped display is steered by.
    let described = {
        let mut described = settled_encoder("x264", false);
        described.info.capped = true;
        described
    };
    *rig.primary_capture().info.lock() = Some(described.clone());
    rig.service
        .reg
        .lock()
        .watches
        .get(PRIMARY_DISPLAY)
        .cloned()
        .expect("the primary's stream watch")
        .describe(crate::stats::stream_info_message(&described));
    let hi = crate::settings::settings().video_bitrate().1.as_f64();
    assert!(hi / 8.0 >= START_KBPS, "a range a light frame sits within");
    // The bytes of a delta frame that asks for `kbps` at the display's frame rate.
    let frame = |kbps: f64| (kbps * 1000.0 / 8.0 / fps) as usize;
    let deepen = |frame_id: u16| {
        assert!(
            rig.service
                .relay_lost(owner.id(), PRIMARY_DISPLAY, frame_id, true, true)
        );
        assert_eq!(frames(&rig), 0, "deep for the paced path");
        crate::ws::now()
    };

    let deepened = deepen(10);
    {
        let mut link = link.lock();
        link.link_kbps = Some(hi / 2.0);
        link.note_frame(2, frame(hi / 8.0), false, deepened);
    }
    rig.service
        .backpressure_check(
            PRIMARY_DISPLAY,
            &link,
            deepened + PACED_DEPTH_HOLD_S + 1.0,
            0.0,
        )
        .await;
    assert_eq!(
        frames(&rig),
        1,
        "frames asking for an eighth of the target on a path of half of it: given back"
    );

    let deepened = deepen(20);
    link.lock().link_kbps = Some(hi / 4.0);
    let mut frame_id = 3;
    for late in [1.0, 10.0, 100.0] {
        let at = deepened + 2.0 * PACED_DEPTH_HOLD_S + late;
        frame_id += 1;
        link.lock().note_frame(frame_id, frame(hi), false, at - 1.0);
        rig.service
            .backpressure_check(PRIMARY_DISPLAY, &link, at, 0.0)
            .await;
        assert_eq!(
            frames(&rig),
            0,
            "frames asking for the target on a path of a quarter of it: kept {late} s past the hold"
        );
    }
    let at = deepened + 2.0 * PACED_DEPTH_HOLD_S + 101.0;
    link.lock().link_kbps = Some(hi);
    link.lock()
        .note_frame(frame_id + 1, frame(hi), false, at - 1.0);
    rig.service
        .backpressure_check(PRIMARY_DISPLAY, &link, at, 0.0)
        .await;
    assert_eq!(
        frames(&rig),
        1,
        "the path widened to the target: given back"
    );

    deepen(30);
    let burst = at + 1.0;
    link.lock().link_kbps = Some(hi / 4.0);
    link.lock().note_frame(40, frame(hi), false, burst);
    rig.service
        .backpressure_check(PRIMARY_DISPLAY, &link, burst + 1.0, 0.0)
        .await;
    assert_eq!(
        frames(&rig),
        0,
        "the burst's frames ask for more than its path"
    );
    let still = burst + 2.0 * PACED_DEPTH_HOLD_S;
    assert!(
        link.lock().peak_ceiling(hi, fps) > hi / 4.0,
        "the peak still reads the burst's frame"
    );
    rig.service
        .backpressure_check(PRIMARY_DISPLAY, &link, still, 0.0)
        .await;
    assert_eq!(
        frames(&rig),
        1,
        "a still screen for two holds after the burst: given back"
    );
}

/// A run is told early only where x264's buffer holds it: deep at 2560x1600 it holds every
/// reference, at 3840x2160 and 60 fps its level holds five frames, too few for a run of
/// `VIDEO_RELAY_REACH_FRAMES` and the frame before it, as one reference is. A build without x264
/// holds none.
#[tokio::test]
async fn an_x264_session_predicts_past_a_run_only_where_its_buffer_holds_it() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    describe_encoder(&rig, "x264", false);
    let size = |rig: &Rig, width: i32, height: i32, references: u32| {
        let mut st = rig.service.st.lock();
        let settings = &mut st.instances.get_mut(PRIMARY_DISPLAY).unwrap().settings;
        settings.width = width;
        settings.height = height;
        settings.target_fps = 60.0;
        settings.video_reference_frames = references;
    };
    let x264 = x264_built();
    size(&rig, 2560, 1600, 1);
    assert!(!rig.service.predicts_past(PRIMARY_DISPLAY), "one reference");
    size(&rig, 2560, 1600, 0);
    assert_eq!(
        rig.service.predicts_past(PRIMARY_DISPLAY),
        x264,
        "every reference"
    );
    size(&rig, 3840, 2160, 0);
    assert!(
        !rig.service.predicts_past(PRIMARY_DISPLAY),
        "five frames at 3840x2160"
    );
    size(&rig, 3840, 1600, 0);
    assert_eq!(
        rig.service.predicts_past(PRIMARY_DISPLAY),
        x264,
        "seven at 3840x1600"
    );
}

/// The frame before a run is held where x264's buffer holds the run and it, told as the frame
/// after the run is coded: at 1920x1080 a run of seven, of its eight references, and not one
/// of eight; at 3840x2160 and 60 fps a run of four, of five; with one reference none, nor in a
/// build without x264.
#[tokio::test]
async fn an_x264_session_holds_the_frame_before_a_run_shorter_than_its_references() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    describe_encoder(&rig, "x264", false);
    let size = |rig: &Rig, width: i32, height: i32, references: u32| {
        let mut st = rig.service.st.lock();
        let settings = &mut st.instances.get_mut(PRIMARY_DISPLAY).unwrap().settings;
        settings.width = width;
        settings.height = height;
        settings.target_fps = 60.0;
        settings.video_reference_frames = references;
    };
    size(&rig, 1920, 1080, 0);
    let x264 = x264_built();
    assert_eq!(
        rig.service.holds_before(PRIMARY_DISPLAY, 7),
        x264,
        "seven of eight"
    );
    assert!(
        !rig.service.holds_before(PRIMARY_DISPLAY, 8),
        "eight of eight"
    );
    size(&rig, 3840, 2160, 0);
    assert_eq!(
        rig.service.holds_before(PRIMARY_DISPLAY, 4),
        x264,
        "four of five"
    );
    assert!(
        !rig.service.holds_before(PRIMARY_DISPLAY, 5),
        "five of five"
    );
    size(&rig, 1920, 1080, 1);
    assert!(
        !rig.service.holds_before(PRIMARY_DISPLAY, 1),
        "one reference"
    );
    describe_encoder(&rig, "nvh264enc", false);
    size(&rig, 1920, 1080, 0);
    assert!(
        !rig.service.holds_before(PRIMARY_DISPLAY, 1),
        "an encoder other than x264"
    );
}

/// Only a paced path's run on an x264 session that keeps one reference deepens it: a run the
/// gate opened, a run on a deeper encoder, and one on any other encoder under the cap each reach
/// the encoder as a loss.
#[tokio::test]
async fn other_runs_reach_the_encoder_as_a_loss() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let frames = |rig: &Rig| {
        rig.service.st.lock().instances[PRIMARY_DISPLAY]
            .settings
            .video_reference_frames
    };
    let lost = |frame: u16, paced: bool| {
        rig.service
            .relay_lost(owner.id(), PRIMARY_DISPLAY, frame, true, paced)
    };
    assert_eq!(frames(&rig), 1);
    describe_encoder(&rig, "VAAPI", true);
    assert!(lost(10, true));
    assert!(capture.has("invalidate 10 true"), "a hardware session");
    rig.service
        .st
        .lock()
        .instances
        .get_mut(PRIMARY_DISPLAY)
        .unwrap()
        .settings
        .encode_node_index = -1;
    describe_encoder(&rig, "libvpx", false);
    assert!(lost(15, true));
    assert!(
        capture.has("invalidate 15 true"),
        "another software encoder"
    );
    describe_encoder(&rig, "x264", false);
    assert!(lost(20, false));
    assert!(capture.has("invalidate 20 true"), "a run the gate opened");
    assert_eq!((frames(&rig), capture.count("tunables")), (1, 0));
    assert!(lost(30, true));
    assert!(!capture.has("invalidate 30 true") && frames(&rig) == 0);
    assert!(lost(40, true));
    assert!(capture.has("invalidate 40 true"), "a deeper encoder");
    assert_eq!(capture.count("tunables"), 1);
}

/// A page on each of two displays is one page per display: the primary keeps one reference.
#[tokio::test]
async fn a_page_on_another_display_leaves_the_primary_one_reference() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "left")).await;
    settle().await;
    assert!(rig.captures.of("display2").is_some());
    assert_eq!(
        rig.service.st.lock().instances[PRIMARY_DISPLAY]
            .settings
            .video_reference_frames,
        1
    );
    assert!(
        rig.primary_capture()
            .starts
            .lock()
            .iter()
            .all(|s| s.video_reference_frames == 1)
    );
}

#[tokio::test]
async fn the_rate_control_and_quality_verbs_apply() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    owner
        .say(r#"SETTINGS,{"tabId":"a","rate_control_mode":"cbr"}"#)
        .await;
    settle().await;
    let starts = capture.count("start");
    rig.service
        .handle_opcode_rate_control("RateControlMode.CRF", PRIMARY_DISPLAY)
        .await;
    settle().await;
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].rate_control_mode,
        "crf"
    );
    assert_eq!(
        capture.count("start"),
        starts + 1,
        "structural: the capture restarts"
    );
    rig.service
        .handle_opcode_rate_control("crf", PRIMARY_DISPLAY)
        .await;
    assert_eq!(
        capture.count("start"),
        starts + 1,
        "the mode it has changes nothing"
    );
    let tunables = capture.count("tunables");
    rig.service.handle_opcode_crf(30, PRIMARY_DISPLAY).await;
    assert_eq!(capture.count("tunables"), tunables + 1);
    rig.service.handle_opcode_audio_bitrate(96000.0).await;
    assert_eq!(rig.audio.bitrates.lock().last(), Some(&96000));
    rig.service
        .handle_opcode_video_bitrate(1.0e9, PRIMARY_DISPLAY)
        .await;
    let hi = crate::settings::settings().video_bitrate().1.as_f64();
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].video_bitrate,
        hi,
        "sanitized like SETTINGS"
    );
    assert!(
        rig.service.st.lock().seeds.video_bitrate == hi,
        "the primary's reseeds the session"
    );
}

#[tokio::test]
async fn native_cursor_rendering_reconfigures_a_running_capture() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let before = capture.starts.lock().len();
    owner.say("SET_NATIVE_CURSOR_RENDERING,true").await;
    settle().await;
    assert!(rig.service.st.lock().capture_cursor);
    assert!(
        rig.service.st.lock().instances[PRIMARY_DISPLAY]
            .settings
            .capture_cursor,
        "the tracked settings carry it"
    );
    assert_eq!(
        capture.starts.lock().len(),
        before,
        "a tunable, followed live"
    );
    assert!(capture.has("tunables"));
}

#[tokio::test]
async fn a_second_display_extends_the_layout() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "left")).await;
    settle().await;
    let (p, s) = (
        rig.layout(PRIMARY_DISPLAY).unwrap(),
        rig.layout("display2").unwrap(),
    );
    assert_eq!((s.x, s.w, s.h), (0, 800, 600));
    assert_eq!(p.x, 800, "the primary moves aside");
    assert!(rig.captures.of("display2").unwrap().has("start 800x600"));
    assert!(
        rig.primary_capture().has("region 800 0 1280 720"),
        "a primary kept live is re-targeted"
    );
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    assert!(
        second.binaries().is_empty(),
        "a secondary's socket leaves the primary fan-out"
    );
    let config = rig.service.display_config_payload();
    assert_eq!(config["displays"], json!(["primary", "display2"]));
    // A partial SETTINGS is no move.
    second
        .say(r#"SETTINGS,{"displayId":"display2","keyboardLayout":"de"}"#)
        .await;
    assert_eq!(rig.layout("display2").unwrap().x, 0);
    assert_eq!(rig.service.st.lock().displays["display2"].position, "left");
}

/// The primary's reset is every page's to hear, a second display's own page among them, but not a
/// viewer's shown another display, which would take it for its own picture's.
#[tokio::test]
async fn a_primarys_reset_goes_to_every_page_but_another_displays_viewers() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    let mut viewer = rig.viewer().await;
    viewer.say(&viewer_settings("display2")).await;
    settle().await;
    for page in [&owner, &second, &viewer] {
        page.clear().await;
    }
    rig.service
        .reset_frame_ids_and_notify(PRIMARY_DISPLAY)
        .await;
    let reset = "PIPELINE_RESETTING primary";
    assert!(owner.has(reset).await && second.has(reset).await);
    assert!(!viewer.has(reset).await);
    second.clear().await;
    owner.clear().await;
    rig.service.reset_frame_ids_and_notify("display2").await;
    let reset = "PIPELINE_RESETTING display2";
    assert!(second.has(reset).await && viewer.has(reset).await);
    assert!(!owner.has(reset).await);
}

/// A new page ends the one before on whichever display it names, the third as the second.
#[tokio::test]
async fn a_third_displays_page_is_superseded_as_the_seconds_is() {
    for rig in [Rig::new(), monitors(3)] {
        rig.service.refresh_second_screen_capacity().await;
        let _owner = rig.owner("a").await;
        let mut first = rig.controller().await;
        first.say(&secondary_settings("display3", "right")).await;
        let mut next = rig.controller().await;
        next.say(&secondary_settings("display3", "right")).await;
        settle().await;
        assert!(rig.service.reg.lock().owns(next.id(), "display3"));
        let told = first.texts().await;
        assert!(told.iter().any(|t| t.starts_with("KILL ")));
    }
}

/// The second display's page can stand alone: it is laid out beside the primary as that one was
/// left, whatever the root has grown to since, so that a pass adds nothing to the screen.
#[tokio::test]
async fn a_second_display_outlives_the_primarys_page() {
    let rig = Rig::new();
    *rig.display.root_follows.lock() = true;
    let mut owner = rig.owner("a").await;
    settle().await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    assert_eq!(*rig.display.root.lock(), Some((2080, 720)));
    owner.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !rig.service.st.lock().displays.contains_key(PRIMARY_DISPLAY),
        "the primary's page is given up"
    );
    for pass in 0..3 {
        rig.service.reconfigure_displays().await;
        assert_eq!(
            *rig.display.root.lock(),
            Some((2080, 720)),
            "pass {pass} leaves the screen as it is"
        );
        assert_eq!(
            rig.layout("display2"),
            Some(crate::display::Layout::new(1280, 0, 800, 600))
        );
    }
    assert!(rig.captures.of("display2").unwrap().is_capturing_now());
    assert!(!second.has("VIDEO_STOPPED").await);
}

/// A primary whose page left keeps its viewers' capture as it runs, though the page's encoder was
/// its own fallback, which the session's defaults never take.
#[tokio::test]
async fn a_viewer_keeps_the_primary_whose_page_fell_back() {
    let rig = Rig::new();
    let mut owner = rig.controller().await;
    owner
        .say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a","encoder":"jpeg","encoderFallback":true}"#)
        .await;
    settle().await;
    let viewer = rig.viewer().await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    let capture = rig.primary_capture();
    let started = capture.count("start");
    owner.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !rig.service.st.lock().displays.contains_key(PRIMARY_DISPLAY),
        "the primary's page is given up"
    );
    assert!(capture.is_capturing_now(), "{:?}", capture.calls.lock());
    assert_eq!(capture.count("start"), started, "it is not started anew");
    viewer.clear().await;
    capture.deliver(1, 1, true);
    settle().await;
    assert_eq!(viewer.binaries().len(), 1, "the viewer's picture goes on");
}

/// Where a pass has to stop the capture viewers watch without the primary's page, it starts it
/// again for them.
#[tokio::test]
async fn a_pass_starts_a_watched_primary_without_a_page_again() {
    let rig = monitors(2);
    *rig.display.root.lock() = Some((1920, 1080));
    let mut owner = rig.owner("a").await;
    settle().await;
    let _viewer = rig.viewer().await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    owner.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let capture = rig.primary_capture();
    assert!(capture.is_capturing_now());

    *rig.display.root.lock() = Some((1600, 900));
    rig.service.reconfigure_displays().await;
    settle().await;
    assert!(capture.is_capturing_now(), "{:?}", capture.calls.lock());
    assert!(capture.has("start 1600x900"), "{:?}", capture.calls.lock());
}

/// A second display extends a primary somebody opened: its page alone, before one or after the
/// last page left, lays nothing out and is told that nothing streams.
#[tokio::test]
async fn a_lone_second_display_waits_for_a_primary() {
    let rig = Rig::new();
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    assert!(second.has("VIDEO_STOPPED").await);
    assert_eq!(rig.layout("display2"), None);
    assert!(rig.captures.of("display2").is_none());
    assert!(rig.display.calls.lock().is_empty(), "the screen stays");

    let mut owner = rig.owner("a").await;
    settle().await;
    assert_eq!(
        rig.layout("display2"),
        Some(crate::display::Layout::new(1280, 0, 800, 600))
    );
    assert!(rig.captures.of("display2").unwrap().is_capturing_now());
    assert!(second.has("VIDEO_STARTED").await);

    second.conn.teardown().await;
    owner.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    assert!(second.has("VIDEO_STOPPED").await);
    assert!(!rig.captures.of("display2").unwrap().is_capturing_now());
}

/// A host's own monitors are there whether or not a page opened the first one.
#[tokio::test]
async fn a_lone_page_streams_the_hosts_second_monitor() {
    let rig = monitors(2);
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    for _ in 0..3 {
        assert_eq!(
            rig.layout("display2"),
            Some(crate::display::Layout::new(1920, 0, 800, 600))
        );
        rig.service.reconfigure_displays().await;
    }
    assert!(rig.captures.of("display2").unwrap().is_capturing_now());
}

/// A viewer that asks for a display: `SETTINGS` with its id.
fn viewer_settings(display: &str) -> String {
    format!(r#"SETTINGS,{{"displayId":"{display}"}}"#)
}

/// A view-only link never opens a display. The one it asks for is shown only while a controller
/// streams it, and the primary at any other time.
#[tokio::test]
async fn a_viewer_is_shown_what_a_controller_streams() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let mut viewer = rig.viewer().await;
    viewer.say(&viewer_settings("display2")).await;
    settle().await;
    assert!(viewer.has("PIPELINE_RESETTING primary").await);
    assert!(!viewer.has("PIPELINE_RESETTING display2").await);
    assert!(
        rig.captures.of("display2").is_none(),
        "asking for a display starts nothing"
    );
    let shown = |rig: &Rig, viewer: &RigPage| {
        let reg = rig.service.reg.lock();
        (
            reg.shown_to(viewer.id()).to_string(),
            reg.streams_to("display2").contains(&viewer.id()),
            reg.streams_to(PRIMARY_DISPLAY).contains(&viewer.id()),
        )
    };
    assert_eq!(
        shown(&rig, &viewer),
        (PRIMARY_DISPLAY.to_string(), false, true)
    );

    viewer.clear().await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    assert!(viewer.has("PIPELINE_RESETTING display2").await);
    assert_eq!(shown(&rig, &viewer), ("display2".to_string(), true, false));
    let texts = viewer.texts().await;
    let size = typed(&texts, "stream_resolution").expect("the size of what it is shown");
    assert_eq!(size["displayId"], json!("display2"));
    assert_eq!(
        (&size["width"], &size["height"]),
        (&json!(800), &json!(600))
    );
    assert!(
        rig.service
            .reg
            .lock()
            .audio_listeners(None)
            .contains(&viewer.id()),
        "it still hears the session"
    );

    // The controller hides its page: nothing the viewer does starts the capture again.
    viewer.clear().await;
    second.say("STOP_VIDEO").await;
    settle().await;
    assert!(viewer.has("PIPELINE_RESETTING primary").await);
    let capture = rig.captures.of("display2").unwrap();
    assert!(!capture.is_capturing_now());
    viewer.say("START_VIDEO").await;
    viewer.say(&viewer_settings("display2")).await;
    viewer.say("REQUEST_KEYFRAME").await;
    settle().await;
    assert!(!capture.is_capturing_now());
    assert_eq!(
        shown(&rig, &viewer),
        (PRIMARY_DISPLAY.to_string(), false, true)
    );

    // And comes back with it.
    viewer.clear().await;
    second.say("START_VIDEO").await;
    settle().await;
    assert!(viewer.has("PIPELINE_RESETTING display2").await);
    assert_eq!(shown(&rig, &viewer), ("display2".to_string(), true, false));

    viewer.clear().await;
    second.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(viewer.has("PIPELINE_RESETTING primary").await);
    assert_eq!(
        shown(&rig, &viewer),
        (PRIMARY_DISPLAY.to_string(), false, true)
    );
    assert!(rig.primary_capture().is_capturing_now());
}

/// What a shared page of `display2` sends as it connects, in the two orders its probes leave: the
/// display it wants before the restart of its video, and after it.
#[tokio::test]
async fn a_shared_page_is_shown_the_display_of_its_link() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    let opening = ["_gz,1", "_ping,1", "_pad,1", "_frag,1"];
    let wants = viewer_settings("display2");
    for order in [
        [wants.as_str(), "cr", "STOP_VIDEO", "START_VIDEO"],
        ["STOP_VIDEO", wants.as_str(), "cr", "START_VIDEO"],
        ["STOP_VIDEO", "START_VIDEO", wants.as_str(), "cr"],
    ] {
        let mut viewer = rig.viewer().await;
        for message in opening.into_iter().chain(order) {
            viewer.say(message).await;
        }
        settle().await;
        assert!(viewer.has("PIPELINE_RESETTING display2").await, "{order:?}");
        let reg = rig.service.reg.lock();
        assert_eq!(reg.shown_to(viewer.id()), "display2", "{order:?}");
        assert!(
            reg.streams_to("display2").contains(&viewer.id()),
            "{order:?}"
        );
        assert!(
            !reg.streams_to(PRIMARY_DISPLAY).contains(&viewer.id()),
            "{order:?}"
        );
    }
}

/// A collaborator's pointer lands on the display it is shown.
#[tokio::test]
async fn a_collaborators_input_reaches_the_display_it_is_shown() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    *rig.tokens.table.lock() = Some(vec![("v".into(), entry("viewer", Json::Null))]);
    *rig.tokens.mk.lock() = Some("v".into());
    rig.service.st.lock().last_connections.clear();
    let mut viewer = rig.connect("v", "", None).await.expect("a viewer's token");
    let driven = |rig: &Rig| {
        let messages = rig.input.messages.lock();
        messages.last().map(|m| (m.0.clone(), m.1.clone()))
    };
    viewer.say("m,100,50,0,0").await;
    assert_eq!(
        driven(&rig),
        Some(("m,100,50,0,0".into(), PRIMARY_DISPLAY.into()))
    );
    viewer.say(&viewer_settings("display2")).await;
    viewer.say("m,200,60,0,0").await;
    assert_eq!(
        driven(&rig),
        Some(("m,200,60,0,0".into(), "display2".into()))
    );

    second.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    viewer.say("m,300,70,0,0").await;
    assert_eq!(
        driven(&rig),
        Some(("m,300,70,0,0".into(), PRIMARY_DISPLAY.into()))
    );
}

/// A rig over a host whose displays are its monitors.
fn monitors(count: usize) -> Rig {
    let rig = Rig::new();
    *rig.display.monitors.lock() = Some(count);
    rig
}

/// A monitor keeps its own mode: the display takes that size, uncropped, and its page is told.
#[tokio::test]
async fn a_monitors_size_is_the_displays() {
    let rig = monitors(1);
    *rig.display.root.lock() = Some((1920, 1080));
    let owner = rig.owner("a").await;
    settle().await;
    let laid_out = rig.layout(PRIMARY_DISPLAY).unwrap();
    assert_eq!((laid_out.w, laid_out.h), (1920, 1080));
    let capture = rig.primary_capture();
    assert!(capture.has("start 1920x1080"), "{:?}", capture.calls.lock());
    let told = typed(&owner.texts().await, "stream_resolution").unwrap();
    assert_eq!(
        (&told["width"], &told["height"]),
        (&json!(1920), &json!(1080))
    );

    owner.clear().await;
    rig.service
        .publish_stream_info(
            PRIMARY_DISPLAY,
            serde_json::from_value(json!({"width": 1000, "height": 624})).unwrap(),
        )
        .await;
    let told = typed(&owner.texts().await, "stream_resolution").expect("the size it is scaled to");
    assert_eq!(
        (&told["width"], &told["height"]),
        (&json!(1000), &json!(624))
    );
}

/// A page resized over a monitor that keeps its size is told that size again, and the capture runs on.
#[tokio::test]
async fn a_resize_a_monitor_does_not_follow_leaves_its_capture_alone() {
    let rig = monitors(1);
    *rig.display.root.lock() = Some((1920, 1080));
    let owner = rig.owner("a").await;
    settle().await;
    owner.clear().await;
    for size in ["1600x900", "1400x800"] {
        rig.service.handle_resize(size, PRIMARY_DISPLAY).await;
        settle().await;
    }
    let laid_out = rig.layout(PRIMARY_DISPLAY).unwrap();
    assert_eq!((laid_out.w, laid_out.h), (1920, 1080));
    let capture = rig.primary_capture();
    assert_eq!(capture.starts.lock().len(), 1, "{:?}", capture.calls.lock());
    assert_eq!(capture.count("stop"), 0);
    let told = typed(&owner.texts().await, "stream_resolution").unwrap();
    assert_eq!(
        (&told["width"], &told["height"]),
        (&json!(1920), &json!(1080))
    );
}

/// A capture on Windows that came to a software encoder is not opened again for it, neither the
/// first time nor after its monitor changed.
#[tokio::test]
async fn a_monitors_capture_is_not_opened_again_for_the_encoder_it_found() {
    let rig = monitors(1);
    *rig.display.root.lock() = Some((1920, 1080));
    let _owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let found = settled_encoder("x264", false);
    *capture.info.lock() = Some(found.clone());
    let told = || crate::stats::stream_info_message(&found);
    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, told())
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(capture.count("start"), 1, "{:?}", capture.calls.lock());
    {
        let st = rig.service.st.lock();
        let settings = &st.instances[PRIMARY_DISPLAY].settings;
        assert_eq!(settings.encode_node_index, -1, "it is noted");
        assert_eq!(settings.video_reference_frames, 1);
    }

    *rig.display.root.lock() = Some((1600, 900));
    rig.service.reconfigure_displays().await;
    settle().await;
    rig.service
        .publish_stream_info(PRIMARY_DISPLAY, told())
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(capture.count("start"), 2, "{:?}", capture.calls.lock());
}

/// A host arranged for its clients, its monitors black among it, is put back as the transport shuts
/// down under a page, which nothing counts as leaving any more.
#[tokio::test]
async fn a_host_is_put_back_at_a_shutdown_under_a_page() {
    let rig = monitors(1);
    let _owner = rig.owner("a").await;
    settle().await;
    assert!(*rig.display.arranged.lock());
    rig.service.shutdown().await;
    settle().await;
    assert!(!*rig.display.arranged.lock());
}

/// A duplicate is laid over the primary and captures the primary's monitor.
#[tokio::test]
async fn a_duplicate_mirrors_the_primary() {
    let rig = monitors(2);
    let _owner = rig.owner("a").await;
    settle().await;
    let mut second = rig.controller().await;
    second
        .say(&secondary_settings("display2", "duplicate"))
        .await;
    settle().await;
    assert_eq!(rig.layout("display2"), rig.layout(PRIMARY_DISPLAY));
    let capture = rig.captures.of("display2").expect("a capture of its own");
    let monitor = capture.starts.lock().last().map(|start| start.display_id);
    assert_eq!(monitor, Some(0));
}

/// A capture is kept as its monitor takes the size the page asked for, and streams at that size
/// from then on rather than at the one it was started with.
#[tokio::test]
async fn a_kept_capture_of_a_monitor_is_told_its_new_size() {
    let rig = monitors(1);
    let _owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    rig.service
        .handle_resize("1920x1080", PRIMARY_DISPLAY)
        .await;
    assert!(rig.primary_capture().is_capturing_now());
    assert!(
        capture.has("region 0 0 1920 1080"),
        "{:?}",
        capture.calls.lock()
    );
}

/// A page stays whose monitor is made again by a pass that takes long enough for its capture to
/// count as ended: the capture is started anew on it.
#[tokio::test]
async fn a_capture_that_ended_while_its_monitor_was_made_again_is_started_anew() {
    let rig = monitors(2);
    let _owner = rig.owner("a").await;
    settle().await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    let capture = rig.captures.of("display2").expect("a capture of its own");
    let hold = Arc::new(tokio::sync::Notify::new());
    *rig.display.hold_layout.lock() = Some(hold.clone());
    let service = rig.service.clone();
    let pass = tokio::spawn(async move { service.refresh_after_display_change().await });
    while rig.display.hold_layout.lock().is_some() {
        settle().await;
    }
    *capture.capturing.lock() = false;
    hold.notify_one();
    pass.await.unwrap();
    settle().await;
    let told = second.texts().await;
    assert!(!told.iter().any(|t| t.starts_with("KILL ")), "{told:?}");
    assert!(rig.captures.of("display2").unwrap().is_capturing_now());
}

/// Three monitors stream at once, each beside the one before, and the pages are told how many
/// there are to choose from.
#[tokio::test]
async fn three_monitors_stream_at_once() {
    let rig = monitors(3);
    rig.service.refresh_second_screen_capacity().await;
    let _owner = rig.owner("a").await;
    let mut pages = Vec::new();
    for display in ["display2", "display3"] {
        let mut page = rig.controller().await;
        page.say(&secondary_settings(display, "right")).await;
        settle().await;
        pages.push(page);
    }
    assert!(!pages[0].has("VIDEO_STOPPED").await);
    for (display, x) in [("display2", 1280), ("display3", 2080)] {
        assert!(rig.captures.of(display).unwrap().is_capturing_now());
        assert_eq!(
            rig.layout(display),
            Some(crate::display::Layout::new(x, 0, 800, 600))
        );
    }
    let payload = rig.service.settings_payload_for_display(PRIMARY_DISPLAY);
    assert_eq!(payload["display_count"]["value"], json!(3));
    assert_eq!(payload["keypad_keys"]["value"], json!(true));

    // The last monitor goes, and its page with it.
    *rig.display.monitors.lock() = Some(2);
    rig.service.refresh_after_display_change().await;
    assert!(
        pages[1]
            .texts()
            .await
            .iter()
            .any(|t| t.starts_with("KILL "))
    );
    assert_eq!(rig.layout("display3"), None);
    assert!(rig.captures.of("display2").unwrap().is_capturing_now());
}

/// Where no limit is set, a page of a display past the host's monitors is let in to have one made or
/// wait for the layout, and so are a few, not any number, under names of monitors alone. One page
/// that goes from name to name on its socket counts with all it left.
#[tokio::test]
async fn displays_without_a_monitor_are_few() {
    let rig = monitors(1);
    let mut page = rig.owner("a").await;
    settle().await;
    for display in ["display2", "display3", "display4"] {
        page.say(&secondary_settings(display, "duplicate")).await;
        settle().await;
        assert!(page.has(&format!("DISPLAY_SWITCHED {display}")).await);
    }
    for display in ["display5", "desk"] {
        let mut other = rig.controller().await;
        other.say(&secondary_settings(display, "duplicate")).await;
        settle().await;
        let refusal = format!("KILL {}", crate::display::NO_MONITOR);
        assert!(other.has(&refusal).await, "{display}");
    }
    page.say(&secondary_settings("display5", "duplicate")).await;
    settle().await;
    assert!(!page.has("DISPLAY_SWITCHED display5").await);
    assert_eq!(rig.service.st.lock().displays.len(), 4);
}

/// A page goes on to another monitor and back on the same socket. The one it left stays laid out,
/// so that nothing moves on the desktop, until no page comes back to it.
#[tokio::test]
async fn a_page_goes_from_one_monitor_to_another() {
    let rig = monitors(2);
    let mut page = rig.owner("a").await;
    settle().await;
    let id = page.id();
    page.clear().await;
    let there = secondary_settings("display2", "right");
    page.say(&there).await;
    settle().await;
    assert!(page.has("DISPLAY_SWITCHED display2").await);
    assert!(rig.service.reg.lock().owns(id, "display2"));
    assert!(!rig.service.reg.lock().owns(id, PRIMARY_DISPLAY));
    assert!(!rig.primary_capture().is_capturing_now());
    assert!(rig.captures.of("display2").unwrap().is_capturing_now());
    let (primary, second) = (rig.layout(PRIMARY_DISPLAY), rig.layout("display2"));
    assert_eq!(primary, Some(crate::display::Layout::new(0, 0, 1280, 720)));
    assert_eq!(second, Some(crate::display::Layout::new(1280, 0, 800, 600)));

    page.clear().await;
    page.say(r#"SETTINGS,{"displayId":"primary","initialClientWidth":1280,"initialClientHeight":720,"tabId":"a"}"#)
        .await;
    settle().await;
    assert!(page.has("DISPLAY_SWITCHED primary").await);
    assert!(rig.service.reg.lock().owns(id, PRIMARY_DISPLAY));
    assert!(rig.primary_capture().is_capturing_now());
    assert!(!rig.captures.of("display2").unwrap().is_capturing_now());
    assert_eq!(rig.layout("display2"), second);
    rig.service.drop_left_displays();
    assert_eq!(rig.layout("display2"), None);
}

/// Off a host's monitors a page that names another display on its socket keeps the one it has
/// beside it, and is told of no switch.
#[tokio::test]
async fn an_x11_page_is_not_switched_in_place() {
    let rig = Rig::new();
    let mut page = rig.owner("a").await;
    settle().await;
    page.say(&secondary_settings("display2", "right")).await;
    settle().await;
    assert!(!page.has("DISPLAY_SWITCHED display2").await);
    for display in [PRIMARY_DISPLAY, "display2"] {
        assert!(rig.service.reg.lock().owns(page.id(), display), "{display}");
        assert!(rig.captures.of(display).unwrap().is_capturing_now());
    }
    let payload = rig.service.settings_payload_for_display(PRIMARY_DISPLAY);
    for key in ["server_os", "keypad_keys", "display_count"] {
        assert!(!payload.contains_key(key), "{key}");
    }
}

#[tokio::test]
async fn a_page_is_told_of_a_host_without_gamepads() {
    let rig = Rig::new();
    let told = || {
        rig.service
            .settings_payload_for_display(PRIMARY_DISPLAY)
            .get("gamepads_available")
            .cloned()
    };
    assert_eq!(told(), None);
    *rig.input.without_gamepads.lock() = true;
    assert_eq!(told(), Some(json!({"value": false})));
}

/// The displays stand around the primary by their number and side and stream at once, up to the
/// limit, past which one more is refused and those there go on. A page back on a display the
/// session has takes no further place.
#[tokio::test]
async fn several_secondaries_stream_at_once_up_to_the_limit() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let mut pages = Vec::new();
    for (display, side) in [
        ("display2", "right"),
        ("display3", "right"),
        ("display4", "left"),
    ] {
        let mut page = rig.controller().await;
        page.say(&secondary_settings(display, side)).await;
        settle().await;
        pages.push(page);
    }
    let stands = |rig: &Rig| {
        for (display, x) in [
            ("display4", 0),
            (PRIMARY_DISPLAY, 800),
            ("display2", 2080),
            ("display3", 2880),
        ] {
            assert_eq!(rig.layout(display).map(|l| (l.x, l.y)), Some((x, 0)));
            let capture = rig.captures.of(display).expect(display);
            assert!(capture.is_capturing_now(), "{display}");
        }
    };
    stands(&rig);
    for page in pages.iter().chain([&owner]) {
        assert!(!page.has("VIDEO_STOPPED").await);
    }
    let payload = rig.service.settings_payload_for_display(PRIMARY_DISPLAY);
    assert_eq!(payload["max_displays"]["value"], json!(4));

    let mut fifth = rig.controller().await;
    fifth.say(&secondary_settings("display5", "right")).await;
    settle().await;
    assert!(fifth.has("KILL This server allows 4 displays.").await);
    assert!(!rig.service.st.lock().displays.contains_key("display5"));
    stands(&rig);

    let mut again = rig.controller().await;
    again.say(&secondary_settings("display3", "right")).await;
    settle().await;
    assert!(rig.service.reg.lock().owns(again.id(), "display3"));
    stands(&rig);
}

/// A page counts from the moment it is admitted, before it is seated: of two that ask at the same
/// moment for the last place one gets it, and a page that goes unseated gives its place back.
#[tokio::test]
async fn two_pages_asking_at_once_do_not_pass_the_limit() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let mut pages = Vec::new();
    for display in ["display2", "display3"] {
        let mut page = rig.controller().await;
        page.say(&secondary_settings(display, "right")).await;
        pages.push(page);
    }
    settle().await;
    let (one, other) = (rig.controller().await, rig.controller().await);
    let place = rig.service.admit(one.id(), "display4").expect("the last");
    let refused = rig.service.admit(other.id(), "display5").err();
    assert_eq!(
        refused.as_deref(),
        Some("This server allows 4 displays."),
        "counted against a page not yet seated"
    );
    let same = rig.service.admit(other.id(), "display4");
    assert!(same.is_ok(), "the same display is no further one");
    drop((place, same));
    assert!(rig.service.admit(other.id(), "display5").is_ok());
    assert!(rig.service.st.lock().arriving.is_empty());
}

/// The root has no room for the third display: that one goes, and the two that fit go on.
#[tokio::test]
async fn a_display_past_the_root_goes_alone() {
    let rig = Rig::new();
    *rig.display.root.lock() = Some((2080, 720));
    let _owner = rig.owner("a").await;
    settle().await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    let mut third = rig.controller().await;
    third.say(&secondary_settings("display3", "right")).await;
    settle().await;
    assert!(
        third
            .has("KILL The X server cannot extend the desktop to fit this display.")
            .await
    );
    assert_eq!(rig.layout("display3"), None);
    for display in [PRIMARY_DISPLAY, "display2"] {
        assert!(rig.layout(display).is_some(), "{display}");
        assert!(rig.captures.of(display).unwrap().is_capturing_now());
    }
}

#[tokio::test]
async fn a_realized_root_smaller_than_the_layout_clamps_and_drops() {
    let rig = Rig::new();
    *rig.display.root.lock() = Some((1000, 700));
    let owner = rig.owner("a").await;
    settle().await;
    assert_eq!(
        rig.layout(PRIMARY_DISPLAY).map(|l| (l.w, l.h)),
        Some((1000, 700)),
        "clamped to the realized root"
    );
    assert_eq!(rig.service.st.lock().displays[PRIMARY_DISPLAY].width, 1000);
    assert_eq!(
        typed(&owner.texts().await, "stream_resolution").unwrap()["width"],
        json!(1000)
    );
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    assert!(
        second
            .has("KILL The X server cannot extend the desktop to fit this display.")
            .await
    );
    assert!(!rig.service.st.lock().displays.contains_key("display2"));
}

/// Where the display already fitted the layout to the realized root, as the logical-monitor
/// path does, the pages still hear their clamped sizes and the display with no room is refused.
#[tokio::test]
async fn a_layout_the_display_fitted_in_place_still_clamps_and_drops() {
    let rig = Rig::new();
    *rig.display.root.lock() = Some((1000, 700));
    *rig.display.fits.lock() = true;
    let owner = rig.owner("a").await;
    settle().await;
    assert_eq!(rig.service.st.lock().displays[PRIMARY_DISPLAY].width, 1000);
    assert_eq!(
        typed(&owner.texts().await, "stream_resolution").unwrap()["width"],
        json!(1000)
    );
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    assert!(
        second
            .has("KILL The X server cannot extend the desktop to fit this display.")
            .await
    );
    assert!(!rig.service.st.lock().displays.contains_key("display2"));
}

#[tokio::test]
async fn reconciliation_reopens_the_effective_realized_layout() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    let actual = settled_encoder("x264", false);
    *capture.info.lock() = Some(actual);
    *capture.info_delay.lock() = Duration::ZERO;
    rig.service
        .st
        .lock()
        .instances
        .get_mut(PRIMARY_DISPLAY)
        .unwrap()
        .settings
        .video_reference_frames = 0;
    let starts = capture.count("start");
    let layout_guard = rig.service.reconfigure_lock.lock().await;
    let service = rig.service.clone();
    let reconcile =
        tokio::spawn(async move { service.reconcile_reference_frames("primary").await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(capture.count("start"), starts);

    // A realized-root clamp followed classification while reconciliation was reading the encoder.
    rig.service.st.lock().layouts.insert(
        PRIMARY_DISPLAY.to_string(),
        crate::display::Layout::new(0, 0, 1000, 700),
    );
    capture.update_capture_region(0, 0, 1000, 700).unwrap();
    drop(layout_guard);
    reconcile.await.unwrap();

    assert_eq!(capture.count("start"), starts + 1);
    let effective = rig.layout(PRIMARY_DISPLAY).unwrap();
    let last = capture.starts.lock().last().unwrap().clone();
    assert_eq!(
        (last.width, last.height),
        (effective.w, effective.h),
        "a realized-root change cannot be undone by a stale reconciliation reopen"
    );
}

#[tokio::test]
async fn a_failed_start_tells_the_truth_and_the_next_pass_restarts() {
    let rig = Rig::new();
    let mut owner = rig.controller().await;
    let capture = {
        use crate::ws::host::CaptureFactory;
        let _ = rig.captures.capture("spare");
        rig.captures.of("spare").unwrap()
    };
    *capture.fail_start.lock() = true;
    rig.service
        .st
        .lock()
        .persistent
        .insert(PRIMARY_DISPLAY.to_string(), capture.clone());
    owner
        .say(r#"SETTINGS,{"tabId":"a","initialClientWidth":640,"initialClientHeight":480}"#)
        .await;
    settle().await;
    assert!(
        owner.has("VIDEO_STOPPED").await,
        "a capture that did not come up yields a verdict"
    );
    assert!(rig.service.st.lock().displays[PRIMARY_DISPLAY].stop_signaled);
    assert!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].video_active,
        "kept, so the next pass restarts it"
    );
    *capture.fail_start.lock() = false;
    owner.clear().await;
    rig.service.reconfigure_displays().await;
    settle().await;
    assert!(owner.has("VIDEO_STARTED").await);
    assert!(capture.is_capturing_now());
}

#[tokio::test]
async fn the_gate_flushes_the_owner_and_the_lift_asks_for_a_key_frame() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let capture = rig.primary_capture();
    capture.deliver(1, 1, true);
    settle().await;
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    // Stripes name no reference: the gate gates every row until the lift's key frame.
    {
        let mut l = link.lock();
        l.backpressure_enabled = false;
        l.stall_gated_at = Some(crate::ws::now());
    }
    capture.deliver(2, 2, false);
    settle().await;
    assert_eq!(owner.binaries().len(), 1, "a shut gate skips the owner");
    let idrs = capture.count("idr");
    let at = crate::ws::now();
    {
        let mut l = link.lock();
        l.stall_gated_at = None;
        l.acknowledged_frame_id = -1;
    }
    rig.service
        .backpressure_check(PRIMARY_DISPLAY, &link, at, 0.0)
        .await;
    assert!(
        link.lock().backpressure_enabled,
        "an ack of -1 opens the gate"
    );
    assert_eq!(
        capture.count("idr"),
        idrs + 1,
        "the lift asks for one key frame"
    );
    assert_eq!(
        rig.metrics.keyframe_requests(PRIMARY_DISPLAY, "gate_lift"),
        1,
        "counted as the gate's"
    );
    capture.deliver(3, 3, false);
    settle().await;
    assert_eq!(owner.binaries().len(), 1, "and the deltas ahead of it wait");
    capture.deliver(4, 4, true);
    settle().await;
    assert_eq!(owner.binaries().len(), 2);
}

#[tokio::test]
async fn a_checks_gate_events_reach_the_metrics() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    settle().await;
    rig.primary_capture().deliver(1, 1, true);
    settle().await;
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    let at = crate::ws::now();
    {
        let mut l = link.lock();
        l.acknowledged_frame_id = 1;
        l.has_sent_any_frame = true;
        l.last_sent_frame_id = 1;
        l.unacked_since = Some(at - 60.0);
    }
    rig.service
        .backpressure_check(PRIMARY_DISPLAY, &link, at, 0.0)
        .await;
    rig.service
        .backpressure_check(PRIMARY_DISPLAY, &link, at + 0.1, 0.0)
        .await;
    assert_eq!(link.lock().gate_counts.stalled, 1, "a silent page stalls");
    assert_eq!(
        *rig.metrics.gate_events.lock(),
        vec![(PRIMARY_DISPLAY.to_string(), "stalled", 1)],
        "once, though the gate is checked twice"
    );
}

#[tokio::test]
async fn a_steered_rate_held_is_told_to_its_page() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","rate_control_mode":"cbr","video_bitrate":4000}"#)
        .await;
    settle().await;
    owner.clear().await;
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    let capture = rig.primary_capture();
    let steered = crate::settings::settings().congestion_control().on;
    let mut bytes = 0u64;
    for tick in 0..30 {
        let at = crate::ws::now() + f64::from(tick) * 0.5;
        {
            let mut l = link.lock();
            l.acknowledged_frame_id = 1;
            l.has_sent_any_frame = true;
            l.last_sent_frame_id = 1;
            for ack in 0..10 {
                bytes += 25_000;
                l.sent_bytes = bytes;
                l.note_round_trip(20.0, bytes, at - 0.5 + f64::from(ack) * 0.05);
            }
        }
        rig.service
            .backpressure_check(PRIMARY_DISPLAY, &link, at, 0.0)
            .await;
    }
    settle().await;
    if steered {
        assert!(
            owner
                .texts()
                .await
                .iter()
                .any(|t| t.starts_with("CC_RATE ")),
            "{:?}",
            capture.calls.lock()
        );
    }
}

/// A CRF display opens capped at the steer's start, its peak climbs as a CBR target does under
/// the ceiling its largest frame sets (25 kB at 60 frames a second: 12 Mbit/s), its page is
/// told no peak a queue has not shown its path, and a client's bitrate, CBR's alone, leaves
/// the peak where the steer put it.
#[tokio::test]
async fn a_crf_display_is_steered_by_its_peak() {
    use crate::ws::steer::START_KBPS;
    let rig = Rig::new();
    let mut owner = rig.controller().await;
    owner
        .say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a","encoder":"h264enc","rate_control_mode":"crf"}"#)
        .await;
    settle().await;
    if !crate::settings::settings().congestion_control().on {
        return;
    }
    let capture = rig.primary_capture();
    let opened = capture.starts.lock().last().cloned().expect("a capture");
    assert!(!opened.video_cbr_mode);
    assert_eq!(
        opened.video_vbv_multiplier,
        pixelflux::encoders::CAPPED_VBV_FRAMES,
        "capped from the first frame, so a cut never reopens the encoder"
    );
    assert_eq!(opened.video_bitrate_kbps, START_KBPS as i32);
    owner.clear().await;
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    let hi = crate::settings::settings().video_bitrate().1.as_f64();
    let mut bytes = 0u64;
    for tick in 0..30 {
        let at = crate::ws::now() + f64::from(tick) * 0.5;
        {
            let mut l = link.lock();
            l.acknowledged_frame_id = 1;
            l.has_sent_any_frame = true;
            l.last_sent_frame_id = 1;
            for ack in 0..10 {
                bytes += 25_000;
                l.sent_bytes = bytes;
                l.note_frame(2, 25_000, false, at);
                l.note_round_trip(20.0, bytes, at - 0.5 + f64::from(ack) * 0.05);
            }
        }
        rig.service
            .backpressure_check(PRIMARY_DISPLAY, &link, at, 0.0)
            .await;
    }
    settle().await;
    let peaks: Vec<i64> = capture
        .calls
        .lock()
        .iter()
        .filter_map(|c| c.strip_prefix("bitrate ")?.parse().ok())
        .collect();
    assert!(
        peaks.first().is_some_and(|p| *p > START_KBPS as i64),
        "the peak climbs from the start: {peaks:?}"
    );
    assert!(
        hi > 12_000.0 && peaks.iter().all(|p| *p <= 12_000),
        "under its largest frame's ceiling: {peaks:?}"
    );
    assert!(
        !owner
            .texts()
            .await
            .iter()
            .any(|t| t.starts_with("CC_RATE ")),
        "a peak no queue showed its path is not one to keep: {peaks:?}"
    );
    let calls = capture.calls.lock().len();
    rig.service
        .handle_opcode_video_bitrate(2000.0, PRIMARY_DISPLAY)
        .await;
    assert_eq!(
        capture.calls.lock().len(),
        calls,
        "a client's bitrate moves no peak"
    );
    assert_eq!(
        rig.service.st.lock().displays[PRIMARY_DISPLAY].video_bitrate,
        2000.0,
        "and is kept for CBR"
    );
}

/// A CRF display whose capture says its encoder reads no peak is left to its rate factor, as
/// without congestion control: no steer, no rate told to its page, and its encoder back at the
/// bitrate its client chose.
#[tokio::test]
async fn a_crf_display_whose_encoder_reads_no_peak_is_not_steered() {
    let rig = Rig::new();
    let mut owner = rig.controller().await;
    owner
        .say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a","encoder":"h264enc","rate_control_mode":"crf","video_bitrate":6000}"#)
        .await;
    settle().await;
    if !crate::settings::settings().congestion_control().on {
        return;
    }
    let watch = rig.service.reg.lock().watches.get(PRIMARY_DISPLAY).cloned();
    let mut described = serde_json::Map::new();
    described.insert("capped".into(), json!(false));
    watch.expect("a watch").describe(described);
    owner.clear().await;
    let capture = rig.primary_capture();
    let calls = capture.calls.lock().len();
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    let mut bytes = 0u64;
    for tick in 0..30 {
        let at = crate::ws::now() + f64::from(tick) * 0.5;
        {
            let mut l = link.lock();
            l.acknowledged_frame_id = 1;
            l.has_sent_any_frame = true;
            l.last_sent_frame_id = 1;
            for ack in 0..10 {
                bytes += 25_000;
                l.sent_bytes = bytes;
                l.note_round_trip(20.0, bytes, at - 0.5 + f64::from(ack) * 0.05);
            }
        }
        rig.service
            .backpressure_check(PRIMARY_DISPLAY, &link, at, 0.0)
            .await;
    }
    settle().await;
    let rates: Vec<String> = capture.calls.lock()[calls..]
        .iter()
        .filter(|c| c.starts_with("bitrate "))
        .cloned()
        .collect();
    assert_eq!(
        rates,
        ["bitrate 6000"],
        "back at the client's bitrate, once"
    );
    assert!(
        !owner
            .texts()
            .await
            .iter()
            .any(|t| t.starts_with("CC_RATE ")),
        "no rate the stream never ran at is remembered"
    );
    // On to an encoder that takes the peak: the new session opens capped at the rate the stream
    // ran at, not at the range's high end.
    assert_eq!(link.lock().link_kbps, None);
    owner
        .say(r#"SETTINGS,{"tabId":"a","encoder":"vp9enc","rate_control_mode":"crf","video_bitrate":6000}"#)
        .await;
    settle().await;
    assert_eq!(
        rig.service.link(PRIMARY_DISPLAY).unwrap().lock().link_kbps,
        Some(6000.0),
        "the encoder's switch left the new capped session at the range's high end"
    );
}

#[tokio::test]
async fn the_clipboard_host_sends_to_one_client_and_waits_on_its_queue() {
    use crate::clipboard::outbound::ClipboardHost;
    let rig = Rig::new();
    let owner = rig.controller().await;
    let viewer = rig.viewer().await;
    let clients = ClipboardHost::clients(rig.service.as_ref());
    assert_eq!(clients.len(), 2);
    assert!(clients.contains(&(viewer.id(), crate::core::Role::Viewer)));
    owner.clear().await;
    viewer.clear().await;
    assert!(
        rig.service
            .send_text(owner.id(), "clipboard,aGk=".into())
            .await
    );
    assert!(owner.has("clipboard,aGk=").await);
    assert!(!viewer.has("clipboard,aGk=").await);
    assert!(
        !rig.service.send_text(9999, "clipboard,aGk=".into()).await,
        "a requester since gone receives nothing"
    );
    let started = crate::ws::now();
    rig.service.bulk_window(owner.id(), 16_000).await;
    assert!(
        crate::ws::now() - started < 1.0,
        "a short queue admits the chunk"
    );
}

/// The allowance a client's bulk transfers are paced in, once one asked for a window.
async fn bulk_rate(rig: &Rig, client: crate::ws::client::ClientId) -> f64 {
    let pace = rig
        .service
        .reg
        .lock()
        .bulk
        .get(&client)
        .cloned()
        .expect("a bulk allowance");
    pace.lock().await.1.rate_bps()
}

/// The pings a page was sent.
fn pings(page: &RigPage) -> Vec<Bytes> {
    page.page
        .sent
        .lock()
        .iter()
        .filter_map(|frame| match frame {
            crate::ws::client::Frame::Ping(payload) => Some(payload.clone()),
            _ => None,
        })
        .collect()
}

/// The rate a page kept starts its display only once the socket's opening ping was answered, the
/// round trip then the link's floor: with the page's SETTINGS, or as its pong comes behind them,
/// the running capture then moved to it. A frame sent before the pong changes nothing, no video
/// having gone out before the ping. A rate the steer has begun on stands, and what waited for one
/// page's pong is not the next one's.
#[tokio::test]
async fn a_kept_rate_starts_a_display_whose_path_the_opening_ping_has_read() {
    use crate::ws::steer::START_KBPS;
    const KEPT: &str = r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a","encoder":"h264enc","ccStartKbps":2000}"#;
    let started = |rig: &Rig| {
        let link = rig.service.link(PRIMARY_DISPLAY).expect("a link");
        let link = link.lock();
        (link.link_kbps, link.rtt_floor_ms.is_some())
    };
    let coded = |rig: &Rig| {
        let st = rig.service.st.lock();
        st.instances[PRIMARY_DISPLAY].settings.video_bitrate_kbps
    };

    let rig = Rig::new();
    if !crate::settings::settings().congestion_control().on {
        return;
    }
    let mut owner = rig.controller().await;
    let opening = pings(&owner).first().cloned().expect("an opening ping");
    owner.client().note_pong(&opening);
    owner.say(KEPT).await;
    assert_eq!((started(&rig), coded(&rig)), ((Some(2000.0), true), 2000));

    for (sent, steered, handed) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (false, false, true),
    ] {
        let rig = Rig::new();
        let mut owner = rig.controller().await;
        owner.say(KEPT).await;
        let start = START_KBPS as i32;
        assert_eq!(
            (started(&rig), coded(&rig)),
            ((Some(START_KBPS), false), start)
        );
        let link = rig.service.link(PRIMARY_DISPLAY).expect("a link");
        if sent {
            link.lock().note_send(1, 1000, crate::ws::now());
        }
        if steered {
            link.lock().link_steer = Some(crate::ws::steer::CongestionSteer::default());
        }
        if handed {
            link.lock().forget_path();
        }
        let opening = pings(&owner).first().cloned().expect("an opening ping");
        owner.client().note_pong(&opening);
        let kbps = if steered || handed {
            START_KBPS
        } else {
            2000.0
        };
        assert_eq!(
            (started(&rig), coded(&rig)),
            ((Some(kbps), true), kbps as i32),
            "a frame sent before the pong: {sent}, steered: {steered}, handed on: {handed}"
        );
    }
}

/// The pong that comes behind the page's first SETTINGS is read while those start the capture:
/// timed as it arrives, and its kept rate brought to the encoder once that runs, the start itself
/// having been given the rate from before.
#[tokio::test]
async fn a_pong_behind_the_first_settings_is_read_while_they_start_the_capture() {
    use crate::ws::host::CaptureFactory;
    use tokio_websockets::Message;
    let rig = Rig::new();
    if !crate::settings::settings().congestion_control().on {
        return;
    }
    let _ = rig.captures.capture("spare");
    let capture = rig.captures.of("spare").unwrap();
    *capture.start_delay.lock() = Duration::from_millis(600);
    let service = rig.service.clone();
    service
        .st
        .lock()
        .persistent
        .insert(PRIMARY_DISPLAY.to_string(), capture.clone());
    let asked = std::time::Instant::now();
    let mut owner = rig.controller().await;
    let client = owner.client().clone();
    let opening = pings(&owner).first().cloned().expect("an opening ping");
    let (tx, mut socket) = futures::channel::mpsc::unbounded::<Result<Message, ()>>();
    let pong = tokio::spawn(async move {
        while !service.st.lock().starting.contains_key(PRIMARY_DISPLAY) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tx.unbounded_send(Ok(Message::pong(opening))).unwrap();
        tx
    });
    let mut early = Default::default();
    let settings = owner.conn.handle_text(
        r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a","encoder":"h264enc","ccStartKbps":2000}"#,
    );
    let _ = crate::ws::handler::read_beside(&client, &mut socket, &mut early, settings).await;
    let _open = pong.await.unwrap();
    let rtt_ms = client.opening_rtt_ms().expect("the pong was read");
    let all_ms = asked.elapsed().as_secs_f64() * 1_000.0;
    assert!(rtt_ms < all_ms - 300.0, "{rtt_ms} of {all_ms} ms");
    let started = capture.starts.lock()[0].video_bitrate_kbps;
    assert_eq!(started, crate::ws::steer::START_KBPS as i32);
    let calls = capture.calls.lock().clone();
    let at = |call: &str| calls.iter().rposition(|c| c.starts_with(call));
    assert!(
        at("bitrate 2000") > at("start "),
        "after the start, not only before it: {calls:?}"
    );
    let st = rig.service.st.lock();
    let coded = st.instances[PRIMARY_DISPLAY].settings.video_bitrate_kbps;
    assert_eq!(coded, 2000);
}

/// A handshake that waits before the opening ping, for the table that says who the peer is, has
/// nothing of the peer's read into memory.
#[tokio::test]
async fn nothing_is_read_before_the_opening_ping_went() {
    use tokio_websockets::Message;
    let page = crate::ws::client::testing::Page::new(1, "controller");
    let (tx, mut socket) = futures::channel::mpsc::unbounded::<Result<Message, ()>>();
    tx.unbounded_send(Ok(Message::text("kd,97"))).unwrap();
    let mut early = std::collections::VecDeque::new();
    let waits = tokio::time::sleep(Duration::from_millis(50));
    crate::ws::handler::read_beside(&page.client, &mut socket, &mut early, waits).await;
    assert!(early.is_empty(), "read while the peer is unknown");
    let greets = async {
        page.client.ping_opening(|_| {});
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    crate::ws::handler::read_beside(&page.client, &mut socket, &mut early, greets).await;
    assert_eq!(early.len(), 1, "read once the ping went");
}

/// The opening ping's pong is timed as it arrives, not once the handshake lets the read loop
/// run, and what the page sent ahead of it is kept in order.
#[tokio::test]
async fn the_opening_pong_is_timed_beside_a_handshake_that_waits() {
    use futures::StreamExt;
    use tokio_websockets::Message;
    let rig = Rig::new();
    let page = rig.controller().await;
    let opening = pings(&page).first().cloned().expect("an opening ping");
    let (tx, mut socket) = futures::channel::mpsc::unbounded::<Result<Message, ()>>();
    for message in [
        Message::text("SETTINGS,{}"),
        Message::text("_gz,1"),
        Message::pong(opening),
        Message::text("_pad,1"),
    ] {
        tx.unbounded_send(Ok(message)).unwrap();
    }
    let waits = async {
        tokio::time::sleep(Duration::from_millis(600)).await;
        true
    };
    let mut early = Default::default();
    let welcomed =
        crate::ws::handler::read_beside(page.client(), &mut socket, &mut early, waits).await;
    assert!(welcomed);
    let rtt_ms = page.client().opening_rtt_ms().expect("the pong was read");
    assert!(rtt_ms < 400.0, "{rtt_ms} ms holds the handshake");
    let said: Vec<String> = early
        .iter()
        .filter_map(|m| m.as_ref()?.as_ref().ok()?.as_text().map(str::to_string))
        .collect();
    assert_eq!(said, ["SETTINGS,{}", "_gz,1"]);
    let next = socket.next().await.unwrap().unwrap();
    assert_eq!(next.as_text(), Some("_pad,1"), "left for the read loop");
}

#[tokio::test]
async fn a_bulk_window_for_a_client_gone_waits_on_nothing() {
    use crate::clipboard::outbound::ClipboardHost;
    let rig = Rig::new();
    let started = crate::ws::now();
    rig.service.bulk_window(9999, 1 << 20).await;
    assert!(crate::ws::now() - started < 0.1);
    assert!(rig.service.reg.lock().bulk.is_empty(), "no allowance kept");
}

#[tokio::test]
async fn each_clients_bulk_window_is_its_own() {
    use crate::clipboard::outbound::ClipboardHost;
    let rig = Rig::new();
    let owner = rig.controller().await;
    let viewer = rig.viewer().await;
    // Two megabytes overdraw the owner's opening allowance for seconds.
    let service = rig.service.clone();
    let owner_id = owner.id();
    let large = tokio::spawn(async move { service.bulk_window(owner_id, 2 << 20).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!large.is_finished(), "the owner's transfer is paced");
    let started = crate::ws::now();
    rig.service.bulk_window(viewer.id(), 16_000).await;
    assert!(
        crate::ws::now() - started < 0.1,
        "the viewer's window waits on none of it"
    );
    large.abort();
}

#[tokio::test]
async fn a_bulk_window_follows_its_sockets_verdicts() {
    use crate::clipboard::outbound::ClipboardHost;
    let rig = Rig::new();
    let owner = rig.controller().await;
    rig.service.bulk_window(owner.id(), 16_000).await;
    let opening = bulk_rate(&rig, owner.id()).await;
    // Every ping answered at once: a clear path, and the allowance the transfer fills grows.
    let mut answered = 0;
    let deadline = crate::ws::now() + 3.0;
    while bulk_rate(&rig, owner.id()).await < 2.0 * opening && crate::ws::now() < deadline {
        rig.service.bulk_window(owner.id(), 16_000).await;
        for ping in pings(&owner).into_iter().skip(answered) {
            owner.client().note_pong(&ping);
            answered += 1;
        }
    }
    let raised = bulk_rate(&rig, owner.id()).await;
    assert!(raised >= 2.0 * opening, "{opening} -> {raised}");
    // The next pong comes back late over the path's floor: the allowance is cut.
    let deadline = crate::ws::now() + 3.0;
    while pings(&owner).len() == answered && crate::ws::now() < deadline {
        rig.service.bulk_window(owner.id(), 16_000).await;
    }
    let late = pings(&owner).pop().expect("a ping");
    tokio::time::sleep(Duration::from_millis(80)).await;
    owner.client().note_pong(&late);
    let before = bulk_rate(&rig, owner.id()).await;
    rig.service.bulk_window(owner.id(), 16_000).await;
    let cut = bulk_rate(&rig, owner.id()).await;
    assert!(cut < before, "{before} -> {cut}");
}

#[tokio::test]
async fn a_bulk_window_waits_for_its_sockets_backlog() {
    use crate::clipboard::outbound::ClipboardHost;
    let rig = Rig::new();
    let owner = rig.controller().await;
    owner.page.unsent.store(
        i64::try_from(4 * crate::ws::protocol::WS_BULK_BACKLOG_BYTES).unwrap(),
        std::sync::atomic::Ordering::Relaxed,
    );
    let service = rig.service.clone();
    let owner_id = owner.id();
    let window = tokio::spawn(async move { service.bulk_window(owner_id, 1000).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!window.is_finished(), "a backlog past the bound holds it");
    owner
        .page
        .unsent
        .store(0, std::sync::atomic::Ordering::Relaxed);
    tokio::time::timeout(Duration::from_millis(500), window)
        .await
        .expect("the drained backlog lets it go")
        .unwrap();
}

#[tokio::test]
async fn capture_demand_goes_to_controllers_on_the_primary() {
    use crate::webcam::demand::DemandTransport;
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let _viewer = rig.viewer().await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    assert_eq!(
        rig.service.capture_candidates(),
        vec![owner.id().to_string()]
    );
    assert!(
        rig.service
            .tell_capture(&owner.id().to_string(), "webcam", true)
            .await
    );
    assert!(owner.has("CAPTURE_DEMAND webcam 1").await);
    assert!(!rig.service.tell_capture("9999", "webcam", true).await);
}

#[tokio::test]
async fn sessions_list_the_pages_and_one_can_be_disconnected() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let mut perms = owner.client().perms();
    perms.connected_at = 1_000_000.5;
    owner.client().set_perms(perms);
    let sessions = {
        let service = rig.service.clone();
        let task = tokio::spawn(async move { service.sessions().await });
        tokio::time::sleep(Duration::from_millis(5)).await;
        // A page's network process answers the ping.
        let pings: Vec<Bytes> = owner
            .page
            .sent
            .lock()
            .iter()
            .filter_map(|f| match f {
                crate::ws::client::Frame::Ping(p) => Some(p.clone()),
                _ => None,
            })
            .collect();
        for ping in pings {
            owner.client().note_pong(&ping);
        }
        task.await.unwrap()
    };
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["transport"], json!("websockets"));
    assert_eq!(sessions[0]["display"], json!("primary"));
    // The form the audit trail and the WebRTC listing carry: UTC to the millisecond.
    assert_eq!(
        sessions[0]["connected_at"],
        json!("1970-01-12T13:46:40.500Z")
    );
    let id = sessions[0]["id"].as_str().unwrap().to_string();
    assert!(rig.service.disconnect_session(&id).await);
    assert_eq!(owner.client().close_code(), Some(1001));
    assert!(!rig.service.disconnect_session("nobody").await);
}

#[tokio::test]
async fn the_ping_for_a_key_frames_arrival_is_written_behind_it() {
    use crate::ws::client::Frame;
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let link = rig.service.link(PRIMARY_DISPLAY).unwrap();
    link.lock().expect_key_frame(crate::ws::now());
    owner.clear().await;
    rig.primary_capture().deliver(5, 5, true);
    settle().await;
    let order: Vec<&str> = owner
        .page
        .sent
        .lock()
        .iter()
        .map(|f| match f {
            Frame::Binary(_) => "frame",
            Frame::Ping(_) => "ping",
            _ => "other",
        })
        .collect();
    let frame = order
        .iter()
        .position(|f| *f == "frame")
        .expect("the key frame");
    assert!(
        order[frame + 1..].contains(&"ping") && !order[..frame].contains(&"ping"),
        "a ping ahead of the frame would report it arrived before it left: {order:?}"
    );
}

// --- A single-display Wayland resize -------------------------------------------------------------

/// What the screens were asked since the last call, the capture compositor's and the session's.
#[cfg(target_os = "linux")]
fn sized(rig: &Rig) -> Vec<String> {
    std::mem::take(&mut *rig.display.calls.lock())
        .into_iter()
        .filter(|c| c.starts_with("screen") || c.starts_with("realize"))
        .collect()
}

/// A density the desktop refused is asked of it again by the next settings that carry it, and one
/// it took is not. On Windows none is asked for (`display::dpi_fixed`).
#[cfg(not(windows))]
#[tokio::test]
async fn a_density_the_desktop_refused_is_tried_again() {
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a"}"#)
        .await;
    let tried = || {
        std::mem::take(&mut *rig.display.calls.lock())
            .into_iter()
            .filter(|c| c.starts_with("dpi"))
            .collect::<Vec<_>>()
    };
    tried();
    let settings = r#"SETTINGS,{"scaling_dpi":192}"#;
    *rig.display.refuses_dpi.lock() = true;
    page.say(settings).await;
    assert_eq!(tried(), ["dpi 192"]);
    rig.service.handle_scaling(192.0, PRIMARY_DISPLAY).await;
    assert_eq!(tried(), ["dpi 192"]);
    *rig.display.refuses_dpi.lock() = false;
    page.say(settings).await;
    assert_eq!(tried(), ["dpi 192"], "refused by both ways to ask for it");
    page.say(settings).await;
    assert!(tried().is_empty(), "taken, it is no change any more");
}

/// A nested session's screen is its own compositor's, so the in-place resize carries it along;
/// the Wayland setting is read once per process.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run by a_lone_wayland_resize_carries_the_session_screen, in a process of its own"]
async fn a_lone_wayland_resize_in_its_process() {
    if !crate::session_screens::testing::isolated() {
        return;
    }
    crate::settings::install(crate::settings::Settings::parse(
        &["--wayland=true".to_string()],
        &|_| None,
    ));
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a"}"#)
        .await;
    let capture = rig.primary_capture();
    {
        let mut st = rig.service.st.lock();
        let d = st.displays.get_mut(PRIMARY_DISPLAY).expect("the primary");
        d.scaling_dpi = Some("192".into());
    }

    // The compositor even-masks to 1920x928; the session must land there too.
    *capture.geometry.lock() = Ok(Some((1920, 928, 1.0)));
    sized(&rig);
    rig.service.handle_resize("1920x936", PRIMARY_DISPLAY).await;
    assert_eq!(
        sized(&rig),
        [
            "screen 1920x936 grow_only=true",
            "screen 1920x928 grow_only=false",
            "realize 192 primary Some((1920, 928))",
        ],
        "the capture screen is grown, then fitted to what was realized, and the session's sized \
         once, to the realized geometry, at the DPI the display holds, for the display being resized"
    );

    // At DPR 2 the media resizes, at DPR 1 it comes back, and the session screen arrives at both.
    *capture.geometry.lock() = Ok(None);
    rig.service
        .handle_resize("2400x1440", PRIMARY_DISPLAY)
        .await;
    assert_eq!(
        sized(&rig).last().map(String::as_str),
        Some("realize 192 primary Some((2400, 1440))")
    );
    rig.service
        .st
        .lock()
        .displays
        .get_mut(PRIMARY_DISPLAY)
        .expect("the primary")
        .scaling_dpi = Some("96".into());
    rig.service.handle_resize("1920x936", PRIMARY_DISPLAY).await;
    assert_eq!(
        sized(&rig).last().map(String::as_str),
        Some("realize 96 primary Some((1920, 936))"),
        "a resize after a DPI change moves the session screen with it"
    );

    rig.service.handle_resize("1920x936", PRIMARY_DISPLAY).await;
    assert!(sized(&rig).is_empty(), "a redundant resize sizes nothing");

    rig.service.handle_resize("800x600", "display9").await;
    assert!(
        sized(&rig).is_empty(),
        "a display nobody holds sizes nothing"
    );
}

/// A pass that laid the display out at its old size is in flight when the resize arrives.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run by a_lone_wayland_resize_during_a_pass_is_the_size_kept, in a process of its own"]
async fn a_lone_wayland_resize_during_a_pass_in_its_process() {
    if !crate::session_screens::testing::isolated() {
        return;
    }
    crate::settings::install(crate::settings::Settings::parse(
        &["--wayland=true".to_string()],
        &|_| None,
    ));
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a"}"#)
        .await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *rig.display.hold_layout.lock() = Some(hold.clone());
    let service = rig.service.clone();
    let pass = tokio::spawn(async move { service.reconfigure_displays().await });
    while rig.display.hold_layout.lock().is_some() {
        settle().await;
    }
    sized(&rig);
    rig.service
        .handle_resize("1920x1080", PRIMARY_DISPLAY)
        .await;
    hold.notify_one();
    pass.await.unwrap();
    assert_eq!(
        rig.layout(PRIMARY_DISPLAY).map(|l| (l.w, l.h)),
        Some((1920, 1080)),
        "the pass cannot lay the display out at the size it read before the resize"
    );
    let screens: Vec<String> = sized(&rig)
        .into_iter()
        .filter(|c| c.starts_with("screen"))
        .collect();
    assert_eq!(
        screens.last().map(String::as_str),
        Some("screen 1920x1080 grow_only=false"),
        "and the screen ends at the resize: {screens:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_lone_wayland_resize_during_a_pass_is_the_size_kept() {
    crate::session_screens::testing::run_isolated(
        "ws::server_tests::a_lone_wayland_resize_during_a_pass_in_its_process",
        &[],
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_lone_wayland_resize_carries_the_session_screen() {
    crate::session_screens::testing::run_isolated(
        "ws::server_tests::a_lone_wayland_resize_in_its_process",
        &[],
    );
}

/// A realized-geometry read folds in what the compositor made of the size a pass laid out, and
/// leaves a size the page asked for during the pass to the pass that lays it out.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run by a_request_during_a_pass_outlives_its_realized_read, in a process of its own"]
async fn a_request_during_a_pass_in_its_process() {
    if !crate::session_screens::testing::isolated() {
        return;
    }
    crate::settings::install(crate::settings::Settings::parse(
        &["--wayland=true".to_string()],
        &|_| None,
    ));
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a"}"#)
        .await;
    let capture = rig.primary_capture();
    let size = |rig: &Rig| {
        let st = rig.service.st.lock();
        let d = &st.displays[PRIMARY_DISPLAY];
        (d.width, d.height)
    };

    // The pass laid 1920x1080 out, and the page asked for 1600x838 while it ran.
    {
        let mut st = rig.service.st.lock();
        let d = st.displays.get_mut(PRIMARY_DISPLAY).expect("the primary");
        d.laid_out = Some((1920, 1080));
        (d.width, d.height) = (1600, 838);
    }
    *capture.geometry.lock() = Ok(Some((1920, 1080, 1.0)));
    rig.service
        .sync_wayland_realized_geometry(PRIMARY_DISPLAY, false)
        .await;
    assert_eq!(size(&rig), (1600, 838), "the request outlives the read");
    let layout = rig.layout(PRIMARY_DISPLAY).expect("the primary's layout");
    assert_eq!(
        (layout.w, layout.h),
        (1920, 1080),
        "the layout holds what was realized"
    );

    // Laid out in turn, the request takes what the compositor made of it.
    rig.service
        .st
        .lock()
        .displays
        .get_mut(PRIMARY_DISPLAY)
        .expect("the primary")
        .laid_out = Some((1600, 838));
    *capture.geometry.lock() = Ok(Some((1600, 832, 1.0)));
    rig.service
        .sync_wayland_realized_geometry(PRIMARY_DISPLAY, false)
        .await;
    assert_eq!(size(&rig), (1600, 832));
}

#[cfg(target_os = "linux")]
#[test]
fn a_request_during_a_pass_outlives_its_realized_read() {
    crate::session_screens::testing::run_isolated(
        "ws::server_tests::a_request_during_a_pass_in_its_process",
        &[],
    );
}

/// A compositor that realizes a size other than the one asked for, as Mutter does for a scaled
/// virtual monitor, leaves the display asking for the page's size: a later `SETTINGS` without a
/// size neither aligns what was realized again nor keeps the alignment it turns off, and the
/// page asking for its size again is no new request.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run by a_cut_the_compositor_makes_is_not_asked_for_again, in a process of its own"]
async fn a_cut_the_compositor_makes_in_its_process() {
    if !crate::session_screens::testing::isolated() {
        return;
    }
    crate::settings::install(crate::settings::Settings::parse(
        &["--wayland=true".to_string()],
        &|_| None,
    ));
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say(
        r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"force_aligned_resolution":true,"tabId":"a"}"#,
    )
    .await;
    let capture = rig.primary_capture();

    // Aligned, 2254x1390 asks for 2240x1376; at scale 1.25 the compositor makes 2240x1370 of it.
    *capture.geometry.lock() = Ok(Some((2240, 1370, 1.25)));
    rig.service
        .handle_resize("2254x1390", PRIMARY_DISPLAY)
        .await;
    sized(&rig);
    page.say(r#"SETTINGS,{"scaling_dpi":120}"#).await;
    let asked = sized(&rig);
    assert!(
        asked.iter().all(|c| !c.contains("1360")),
        "what the compositor realized is not aligned again: {asked:?}"
    );
    assert!(
        asked.iter().any(|c| c.contains("(2240, 1376)")),
        "the new density is applied at the size the page asked for: {asked:?}"
    );

    // Alignment off asks for the page's own size again.
    *capture.geometry.lock() = Ok(Some((2250, 1390, 1.25)));
    page.say(r#"SETTINGS,{"force_aligned_resolution":false}"#)
        .await;
    let asked = sized(&rig);
    assert!(
        asked.iter().any(|c| c.contains("2254x1390")),
        "alignment off is the page's size, not the aligned one kept: {asked:?}"
    );

    // The page asking for its size again, now realized as 2250x1390, changes nothing.
    rig.service
        .handle_resize("2254x1390", PRIMARY_DISPLAY)
        .await;
    let asked = sized(&rig);
    assert!(
        asked.is_empty(),
        "a size the page already asked for is no new request: {asked:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_cut_the_compositor_makes_is_not_asked_for_again() {
    crate::session_screens::testing::run_isolated(
        "ws::server_tests::a_cut_the_compositor_makes_in_its_process",
        &[],
    );
}

/// A primary page that reports the whole extended screen is clamped to its own place in the
/// layout, and the clamp ends its request: a later density change sizes the screen as it was laid
/// out, never at the size the clamp refused.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run by a_density_change_keeps_a_clamped_primary_clamped, in a process of its own"]
async fn a_density_change_keeps_a_clamped_primary_clamped_in_its_process() {
    if !crate::session_screens::testing::isolated() {
        return;
    }
    crate::settings::install(crate::settings::Settings::parse(
        &["--wayland=true".to_string()],
        &|_| None,
    ));
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a"}"#)
        .await;
    settle().await;
    *rig.primary_capture().geometry.lock() = Ok(Some((1280, 720, 1.0)));
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    rig.service.handle_resize("2080x720", PRIMARY_DISPLAY).await;
    settle().await;
    sized(&rig);
    page.say(r#"SETTINGS,{"scaling_dpi":120}"#).await;
    settle().await;
    let asked = sized(&rig);
    assert!(
        asked.iter().any(|c| c.starts_with("realize 120 primary")),
        "the density reached the screen: {asked:?}"
    );
    assert!(
        asked.iter().all(|c| !c.contains("2080")),
        "the density is applied at the size the layout gave: {asked:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_density_change_keeps_a_clamped_primary_clamped() {
    crate::session_screens::testing::run_isolated(
        "ws::server_tests::a_density_change_keeps_a_clamped_primary_clamped_in_its_process",
        &[],
    );
}

/// Where the desktop keeps its own geometry no page asks for a size, so a density change sizes
/// the screen at the size last read back from the desktop, not at the one it had at the start.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run by a_desktop_keeping_its_size_is_sized_as_read_back, in a process of its own"]
async fn a_desktop_keeping_its_size_is_sized_as_read_back_in_its_process() {
    if !crate::session_screens::testing::isolated() {
        return;
    }
    crate::settings::install(crate::settings::Settings::parse(
        &[
            "--wayland=true".to_string(),
            "--enable_resize=false".to_string(),
        ],
        &|_| None,
    ));
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a"}"#)
        .await;
    settle().await;
    *rig.primary_capture().geometry.lock() = Ok(Some((1600, 900, 1.0)));
    rig.service
        .sync_wayland_realized_geometry(PRIMARY_DISPLAY, false)
        .await;
    sized(&rig);
    page.say(r#"SETTINGS,{"scaling_dpi":120}"#).await;
    settle().await;
    let asked = sized(&rig);
    assert!(
        asked.iter().any(|c| c.contains("(1600, 900)")),
        "the density is applied at the desktop's own size: {asked:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_desktop_keeping_its_size_is_sized_as_read_back() {
    crate::session_screens::testing::run_isolated(
        "ws::server_tests::a_desktop_keeping_its_size_is_sized_as_read_back_in_its_process",
        &[],
    );
}

/// A size an application sets ends the page's request, even one equal to what that request
/// holds: turning alignment off then keeps the application's size.
#[tokio::test]
async fn a_size_an_application_sets_ends_the_pages_request() {
    let rig = Rig::new();
    let mut page = rig.controller().await;
    page.say(
        r#"SETTINGS,{"initialClientWidth":1366,"initialClientHeight":768,"force_aligned_resolution":true,"tabId":"a"}"#,
    )
    .await;
    settle().await;
    rig.service
        .set_stream_resolution(PRIMARY_DISPLAY, 1360, 768)
        .await;
    page.say(r#"SETTINGS,{"force_aligned_resolution":false}"#)
        .await;
    settle().await;
    let st = rig.service.st.lock();
    let d = &st.displays[PRIMARY_DISPLAY];
    assert_eq!(
        (d.width, d.height),
        (1360, 768),
        "the application's size is kept"
    );
}

/// The desktop follows the primary display's page alone, through the shared sanitizer: a
/// secondary's page and a viewer's ask for nothing, and a value outside the list asks for the
/// server's own.
#[tokio::test]
async fn the_color_scheme_is_the_primary_pages_alone() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","color_scheme":"dark"}"#)
        .await;
    settle().await;
    let mut second = rig.controller().await;
    second
        .say(r#"SETTINGS,{"displayId":"display2","displayPosition":"left","initialClientWidth":800,"initialClientHeight":600,"color_scheme":"light"}"#)
        .await;
    let mut viewer = rig.viewer().await;
    viewer
        .say(r#"SETTINGS,{"tabId":"v","color_scheme":"light"}"#)
        .await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","color_scheme":"sepia"}"#)
        .await;
    settle().await;
    assert_eq!(
        *rig.input.color_schemes.lock(),
        ["dark", "off"],
        "the primary's page asks, and a scheme outside the list is the server's own"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "run by an_operators_color_scheme_is_locked, in a process of its own"]
async fn an_operators_color_scheme_is_locked_in_its_process() {
    if !crate::session_screens::testing::isolated() {
        return;
    }
    crate::settings::install(crate::settings::Settings::parse(
        &["--color-scheme=dark".to_string()],
        &|_| None,
    ));
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    owner
        .say(r#"SETTINGS,{"tabId":"a","color_scheme":"light"}"#)
        .await;
    settle().await;
    assert_eq!(
        *rig.input.color_schemes.lock(),
        ["dark"],
        "a page's scheme gives way to the one the operator locked"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn an_operators_color_scheme_is_locked() {
    crate::session_screens::testing::run_isolated(
        "ws::server_tests::an_operators_color_scheme_is_locked_in_its_process",
        &[],
    );
}

/// A reply the socket cannot take holds up nothing the page sends after it, and the socket,
/// whose far side takes nothing, is dropped.
#[tokio::test]
async fn a_reply_the_socket_cannot_take_holds_up_no_input() {
    let liveness = crate::ws::client::Liveness {
        stall_s: 0.5,
        probe_s: 0.05,
    };
    let rig = Rig::with_timings(crate::ws::server::Timings {
        reconnect_grace_s: 0.05,
        hidden_owner_handoff_s: 0.05,
        idle_owner_handoff_s: 3.0,
        backpressure_check_s: 3600.0,
        liveness,
    });
    let socket = FakeSocket::new(rig.service.next_client_id(), 0.0, 0, liveness);
    let mut conn = crate::ws::handler::Connection::new(rig.service.clone(), socket.client.clone());
    assert!(conn.handshake(Default::default()).await);
    let _ = conn
        .handle_text(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a","encoder":"h264enc"}"#)
        .await;
    // A key frame the far side never takes, ahead of everything queued after it.
    socket
        .client
        .fire(crate::ws::client::Frame::Binary(Bytes::from(vec![
            0u8;
            100_000
        ])));
    let echo = tokio::time::timeout(Duration::from_secs(1), conn.handle_text("_sent,1")).await;
    assert!(echo.is_ok(), "the echo of _sent holds the read loop");
    let typed = tokio::time::timeout(Duration::from_secs(1), conn.handle_text("kd,65")).await;
    assert!(
        typed.is_ok() && rig.input.messages.lock().iter().any(|m| m.0 == "kd,65"),
        "the key typed after the echo is dispatched"
    );
    for _ in 0..100 {
        if socket.client.aborted() {
            break;
        }
        settle().await;
    }
    assert!(
        socket.client.aborted(),
        "the socket that takes nothing is dropped"
    );
}

/// A pointer that changes faster than a page's path takes its images, as another machine or a guest
/// can have it do for as long as it likes, leaves nothing piled up, and the page has the last one.
#[tokio::test]
async fn a_pointer_that_never_rests_does_not_pile_up_for_a_slow_page() {
    let rig = Rig::new();
    let liveness = crate::ws::client::Liveness::default();
    let slow = FakeSocket::new(rig.service.next_client_id(), 1024.0, 0, liveness);
    let mut conn = crate::ws::handler::Connection::new(rig.service.clone(), slow.client.clone());
    assert!(conn.handshake(Default::default()).await);
    let fast = rig.viewer().await;
    let image = "x".repeat(4096);
    for n in 0..1000 {
        rig.service
            .send_cursor_data(json!({"curdata": image, "handle": n}));
        tokio::task::yield_now().await;
    }
    settle().await;
    let owed = slow.client.write_backlog().unwrap();
    assert!(owed < 100_000, "{owed} bytes wait for the slow page");
    let last = fast.texts().await.pop().expect("the other page is told");
    assert!(last.contains("\"handle\":999"), "{}", &last[4000..]);
}

/// A page that reads, but slower than it asks for replies, is dropped once its unwritten
/// replies pass the bound rather than growing the outbox.
#[tokio::test]
async fn a_page_asking_faster_than_it_reads_is_dropped() {
    let rig = Rig::new();
    let socket = FakeSocket::new(
        rig.service.next_client_id(),
        1024.0,
        0,
        crate::ws::client::Liveness::default(),
    );
    let mut conn = crate::ws::handler::Connection::new(rig.service.clone(), socket.client.clone());
    assert!(conn.handshake(Default::default()).await);
    settle().await;
    // A key frame the far side takes a kilobyte a second of.
    socket
        .client
        .fire(crate::ws::client::Frame::Binary(Bytes::from(vec![
            0u8;
            100_000
        ])));
    for _ in 0..crate::ws::client::MAX_UNWRITTEN_REPLIES {
        let _ = conn.handle_text("_sent,1").await;
    }
    assert!(!socket.client.aborted(), "up to the bound the page is kept");
    let _ = conn.handle_text("_sent,1").await;
    assert!(socket.client.aborted(), "past it the page is dropped");
}

/// A broadcast a page's message causes holds up neither that page's read loop nor its input
/// behind another page that stopped reading; the triggering page is told in order, and the
/// page that takes nothing is still dropped at its own stall bound.
#[tokio::test]
async fn a_broadcast_to_a_page_that_stopped_reading_holds_up_no_other_page() {
    let liveness = crate::ws::client::Liveness {
        stall_s: 1.0,
        probe_s: 0.05,
    };
    let rig = Rig::with_timings(crate::ws::server::Timings {
        reconnect_grace_s: 0.05,
        hidden_owner_handoff_s: 0.05,
        idle_owner_handoff_s: 3.0,
        backpressure_check_s: 3600.0,
        liveness,
    });
    let _owner = rig.owner("a").await;
    settle().await;
    let dead = FakeSocket::new(rig.service.next_client_id(), 0.0, 0, liveness);
    let mut dead_conn =
        crate::ws::handler::Connection::new(rig.service.clone(), dead.client.clone());
    rig.service.st.lock().last_connections.clear();
    assert!(dead_conn.handshake(Default::default()).await);
    // A key frame the far side never takes, ahead of everything queued after it.
    dead.client
        .fire(crate::ws::client::Frame::Binary(Bytes::from(vec![
            0u8;
            100_000
        ])));
    let mut beside = rig.controller().await;
    beside.clear().await;
    let joined = tokio::time::timeout(
        Duration::from_millis(300),
        beside.say(r#"SETTINGS,{"tabId":"b","initialClientWidth":640,"initialClientHeight":480}"#),
    )
    .await;
    assert!(
        joined.is_ok(),
        "the join's stream-resolution broadcast holds the joining page's loop"
    );
    let typed = tokio::time::timeout(Duration::from_millis(300), beside.say("kd,65")).await;
    assert!(
        typed.is_ok() && rig.input.messages.lock().iter().any(|m| m.0 == "kd,65"),
        "the key typed after the join is dispatched"
    );
    let order: Vec<String> = beside
        .texts()
        .await
        .into_iter()
        .filter(|t| {
            t.contains("\"stream_resolution\"")
                || t == "PIPELINE_RESETTING primary"
                || t.contains("\"display_settings\"")
        })
        .collect();
    assert!(
        order.len() == 3
            && order[0].contains("\"stream_resolution\"")
            && order[1] == "PIPELINE_RESETTING primary"
            && order[2].contains("\"display_settings\""),
        "the joining page is told its resolution, the reset and its settings, in order: {order:?}"
    );
    assert!(
        !dead.client.aborted(),
        "the page that stopped reading is kept until its stall bound"
    );
    for _ in 0..300 {
        if dead.client.aborted() && !rig.service.reg.lock().clients.contains_key(&dead.client.id) {
            break;
        }
        settle().await;
    }
    assert!(
        dead.client.aborted() && !rig.service.reg.lock().clients.contains_key(&dead.client.id),
        "and then dropped and taken out of the registry"
    );
    dead.stop();
}

/// The title says what the user listens to, so neither a viewer nor a page of another display is
/// told: not as it connects, not between that and its `SETTINGS`, and not after.
#[tokio::test]
async fn an_announcement_reaches_the_primary_displays_controllers_alone() {
    let rig = Rig::new();
    let told = async |page: &RigPage| -> Vec<String> {
        let texts = page.texts().await;
        let parsed = texts
            .iter()
            .filter_map(|t| serde_json::from_str::<Json>(t).ok());
        parsed
            .filter(|m| m["type"] == "media_player")
            .map(|m| m["title"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    let announce = |title: &str| {
        let payload = json!({"state": "playing", "title": title});
        *rig.supervisor.pending.lock() = vec![("media_player".into(), payload.clone())];
        rig.service.announce("media_player", payload)
    };
    assert_eq!(announce("first"), 0, "nobody is there");

    let mut owner = rig.controller().await;
    let viewer = rig.viewer().await;
    let mut second = rig.controller().await;
    assert_eq!(
        announce("second"),
        2,
        "the controllers that have yet to say their display count"
    );
    assert!(told(&owner).await.is_empty() && told(&second).await.is_empty());

    owner
        .say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a","encoder":"h264enc"}"#)
        .await;
    second.say(&secondary_settings("display2", "left")).await;
    assert!(rig.service.reg.lock().owns(second.id(), "display2"));
    let mut beside = rig.controller().await;
    beside
        .say(r#"SETTINGS,{"tabId":"b","initialClientWidth":640,"initialClientHeight":480}"#)
        .await;
    assert!(rig.service.reg.lock().is_beside(beside.id()));
    assert_eq!(announce("third"), 2);
    owner.say(r#"SETTINGS,{"tabId":"a"}"#).await;
    settle().await;
    assert_eq!(told(&owner).await, ["second", "third"]);
    assert_eq!(told(&beside).await, ["second", "third"]);
    // Made the owner, a page is not beside it any more, and is not its owner yet.
    rig.service.reg.lock().co_controllers.clear();
    assert_eq!(announce("fourth"), 2);
    settle().await;
    assert_eq!(
        told(&beside).await,
        ["second", "third", "fourth"],
        "it misses nothing"
    );
    assert!(told(&second).await.is_empty(), "a second display's page");
    assert!(told(&viewer).await.is_empty(), "a viewer");
}

#[tokio::test]
async fn an_application_resize_reaches_the_page_and_the_layout() {
    let rig = Rig::new();
    let page = rig.owner("a").await;
    settle().await;
    page.clear().await;
    rig.service
        .set_stream_resolution(PRIMARY_DISPLAY, 1440, 1080)
        .await;
    let texts = page.texts().await;
    assert_eq!(
        typed(&texts, "stream_resolution"),
        Some(
            json!({"type": "stream_resolution", "width": 1440, "height": 1080, "displayId": "primary"})
        )
    );
    assert_eq!(
        rig.layout(PRIMARY_DISPLAY).map(|l| (l.w, l.h)),
        Some((1440, 1080))
    );
}

#[tokio::test]
async fn an_application_resize_before_any_page_tells_nobody_and_refuses_no_size() {
    let rig = Rig::new();
    rig.service
        .set_stream_resolution(PRIMARY_DISPLAY, 1024, 960)
        .await;
    rig.service
        .set_stream_resolution(PRIMARY_DISPLAY, 0, 960)
        .await;
    let page = rig.owner("a").await;
    settle().await;
    assert!(typed(&page.texts().await, "stream_resolution").is_some());
}

#[tokio::test]
async fn a_viewer_alone_arranges_the_host() {
    let rig = monitors(1);
    let mut viewer = rig.viewer().await;
    viewer.say(&viewer_settings(PRIMARY_DISPLAY)).await;
    settle().await;
    assert!(
        rig.primary_capture().is_capturing_now(),
        "the viewer streams"
    );
    assert!(*rig.display.arranged.lock(), "a page streams");
}

#[tokio::test]
async fn a_viewer_left_behind_keeps_the_host_arranged() {
    let rig = monitors(1);
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say(&viewer_settings(PRIMARY_DISPLAY)).await;
    settle().await;
    assert!(*rig.display.arranged.lock());
    owner.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    viewer.say("START_VIDEO").await;
    settle().await;
    assert!(
        rig.primary_capture().is_capturing_now(),
        "the viewer streams"
    );
    assert!(*rig.display.arranged.lock(), "a page streams");
}

#[tokio::test]
async fn the_last_viewer_leaving_puts_the_host_back() {
    let rig = monitors(1);
    let mut viewer = rig.viewer().await;
    viewer.say(&viewer_settings(PRIMARY_DISPLAY)).await;
    settle().await;
    assert!(*rig.display.arranged.lock());
    viewer.conn.teardown().await;
    settle().await;
    assert!(!rig.primary_capture().is_capturing_now());
    assert!(!*rig.display.arranged.lock(), "nobody is there");
}

/// The controller's page leaves, the viewer's stays and has not asked again yet, which its page does
/// once it saw nothing for some seconds.
#[tokio::test]
async fn the_host_stays_arranged_as_a_controller_leaves_a_viewer() {
    let rig = monitors(1);
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say(&viewer_settings(PRIMARY_DISPLAY)).await;
    settle().await;
    rig.display.calls.lock().clear();
    owner.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let calls = rig.display.calls.lock().clone();
    assert!(!calls.iter().any(|c| c == "put back"), "{calls:?}");
    assert!(*rig.display.arranged.lock());
    viewer.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!*rig.display.arranged.lock(), "nobody is there");
}

/// The same with a viewer that hides its page, then leaves.
#[tokio::test]
async fn a_viewer_left_behind_that_stops_its_video_puts_the_host_back() {
    let rig = monitors(1);
    let mut owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say(&viewer_settings(PRIMARY_DISPLAY)).await;
    settle().await;
    owner.conn.teardown().await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    viewer.say("STOP_VIDEO").await;
    settle().await;
    assert!(!*rig.display.arranged.lock(), "nobody watches");
}

#[tokio::test]
async fn app_managed_primary_seats_settingsless_client_and_processes_acks() {
    let rig = Rig::new();
    rig.service.set_app_managed_primary(true);

    let mut host = rig.controller().await;
    host.say("_ping,1").await;
    host.say("_pad,1").await;
    host.say("START_VIDEO").await;
    host.say("START_AUDIO").await;
    settle().await;

    let texts = host.texts().await;
    assert!(
        texts.iter().any(|t| t == "VIDEO_STARTED"),
        "owner receives VIDEO_STARTED: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| t == "AUDIO_STARTED"),
        "START_AUDIO unblocked without SETTINGS: {texts:?}"
    );
    assert!(
        rig.service.reg.lock().owns(host.id(), PRIMARY_DISPLAY),
        "first controller owns primary"
    );
    assert!(
        rig.service.link(PRIMARY_DISPLAY).is_some(),
        "primary display link is live"
    );

    host.say("CLIENT_FRAME_ACK 7 12 1000.0 4096").await;
    settle().await;
    let acked = rig
        .service
        .link(PRIMARY_DISPLAY)
        .expect("link")
        .lock()
        .acknowledged_frame_id;
    assert_eq!(acked, 7, "CLIENT_FRAME_ACK feeds the primary DisplayLink");

    // A second controller joining without SETTINGS shares the stream without stealing ownership.
    let mut guest = rig.controller().await;
    guest.say("START_VIDEO").await;
    settle().await;
    assert!(
        rig.service.reg.lock().owns(host.id(), PRIMARY_DISPLAY),
        "existing owner keeps primary"
    );
    assert!(
        guest.has("PIPELINE_RESETTING primary").await,
        "shared joiner gets reset + IDR"
    );
}

#[tokio::test]
async fn app_managed_primary_ignores_viewers_and_disabled_mode() {
    let rig = Rig::new();
    // Default (disabled): a settingsless controller does not claim primary.
    let mut ctrl = rig.controller().await;
    ctrl.say("START_VIDEO").await;
    settle().await;
    assert!(
        !rig.service.reg.lock().owns(ctrl.id(), PRIMARY_DISPLAY),
        "disabled app_managed_primary leaves ownership unclaimed"
    );

    // Enabled: a viewer sending START_VIDEO still cannot claim primary ownership.
    rig.service.set_app_managed_primary(true);
    let mut viewer = rig.viewer().await;
    viewer.say("START_VIDEO").await;
    settle().await;
    assert!(
        !rig.service.reg.lock().owns(viewer.id(), PRIMARY_DISPLAY),
        "viewers never claim primary"
    );
}

#[tokio::test]
async fn app_managed_primary_warm_takeover_reuses_link_during_reconnect_grace() {
    let rig = Rig::new();
    rig.service.set_app_managed_primary(true);

    let mut first = rig.controller().await;
    first.say("START_VIDEO").await;
    settle().await;
    assert!(rig.service.reg.lock().owns(first.id(), PRIMARY_DISPLAY));
    let original_link = rig.service.link(PRIMARY_DISPLAY).expect("primary link");

    first.say("CLIENT_FRAME_ACK 11 10 1000.0 4096").await;
    settle().await;
    assert_eq!(original_link.lock().acknowledged_frame_id, 11);

    // Disconnect the first owner; within reconnect grace, a second settingsless controller
    // takes over primary in place without discarding the DisplayLink.
    first.conn.teardown().await;
    let mut second = rig.controller().await;
    second.say("START_VIDEO").await;
    settle().await;

    assert!(
        rig.service.reg.lock().owns(second.id(), PRIMARY_DISPLAY),
        "reconnecting controller claims primary"
    );
    let current_link = rig.service.link(PRIMARY_DISPLAY).expect("primary link");
    assert!(
        Arc::ptr_eq(&original_link, &current_link),
        "warm takeover keeps the existing DisplayLink"
    );
    assert!(
        second.has("VIDEO_STARTED").await,
        "new owner receives VIDEO_STARTED"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn app_control_helpers_update_seeds_and_raise_congestion_ceiling() {
    let rig = Rig::new();
    rig.service.set_app_managed_primary(true);

    // Pre-connection updates seed primary even before any client joins.
    rig.service
        .set_app_rate_control("rate.cbr", PRIMARY_DISPLAY)
        .await;
    rig.service.set_app_crf(21, PRIMARY_DISPLAY).await;
    rig.service
        .set_app_video_bitrate(5_000.0, PRIMARY_DISPLAY)
        .await;
    {
        let st = rig.service.st.lock();
        assert_eq!(st.seeds.rc_mode, "cbr");
        assert_eq!(st.seeds.video_crf, 21);
        assert_eq!(st.seeds.video_bitrate, 5_000.0);
    }

    let mut host = rig.controller().await;
    host.say("START_VIDEO").await;
    settle().await;
    {
        let st = rig.service.st.lock();
        let primary = st.displays.get(PRIMARY_DISPLAY).expect("primary display");
        assert_eq!(primary.rate_control_mode, "cbr");
        assert_eq!(primary.video_crf, 21);
        assert_eq!(primary.video_bitrate, 5_000.0);
    }

    // When congestion control is holding strictly below the old ceiling, raising the ceiling
    // keeps the active congestion cap intact.
    let link = rig.service.link(PRIMARY_DISPLAY).expect("primary link");
    {
        let mut l = link.lock();
        l.link_kbps = Some(2_000.0);
        let mut steer = crate::ws::steer::CongestionSteer::default();
        steer.widen(2_000.0, crate::ws::now());
        l.link_steer = Some(steer);
    }
    rig.service
        .set_app_video_bitrate(8_000.0, PRIMARY_DISPLAY)
        .await;
    assert_eq!(
        link.lock().link_kbps,
        Some(2_000.0),
        "active congestion hold below old ceiling is preserved"
    );

    // When running cleanly at the old ceiling (below START_KBPS), raising the ceiling clears
    // the landed cap and advances link_kbps toward the new ceiling.
    rig.service
        .set_app_video_bitrate(1_500.0, PRIMARY_DISPLAY)
        .await;
    {
        let mut l = link.lock();
        l.link_kbps = Some(1_500.0);
    }
    rig.service
        .set_app_video_bitrate(10_000.0, PRIMARY_DISPLAY)
        .await;
    assert!(
        link.lock()
            .link_kbps
            .is_some_and(|kbps| kbps >= crate::ws::steer::START_KBPS),
        "raising from a clean ceiling unlocks the climb: {:?}",
        link.lock().link_kbps
    );

    // Live CRF and rate-control helpers update the active display.
    rig.service.set_app_crf(24, PRIMARY_DISPLAY).await;
    rig.service
        .set_app_rate_control("crf", PRIMARY_DISPLAY)
        .await;
    let st = rig.service.st.lock();
    let primary = st.displays.get(PRIMARY_DISPLAY).expect("primary display");
    assert_eq!(primary.video_crf, 24);
    assert_eq!(primary.rate_control_mode, "crf");
}

// The places of a session (`crate::places`).

/// A service with room for `controllers` and `viewers`.
fn limited_rig(controllers: usize, viewers: usize) -> Rig {
    let limits = Limits {
        controllers,
        viewers,
        may_watch: true,
    };
    Rig::with(
        Timings::default(),
        |deps| deps.places = Places::new(limits),
        |_, input| input,
    )
}

/// The page of `tab`, with `token` in secure mode, on `display`.
fn from_tab(tab: &str, token: &str, display: &str) -> Handshake {
    Handshake {
        token: token.into(),
        page: places::Page {
            tab: Some(tab.into()),
            browser: Some(format!("browser of {tab}")),
            display: display.into(),
            token: None,
        },
        ..Handshake::default()
    }
}

/// The page `who` connects as, or the one that is turned away.
async fn knocks(rig: &Rig, who: Handshake) -> Result<RigPage, Page> {
    rig.service.st.lock().last_connections.clear();
    let page = Page::new(rig.service.next_client_id(), "controller");
    rig.enter(page, who).await
}

/// The page `who` connects as.
async fn comes(rig: &Rig, who: Handshake) -> RigPage {
    knocks(rig, who).await.ok().expect("a place")
}

#[tokio::test]
async fn a_controller_over_the_limit_watches_and_says_so_ahead_of_the_mode() {
    let rig = limited_rig(1, 0);
    let mut first = comes(&rig, from_tab("a", "", "primary")).await;
    let texts = first.texts().await;
    assert_eq!(texts[0], "MODE websockets", "nothing is new to who drives");
    assert!(!texts.iter().any(|t| t.starts_with("MK_ACCESS")));
    let mut second = comes(&rig, from_tab("b", "", "primary")).await;
    let texts = second.texts().await;
    let verdict = r#"AUTH_SUCCESS,{"limited":true,"role":"viewer","slot":null}"#;
    assert_eq!(texts[0], verdict);
    assert_eq!(texts[1], "MODE websockets");
    assert_eq!(texts[2], "MK_ACCESS,0");
    second
        .say(r#"SETTINGS,{"displayId":"primary","tabId":"b"}"#)
        .await;
    for verb in [
        "kd,97",
        "m,1,1,0,0",
        "js,b,0,1,1",
        "cmd,xterm",
        "vb,2000",
        "r,800x600",
    ] {
        second.say(verb).await;
    }
    assert!(rig.input.messages.lock().is_empty(), "nothing enters");
    first.say("kd,97").await;
    assert_eq!(rig.input.messages.lock().len(), 1);
    let sessions = rig.service.sessions().await;
    let roles: Vec<_> = sessions.iter().map(|s| s["role"].clone()).collect();
    assert_eq!(roles, [json!("controller"), json!("viewer")]);
}

#[tokio::test]
async fn a_page_without_a_place_to_watch_from_is_turned_away_in_words() {
    let rig = limited_rig(1, 1);
    let _first = comes(&rig, from_tab("a", "", "primary")).await;
    let _second = comes(&rig, from_tab("b", "", "primary")).await;
    let third = knocks(&rig, from_tab("c", "", "primary")).await;
    let third = third.err().expect("no place at all");
    settle().await;
    assert_eq!(third.texts(), [format!("KILL {}", places::NO_PLACE)]);
    assert_eq!(third.client.close_code(), Some(1008));
    let shared = Handshake {
        role: "viewer".into(),
        ..from_tab("d", "", "primary")
    };
    let shared = knocks(&rig, shared).await.err().expect("one viewer more");
    settle().await;
    assert_eq!(
        shared.texts(),
        [format!("KILL {}", places::NO_VIEWER_PLACE)]
    );
    assert_eq!(rig.service.clients().len(), 2);
}

/// The reload's page may come before the server knows that its last connection ended.
#[tokio::test]
async fn a_reload_has_its_place_back_and_who_watches_gets_none_by_itself() {
    let rig = limited_rig(1, 0);
    let mut driver = comes(&rig, from_tab("a", "", "primary")).await;
    driver
        .say(r#"SETTINGS,{"displayId":"primary","tabId":"a"}"#)
        .await;
    let watcher = comes(&rig, from_tab("b", "", "primary")).await;
    let mut back = comes(&rig, from_tab("a", "", "primary")).await;
    assert!(!back.client().is_viewer(), "over its own ghost");
    back.say(r#"SETTINGS,{"displayId":"primary","tabId":"a"}"#)
        .await;
    driver.conn.teardown().await;
    back.conn.teardown().await;
    let stranger = comes(&rig, from_tab("c", "", "primary")).await;
    assert!(stranger.client().is_viewer(), "the place is kept");
    assert!(watcher.client().is_viewer());
    let back = comes(&rig, from_tab("a", "", "primary")).await;
    assert!(!back.client().is_viewer());
}

#[tokio::test]
async fn a_page_that_was_told_to_watch_asks_for_no_more_as_it_reconnects() {
    let rig = limited_rig(1, 0);
    let watches = Handshake {
        watches: true,
        ..from_tab("b", "", "primary")
    };
    let page = comes(&rig, watches).await;
    assert!(page.client().is_viewer(), "with the place free");
    assert_eq!(page.texts().await[0], "MODE websockets", "it knows");
}

#[tokio::test]
async fn a_display_said_at_the_handshake_alone_opens_no_second_place() {
    let rig = limited_rig(1, 0);
    let _first = comes(&rig, from_tab("a", "", "primary")).await;
    let mut who = from_tab("b", "", "display2");
    who.page.browser = Some("browser of a".into());
    let mut second = comes(&rig, who).await;
    assert!(!second.client().is_viewer(), "one person's second display");
    second.clear().await;
    second
        .say(r#"SETTINGS,{"displayId":"primary","tabId":"b"}"#)
        .await;
    let refusal = format!("KILL {}", places::NO_CONTROLLER_PLACE);
    assert!(second.has(&refusal).await, "which it has to stay on");
    assert_eq!(second.client().close_code(), Some(1008));
}

#[tokio::test]
async fn the_table_says_who_types_under_a_limit() {
    let rig = limited_rig(1, 0);
    let table = |entries: &[(&str, &str)]| {
        let entries = entries.iter();
        Some(
            entries
                .map(|(t, role)| (t.to_string(), entry(role, Json::Null)))
                .collect::<Vec<_>>(),
        )
    };
    *rig.tokens.table.lock() = table(&[("one", "controller"), ("two", "controller")]);
    let mut one = comes(&rig, from_tab("a", "one", "primary")).await;
    let mut two = comes(&rig, from_tab("b", "two", "primary")).await;
    let mut beside = comes(&rig, from_tab("c", "two", "primary")).await;
    assert!(two.has("MK_ACCESS,0").await);
    let verdict = r#"AUTH_SUCCESS,{"limited":true,"role":"viewer","slot":null}"#;
    assert!(two.has(verdict).await);
    two.say("kd,97").await;
    assert!(rig.input.messages.lock().is_empty());

    for page in [&one, &two, &beside] {
        page.clear().await;
    }
    *rig.tokens.mk.lock() = Some("two".into());
    rig.service.reconcile_clients().await;
    for page in [&one, &two, &beside] {
        assert_eq!(page.client().close_code(), None, "nobody has to reconnect");
    }
    assert!(one.has("MK_ACCESS,0").await);
    assert!(two.has("MK_ACCESS,1").await);
    assert!(beside.has("MK_ACCESS,0").await);
    one.say("kd,97").await;
    beside.say("kd,97").await;
    assert!(rig.input.messages.lock().is_empty());
    two.say("kd,97").await;
    assert_eq!(rig.input.messages.lock().len(), 1, "one page types");
    two.say("cmd,xterm").await;
    assert_eq!(rig.input.messages.lock().len(), 1, "as a collaborator");

    *rig.tokens.table.lock() = table(&[("one", "controller"), ("two", "viewer")]);
    rig.service.reconcile_clients().await;
    assert_eq!(two.client().close_code(), Some(4002), "its role changed");
    assert_eq!(one.client().close_code(), None);
}

/// A page that comes while the service goes down for a switch of the mode, when its transport is
/// still named as the one in force, is told to go and to come back; the service takes pages again
/// once it is begun anew.
#[tokio::test]
async fn a_page_that_comes_during_the_shutdown_is_told_to_go() {
    let rig = Rig::new();
    let owner = rig.owner("a").await;
    settle().await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *rig.audio.hold_stop.lock() = Some(hold.clone());
    let service = rig.service.clone();
    let stopping = tokio::spawn(async move { service.shutdown().await });
    let asked = async {
        while rig.audio.hold_stop.lock().is_some() {
            settle().await;
        }
    };
    let asked = tokio::time::timeout(Duration::from_secs(5), asked).await;
    assert!(asked.is_ok(), "the shutdown stops the audio");
    assert_eq!(owner.client().close_code(), Some(4000));

    rig.service.st.lock().last_connections.clear();
    let page = Page::new(rig.service.next_client_id(), "controller");
    let client = page.client.clone();
    let seated = rig.seat(page, "", "", None).await.is_some();
    hold.notify_one();
    stopping.await.unwrap();
    assert_eq!((seated, client.close_code()), (false, Some(4000)));
    assert!(rig.service.reg.lock().clients.is_empty());

    rig.service.begin();
    let back = rig.owner("a").await;
    settle().await;
    assert!(rig.service.reg.lock().owns(back.id(), PRIMARY_DISPLAY));
    assert!(rig.captures.any_runs());
}

/// A page whose close comes late ends after the switch: it stops what the service still ran for
/// it, and leaves the displays, the keys held and the word of who is connected to the other mode.
#[tokio::test]
async fn a_page_that_goes_after_the_shutdown_leaves_the_other_mode_alone() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    rig.service.shutdown().await;
    rig.service.deps.audio.start().await;
    rig.display.calls.lock().clear();
    rig.supervisor.present.lock().clear();
    *rig.input.released.lock() = 0;
    owner.conn.teardown().await;
    rig.service.report_presence();
    settle().await;
    assert_eq!(*rig.display.calls.lock(), Vec::<String>::new());
    assert_eq!(*rig.input.released.lock(), 0, "the other mode's keys");
    assert_eq!(*rig.supervisor.present.lock(), Vec::<bool>::new());
    assert!(!*rig.audio.capturing.lock(), "the sound started for it");
    assert_eq!(
        *rig.input.gamepads.lock(),
        [owner.id()],
        "its own are let go"
    );
}

/// A page seated as the service went down leaves no display behind for the next run, and its
/// grace, which ends in the other mode, leaves the desktop alone.
#[tokio::test]
async fn a_page_seated_during_the_shutdown_leaves_nothing_behind() {
    let rig = Rig::new();
    let mut owner = rig.controller().await;
    rig.service.shutdown().await;
    owner
        .say(r#"SETTINGS,{"initialClientWidth":1280,"initialClientHeight":720,"tabId":"a"}"#)
        .await;
    settle().await;
    assert!(rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY));
    rig.display.calls.lock().clear();
    owner.conn.teardown().await;
    let left = async {
        while rig.service.reg.lock().owns(owner.id(), PRIMARY_DISPLAY) {
            settle().await;
        }
    };
    let left = tokio::time::timeout(Duration::from_secs(5), left).await;
    assert!(left.is_ok(), "its grace ends");
    settle().await;
    assert!(rig.service.st.lock().displays.is_empty());
    assert!(!rig.captures.any_runs());
    assert_eq!(*rig.display.calls.lock(), Vec::<String>::new());
}

/// A second display stops with a viewer on it that takes nothing: no start or stop of another
/// capture waits for that viewer.
#[tokio::test]
async fn a_viewer_that_stopped_reading_holds_no_capture_back() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let mut second = rig.controller().await;
    second.say(&secondary_settings("display2", "right")).await;
    settle().await;
    rig.service.st.lock().last_connections.clear();
    let socket = FakeSocket::new(rig.service.next_client_id(), 0.0, 0, Default::default());
    let mut viewer =
        crate::ws::handler::Connection::new(rig.service.clone(), socket.client.clone());
    let who = crate::ws::handler::Handshake {
        role: "viewer".into(),
        ..Default::default()
    };
    assert!(viewer.handshake(who).await);
    let _ = viewer
        .handle_text(r#"SETTINGS,{"displayId":"display2"}"#)
        .await;
    settle().await;
    let id = socket.client.id;
    assert_eq!(rig.service.reg.lock().shown_to(id), "display2");
    socket
        .client
        .fire(Frame::Binary(Bytes::from(vec![0u8; 100_000])));
    settle().await;
    let hides = tokio::spawn(async move {
        second.say("STOP_VIDEO").await;
        second
    });
    settle().await;
    // Under the lock of every start and stop; no display has this name.
    let other = rig.service.stop_capture_for_display("none");
    let other = tokio::time::timeout(Duration::from_secs(2), other).await;
    assert!(other.is_ok(), "a start or stop of a capture waited");
    let second = hides.await.unwrap();
    let told = "PIPELINE_RESETTING display2";
    assert!(second.page.texts().iter().any(|text| text == told));
}

/// The audio's coding is what every page takes, so a page gone in its handshake is not counted.
#[tokio::test]
async fn the_audio_forgets_a_page_cut_in_its_handshake() {
    settings_installed();
    let engine = crate::audio::AudioEngine::new(crate::audio::Framing::Headered);
    let audio = Arc::new(crate::ws::wiring::EngineAudio(engine.clone()));
    let rig = Rig::with(
        Timings::default(),
        |deps| deps.audio = audio,
        |_, fake| fake,
    );
    let page = Page::new(rig.service.next_client_id(), "controller");
    let id = page.client.id;
    page.client.abort();
    assert!(rig.seat(page, "", "", None).await.is_none(), "it was gone");
    assert_eq!(engine.client_capability(id), None);
}

/// A page comes back as its grace ends, while the keys it held are let go.
#[tokio::test]
async fn a_page_back_as_its_grace_ends_keeps_its_display() {
    let rig = Rig::new();
    let mut owner = rig.owner("a").await;
    settle().await;
    let hold = Arc::new(tokio::sync::Notify::new());
    *rig.input.hold_release.lock() = Some(hold.clone());
    owner.client().set_closed(Some(1006));
    owner.conn.teardown().await;
    let ends = async {
        while rig.input.hold_release.lock().is_some() {
            settle().await;
        }
    };
    let ends = tokio::time::timeout(Duration::from_secs(5), ends).await;
    assert!(ends.is_ok(), "what it held is let go");
    let back = rig.owner("a").await;
    hold.notify_one();
    settle().await;
    assert_eq!(*rig.input.released.lock(), 1);
    assert!(
        rig.service.reg.lock().owns(back.id(), PRIMARY_DISPLAY),
        "the display was taken from the page that came back"
    );
    assert!(rig.service.st.lock().displays.contains_key(PRIMARY_DISPLAY));
}

/// What a viewer asked to have repaired is forgotten with it.
#[tokio::test]
async fn a_page_that_left_keeps_no_record_of_its_repairs() {
    let rig = Rig::new();
    let _owner = rig.owner("a").await;
    let mut viewer = rig.viewer().await;
    viewer.say("_still,1").await;
    viewer.say("_still,lost").await;
    let id = viewer.id();
    let kept = || {
        let reg = rig.service.reg.lock();
        reg.repair_times.keys().filter(|(c, _)| *c == id).count()
    };
    assert_eq!(kept(), 1, "its lost picture");
    viewer.conn.teardown().await;
    assert_eq!(kept(), 0);
}
