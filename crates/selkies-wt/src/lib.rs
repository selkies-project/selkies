/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The wire of a WebTransport session, for the server and for the native client.
//!
//! [`frame`] has how messages stand on the streams, [`repair`] how a bulk message is cut into
//! datagrams with parity, [`join`] how it is put together again and what is asked for a second time,
//! and [`order`] in which order all of it is handed over. Nothing here touches a socket or a clock:
//! the times are the caller's. The page has the receiving half in
//! `web/selkies-web-core/lib/webtransport-repair.ts` and `webtransport-socket.ts`.

mod field;
pub mod frame;
pub mod join;
pub mod order;
pub mod repair;
