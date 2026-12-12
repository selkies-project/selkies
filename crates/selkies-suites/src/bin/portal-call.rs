/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! An application's file dialog, for the suites: calls the desktop portal's FileChooser on the
//! session bus `DBUS_SESSION_BUS_ADDRESS` names as an application does, subscribed to its
//! request's `Response` first, and prints the response's code and URIs as one JSON line. It says
//! `asked` on its standard output once the call returned its request.
//!
//! Usage: portal-call METHOD TOKEN [NAME]
//! (METHOD is `OpenFile` or `SaveFile`; a save proposes NAME)

use std::collections::HashMap;
use std::io::Write;
use std::process::ExitCode;

use futures::StreamExt;
use zbus::{MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Variant};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [method, token, rest @ ..] = args.as_slice() else {
        eprintln!("usage: portal-call METHOD TOKEN [NAME]");
        return ExitCode::from(2);
    };
    match zbus::block_on(call(method, token, rest.first().map(String::as_str))) {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("portal-call: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn call(method: &str, token: &str, name: Option<&str>) -> zbus::Result<String> {
    let connection = zbus::connection::Builder::session().build().await?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Request")
        .member("Response")
        .build()?;
    let mut responses = MessageStream::for_match_rule(rule, &connection, None).await?;
    let mut options: HashMap<&str, Variant<'_>> =
        HashMap::from([("handle_token", Variant::from(token))]);
    if let Some(name) = name {
        options.insert("current_name", Variant::from(name));
    }
    let reply = connection
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.portal.FileChooser"),
            method,
            &("", "A suite's dialog", options),
        )
        .await?;
    let request: OwnedObjectPath = reply.body().deserialize()?;
    println!("asked");
    let _ = std::io::stdout().flush();
    while let Some(message) = responses.next().await {
        let message = message?;
        if message.header().path().map(|p| p.as_str()) != Some(request.as_str()) {
            continue;
        }
        let (code, results): (u32, HashMap<String, OwnedVariant>) = message.body().deserialize()?;
        let uris = match results.get("uris") {
            Some(uris) => <Vec<String>>::try_from(uris.try_clone()?)?,
            None => Vec::new(),
        };
        return Ok(serde_json::json!({"code": code, "uris": uris}).to_string());
    }
    Err(zbus::Error::Failure(
        "the bus went away before the answer".into(),
    ))
}
