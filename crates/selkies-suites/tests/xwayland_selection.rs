/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A selection set on the Wayland side takes the X11 selection from the X11 client that held
//! it, at once (Wayland, under the Selkies window manager).
//!
//! The capture compositor's X window manager takes the X11 selection for what the page or a
//! Wayland client puts on the clipboard. The X11 client that owned it has to hear that it lost
//! it (its `SelectionClear`) when that happens, not at the manager's next X11 event: a client
//! that pastes its own copy for as long as it owns the selection, as Wine does, pastes that
//! instead. So nothing the suite does between the write and the check raises an X11 event at
//! the manager: the owners are in place and the manager has read them before the write, the
//! X11 traffic of that read is given a moment to end, and the check watches the owners alone
//! over a stated window. Only then is a window mapped, for a paste that reads what the manager
//! serves now: it answers an X11 client's paste only while an X11 window has the keyboard.
//!
//! Driven with a raw WebSocket client on the websockets transport, no browser; the Wayland copy
//! is the suite's own data-control client (`wl-clipboard-owner`).

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use selkies_suites::x11::{ManagedProbe, SelectionOwner, read_clipboard};
use selkies_suites::{Checks, Client, Server, private_dir, server};
use serde_json::json;

/// The compositor's socket under the server's runtime directory.
const WL_SOCKET: &str = "wayland-1";
const X11_TEXT: &str = "copied by an X11 client";
/// "copied by an X11 client", as a clipboard message carries it.
const X11_TEXT_BASE64: &str = "Y29waWVkIGJ5IGFuIFgxMSBjbGllbnQ=";
const PAGE_TEXT: &str = "sent from the page";
/// "sent from the page", as a clipboard message carries it.
const PAGE_TEXT_BASE64: &str = "c2VudCBmcm9tIHRoZSBwYWdl";
const WAYLAND_TEXT: &str = "copied by a Wayland client";
/// "copied by a Wayland client", as a clipboard message carries it.
const WAYLAND_TEXT_BASE64: &str = "Y29waWVkIGJ5IGEgV2F5bGFuZCBjbGllbnQ=";
/// How long the session is left after the manager read the X11 owners and before the write:
/// the X11 events that read raised (its transfer windows going away) are handled well within
/// it, and one handled after the write would send the change along with it.
const QUIET: Duration = Duration::from_secs(2);
/// How long an owner is given to hear that it lost its selection. The manager sends the change
/// as it makes it, so it arrives in milliseconds; held back, it waits for an X11 event that
/// nothing here raises.
const DISPLACED: Duration = Duration::from_secs(5);

/// The SETTINGS a primary page sends.
fn settings() -> String {
    format!(
        "SETTINGS,{}",
        json!({
            "displayId": "primary", "initialClientWidth": 1280, "initialClientHeight": 720,
            "manual_resolution": false, "framerate": 30, "encoder": "jpeg",
            "video_crf": 25, "video_bitrate": 4000, "audio_bitrate": 128_000,
            "scaling_dpi": 96,
        })
    )
}

/// A server on its own compositor under the window manager, its page connected and capturing,
/// and the display its Xwayland answers on; `None` for the display when it never came up.
async fn session(label: &str, checks: &mut Checks) -> (Server, Client, Option<String>) {
    let server = server::launch(label)
        .wayland(true)
        .env("SELKIES_WM", "true")
        .start()
        .await;
    let page = Client::connect(&server, "").await;
    let mark = server.mark();
    page.send(&settings());
    checks.check(
        "capture starts under the window manager",
        server
            .saw(
                mark,
                "Capture started for 'primary'",
                Duration::from_secs(45),
            )
            .await,
        "",
    );
    let display = xwayland_display(&server, Duration::from_secs(30)).await;
    checks.check(
        "the window manager's Xwayland comes up",
        display.is_some(),
        format!("{display:?}"),
    );
    (server, page, display)
}

/// The display the window manager's Xwayland answers on, as the server logs it once it is up,
/// waiting up to `timeout` for the line.
async fn xwayland_display(server: &Server, timeout: Duration) -> Option<String> {
    const LINE: &str = "Xwayland on display :";
    server.saw_at(0, LINE, timeout).await?;
    let log = server.log();
    let number: String = log
        .split(LINE)
        .nth(1)?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (!number.is_empty()).then(|| format!(":{number}"))
}

/// Whether the page is sent the text whose base64 is `base64` within `timeout`, from message
/// `mark` on.
async fn sent_to_page(page: &Client, mark: usize, base64: &str, timeout: Duration) -> bool {
    let wanted = format!("clipboard,{base64}");
    page.text(mark, timeout, |text| text == wanted)
        .await
        .is_some()
}

/// How long after `since` `owner` lost its selection on `display`, looked at every 50 ms up to
/// `timeout`; `None` when it still holds it.
async fn lost_after(
    display: &str,
    owner: &SelectionOwner,
    since: Instant,
    timeout: Duration,
) -> Option<Duration> {
    loop {
        if !owner.owns(display) {
            return Some(since.elapsed());
        }
        if since.elapsed() >= timeout {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What an X11 client pastes from CLIPBOARD on `display` once it is `wanted`, or the last paste
/// when `timeout` passes first: the manager answers only while an X11 window has the keyboard,
/// which a window it just mapped is given.
async fn pasted(display: &str, wanted: &str, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let on = display.to_owned();
        let paste =
            tokio::task::spawn_blocking(move || read_clipboard(&on, Duration::from_secs(2)))
                .await
                .ok()
                .flatten();
        if paste.as_deref() == Some(wanted) || Instant::now() >= deadline {
            return paste;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A Wayland client holding the clipboard of the server's compositor, through data control, so
/// it needs no surface and raises no X11 event; dropping it lets the selection go.
struct WaylandCopy {
    child: Child,
}

impl WaylandCopy {
    /// Copy `text` as a Wayland client, waiting up to `timeout` for the client to say it owns
    /// the selection.
    ///
    /// # Errors
    ///
    /// What the client said in place of `owned`, or that it did not start.
    async fn take(text: &str, timeout: Duration) -> Result<WaylandCopy, String> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_wl-clipboard-owner"))
            .arg(WL_SOCKET)
            .args(["--offer", "text/plain;charset=utf-8", text])
            .args(["--offer", "text/plain", text])
            .env("XDG_RUNTIME_DIR", private_dir("run"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("wl-clipboard-owner did not start: {e}"))?;
        let stdout = child.stdout.take().ok_or("no standard output")?;
        let copy = WaylandCopy { child };
        let said = tokio::time::timeout(
            timeout,
            tokio::task::spawn_blocking(move || {
                let mut line = String::new();
                BufReader::new(stdout).read_line(&mut line).map(|_| line)
            }),
        )
        .await;
        match said {
            Ok(Ok(Ok(line))) if line.trim() == "owned" => Ok(copy),
            Ok(Ok(Ok(line))) => Err(format!("said {line:?}")),
            Ok(Ok(Err(e))) => Err(e.to_string()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err(format!("said nothing within {timeout:?}")),
        }
    }
}

impl Drop for WaylandCopy {
    fn drop(&mut self) {
        // Its standard input closing is what lets the selection go.
        drop(self.child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
#[ignore = "needs a built selkies server and Xwayland"]
async fn text_from_the_page_takes_both_selections_from_their_x11_owners_at_once() {
    let mut checks = Checks::new("xwayland-selection-page");
    let (server, page, display) = session("xwayland-selection-page", &mut checks).await;
    let Some(display) = display else {
        checks.finish(&server.stop().await);
        return;
    };
    let mark = page.texts();
    let clipboard = SelectionOwner::serving(&display, X11_TEXT.as_bytes());
    let primary = SelectionOwner::serving_primary(&display, X11_TEXT.as_bytes());
    checks.check(
        "an X11 client's copy reaches the page",
        sent_to_page(&page, mark, X11_TEXT_BASE64, Duration::from_secs(20)).await,
        "",
    );
    tokio::time::sleep(QUIET).await;

    let sent = Instant::now();
    page.send(&format!("cw,{PAGE_TEXT_BASE64}"));
    let clipboard_lost = lost_after(&display, &clipboard, sent, DISPLACED).await;
    let primary_lost = lost_after(&display, &primary, sent, DISPLACED).await;
    checks.check(
        "the X11 client that owned CLIPBOARD loses it as the page's text arrives",
        clipboard_lost.is_some(),
        format!("lost after {clipboard_lost:?}"),
    );
    checks.check(
        "the X11 client that owned PRIMARY loses it as the page's text arrives",
        primary_lost.is_some(),
        format!("lost after {primary_lost:?}"),
    );
    let mark = page.texts();
    page.send("cr");
    let read_back = match page
        .text_at(mark, Duration::from_secs(10), |text| {
            text == "clipboard_reply,cr"
        })
        .await
    {
        Some((at, _)) => {
            page.text(at + 1, Duration::from_secs(10), |text| {
                text.starts_with("clipboard,")
            })
            .await
        }
        None => None,
    };
    checks.check(
        "the session's clipboard reads back the page's text",
        read_back.as_deref() == Some(&format!("clipboard,{PAGE_TEXT_BASE64}")),
        format!("{read_back:.64?}"),
    );

    let probe = ManagedProbe::start(&display, "xwayland-selection", 240, 160);
    checks.check(
        "an X11 window maps for the paste",
        probe.is_ok(),
        format!("{:?}", probe.as_ref().err()),
    );
    let paste = pasted(&display, PAGE_TEXT, Duration::from_secs(15)).await;
    checks.check(
        "an X11 client pastes the page's text",
        paste.as_deref() == Some(PAGE_TEXT),
        format!("{paste:?}"),
    );
    drop(probe);
    drop(clipboard);
    drop(primary);
    checks.finish(&server.stop().await);
}

#[tokio::test]
#[ignore = "needs a built selkies server and Xwayland"]
async fn a_wayland_copy_takes_the_clipboard_from_its_x11_owner_at_once() {
    let mut checks = Checks::new("xwayland-selection-wayland");
    let (server, page, display) = session("xwayland-selection-wayland", &mut checks).await;
    let Some(display) = display else {
        checks.finish(&server.stop().await);
        return;
    };
    let mark = page.texts();
    let owner = SelectionOwner::serving(&display, X11_TEXT.as_bytes());
    checks.check(
        "an X11 client's copy reaches the page",
        sent_to_page(&page, mark, X11_TEXT_BASE64, Duration::from_secs(20)).await,
        "",
    );
    tokio::time::sleep(QUIET).await;

    let mark = page.texts();
    let copy = WaylandCopy::take(WAYLAND_TEXT, Duration::from_secs(10)).await;
    let copied = Instant::now();
    checks.check(
        "a Wayland client takes the clipboard",
        copy.is_ok(),
        format!("{:?}", copy.as_ref().err()),
    );
    let lost = lost_after(&display, &owner, copied, DISPLACED).await;
    checks.check(
        "the X11 client that owned CLIPBOARD loses it as the Wayland client copies",
        lost.is_some(),
        format!("lost after {lost:?}"),
    );
    checks.check(
        "the Wayland client's copy reaches the page",
        sent_to_page(&page, mark, WAYLAND_TEXT_BASE64, Duration::from_secs(10)).await,
        "",
    );

    let probe = ManagedProbe::start(&display, "xwayland-selection", 240, 160);
    checks.check(
        "an X11 window maps for the paste",
        probe.is_ok(),
        format!("{:?}", probe.as_ref().err()),
    );
    let paste = pasted(&display, WAYLAND_TEXT, Duration::from_secs(15)).await;
    checks.check(
        "an X11 client pastes the Wayland client's copy",
        paste.as_deref() == Some(WAYLAND_TEXT),
        format!("{paste:?}"),
    );
    drop(probe);
    drop(copy);
    drop(owner);
    checks.finish(&server.stop().await);
}
