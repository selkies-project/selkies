/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The text lines a page sends on the signaling socket: its hello, and the descriptions and
//! candidates relayed after it. Whatever a hello says, the session line the relay makes of it
//! reads back with the same display, and with its token or none: no field of it forges another.
#![no_main]

use libfuzzer_sys::fuzz_target;
use selkies_rtc::signaling::wire::{
    ServerLine, SessionStart, parse_hello, parse_server_line, valid_display_id,
};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(hello) = parse_hello(text)
        && let Some(role) = hello.client_type
    {
        assert!(valid_display_id(&hello.display_id));
        let made = SessionStart {
            peer_id: "peer".into(),
            client_type: role.as_str().into(),
            display_id: hello.display_id,
            display_position: hello.display_position,
            client_token: hello.client_token,
            fullcolor_codecs: hello.fullcolor_codecs,
            tenbit_codecs: hello.tenbit_codecs,
        };
        let read = SessionStart::parse(&made.to_line()).expect("the line reads back");
        assert_eq!(read.client_type, made.client_type);
        assert_eq!(read.display_id, made.display_id);
        assert_eq!(read.display_position, made.display_position);
        assert!(read.client_token.is_none() || read.client_token == made.client_token);
    }
    if let ServerLine::Ice { body, .. } = parse_server_line(text) {
        let _ = body.to_candidate();
    }
});
