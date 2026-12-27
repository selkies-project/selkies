// SPDX-License-Identifier: MPL-2.0
/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! QEMU's character devices of the type `dbus`, which take a socket for a stream.

use std::os::unix::net::UnixStream as StdUnixStream;

use futures::StreamExt;
use tokio::net::UnixStream;
use tokio::sync::watch;
use zbus::fdo::ManagedObjects;
use zbus::{Connection, MatchRule, MessageStream};

use super::{PROPERTIES_INTERFACE, property};

/// Where QEMU lists its objects.
pub const ROOT_PATH: &str = "/org/qemu/Display1";
/// The interface of a character device.
pub const CHARDEV_INTERFACE: &str = "org.qemu.Display1.Chardev";
/// The name that makes a `usb-redir` device's character device the browser's camera.
pub const WEBCAM_NAME: &str = "org.qemu.usbredir.webcam";

/// The path of the character device called `name`.
///
/// # Errors
///
/// Returns an error if QEMU does not list its objects.
pub async fn find(
    connection: &Connection,
    destination: Option<&str>,
    name: &str,
) -> Result<Option<String>, String> {
    let reply = connection
        .call_method(
            destination,
            ROOT_PATH,
            Some("org.freedesktop.DBus.ObjectManager"),
            "GetManagedObjects",
            &(),
        )
        .await
        .map_err(|error| format!("list QEMU's objects: {error}"))?;
    let objects: ManagedObjects = reply
        .body()
        .deserialize()
        .map_err(|error| format!("decode QEMU's objects: {error}"))?;
    Ok(objects.into_iter().find_map(|(path, interfaces)| {
        let (_, properties) = interfaces
            .into_iter()
            .find(|(interface, _)| interface.as_str() == CHARDEV_INTERFACE)?;
        let called = String::try_from(properties.get("Name")?.clone()).ok()?;
        (called == name).then(|| path.as_str().to_owned())
    }))
}

/// Connects a new stream to the character device at `path`.
///
/// # Errors
///
/// Returns an error if QEMU refuses the stream, as it does while another client has the device.
pub async fn open(
    connection: &Connection,
    destination: Option<&str>,
    path: &str,
) -> Result<UnixStream, String> {
    let (ours, theirs) =
        StdUnixStream::pair().map_err(|error| format!("create a socket pair: {error}"))?;
    connection
        .call_method(
            destination,
            path,
            Some(CHARDEV_INTERFACE),
            "Register",
            &zbus::Fd::from(&theirs),
        )
        .await
        .map_err(|error| format!("open {path}: {error}"))?;
    ours.set_nonblocking(true)
        .and_then(|()| UnixStream::from_std(ours))
        .map_err(|error| format!("use the stream of {path}: {error}"))
}

/// Keeps `open` at whether the guest has the device at `path` open, for as long as the future
/// runs.
///
/// # Errors
///
/// Returns an error if QEMU does not say.
pub async fn follow(
    connection: &Connection,
    destination: Option<&str>,
    path: &str,
    open: &watch::Sender<bool>,
) -> Result<(), String> {
    let ask = || property::<bool>(connection, destination, path, CHARDEV_INTERFACE, "FEOpened");
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(PROPERTIES_INTERFACE)
        .member("PropertiesChanged")
        .path(path)
        .build()
        .map_err(|error| format!("follow {path}: {error}"))?;
    let mut changes = MessageStream::for_match_rule(rule, connection, None)
        .await
        .map_err(|error| format!("follow {path}: {error}"))?;
    // The property is asked for after each signal, which may be about another one. Signals are taken
    // while the answer is out: the connection waits for who takes them, and the answer behind them.
    let mut asked = Some(Box::pin(ask()));
    let mut again = false;
    loop {
        tokio::select! {
            change = changes.next() => {
                if change.is_none() {
                    return Err("QEMU's connection ended".to_owned());
                }
                again = asked.is_some();
                asked.get_or_insert_with(|| Box::pin(ask()));
            }
            now = async { asked.as_mut().expect("an answer is out").await }, if asked.is_some() => {
                let now = now?;
                open.send_if_modified(|open| std::mem::replace(open, now) != now);
                asked = std::mem::take(&mut again).then(|| Box::pin(ask()));
            }
        }
    }
}
