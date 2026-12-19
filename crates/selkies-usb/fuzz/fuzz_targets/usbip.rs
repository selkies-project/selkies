/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! One complete USB/IP message as the stream it arrived on hands it whole,
//! through every read `usbip` makes of one: the `OP` requests and replies
//! (`parse_request`, `parse_reply`) with their fixed bus id and device path
//! fields, their device and interface records, and their counts; and the URB
//! forms (`parse_urb_request` for a `CMD_SUBMIT` or a `CMD_UNLINK`,
//! `parse_ret_submit`, `parse_ret_unlink`) with their reserved spans,
//! padding, lengths, and payloads held to what the protocol fixes.
//!
//! Nothing may panic or read past the message, and everything that parses
//! encodes back to the very bytes it parsed from.
#![no_main]

use libfuzzer_sys::fuzz_target;
use selkies_usb::usbip::{
    Direction, UrbRequest, encode_cmd_submit, encode_cmd_unlink, encode_reply, encode_request,
    encode_ret_submit, encode_ret_unlink, parse_reply, parse_request, parse_ret_submit,
    parse_ret_unlink, parse_urb_request,
};

fuzz_target!(|message: &[u8]| {
    if let Ok(request) = parse_request(message) {
        assert_eq!(
            encode_request(&request).expect("a parsed request encodes"),
            message,
            "a request re-encoded differently than it parsed"
        );
    }
    if let Ok(reply) = parse_reply(message) {
        assert_eq!(
            encode_reply(&reply).expect("a parsed reply encodes"),
            message,
            "a reply re-encoded differently than it parsed"
        );
    }
    match parse_urb_request(message) {
        Ok(UrbRequest::Submit(submit)) => assert_eq!(
            encode_cmd_submit(&submit).expect("a parsed submit encodes"),
            message,
            "a CMD_SUBMIT re-encoded differently than it parsed"
        ),
        Ok(UrbRequest::Unlink(unlink)) => assert_eq!(
            encode_cmd_unlink(&unlink),
            message,
            "a CMD_UNLINK re-encoded differently than it parsed"
        ),
        Err(_) => {}
    }
    if message.len() >= 28 {
        let actual_length =
            i32::from_be_bytes([message[24], message[25], message[26], message[27]]);
        for direction in [Direction::Out, Direction::In] {
            if let Ok(ret) = parse_ret_submit(message, direction, actual_length) {
                assert_eq!(
                    encode_ret_submit(&ret).expect("a parsed return encodes"),
                    message,
                    "a RET_SUBMIT re-encoded differently than it parsed"
                );
            }
        }
    }
    if let Ok(unlink) = parse_ret_unlink(message) {
        assert_eq!(
            encode_ret_unlink(&unlink),
            message,
            "a RET_UNLINK re-encoded differently than it parsed"
        );
    }
});
