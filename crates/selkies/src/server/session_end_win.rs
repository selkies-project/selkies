/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The end of the Windows session, told by a window nobody sees.
//!
//! A console program hears of a logoff and a shutdown through its console only as long as it loads
//! neither user32 nor gdi32, and the server loads both. Windows asks every top-level window instead
//! and ends a process soon after its window has answered, so the window here answers only once the
//! server is done, or when Windows would lose its patience.

use std::sync::Once;
use std::time::Duration;

use tokio::sync::Notify;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, RegisterClassW,
    WINDOW_EX_STYLE, WM_ENDSESSION, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::w;

/// How long the window holds its answer back: Windows waits five seconds before it takes a program
/// for hung.
const PATIENCE: Duration = Duration::from_millis(4500);

static ENDING: Notify = Notify::const_new();

/// The window's procedure: tell the server of the session's end and wait for it to go.
unsafe extern "system" fn answer(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_ENDSESSION && wparam.0 != 0 {
        ENDING.notify_one();
        // The process, and this thread with it, ends as soon as the server has stopped.
        std::thread::sleep(PATIENCE);
        return LRESULT(0);
    }
    // SAFETY: the arguments are the ones this window was called with.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// Make the window and answer its messages, on a thread of its own.
fn listen() {
    let class = WNDCLASSW {
        lpfnWndProc: Some(answer),
        lpszClassName: w!("SelkiesSessionEnd"),
        ..Default::default()
    };
    // SAFETY: the class and its name live as long as the process, and the window belongs to this
    // thread, which reads its messages.
    unsafe {
        RegisterClassW(&raw const class);
        let made = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class.lpszClassName,
            w!("Selkies"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        );
        if let Err(error) = made {
            log::warn!(target: "main", "A logoff ends the server without its shutdown: {error}");
            return;
        }
        let mut message = MSG::default();
        while GetMessageW(&raw mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&raw const message);
        }
    }
}

/// Resolve when Windows ends the session, for a logoff, a restart, or a shutdown.
pub async fn ended() {
    static LISTENING: Once = Once::new();
    LISTENING.call_once(|| {
        std::thread::spawn(listen);
    });
    ENDING.notified().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_end_of_the_session_is_heard_and_a_canceled_one_is_not() {
        let ended = tokio::spawn(ended());
        // SAFETY: the procedure is called as Windows calls it, on a thread that may wait.
        let send = |ending: usize| unsafe {
            answer(HWND::default(), WM_ENDSESSION, WPARAM(ending), LPARAM(0))
        };
        send(0);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!ended.is_finished());
        std::thread::spawn(move || send(1));
        tokio::time::timeout(Duration::from_secs(2), ended)
            .await
            .expect("told at once")
            .unwrap();
    }
}
