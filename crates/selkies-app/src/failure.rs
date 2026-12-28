/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Why no session was opened, in a sentence that says what to do about it.
//!
//! The library's errors name the protocol's fault, which is for the log. The interface shows one of
//! the strings `failure.*`, with the address that was tried.

use selkies_client_core::types::{AuthConfig, ClientCoreError, Unreached};
use selkies_ui::i18n::Translator;
use url::Url;

/// A session that was not opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unopened {
    /// The key of the sentence.
    pub says: &'static str,
    /// The address tried, without what is secret in it.
    pub address: String,
    /// What the library says, for the log and for a failure that has no sentence of its own.
    pub reason: String,
    /// Whether a user name and a password may help.
    pub wants_login: bool,
}

impl Unopened {
    /// The key of what is said of a server that speaks no TLS where it was asked to.
    pub const NO_TLS: &str = "failure.noTls";

    /// What `err` is to a user who opened `endpoint` with `auth`.
    #[must_use]
    pub fn new(err: &ClientCoreError, endpoint: &str, auth: &AuthConfig) -> Self {
        let says = match err {
            ClientCoreError::Auth(_) if gave_no_login(auth) => "failure.needsLogin",
            ClientCoreError::Auth(_) => "failure.wrongLogin",
            ClientCoreError::Unreached { why, .. } => match why {
                Unreached::NameNotFound => "failure.name",
                Unreached::Refused => "failure.refused",
                Unreached::NoAnswer => "failure.noAnswer",
                Unreached::SpeaksNoTls => Self::NO_TLS,
                Unreached::SpeaksNoHttp => "failure.noHttp",
                Unreached::NotSelkies => "failure.notSelkies",
            },
            _ => "failure.other",
        };
        Self {
            says,
            address: shown(endpoint),
            reason: err.to_string(),
            wants_login: matches!(err, ClientCoreError::Auth(_)),
        }
    }

    /// The sentence in the user's language.
    #[must_use]
    pub fn words(&self, translator: Translator) -> String {
        let address = in_short(&self.address);
        let vars = [
            ("address", address.as_str()),
            ("reason", self.reason.as_str()),
        ];
        translator.t_fmt(self.says, &vars)
    }
}

/// An address that leaves room for the reason after it in a notice: a long one loses its middle, as its
/// start and its end tell it from another.
fn in_short(address: &str) -> String {
    let letters: Vec<char> = address.chars().collect();
    if letters.len() <= 64 {
        return address.to_owned();
    }
    let (start, end) = (&letters[..31], &letters[letters.len() - 32..]);
    start.iter().chain(['\u{2026}'].iter()).chain(end).collect()
}

/// Whether the user gave no password, a user name alone included, as `--username` does.
fn gave_no_login(auth: &AuthConfig) -> bool {
    match auth {
        AuthConfig::None => true,
        AuthConfig::Basic { password, .. } => password.is_empty(),
        AuthConfig::Token { .. } | AuthConfig::Cookie { .. } => false,
    }
}

/// An address without a user name, a password, and a query, any of which may be secret.
#[must_use]
pub fn shown(endpoint: &str) -> String {
    let Ok(mut url) = Url::parse(endpoint) else {
        return endpoint
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_owned();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.as_str().trim_end_matches('/').to_owned()
}

#[cfg(test)]
mod tests {
    use selkies_ui::i18n::Locale;

    use super::*;

    const PLACE: &str = "https://ann:pw@host.example:3001/?token=abc";

    #[test]
    fn every_failure_has_a_sentence_in_every_language() {
        let unreached = |why| ClientCoreError::Unreached {
            why,
            detail: "os error 111".to_owned(),
        };
        let login = AuthConfig::Basic {
            username: "ann".to_owned(),
            password: "pw".to_owned(),
        };
        let mut said = Vec::new();
        for (err, auth) in [
            (unreached(Unreached::NameNotFound), &AuthConfig::None),
            (unreached(Unreached::Refused), &AuthConfig::None),
            (unreached(Unreached::NoAnswer), &AuthConfig::None),
            (unreached(Unreached::SpeaksNoTls), &AuthConfig::None),
            (unreached(Unreached::SpeaksNoHttp), &AuthConfig::None),
            (unreached(Unreached::NotSelkies), &AuthConfig::None),
            (ClientCoreError::Auth("401".to_owned()), &AuthConfig::None),
            (ClientCoreError::Auth("401".to_owned()), &login),
            (ClientCoreError::Protocol("odd".to_owned()), &login),
        ] {
            let failure = Unopened::new(&err, PLACE, auth);
            assert_eq!(failure.address, "https://host.example:3001");
            for locale in Locale::ALL {
                let translator = Translator::new(locale);
                assert_ne!(translator.t(failure.says), failure.says, "{locale:?}");
                let words = failure.words(translator);
                assert!(words.contains(&failure.address), "{locale:?}: {words}");
                assert!(!words.contains('{'), "{locale:?}: {words}");
            }
            said.push(failure.says);
        }
        let all = said.len();
        said.sort_unstable();
        said.dedup();
        assert_eq!(said.len(), all, "each says something else");
    }

    #[test]
    fn a_login_is_asked_for_where_one_was_refused() {
        let auth = |err| Unopened::new(&err, PLACE, &AuthConfig::None).wants_login;
        assert!(auth(ClientCoreError::Auth(String::new())));
        assert!(!auth(ClientCoreError::Transport(String::new())));
        let name_alone = AuthConfig::Basic {
            username: "ann".to_owned(),
            password: String::new(),
        };
        let refused = ClientCoreError::Auth("401".to_owned());
        let says = Unopened::new(&refused, PLACE, &name_alone).says;
        assert_eq!(says, "failure.needsLogin");
    }

    #[test]
    fn a_long_address_leaves_the_reason_its_room() {
        let address = format!("https://{}example.org:3001", "department.".repeat(12));
        let failure = Unopened {
            says: "failure.name",
            address: address.clone(),
            reason: String::new(),
            wants_login: false,
        };
        for locale in Locale::ALL {
            let words = failure.words(Translator::new(locale));
            assert!(!words.contains(&address) && words.contains("example.org:3001"));
            assert!(words.chars().count() <= 170, "{locale:?}: {words}");
        }
        assert_eq!(
            in_short("https://desk.example.org"),
            "https://desk.example.org"
        );
    }
}
