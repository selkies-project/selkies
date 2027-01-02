/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! What an address says beside where the server is, read as the page reads its own.
//!
//! The part after the `#` holds a keyword and may hold the session's token beside it, in either
//! order: `#shared` only watches, `#player2` to `#player4` watch with that player's gamepad, and
//! `#display2`, `#display2-left`, or `#display2-shared` take a display of their own. In the query,
//! `view=1` only watches, `display=2` names the display, and `token=` is the token as well. Without a
//! token the server goes by the `role` and the `slot` it is asked for, which every request reads off
//! the address; with one it goes by the token.
//!
//! The credentials leave the address as they are read. It is what the title, the saved places, the
//! log, and a shared link show.

use std::sync::atomic::Ordering;

use url::Url;

use crate::types::{AuthConfig, ClientConfig, DisplayPosition};

/// What the keyword behind the `#` asks for.
#[derive(Debug, Default, PartialEq, Eq)]
struct Keyword {
    watches: bool,
    slot: Option<u8>,
    display: Option<String>,
    position: Option<DisplayPosition>,
}

/// The display that `2` or `display2` names.
fn display(name: &str) -> Option<String> {
    let name = name.trim().to_ascii_lowercase();
    if matches!(&name[..], "primary" | "1") {
        return Some("primary".to_owned());
    }
    let number = name.strip_prefix("display").unwrap_or(&name);
    let digits = number.len() <= 9 && number.bytes().all(|b| b.is_ascii_digit());
    let named = digits && !number.starts_with('0') && !matches!(number, "" | "1");
    named.then(|| format!("display{number}"))
}

impl Keyword {
    fn read(keyword: &str) -> Self {
        let mut read = Self::default();
        match keyword {
            "shared" => read.watches = true,
            "player2" | "player3" | "player4" => {
                read.watches = true;
                read.slot = keyword[6..].parse().ok();
            }
            _ => {
                let (name, place) = keyword.split_once('-').unwrap_or((keyword, ""));
                let Some(named) = name.strip_prefix("display").and_then(display) else {
                    return read;
                };
                if named == "primary" {
                    return read;
                }
                read.display = Some(named);
                read.watches = place == "shared";
                read.position = match place {
                    "left" => Some(DisplayPosition::Left),
                    "right" => Some(DisplayPosition::Right),
                    "up" => Some(DisplayPosition::Up),
                    "down" => Some(DisplayPosition::Down),
                    _ => None,
                };
            }
        }
        read
    }
}

/// `%XX` in the name or the password of an address as the character it stands for.
fn decoded(part: &str) -> String {
    // The one decoder there is reads a query's value, where a `+` is a space.
    let part = part.replace('+', "%2B");
    let mut pairs = url::form_urlencoded::parse(part.as_bytes());
    pairs
        .next()
        .map(|(name, _)| name.into_owned())
        .unwrap_or_default()
}

/// Leaves of the query what is `kept` alone, and a query it all is as it is written.
fn keep_query(url: &mut Url, kept: impl Fn(&str) -> bool) {
    if url.query_pairs().all(|(name, _)| kept(&name)) {
        return;
    }
    let pairs = url.query_pairs().filter(|(name, _)| kept(name));
    let pairs: Vec<_> = pairs
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    if !pairs.is_empty() {
        url.query_pairs_mut().extend_pairs(pairs);
    }
}

impl ClientConfig {
    /// Takes what [`Self::endpoint`] says beside where the server is, and leaves that alone there.
    /// Credentials that are known already count before those of the address, which go all the same.
    pub fn read_address(&mut self) {
        let Ok(mut url) = Url::parse(self.endpoint.trim()) else {
            return;
        };
        let mut tokens = Vec::new();
        let mut keyword = None;
        for item in url.fragment().unwrap_or_default().split('&') {
            if item.starts_with("token=") {
                let mut pairs = url::form_urlencoded::parse(item.as_bytes());
                tokens.extend(pairs.next().map(|(_, token)| token.into_owned()));
            } else if keyword.is_none() && !item.is_empty() {
                keyword = Some(Keyword::read(item));
            }
        }
        let mut keyword = keyword.unwrap_or_default();
        let mut view = false;
        let mut kept: Vec<(String, String)> = Vec::new();
        for (name, value) in url.query_pairs() {
            match &*name {
                "token" => tokens.push(value.into_owned()),
                "view" => view |= matches!(&*value, "1" | "true"),
                "display" => keyword.display = keyword.display.or_else(|| display(&value)),
                _ => kept.push((name.into_owned(), value.into_owned())),
            }
        }

        let token = tokens.into_iter().find(|token| !token.is_empty());
        let (username, password) = (url.username(), url.password().unwrap_or_default());
        let known = self.auth != AuthConfig::None;
        if let Some(token) = token.filter(|_| !known) {
            self.auth = AuthConfig::Token { token };
        } else if !known && !username.is_empty() {
            self.auth = AuthConfig::Basic {
                username: decoded(username),
                password: decoded(password),
            };
        }
        if let Some(display) = keyword.display {
            self.display_id = display;
            self.display_position = keyword.position.or(self.display_position);
        }
        let by_token = matches!(self.auth, AuthConfig::Token { .. });
        if view || (keyword.watches && !by_token) {
            kept.retain(|(name, _)| name != "role" && name != "slot");
            kept.push(("role".to_owned(), "viewer".to_owned()));
            if let Some(slot) = keyword.slot.filter(|_| !view) {
                kept.push(("slot".to_owned(), slot.to_string()));
            }
        }

        let bare = url.username().is_empty() && url.password().is_none();
        let same = kept.iter().map(|(name, value)| (&name[..], &value[..]));
        let same = same.eq(url
            .query_pairs()
            .collect::<Vec<_>>()
            .iter()
            .map(|(n, v)| (&**n, &**v)));
        if bare && same && url.fragment().is_none() {
            return;
        }
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_fragment(None);
        url.set_query(None);
        if !kept.is_empty() {
            url.query_pairs_mut().extend_pairs(kept);
        }
        self.endpoint = url.into();
    }

    /// Whether the address asks to watch alone, or with a gamepad at the most.
    #[must_use]
    pub fn watches(&self) -> bool {
        Url::parse(self.endpoint.trim()).is_ok_and(|url| {
            let role = url.query_pairs().find(|(name, _)| name == "role");
            role.is_some_and(|(_, role)| role.eq_ignore_ascii_case("viewer"))
        })
    }

    /// What a connection for the session says of who it is, as a page's does: the client, the
    /// device, the display, and whether it asks to watch alone ([`Self::only_watches`]).
    #[must_use]
    pub fn introduction(&self) -> Vec<(&'static str, &str)> {
        let watch = self.only_watches.load(Ordering::Relaxed);
        [
            ("tab", self.client_id.as_str()),
            ("browser", self.device_id.as_str()),
            ("display", self.display_id.as_str()),
            ("watch", if watch { "1" } else { "" }),
        ]
        .into_iter()
        .filter(|(_, value)| !value.is_empty())
        .collect()
    }

    /// Whether the session's sound is this connection's to play: that of the primary display, whose
    /// other displays leave it to it, and that of every viewer.
    #[must_use]
    pub fn hears(&self) -> bool {
        self.display_id == crate::monitors::PRIMARY_DISPLAY_ID || self.watches()
    }

    /// Where the address leads, whichever role and slot it asks for there.
    #[must_use]
    pub fn place(&self) -> Option<Url> {
        let mut url = Url::parse(self.endpoint.trim()).ok()?;
        keep_query(&mut url, |name| name != "role" && name != "slot");
        Some(url)
    }

    /// The address to hand to somebody else, for `keyword` (`shared`, `player2`): the page of the
    /// session, without anything of this client's own.
    #[must_use]
    pub fn shared_address(&self, keyword: &str) -> Option<String> {
        let mut own = self.clone();
        own.read_address();
        let mut url = own.place()?;
        let page = match url.scheme() {
            "ws" => "http",
            "wss" => "https",
            _ => url.scheme(),
        };
        let page = page.to_owned();
        url.set_scheme(&page).ok()?;
        url.set_fragment(Some(keyword));
        Some(url.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(address: &str) -> ClientConfig {
        let mut config = ClientConfig::new(address);
        config.read_address();
        config
    }

    fn token(token: &str) -> AuthConfig {
        AuthConfig::Token {
            token: token.to_owned(),
        }
    }

    #[test]
    fn an_address_that_says_nothing_more_is_left_as_it_is_written() {
        for address in [
            "https://desk:3001",
            "http://10.0.0.5:8080/sub/",
            "https://desk/?role=viewer&slot=2",
            "wss://desk/api/websockets?a=1&b=c%20d",
            "desk:3001",
            "",
        ] {
            assert_eq!(read(address), ClientConfig::new(address), "{address}");
        }
    }

    #[test]
    fn credentials_leave_the_address() {
        let basic = AuthConfig::Basic {
            username: "a@b".to_owned(),
            password: "p+ w:/".to_owned(),
        };
        for (address, left, auth) in [
            ("https://desk/#token=t%2F1", "https://desk/", token("t/1")),
            (
                "https://desk/s/?token=q&x=1",
                "https://desk/s/?x=1",
                token("q"),
            ),
            ("https://desk/?token=q#token=f", "https://desk/", token("f")),
            (
                "https://desk/?token=#token=",
                "https://desk/",
                AuthConfig::None,
            ),
            ("https://a%40b:p+%20w%3A%2F@desk/", "https://desk/", basic),
            ("https://a:b@desk/?token=q", "https://desk/", token("q")),
        ] {
            let config = read(address);
            assert_eq!(
                (&config.endpoint[..], &config.auth),
                (left, &auth),
                "{address}"
            );
        }
        // What was given beside the address counts, and the address still loses its own.
        let mut config = ClientConfig::new("https://u:p@desk/?token=q#token=f");
        config.auth = token("given");
        config.read_address();
        assert_eq!(config.endpoint, "https://desk/");
        assert_eq!(config.auth, token("given"));
    }

    #[test]
    fn a_keyword_says_who_comes_and_for_which_display() {
        let right = Some(DisplayPosition::Right);
        for (address, left, display, position) in [
            (
                "https://desk/#shared",
                "https://desk/?role=viewer",
                "primary",
                None,
            ),
            (
                "https://desk/?view=1",
                "https://desk/?role=viewer",
                "primary",
                None,
            ),
            ("https://desk/?view=0", "https://desk/", "primary", None),
            (
                "https://desk/#player3",
                "https://desk/?role=viewer&slot=3",
                "primary",
                None,
            ),
            (
                "https://desk/?view=true#player3",
                "https://desk/?role=viewer",
                "primary",
                None,
            ),
            ("https://desk/#player5", "https://desk/", "primary", None),
            ("https://desk/#display2", "https://desk/", "display2", None),
            (
                "https://desk/#display22-right",
                "https://desk/",
                "display22",
                right,
            ),
            (
                "https://desk/#display10",
                "https://desk/",
                "display10",
                None,
            ),
            (
                "https://desk/?display=19",
                "https://desk/",
                "display19",
                None,
            ),
            ("https://desk/#display02", "https://desk/", "primary", None),
            ("https://desk/#display", "https://desk/", "primary", None),
            (
                "https://desk/#display3-shared",
                "https://desk/?role=viewer",
                "display3",
                None,
            ),
            ("https://desk/?display=2", "https://desk/", "display2", None),
            (
                "https://desk/?display=2#display3",
                "https://desk/",
                "display3",
                None,
            ),
            ("https://desk/#display1", "https://desk/", "primary", None),
            (
                "https://desk/#display../x",
                "https://desk/",
                "primary",
                None,
            ),
        ] {
            let config = read(address);
            let said = (
                &config.endpoint[..],
                &config.display_id[..],
                config.display_position,
            );
            assert_eq!(said, (left, display, position), "{address}");
            let mut again = config.clone();
            again.read_address();
            assert_eq!(again, config, "read twice: {address}");
        }
        let config = read("https://desk/#display2-left&token=t");
        assert_eq!(
            (&config.display_id[..], &config.auth),
            ("display2", &token("t"))
        );
        // The token says who comes.
        let config = read("https://desk/#token=t&player2");
        assert_eq!(
            (&config.endpoint[..], &config.auth),
            ("https://desk/", &token("t"))
        );
        assert!(!config.watches());
        assert!(read("https://desk/?view=1#token=t").watches());
    }

    #[test]
    fn a_viewer_hears_the_session_from_any_display() {
        assert!(read("https://desk/").hears());
        assert!(!read("https://desk/#display2").hears());
        assert!(read("https://desk/#display2-shared").hears());
    }

    #[test]
    fn a_client_says_who_it_is_and_nothing_it_does_not_know() {
        let mut config = read("https://desk/#display2");
        assert_eq!(config.introduction(), [("display", "display2")]);
        config.client_id = "me".to_owned();
        config.device_id = "mine".to_owned();
        config.only_watches.store(true, Ordering::Relaxed);
        let all = [
            ("tab", "me"),
            ("browser", "mine"),
            ("display", "display2"),
            ("watch", "1"),
        ];
        assert_eq!(config.introduction(), all);
    }

    #[test]
    fn a_shared_link_carries_nothing_of_its_sharers() {
        for (address, link) in [
            (
                "https://u:p@desk/s/?token=t&x=1",
                "https://desk/s/?x=1#shared",
            ),
            (
                "wss://desk/?role=viewer&slot=2#token=t",
                "https://desk/#shared",
            ),
            ("http://desk:8080", "http://desk:8080/#shared"),
        ] {
            let shared = ClientConfig::new(address).shared_address("shared");
            assert_eq!(shared.as_deref(), Some(link));
        }
        assert_eq!(ClientConfig::new("desk").shared_address("shared"), None);
    }
}
