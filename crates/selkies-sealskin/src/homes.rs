/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Where a launch keeps what its application writes.
//!
//! A SealSkin server gives a launch that names no home directory a temporary one, which goes with
//! the session, and everything saved in it. So a launch names one wherever the account and the
//! application keep homes: the application's own as long as the user picks no other, under the name
//! SealSkin's own launchers give it, so that the files are the same from all of them.

use http::StatusCode;

use crate::client::{Application, SealSkinClient, SessionInfo};
use crate::error::{Result, SealSkinError};

/// The pick for an application's own home.
pub const AUTO: &str = "auto";
/// The pick for a temporary one.
pub const TEMPORARY: &str = "cleanroom";
/// The home the server keeps for what the user's sessions share.
pub const SHARED: &str = "_sealskin_shared_files";

/// Where a launch keeps its files.
#[derive(Clone, Debug, PartialEq)]
pub enum Home {
    /// The account or the application keeps none.
    Unkept,
    /// The home of that name, or [`TEMPORARY`].
    Named(String),
    /// A running session has the home, and two that share one may damage what is in it.
    InUse(Box<SessionInfo>),
}

/// FNV-1a over the UTF-16 code units of `text`.
fn hash(text: &str) -> u32 {
    text.encode_utf16().fold(0x811c_9dc5, |hash, unit| {
        (hash ^ u32::from(unit)).wrapping_mul(0x0100_0193)
    })
}

/// The name of the own home of an application called `app`. It takes letters of ASCII alone, so a
/// name with others ends in a hash, but where the user has a home without it from before.
#[must_use]
pub fn own_home(app: &str, homes: &[String]) -> String {
    let name = app.to_lowercase();
    let mut plain = "auto-".to_owned();
    let mut in_gap = false;
    for c in name.chars() {
        let is_gap = c == '_' || c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}');
        if is_gap && !in_gap {
            plain.push('-');
        } else if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
            plain.push(c);
        }
        in_gap = is_gap;
    }
    if name.is_ascii() {
        return plain;
    }
    let own = format!("{plain}-{:08x}", hash(&name));
    if homes.contains(&plain) && !homes.contains(&own) {
        plain
    } else {
        own
    }
}

/// The homes a user may pick by name: neither the server's own nor an application's.
#[must_use]
pub fn pickable(homes: &[String]) -> Vec<String> {
    let named = homes
        .iter()
        .filter(|home| *home != SHARED && !home.starts_with("auto-"));
    named.cloned().collect()
}

/// The running session that has `home`, one of `app` before another's.
fn user_of<'a>(
    sessions: &'a [SessionInfo],
    home: &str,
    app: &Application,
) -> Option<&'a SessionInfo> {
    let is_same = |session: &&SessionInfo| session.app_id.as_deref() == Some(&app.id);
    let has = |session: &&SessionInfo| {
        let held = session.homedir.as_deref().unwrap_or_default();
        held == home || (app.is_meta_app && is_same(session) && !held.is_empty())
    };
    let runs = |session: &&SessionInfo| !session.status.eq_ignore_ascii_case("stopped");
    let using = || sessions.iter().filter(runs).filter(has);
    using().find(is_same).or_else(|| using().next())
}

impl SealSkinClient {
    /// The names of the homes the account keeps, or none where it keeps none.
    ///
    /// # Errors
    ///
    /// Where the server does not say.
    pub async fn kept_homes(&self) -> Result<Option<Vec<String>>> {
        let status = self.status().await?;
        let settings = status.extra.get("settings");
        let keeps = settings.and_then(|settings| settings.get("persistent_storage"));
        if keeps.and_then(serde_json::Value::as_bool) != Some(true) {
            return Ok(None);
        }
        self.list_homedirs().await.map(Some)
    }

    /// Settles where a launch of `app_id` keeps its files, by what the user picked: [`AUTO`],
    /// [`TEMPORARY`], or a home's name, and the application's own where that one is gone. The own
    /// one is made first where it is not there. `shares` is whether a home that a session has is
    /// taken all the same.
    ///
    /// # Errors
    ///
    /// Where the server does not say what there is, or makes no home: a launch without one would
    /// lose what is saved in it.
    pub async fn home_for(&self, app_id: &str, pick: &str, shares: bool) -> Result<Home> {
        let Some(homes) = self.kept_homes().await? else {
            return Ok(Home::Unkept);
        };
        let apps = self.list_applications().await?;
        let Some(app) = apps.into_iter().find(|app| app.id == app_id) else {
            return Ok(Home::Unkept);
        };
        if !app.home_directories && !app.is_meta_app {
            return Ok(Home::Unkept);
        }
        if pick == TEMPORARY {
            return Ok(Home::Named(pick.to_owned()));
        }
        let is_there = !app.is_meta_app && pickable(&homes).iter().any(|home| home == pick);
        let home = if is_there {
            pick.to_owned()
        } else {
            own_home(&app.name, &homes)
        };
        if !shares {
            let sessions = self.list_sessions().await?;
            if let Some(session) = user_of(&sessions, &home, &app) {
                return Ok(Home::InUse(Box::new(session.clone())));
            }
        }
        // The server makes that of an application with a template by itself.
        if !homes.contains(&home) && !app.is_meta_app {
            match self.create_homedir(&home).await {
                // Another launch was first.
                Err(SealSkinError::HttpStatus { status, .. }) if status == StatusCode::CONFLICT => {
                }
                made => made?,
            }
        }
        Ok(Home::Named(home))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_own_home_has_the_name_other_launchers_give_it() {
        let before = ["auto-caf-player".to_owned()];
        for (app, homes, name) in [
            ("Firefox", &[][..], "auto-firefox"),
            ("VS Code_Insiders", &[], "auto-vs-code-insiders"),
            ("GIMP (2.10)", &[], "auto-gimp-210"),
            ("  ", &[], "auto--"),
            ("한글", &[], "auto--b75d6ac1"),
            ("Café Player", &[], "auto-caf-player-05c76bc9"),
            ("Café Player", &before, "auto-caf-player"),
            ("😀 Mail", &[], "auto--mail-5c7a20df"),
            ("İstanbul", &[], "auto-istanbul-0b45e5f0"),
        ] {
            assert_eq!(own_home(app, homes), name, "{app}");
        }
    }

    #[test]
    fn a_home_is_in_use_by_a_running_session_alone() {
        let session = |id: &str, app: &str, home: &str, status: &str| SessionInfo {
            session_id: id.to_owned(),
            app_id: Some(app.to_owned()),
            homedir: Some(home.to_owned()),
            status: status.to_owned(),
            ..Default::default()
        };
        let sessions = [
            session("1", "web", "work", "stopped"),
            session("2", "office", "work", "running"),
            session("3", "web", "work", ""),
            session("4", "desk", "auto-desk", "running"),
        ];
        let mut app = Application {
            id: "web".to_owned(),
            ..Default::default()
        };
        let user = |app: &Application, home: &str| {
            user_of(&sessions, home, app).map(|session| session.session_id.clone())
        };
        assert_eq!(user(&app, "work").as_deref(), Some("3"), "its own first");
        assert_eq!(user(&app, "play"), None);
        app.id = "desk".to_owned();
        assert_eq!(user(&app, "work").as_deref(), Some("2"));
        app.is_meta_app = true;
        assert_eq!(user(&app, "another-name").as_deref(), Some("4"));
    }
}
