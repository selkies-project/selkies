/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! Encrypted local configuration, credential vault, and persistent TOFU TLS pin store.
//!
//! Non-secret UI preferences (active shell, theme, grab shortcut, activator coordinates, saved
//! host metadata, and SealSkin server descriptors) live in `prefs.json` under the application
//! data directory. Sensitive credentials (Selkies passwords/tokens and SealSkin Application Keys
//! or Key-File metadata) are encrypted at rest in `vault.enc` using `aws-lc-rs` `AES-256-GCM`
//! with a 32-byte key stored in `vault.key` (`0600` permissions on Unix). Trust-On-First-Use
//! SHA-256 leaf certificate fingerprints are persisted in `tls_pins.json` through
//! [`FilePinStore`], which implements [`selkies_client_core::TlsPinStore`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::aead::{AES_256_GCM, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use aws_lc_rs::{hmac, rand as lc_rand};
use parking_lot::{Mutex, RwLock};
use selkies_client_core::input::{GrabKey, GrabPreset, GrabShortcut};
use selkies_client_core::{AuthConfig, ClientConfig, TlsPinStore, TransportChoice};
use selkies_ui::contract::UiShellId;
use selkies_ui::state::{ActivatorEdge, SavedHost, SealSkinAuthKind};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::kept::{Held, is_shared};
use crate::place::WindowPlace;
use crate::standing::{Server, address_of};
use crate::together::merged;

/// Default keyboard grab/ungrab and fullscreen-release shortcut label.
pub const DEFAULT_GRAB_SHORTCUT: &str = "Ctrl+Alt+G";

/// Magic prefix and version byte prepended to `vault.enc` payloads (`"SLKV\x01"`).
const VAULT_HEADER: &[u8; 5] = b"SLKV\x01";

/// Associated authenticated data bound to every `AES-256-GCM` vault record.
const VAULT_AAD: &[u8] = b"selkies-client-vault-v1";

/// AES-256 key length in bytes.
const VAULT_KEY_LEN: usize = 32;

/// Filename storing the 32-byte local AES-256 key.
const KEY_FILE_NAME: &str = crate::kept::KEY;

/// Filename storing the encrypted credential blob.
const SECRETS_FILE_NAME: &str = "vault.enc";

/// Filename storing non-secret preferences and bookmarks.
const PREFS_FILE_NAME: &str = "prefs.json";

/// The file that is locked while another is read and written.
const LOCK_FILE_NAME: &str = "vault.lock";

/// Filename storing persisted TOFU SHA-256 TLS pins.
const PINS_FILE_NAME: &str = "tls_pins.json";

/// Errors returned by [`ClientVault`] and [`FilePinStore`] persistence operations.
#[derive(Debug, Error)]
pub enum VaultError {
    /// Underlying filesystem error.
    #[error("vault I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON serialization or deserialization failed.
    #[error("vault serialization error: {0}")]
    Json(#[from] serde_json::Error),
    /// Cryptographic key generation, sealing, or opening failed.
    #[error("vault crypto error: {0}")]
    Crypto(String),
}

/// Convenience result alias for vault operations.
pub type VaultResult<T> = std::result::Result<T, VaultError>;

/// Persisted activator handle anchor stored in [`ClientPreferences`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivatorPosition {
    /// Normalized horizontal anchor inside the safe viewport (`0.0..=1.0`).
    pub x_frac: f32,
    /// Normalized vertical anchor inside the safe viewport (`0.0..=1.0`).
    pub y_frac: f32,
    /// Snapped viewport edge (`"top"`, `"bottom"`, `"left"`, `"right"`, or `"free"`).
    pub edge: String,
}

impl ActivatorPosition {
    /// Converts the persisted edge string into an [`ActivatorEdge`].
    #[must_use]
    pub fn parsed_edge(&self) -> ActivatorEdge {
        ActivatorEdge::parse(&self.edge)
    }
}

/// Non-secret SealSkin server profile metadata stored in [`ClientPreferences`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealSkinProfileRecord {
    /// Stable local profile identifier.
    pub id: String,
    /// Human-readable server display name.
    pub name: String,
    /// Base URL of the SealSkin server.
    pub url: String,
    /// Authentication mode used for this profile.
    #[serde(default)]
    pub auth_kind: SealSkinAuthKind,
    /// Optional SHA-256 TLS leaf certificate pin (`"sha256:..."`).
    #[serde(default)]
    pub tls_fingerprint: Option<String>,
}

/// Non-secret UI preferences, bookmarks, and profile metadata stored in `prefs.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClientPreferences {
    /// Selected pure-Rust UI shell.
    #[serde(default)]
    pub active_shell: UiShellId,
    /// Whether dark theme is active.
    #[serde(default = "default_true")]
    pub theme_dark: bool,
    /// User-configurable grab/ungrab + fullscreen-release shortcut specification.
    #[serde(default = "default_grab_shortcut")]
    pub grab_shortcut: String,
    /// The chords the user added to the key palette.
    #[serde(default)]
    pub own_chords: Vec<String>,
    /// User-dragged activator position, if customized.
    #[serde(default)]
    pub activator_pos: Option<ActivatorPosition>,
    /// Whether the user was told where the controls are.
    #[serde(default)]
    pub handle_told: bool,
    /// Transport the user wants sessions carried by.
    #[serde(default)]
    pub transport_choice: TransportChoice,
    /// The name the user goes by in rooms.
    #[serde(default)]
    pub room_name: String,
    /// Saved direct Selkies host bookmarks.
    #[serde(default)]
    pub saved_hosts: Vec<SavedHost>,
    /// Saved SealSkin server profile descriptors.
    #[serde(default)]
    pub sealskin_profiles: Vec<SealSkinProfileRecord>,
    /// Where the window was left.
    #[serde(default)]
    pub window: Option<WindowPlace>,
    /// The settings the user picked, by key, for the next session as well.
    #[serde(default)]
    pub picks: serde_json::Map<String, serde_json::Value>,
    /// Where launches keep their files, by the address of the SealSkin server, where the user picked
    /// something else than the application's own home.
    #[serde(default)]
    pub sealskin_homes: BTreeMap<String, String>,
    /// The servers whose printed documents the user lets in and open by themselves.
    #[serde(default)]
    pub takes_prints_of: BTreeSet<Server>,
    /// The servers whose sessions the user plays the MIDI devices of this machine in.
    #[serde(default)]
    pub plays_midi_to: BTreeSet<Server>,
    /// The names of the devices the user keeps from all of them.
    #[serde(default)]
    pub midi_left_out: BTreeSet<String>,
    /// Whether the user wants to be told of a newer release.
    #[serde(default)]
    pub tells_newer: bool,
    /// When the newest release was asked for last, in seconds since 1970, and which it was.
    #[serde(default)]
    pub newest: Option<(u64, Option<String>)>,
}

const fn default_true() -> bool {
    true
}

fn default_grab_shortcut() -> String {
    DEFAULT_GRAB_SHORTCUT.to_owned()
}

impl Default for ClientPreferences {
    fn default() -> Self {
        Self {
            active_shell: UiShellId::default(),
            theme_dark: true,
            grab_shortcut: default_grab_shortcut(),
            own_chords: Vec::new(),
            activator_pos: None,
            handle_told: false,
            transport_choice: TransportChoice::Automatic,
            room_name: String::new(),
            saved_hosts: Vec::new(),
            sealskin_profiles: Vec::new(),
            window: None,
            picks: serde_json::Map::new(),
            sealskin_homes: BTreeMap::new(),
            takes_prints_of: BTreeSet::new(),
            plays_midi_to: BTreeSet::new(),
            midi_left_out: BTreeSet::new(),
            tells_newer: false,
            newest: None,
        }
    }
}

/// Encrypted credentials for a single SealSkin profile stored inside `vault.enc`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealSkinSecret {
    /// Application Key token (`ApplicationKey` mode).
    #[serde(default)]
    pub app_key: Option<String>,
    /// Optional local path to a SealSkin Key-File E2EE v2 bundle.
    #[serde(default)]
    pub key_file_path: Option<String>,
    /// Optional inline Key-File E2EE v2 JSON/PEM contents when imported into the vault.
    #[serde(default)]
    pub key_file_payload: Option<String>,
}

/// Secret credential map encrypted at rest in `vault.enc`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultSecrets {
    /// Credentials for direct Selkies hosts keyed by [`SavedHost::id`].
    #[serde(default)]
    pub host_auth: BTreeMap<String, AuthConfig>,
    /// Credentials for SealSkin profiles keyed by [`SealSkinProfileRecord::id`].
    #[serde(default)]
    pub sealskin_secrets: BTreeMap<String, SealSkinSecret>,
}

/// A folder for what one run hands to other programs, as copied files and printed documents: for this
/// user alone, under a name nobody can foretell, and gone with the last who holds it. One that a killed
/// client left goes as the next is made: its lock is free, or it has none and is a day old.
#[derive(Debug)]
struct Passing {
    path: PathBuf,
    lock: Option<fs::File>,
}

/// What the names of those folders begin with.
const PASSING: &str = "selkies-client-";
/// The file in one that its client has locked.
const PASSING_LOCK: &str = "running.lock";
/// How old one without a lock is before it is nobody's.
const PASSING_LEFT: Duration = Duration::from_secs(24 * 60 * 60);

impl Passing {
    fn new() -> VaultResult<Self> {
        Self::within(&std::env::temp_dir())
    }

    fn within(temporary: &Path) -> VaultResult<Self> {
        let path = temporary.join(format!("{PASSING}{}", ClientVault::free_id()?));
        #[cfg_attr(
            not(unix),
            expect(unused_mut, reason = "a user's own folder is private there")
        )]
        let mut folder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        folder.create(&path)?;
        let lock = fs::File::create_new(path.join(PASSING_LOCK)).ok();
        let lock = lock.filter(|lock| lock.try_lock().is_ok());
        let made = Self { path, lock };
        made.sweep_others(temporary);
        Ok(made)
    }

    /// Removes the folders beside this one that no running client holds.
    fn sweep_others(&self, temporary: &Path) {
        let Ok(own) = fs::symlink_metadata(&self.path) else {
            return;
        };
        for entry in fs::read_dir(temporary).into_iter().flatten().flatten() {
            let (name, path) = (entry.file_name(), entry.path());
            let id = name.to_str().and_then(|name| name.strip_prefix(PASSING));
            if path == self.path
                || !id.is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                continue;
            }
            // A link is no folder of a client's, and another user's is not looked into.
            let Ok(kind) = path.symlink_metadata() else {
                continue;
            };
            if !kind.is_dir() || !is_of_one_user(&own, &kind) {
                continue;
            }
            let is_left = match fs::File::open(path.join(PASSING_LOCK)) {
                Ok(lock) => lock.try_lock().is_ok(),
                Err(why) => {
                    let age = kind.modified().ok().and_then(|at| at.elapsed().ok());
                    why.kind() == std::io::ErrorKind::NotFound
                        && age.is_some_and(|age| age > PASSING_LEFT)
                }
            };
            if is_left {
                let _ = fs::remove_dir_all(path);
            }
        }
    }
}

#[cfg(unix)]
fn is_of_one_user(one: &fs::Metadata, other: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    one.uid() == other.uid()
}

/// Windows gives each user a temporary folder of their own.
#[cfg(not(unix))]
fn is_of_one_user(_: &fs::Metadata, _: &fs::Metadata) -> bool {
    true
}

impl Drop for Passing {
    fn drop(&mut self) {
        self.lock = None;
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Parses a human-readable grab shortcut specification (such as `"Ctrl+Alt+G"`, `"Right Ctrl"`,
/// `"Ctrl+Shift+Alt"`, `"Scroll Lock"`, or `"Ctrl+Shift+F10"`) into a [`GrabShortcut`].
///
/// Unrecognized or empty specifications fall back to [`GrabShortcut::default`] (`Ctrl+Alt+G`).
#[must_use]
pub fn parse_grab_shortcut(spec: &str) -> GrabShortcut {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return GrabShortcut::default();
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "ctrl+alt+g" | "ctrl_alt_g" => return GrabShortcut::from_preset(GrabPreset::CtrlAltG),
        "right ctrl" | "right_ctrl" | "rightctrl" | "rctrl" => {
            return GrabShortcut::from_preset(GrabPreset::RightCtrl);
        }
        "ctrl+shift+alt" | "ctrl+alt+shift" | "ctrl_shift_alt" => {
            return GrabShortcut::from_preset(GrabPreset::CtrlShiftAlt);
        }
        "scroll lock" | "scroll_lock" | "scrolllock" => {
            return GrabShortcut::from_preset(GrabPreset::ScrollLock);
        }
        _ => {}
    }

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut meta = false;
    let mut key: Option<GrabKey> = None;

    for raw_part in trimmed.split('+') {
        let token = raw_part.trim();
        if token.is_empty() {
            continue;
        }
        match token.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => ctrl = true,
            "alt" | "option" | "opt" => alt = true,
            "shift" => shift = true,
            "meta" | "super" | "cmd" | "command" | "win" => meta = true,
            "right ctrl" | "rightctrl" | "rctrl" => key = Some(GrabKey::RightCtrl),
            "left ctrl" | "leftctrl" | "lctrl" => key = Some(GrabKey::LeftCtrl),
            "right alt" | "rightalt" | "altgr" => key = Some(GrabKey::RightAlt),
            "left alt" | "leftalt" => key = Some(GrabKey::LeftAlt),
            "scroll lock" | "scrolllock" => key = Some(GrabKey::ScrollLock),
            "pause" | "break" => key = Some(GrabKey::Pause),
            "esc" | "escape" => key = Some(GrabKey::Escape),
            other => {
                if let Some(num_str) = other.strip_prefix('f')
                    && let Ok(n) = num_str.parse::<u8>()
                    && (1..=12).contains(&n)
                {
                    key = Some(GrabKey::Function(n));
                } else {
                    let mut chars = other.chars();
                    if let (Some(ch), None) = (chars.next(), chars.next()) {
                        key = Some(GrabKey::Char(ch).normalized());
                    }
                }
            }
        }
    }

    match key {
        Some(trigger) => GrabShortcut::Custom {
            key: trigger,
            ctrl,
            alt,
            shift,
            meta,
        },
        None => GrabShortcut::default(),
    }
}

/// Encrypted local configuration and credential vault rooted at one data directory.
#[derive(Clone, Debug)]
pub struct ClientVault {
    data_dir: PathBuf,
    key: [u8; VAULT_KEY_LEN],
    /// Non-secret UI preferences and host/profile metadata.
    pub prefs: ClientPreferences,
    /// Decrypted secret credentials synchronized to `vault.enc`.
    pub secrets: VaultSecrets,
    /// What both were as this program last read or wrote them.
    known: Arc<Mutex<[Value; 2]>>,
    /// Where nothing is kept, the folder of this run.
    passing: Option<Arc<Passing>>,
    /// This client's hold on the folder.
    held: Option<Arc<Held>>,
}

impl ClientVault {
    /// Opens an existing vault under `data_dir` or initializes a fresh vault and key file.
    ///
    /// Creates `data_dir` if absent, generates a random 32-byte `vault.key` (with `0600`
    /// permissions on Unix) if missing, loads `prefs.json` if present, and decrypts `vault.enc`
    /// if present.
    pub fn open(data_dir: impl Into<PathBuf>) -> VaultResult<Self> {
        let data_dir = data_dir.into();
        fs::create_dir_all(&data_dir)?;
        set_dir_permissions_private(&data_dir);
        let held = Held::on(&data_dir).map(Arc::new);

        let key_path = data_dir.join(KEY_FILE_NAME);
        let key = load_or_create_key(&key_path).or_else(|why| {
            set_aside(&key_path, why)?;
            load_or_create_key(&key_path)
        })?;

        let prefs = read_or_begin(&data_dir.join(PREFS_FILE_NAME), |raw| {
            Ok(serde_json::from_slice(raw)?)
        })?;
        let secrets = read_or_begin(&data_dir.join(SECRETS_FILE_NAME), |raw| {
            Ok(serde_json::from_slice(&decrypt_blob(&key, raw)?)?)
        })?;

        let known = [
            serde_json::to_value(&prefs)?,
            serde_json::to_value(&secrets)?,
        ];
        Ok(Self {
            data_dir,
            key,
            prefs,
            secrets,
            known: Arc::new(Mutex::new(known)),
            passing: None,
            held,
        })
    }

    /// A vault of this run alone, for a device without a place for settings: it writes none of what it
    /// holds, and [`Self::data_dir`] is gone with it.
    pub fn of_this_run() -> VaultResult<Self> {
        let passing = Passing::new()?;
        Ok(Self {
            data_dir: passing.path.clone(),
            key: [0; VAULT_KEY_LEN],
            prefs: ClientPreferences::default(),
            secrets: VaultSecrets::default(),
            known: Arc::default(),
            passing: Some(Arc::new(passing)),
            held: None,
        })
    }

    /// Whether what the vault holds is there in the next run too.
    #[must_use]
    pub const fn keeps(&self) -> bool {
        self.passing.is_none()
    }

    /// Whether another running client keeps its things in the same folder.
    pub fn is_shared(&mut self) -> bool {
        self.keeps() && is_shared(&self.data_dir, &mut self.held)
    }

    /// Returns the vault's root data directory.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// An id of this device for the server `config` names, the same in every run and another for
    /// every server, so that no two can tell that a device is the same; empty where the vault keeps
    /// nothing.
    #[must_use]
    pub fn device_id(&self, config: &ClientConfig) -> String {
        let Some(place) = config.place().filter(|_| self.keeps()) else {
            return String::new();
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.key);
        let said = format!("device {}", place.origin().ascii_serialization());
        let tag = hmac::sign(&key, said.as_bytes());
        let id = tag.as_ref().iter().take(16);
        id.map(|byte| format!("{byte:02x}")).collect()
    }

    /// Parses the currently persisted [`ClientPreferences::grab_shortcut`] into a [`GrabShortcut`].
    #[must_use]
    pub fn grab_shortcut(&self) -> GrabShortcut {
        parse_grab_shortcut(&self.prefs.grab_shortcut)
    }

    /// Whether the user lets in what `server` prints without being asked.
    #[must_use]
    pub fn takes_prints_of(&self, server: &Server) -> bool {
        self.prefs.takes_prints_of.contains(server)
    }

    /// Keeps that the user lets in what `server` prints without being asked, and forgets what was said
    /// of another that was at its address.
    pub fn take_prints_of(&mut self, server: Server) -> VaultResult<()> {
        let prints = &mut self.prefs.takes_prints_of;
        prints.retain(|known| known.address != server.address);
        prints.insert(server);
        self.save_prefs()
    }

    /// Keeps whether the user plays the MIDI devices in the sessions of `server`, and forgets another
    /// that was at its address.
    pub fn play_midi_to(&mut self, server: Server, on: bool) -> VaultResult<()> {
        let known = &mut self.prefs.plays_midi_to;
        known.retain(|known| known.address != server.address);
        if on {
            known.insert(server);
        }
        self.save_prefs()
    }

    /// Has the user asked again about what any server at `address` prints, as [`Server::address`]
    /// says it.
    pub fn ask_about_prints_of(&mut self, address: &str) -> VaultResult<()> {
        let prints = &mut self.prefs.takes_prints_of;
        let known = prints.len();
        prints.retain(|known| known.address != address);
        if prints.len() == known {
            return Ok(());
        }
        self.save_prefs()
    }

    /// Persists non-secret preferences to `prefs.json` atomically.
    pub fn save_prefs(&self) -> VaultResult<()> {
        if !self.keeps() {
            return Ok(());
        }
        let read = |raw: &[u8]| Ok(serde_json::from_slice(raw)?);
        let write = |all: &Value| {
            let bytes = serde_json::to_vec_pretty(all)?;
            atomic_write(&self.data_dir.join(PREFS_FILE_NAME), &bytes, false)
        };
        let known = &mut self.known.lock()[0];
        save(
            &self.data_dir,
            PREFS_FILE_NAME,
            &self.prefs,
            known,
            read,
            write,
        )
    }

    /// Encrypts [`Self::secrets`] with `AES-256-GCM` and writes `vault.enc` atomically (`0600` on
    /// Unix).
    pub fn save_secrets(&self) -> VaultResult<()> {
        if !self.keeps() {
            return Ok(());
        }
        let read = |raw: &[u8]| Ok(serde_json::from_slice(&decrypt_blob(&self.key, raw)?)?);
        let write = |all: &Value| {
            let ciphertext = encrypt_blob(&self.key, &serde_json::to_vec(all)?)?;
            atomic_write(&self.data_dir.join(SECRETS_FILE_NAME), &ciphertext, true)
        };
        let known = &mut self.known.lock()[1];
        save(
            &self.data_dir,
            SECRETS_FILE_NAME,
            &self.secrets,
            known,
            read,
            write,
        )
    }

    /// Persists both `prefs.json` and `vault.enc`.
    pub fn save_all(&self) -> VaultResult<()> {
        self.save_prefs()?;
        self.save_secrets()?;
        Ok(())
    }

    /// Upserts a direct Selkies host bookmark and optional encrypted [`AuthConfig`]. A host that is
    /// moved to another server without one loses what signed in to the server before.
    pub fn upsert_host(&mut self, host: SavedHost, auth: Option<AuthConfig>) -> VaultResult<()> {
        let id = host.id.clone();
        if let Some(existing) = self.prefs.saved_hosts.iter_mut().find(|h| h.id == id) {
            if !same_server(&existing.url, &host.url) {
                self.secrets.host_auth.remove(&id);
            }
            *existing = host;
        } else {
            // Whatever the vault has under its id was another host's
            self.secrets.host_auth.remove(&id);
            self.prefs.saved_hosts.push(host);
        }
        if let Some(creds) = auth {
            if creds == AuthConfig::None {
                self.secrets.host_auth.remove(&id);
            } else {
                self.secrets.host_auth.insert(id, creds);
            }
        }
        self.save_all()
    }

    /// An id for a new host or workspace. Another running client makes some too, and a login kept
    /// under one of both would be sent to the other's server, so it is not counted.
    pub fn free_id() -> VaultResult<String> {
        let mut id = [0; 16];
        lc_rand::fill(&mut id)
            .map_err(|_| VaultError::Crypto("no random numbers for an id".to_owned()))?;
        Ok(format!("{:032x}", u128::from_be_bytes(id)))
    }

    /// Forgets a host, what signs in to it, and what the user let it do unasked.
    pub fn remove_host(&mut self, host_id: &str) -> VaultResult<()> {
        let hosts = &mut self.prefs.saved_hosts;
        let gone = hosts.extract_if(.., |host| host.id == host_id);
        for address in gone.filter_map(|host| address_of(&host.url)) {
            let prints = &mut self.prefs.takes_prints_of;
            prints.retain(|known| known.address != address);
            let midi = &mut self.prefs.plays_midi_to;
            midi.retain(|known| known.address != address);
        }
        self.secrets.host_auth.remove(host_id);
        // The login first: what fails in between leaves a host without one, and none without a host
        self.save_secrets()?;
        self.save_prefs()
    }

    /// Returns the stored [`AuthConfig`] for `host_id`, defaulting to [`AuthConfig::None`].
    #[must_use]
    pub fn host_auth(&self, host_id: &str) -> AuthConfig {
        self.secrets
            .host_auth
            .get(host_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Upserts a SealSkin server profile and optional encrypted [`SealSkinSecret`]. The one that was
    /// used last is the last.
    pub fn upsert_sealskin_profile(
        &mut self,
        profile: SealSkinProfileRecord,
        secret: Option<SealSkinSecret>,
    ) -> VaultResult<()> {
        let id = profile.id.clone();
        let profiles = &mut self.prefs.sealskin_profiles;
        let before = profiles.iter().position(|p| p.id == id);
        let before = before.map(|at| profiles.remove(at));
        if !before.is_some_and(|before| same_server(&before.url, &profile.url)) {
            self.secrets.sealskin_secrets.remove(&id);
        }
        profiles.push(profile);
        if let Some(sec) = secret {
            self.secrets.sealskin_secrets.insert(id, sec);
        }
        self.save_all()
    }

    /// Returns the stored [`SealSkinSecret`] for `profile_id`, if any.
    #[must_use]
    pub fn sealskin_secret(&self, profile_id: &str) -> Option<&SealSkinSecret> {
        self.secrets.sealskin_secrets.get(profile_id)
    }

    /// Opens the companion [`FilePinStore`] inside this vault's data directory.
    pub fn open_pin_store(&self) -> VaultResult<FilePinStore> {
        if !self.keeps() {
            return Ok(FilePinStore::default());
        }
        FilePinStore::open(self.data_dir.join(PINS_FILE_NAME))
    }
}

/// Disk-backed [`TlsPinStore`] persisting Trust-On-First-Use SHA-256 leaf certificate fingerprints
/// to a JSON map (`host:port -> sha256:...`).
#[derive(Debug, Default)]
pub struct FilePinStore {
    /// `None` for one that forgets them with this run.
    path: Option<PathBuf>,
    pins: RwLock<BTreeMap<String, String>>,
    /// What they were as this program last read or wrote them.
    known: Mutex<Value>,
}

impl FilePinStore {
    /// Opens or creates a [`FilePinStore`] at `path`, loading any previously persisted pins.
    pub fn open(path: impl Into<PathBuf>) -> VaultResult<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let pins = read_or_begin(&path, |raw| {
            if raw.trim_ascii().is_empty() {
                return Ok(BTreeMap::new());
            }
            Ok(serde_json::from_slice(raw)?)
        })?;
        Ok(Self {
            path: Some(path),
            known: Mutex::new(serde_json::to_value(&pins)?),
            pins: RwLock::new(pins),
        })
    }

    /// Returns a cloned snapshot of all currently persisted `host:port -> sha256:...` pins.
    #[must_use]
    pub fn snapshot(&self) -> BTreeMap<String, String> {
        self.pins.read().clone()
    }

    /// Removes the pinned fingerprint for `host_key` and flushes the updated map to disk.
    pub fn remove_pin(&self, host_key: &str) -> VaultResult<bool> {
        let removed = self.pins.write().remove(host_key).is_some();
        if removed {
            self.flush()?;
        }
        Ok(removed)
    }

    fn flush(&self) -> VaultResult<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let read = |raw: &[u8]| Ok(serde_json::from_slice(raw)?);
        let write = |all: &Value| atomic_write(path, &serde_json::to_vec_pretty(all)?, false);
        let folder = path.parent().unwrap_or(Path::new("."));
        let name = path.file_name().unwrap_or_default();
        let pins = self.pins.read().clone();
        save(folder, name, &pins, &mut self.known.lock(), read, write)
    }
}

/// Whether two addresses are of one server: its scheme, name, and port.
pub fn same_server(one: &str, other: &str) -> bool {
    let origin = |address: &str| url::Url::parse(address).ok().map(|url| url.origin());
    one == other || origin(one).zip(origin(other)).is_some_and(|(a, b)| a == b)
}

impl TlsPinStore for FilePinStore {
    fn get_pin(&self, host_key: &str) -> Option<String> {
        self.pins.read().get(host_key).cloned()
    }

    fn set_pin(&self, host_key: &str, fingerprint: String) {
        self.pins.write().insert(host_key.to_owned(), fingerprint);
        if let Err(err) = self.flush() {
            log::warn!(
                target: "vault",
                "failed to persist TLS pin for {host_key}: {err}"
            );
        }
    }
}

/// Loads an existing 32-byte key from `path` or generates and persists a new random key.
/// Writes `ours` to a file of `folder`, with what another running client made of it since it was
/// `known`.
fn save<T: Serialize + DeserializeOwned>(
    folder: &Path,
    name: impl AsRef<Path>,
    ours: &T,
    known: &mut Value,
    read: impl FnOnce(&[u8]) -> VaultResult<T>,
    write: impl FnOnce(&Value) -> VaultResult<()>,
) -> VaultResult<()> {
    // Held until this returns. Where the file system knows no locks it is as good as alone.
    let lock = fs::File::create(folder.join(LOCK_FILE_NAME)).ok();
    if let Some(lock) = &lock {
        let _ = lock.lock();
    }
    let ours = serde_json::to_value(ours)?;
    let theirs = fs::read(folder.join(name)).ok();
    let theirs = theirs.and_then(|raw| serde_json::to_value(read(&raw).ok()?).ok());
    match theirs {
        Some(theirs) => write(&merged(known, &ours, &theirs))?,
        None => write(&ours)?,
    }
    *known = ours;
    Ok(())
}

/// What a file of the vault holds, or nothing where there is none. One that cannot be made sense of,
/// as after a crash or from a later version, is put aside, so that the program starts all the same.
fn read_or_begin<T: Default>(
    path: &Path,
    read: impl FnOnce(&[u8]) -> VaultResult<T>,
) -> VaultResult<T> {
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(why) if why.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(why) => return Err(why.into()),
    };
    read(&raw).or_else(|why| {
        set_aside(path, why)?;
        Ok(T::default())
    })
}

/// Renames a file that was not understood, which its user may still save something of; one that was
/// not even read is left alone.
fn set_aside(path: &Path, why: VaultError) -> VaultResult<()> {
    if matches!(why, VaultError::Io(_)) {
        return Err(why);
    }
    let mut aside = path.as_os_str().to_owned();
    aside.push(".damaged");
    fs::rename(path, &aside)?;
    log::warn!(
        target: "vault",
        "{} is not understood and now has \".damaged\" at its end: {why}",
        path.display()
    );
    Ok(())
}

fn load_or_create_key(path: &Path) -> VaultResult<[u8; VAULT_KEY_LEN]> {
    if path.exists() {
        let bytes = fs::read(path)?;
        if bytes.len() != VAULT_KEY_LEN {
            return Err(VaultError::Crypto(format!(
                "invalid vault key length in {}: expected {VAULT_KEY_LEN} bytes, got {}",
                path.display(),
                bytes.len()
            )));
        }
        let mut key = [0u8; VAULT_KEY_LEN];
        key.copy_from_slice(&bytes);
        set_file_permissions_private(path);
        return Ok(key);
    }

    let mut key = [0u8; VAULT_KEY_LEN];
    lc_rand::fill(&mut key).map_err(|_| {
        VaultError::Crypto("OS CSPRNG failed while generating vault key".to_owned())
    })?;
    atomic_write(path, &key, true)?;
    Ok(key)
}

/// Encrypts `plaintext` with `AES-256-GCM` using a fresh CSPRNG 96-bit nonce.
fn encrypt_blob(key_bytes: &[u8; VAULT_KEY_LEN], plaintext: &[u8]) -> VaultResult<Vec<u8>> {
    let key = RandomizedNonceKey::new(&AES_256_GCM, key_bytes)
        .map_err(|_| VaultError::Crypto("failed to initialize AES-256-GCM key".to_owned()))?;
    let mut in_out = plaintext.to_vec();
    let nonce = key
        .seal_in_place_append_tag(Aad::from(VAULT_AAD), &mut in_out)
        .map_err(|_| VaultError::Crypto("AES-256-GCM encryption failed".to_owned()))?;

    let mut out = Vec::with_capacity(VAULT_HEADER.len() + NONCE_LEN + in_out.len());
    out.extend_from_slice(VAULT_HEADER);
    out.extend_from_slice(nonce.as_ref());
    out.extend_from_slice(&in_out);
    Ok(out)
}

/// Decrypts and authenticates a `vault.enc` blob produced by [`encrypt_blob`].
fn decrypt_blob(key_bytes: &[u8; VAULT_KEY_LEN], blob: &[u8]) -> VaultResult<Vec<u8>> {
    let min_len = VAULT_HEADER.len() + NONCE_LEN + AES_256_GCM.tag_len();
    if blob.len() < min_len {
        return Err(VaultError::Crypto(
            "encrypted vault payload is truncated".to_owned(),
        ));
    }
    if &blob[..VAULT_HEADER.len()] != VAULT_HEADER {
        return Err(VaultError::Crypto(
            "unrecognized encrypted vault header".to_owned(),
        ));
    }
    let nonce_start = VAULT_HEADER.len();
    let nonce_end = nonce_start + NONCE_LEN;
    let nonce = Nonce::try_assume_unique_for_key(&blob[nonce_start..nonce_end])
        .map_err(|_| VaultError::Crypto("invalid AES-GCM nonce length".to_owned()))?;

    let key = RandomizedNonceKey::new(&AES_256_GCM, key_bytes)
        .map_err(|_| VaultError::Crypto("failed to initialize AES-256-GCM key".to_owned()))?;
    let mut in_out = blob[nonce_end..].to_vec();
    let plaintext = key
        .open_in_place(nonce, Aad::from(VAULT_AAD), &mut in_out)
        .map_err(|_| {
            VaultError::Crypto(
                "AES-256-GCM authentication failed (wrong key or tampered vault)".to_owned(),
            )
        })?;
    Ok(plaintext.to_vec())
}

/// Writes `bytes` to a sibling temp file, sets restrictive permissions when `private`, and
/// atomically renames it into `dest`.
fn atomic_write(dest: &Path, bytes: &[u8], private: bool) -> VaultResult<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("vault");
    let tmp = dest.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));

    {
        let mut file = create_file_with_mode(&tmp, private)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    if private {
        set_file_permissions_private(&tmp);
    }
    fs::rename(&tmp, dest)?;
    Ok(())
}

fn create_file_with_mode(path: &Path, private: bool) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        if private {
            opts.mode(0o600);
        }
        opts.open(path)
    }
    #[cfg(not(unix))]
    {
        let _ = private;
        fs::File::create(path)
    }
}

fn set_file_permissions_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn set_dir_permissions_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use selkies_ui::contract::TransportKind;

    use super::*;

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let n = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "selkies-app-vault-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn host(url: &str) -> SavedHost {
        SavedHost {
            id: ClientVault::free_id().expect("an id"),
            name: url.to_owned(),
            url: url.to_owned(),
            transport: TransportKind::WebSockets,
            tls_fingerprint: None,
            last_connected_ms: None,
        }
    }

    fn login(password: &str) -> AuthConfig {
        AuthConfig::Basic {
            username: "ann".to_owned(),
            password: password.to_owned(),
        }
    }

    #[test]
    fn a_new_run_removes_the_folders_of_killed_ones_and_no_others() {
        let dir = TempDirGuard::new("passing");
        fs::create_dir_all(&dir.0).expect("made");
        let id = |n: u8| format!("{PASSING}{n:032x}");
        let made = |name: &str, lock: bool| {
            let path = dir.0.join(name);
            fs::create_dir_all(&path).expect("made");
            if lock {
                fs::write(path.join(PASSING_LOCK), "").expect("written");
            }
            path
        };
        let running = Passing::within(&dir.0).expect("a folder");
        let killed = made(&id(1), true);
        let begun = made(&id(2), false);
        let others = [made("selkies-client-notes", true), made("elsewhere", true)];
        let next = Passing::within(&dir.0).expect("a folder");
        assert!(!killed.exists());
        assert!(running.path.exists(), "its client runs");
        assert!(begun.exists(), "it may be locked in a moment");
        assert!(others.iter().all(|path| path.exists()));
        let (one, two) = (running.path.clone(), next.path.clone());
        drop((running, next));
        assert!(!one.exists() && !two.exists());
    }

    #[test]
    fn a_device_is_the_same_in_every_run_and_another_to_every_server() {
        let dir = TempDirGuard::new("device");
        let of = |vault: &ClientVault, url: &str| vault.device_id(&ClientConfig::new(url));
        let vault = ClientVault::open(&dir.0).expect("open vault");
        let desk = of(&vault, "https://desk.example/?role=viewer");
        assert_eq!(desk.len(), 32);
        drop(vault);
        let vault = ClientVault::open(&dir.0).expect("open vault");
        assert_eq!(of(&vault, "https://desk.example"), desk);
        assert_ne!(of(&vault, "https://lab.example"), desk);
        let passing = ClientVault::of_this_run().expect("a vault");
        assert_eq!(of(&passing, "https://desk.example"), "", "one all share");
    }

    #[test]
    fn a_new_host_takes_neither_the_place_nor_the_login_of_another() {
        let dir = TempDirGuard::new("numbers");
        let mut vault = ClientVault::open(&dir.0).expect("open vault");
        let ids = ["one", "two", "three"].map(|name| {
            let new = host(name);
            let id = new.id.clone();
            vault.upsert_host(new, Some(login(name))).expect("keep");
            id
        });
        vault.remove_host(&ids[0]).expect("remove");
        let four = host("four");
        let id = four.id.clone();
        vault.upsert_host(four, None).expect("keep");
        let urls: Vec<_> = vault.prefs.saved_hosts.iter().map(|h| &h.url).collect();
        assert_eq!(urls, ["two", "three", "four"]);
        assert_eq!(vault.host_auth(&id), AuthConfig::None);
        assert_eq!(vault.host_auth(&ids[1]), login("two"));
        assert_eq!(vault.host_auth(&ids[2]), login("three"));
    }

    #[test]
    fn a_host_moved_to_another_server_loses_its_login() {
        let dir = TempDirGuard::new("moved");
        let mut vault = ClientVault::open(&dir.0).expect("open vault");
        let mut desk = host("https://desk.example");
        let id = desk.id.clone();
        vault
            .upsert_host(desk.clone(), Some(login("desk")))
            .expect("keep");
        desk.url = "https://desk.example:443/seat".to_owned();
        vault.upsert_host(desk.clone(), None).expect("change");
        assert_eq!(vault.host_auth(&id), login("desk"), "the same server's");
        desk.url = "http://desk.example".to_owned();
        vault.upsert_host(desk, None).expect("move");
        assert_eq!(vault.host_auth(&id), AuthConfig::None);
    }

    #[test]
    fn two_running_clients_keep_what_either_saved_and_no_login_goes_to_the_others_host() {
        let dir = TempDirGuard::new("two");
        let mut one = ClientVault::open(&dir.0).expect("open vault");
        let mut two = ClientVault::open(&dir.0).expect("open vault");
        let pins = |vault: &ClientVault| vault.open_pin_store().expect("the pins");
        let (pins_one, pins_two) = (pins(&one), pins(&two));
        let (desk, lab) = (host("https://desk.example"), host("https://lab.example"));
        two.upsert_host(lab.clone(), None).expect("keep");
        one.upsert_host(desk.clone(), Some(login("desk")))
            .expect("keep");
        pins_one.set_pin("desk.example:443", "sha256:1".to_owned());
        pins_two.set_pin("lab.example:443", "sha256:2".to_owned());
        two.prefs.theme_dark = !two.prefs.theme_dark;
        two.save_prefs().expect("saved");
        one.save_prefs().expect("saved");

        let vault = ClientVault::open(&dir.0).expect("open it again");
        let hosts = vault.prefs.saved_hosts.iter();
        let mut logins: Vec<_> = hosts
            .map(|host| (host.url.as_str(), vault.host_auth(&host.id)))
            .collect();
        logins.sort_by_key(|(url, _)| *url);
        assert_eq!(
            logins,
            [
                ("https://desk.example", login("desk")),
                ("https://lab.example", AuthConfig::None)
            ]
        );
        assert_eq!(vault.prefs.theme_dark, two.prefs.theme_dark);
        assert_eq!(pins(&vault).snapshot().len(), 2);
        one.remove_host(&desk.id).expect("removed");
        two.save_all().expect("saved");
        let vault = ClientVault::open(&dir.0).expect("open it again");
        assert_eq!(vault.prefs.saved_hosts, [lab], "what one forgot is gone");
        assert!(vault.secrets.host_auth.is_empty());
    }

    #[test]
    fn a_vault_of_one_run_writes_nothing_and_takes_its_folder_with_it() {
        let mut vault = ClientVault::of_this_run().expect("a folder");
        let other = ClientVault::of_this_run().expect("another");
        assert_ne!(vault.data_dir(), other.data_dir());
        let desk = host("https://desk.example");
        let id = desk.id.clone();
        vault.upsert_host(desk, Some(login("desk"))).expect("held");
        let pins = vault.open_pin_store().expect("the pins");
        pins.set_pin("desk.example:443", "sha256:1".to_owned());
        assert_eq!(vault.host_auth(&id), login("desk"));
        assert!(pins.get_pin("desk.example:443").is_some());
        assert!(!vault.keeps());
        let folder = vault.data_dir().to_owned();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&folder)
                .expect("the folder")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let entries = fs::read_dir(&folder).expect("the folder").flatten();
        let names: Vec<_> = entries.map(|entry| entry.file_name()).collect();
        assert_eq!(names, [PASSING_LOCK]);
        let held = vault.clone();
        drop(vault);
        assert!(folder.exists());
        drop(held);
        assert!(!folder.exists());
    }

    #[test]
    fn a_removed_host_takes_its_login_with_it() {
        let dir = TempDirGuard::new("removed");
        let mut vault = ClientVault::open(&dir.0).expect("open vault");
        let one = host("one");
        let id = one.id.clone();
        vault.upsert_host(one, Some(login("one"))).expect("keep");
        vault.remove_host(&id).expect("remove");
        let vault = ClientVault::open(&dir.0).expect("open it again");
        assert!(vault.prefs.saved_hosts.is_empty());
        assert!(vault.secrets.host_auth.is_empty());
    }

    #[test]
    fn a_login_left_without_its_host_goes_to_no_new_one() {
        let dir = TempDirGuard::new("orphan");
        let mut vault = ClientVault::open(&dir.0).expect("open vault");
        let left = login("left");
        vault.secrets.host_auth.insert("host-1".to_owned(), left);
        let mut new = host("new");
        new.id = "host-1".to_owned();
        vault.upsert_host(new, None).expect("keep");
        assert_eq!(vault.host_auth("host-1"), AuthConfig::None);
        let vault = ClientVault::open(&dir.0).expect("open it again");
        assert_eq!(vault.host_auth("host-1"), AuthConfig::None);
    }

    #[test]
    fn vault_encrypts_secrets_persists_prefs_and_sets_unix_key_permissions() {
        let dir = TempDirGuard::new("roundtrip");
        let mut vault = ClientVault::open(&dir.0).expect("open fresh vault");
        assert_eq!(vault.prefs.grab_shortcut, DEFAULT_GRAB_SHORTCUT);
        assert!(vault.prefs.theme_dark);

        vault.prefs.active_shell = UiShellId::Aura;
        vault.prefs.theme_dark = false;
        vault.prefs.grab_shortcut = "Ctrl+Shift+F10".to_owned();
        vault.prefs.activator_pos = Some(ActivatorPosition {
            x_frac: 0.95,
            y_frac: 0.25,
            edge: "right".to_owned(),
        });

        let host = SavedHost {
            id: "workstation".to_owned(),
            name: "Workstation".to_owned(),
            url: "https://10.0.0.5:3001".to_owned(),
            transport: TransportKind::WebSockets,
            tls_fingerprint: None,
            last_connected_ms: Some(1_700_000_000_000),
        };
        vault
            .upsert_host(
                host.clone(),
                Some(AuthConfig::Basic {
                    username: "alice".to_owned(),
                    password: "super-secret-password".to_owned(),
                }),
            )
            .expect("upsert host");

        vault
            .upsert_sealskin_profile(
                SealSkinProfileRecord {
                    id: "home-ss".to_owned(),
                    name: "Home SealSkin".to_owned(),
                    url: "https://ss.example.com".to_owned(),
                    auth_kind: SealSkinAuthKind::ApplicationKey,
                    tls_fingerprint: None,
                },
                Some(SealSkinSecret {
                    app_key: Some("sk-app-secret-key".to_owned()),
                    key_file_path: None,
                    key_file_payload: None,
                }),
            )
            .expect("upsert sealskin");

        // Verify secrets do NOT appear in plaintext in vault.enc or prefs.json.
        let enc_bytes = fs::read(dir.0.join(SECRETS_FILE_NAME)).expect("read vault.enc");
        assert!(enc_bytes.starts_with(VAULT_HEADER));
        let enc_lossy = String::from_utf8_lossy(&enc_bytes);
        assert!(!enc_lossy.contains("super-secret-password"));
        assert!(!enc_lossy.contains("sk-app-secret-key"));

        let prefs_text = fs::read_to_string(dir.0.join(PREFS_FILE_NAME)).expect("read prefs.json");
        assert!(!prefs_text.contains("super-secret-password"));
        assert!(!prefs_text.contains("sk-app-secret-key"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(dir.0.join(KEY_FILE_NAME))
                .expect("stat vault.key")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Reopen vault from disk and verify exact round trip.
        let reopened = ClientVault::open(&dir.0).expect("reopen vault");
        assert_eq!(reopened.prefs.active_shell, UiShellId::Aura);
        assert!(!reopened.prefs.theme_dark);
        assert_eq!(reopened.prefs.grab_shortcut, "Ctrl+Shift+F10");
        assert_eq!(reopened.prefs.saved_hosts, vec![host]);
        assert_eq!(
            reopened.host_auth("workstation"),
            AuthConfig::Basic {
                username: "alice".to_owned(),
                password: "super-secret-password".to_owned(),
            }
        );
        assert_eq!(
            reopened
                .sealskin_secret("home-ss")
                .and_then(|s| s.app_key.as_deref()),
            Some("sk-app-secret-key")
        );

        // What was tampered with is not taken, and is still there for its user.
        let mut tampered = enc_bytes;
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        fs::write(dir.0.join(SECRETS_FILE_NAME), &tampered).expect("write tampered");
        let opened = ClientVault::open(&dir.0).expect("it starts all the same");
        assert_eq!(opened.host_auth("workstation"), AuthConfig::None);
        assert_eq!(opened.prefs, reopened.prefs);
        let aside = dir.0.join(format!("{SECRETS_FILE_NAME}.damaged"));
        assert_eq!(fs::read(aside).expect("put aside"), tampered);
    }

    #[test]
    fn a_file_a_crash_left_empty_does_not_keep_the_program_from_starting() {
        let dir = TempDirGuard::new("damaged");
        let mut vault = ClientVault::open(&dir.0).expect("open vault");
        vault.prefs.grab_shortcut = "Right Ctrl".to_owned();
        vault.save_all().expect("saved");
        let pins = vault.open_pin_store().expect("the pins");
        pins.set_pin("host:443", format!("sha256:{}", "a".repeat(64)));
        for name in [PREFS_FILE_NAME, PINS_FILE_NAME, KEY_FILE_NAME] {
            fs::write(dir.0.join(name), [0; 9]).expect("written");
        }
        let vault = ClientVault::open(&dir.0).expect("it starts");
        assert_eq!(vault.prefs, ClientPreferences::default());
        let pins = vault.open_pin_store().expect("the pins");
        assert_eq!(pins.get_pin("host:443"), None, "and asks again");
        vault.save_all().expect("saved");
        ClientVault::open(&dir.0).expect("and starts again");
        for name in [PREFS_FILE_NAME, PINS_FILE_NAME, KEY_FILE_NAME] {
            assert!(dir.0.join(format!("{name}.damaged")).exists(), "{name}");
        }
        // A folder in the place of a file is no damaged file.
        fs::remove_file(dir.0.join(PREFS_FILE_NAME)).expect("removed");
        fs::create_dir(dir.0.join(PREFS_FILE_NAME)).expect("made");
        assert!(ClientVault::open(&dir.0).is_err());
    }

    #[test]
    fn a_servers_word_to_print_goes_with_its_certificate_its_host_and_when_it_is_taken_back() {
        let guard = TempDirGuard::new("prints");
        let dir = guard.0.clone();
        let server = |address: &str, certificate: Option<&str>| Server {
            address: address.to_owned(),
            certificate: certificate.map(str::to_owned),
        };
        let desk = "https://desk.example:443/team";
        let (first, renewed) = (server(desk, Some("a")), server(desk, Some("b")));
        let other = server("https://other.example:443", None);
        let mut vault = ClientVault::open(&dir).expect("open vault");
        vault.take_prints_of(first.clone()).expect("kept");
        vault.take_prints_of(other.clone()).expect("kept");
        assert!(vault.takes_prints_of(&first) && !vault.takes_prints_of(&renewed));
        // One word for an address: the certificate it had before is no longer let in.
        vault.take_prints_of(renewed.clone()).expect("kept");
        let mut vault = ClientVault::open(&dir).expect("open vault");
        assert!(!vault.takes_prints_of(&first) && vault.takes_prints_of(&renewed));

        let host = |id: &str, url: &str| SavedHost {
            id: id.to_owned(),
            name: id.to_owned(),
            url: url.to_owned(),
            transport: selkies_client_core::TransportKind::WebSockets,
            tls_fingerprint: None,
            last_connected_ms: None,
        };
        let desk = host("desk", "https://desk.example/team/");
        vault.upsert_host(desk, None).expect("kept");
        vault
            .upsert_host(host("more", "https://more.example"), None)
            .expect("kept");
        vault.remove_host("more").expect("forgotten");
        assert!(vault.takes_prints_of(&renewed));
        vault.remove_host("desk").expect("forgotten");
        assert!(!vault.takes_prints_of(&renewed) && vault.takes_prints_of(&other));
        vault
            .ask_about_prints_of(&other.address)
            .expect("taken back");
        let vault = ClientVault::open(&dir).expect("open vault");
        assert!(vault.prefs.takes_prints_of.is_empty());
    }

    #[test]
    fn file_pin_store_persists_and_reloads_tofu_pins() {
        let dir = TempDirGuard::new("pins");
        let pin_path = dir.0.join(PINS_FILE_NAME);
        let store = FilePinStore::open(&pin_path).expect("open pin store");
        assert_eq!(store.get_pin("10.0.0.5:3001"), None);

        let fp = format!("sha256:{}", "ab".repeat(32));
        store.set_pin("10.0.0.5:3001", fp.clone());
        assert_eq!(store.get_pin("10.0.0.5:3001").as_deref(), Some(fp.as_str()));

        // Reload in a brand-new FilePinStore instance and verify persistence.
        let reloaded = FilePinStore::open(&pin_path).expect("reload pin store");
        assert_eq!(
            reloaded.get_pin("10.0.0.5:3001").as_deref(),
            Some(fp.as_str())
        );
        assert!(reloaded.remove_pin("10.0.0.5:3001").expect("remove pin"));
        assert_eq!(reloaded.get_pin("10.0.0.5:3001"), None);
    }

    #[test]
    fn parse_grab_shortcut_handles_presets_and_custom_chords() {
        assert_eq!(
            parse_grab_shortcut("Ctrl+Alt+G"),
            GrabShortcut::from_preset(GrabPreset::CtrlAltG)
        );
        assert_eq!(
            parse_grab_shortcut("Right Ctrl"),
            GrabShortcut::from_preset(GrabPreset::RightCtrl)
        );
        assert_eq!(
            parse_grab_shortcut("Ctrl+Shift+Alt"),
            GrabShortcut::from_preset(GrabPreset::CtrlShiftAlt)
        );
        assert_eq!(
            parse_grab_shortcut("Scroll Lock"),
            GrabShortcut::from_preset(GrabPreset::ScrollLock)
        );
        assert_eq!(
            parse_grab_shortcut("Ctrl+Shift+F10"),
            GrabShortcut::Custom {
                key: GrabKey::Function(10),
                ctrl: true,
                alt: false,
                shift: true,
                meta: false,
            }
        );
        assert_eq!(parse_grab_shortcut(""), GrabShortcut::default());
    }
}
