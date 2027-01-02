/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! A SealSkin collaboration room: the people around one session, as its room page has them.
//!
//! A room is entered by a link ([`RoomLink`]), which its host hands out or a launch answers with. The
//! [`door`] turns that into a [`Ticket`]: who this is in the room, what the room allows, and a token
//! that opens both the session's stream and the room's own socket. On the socket ([`wire`]) go the
//! chat, who is there, and who holds which input as JSON ([`words`]), and the cameras and microphones
//! of everyone as packets ([`media`]).
//!
//! A room has the security of its TLS connection: the server reads what is said in it, and the
//! end-to-end encryption of a key file covers the API alone. Everything that comes from it was written
//! by the server or by a stranger with a link, so each part is read into a type of a bounded size, and
//! what does not fit is left out.

pub mod door;
pub mod media;
pub mod wire;
pub mod words;

pub use door::{DoorError, RoomLink, Ticket, enter};
pub use media::{Kind, Packet, PublicId};
pub use wire::{Outbox, RoomHandle, RoomSays, open};
pub use words::{
    Ask, ChatLine, Heard, LONGEST_NAME, Permission, Person, PersonSize, RoomApp, RoomState, Rules,
    SLOTS,
};
