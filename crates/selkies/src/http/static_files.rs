/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The web client: where it is served from and how.
//!
//! One source serves it, settled once at start ([`resolve`]): a configured `web_root` when it holds
//! an `index.html`; else the directory `SELKIES_WEB_BUNDLE` names, a client under development
//! served as it is rebuilt; else the client compiled into the executable ([`super::embedded`]);
//! else, in a build that embedded none, `dist/web` in the tree it was built from, where
//! `scripts/ci/build-web.sh` writes it. A directory is served by tower-http's `ServeDir`, and a
//! symbolic link leading out of it is not followed: the name a request gives is checked to resolve
//! inside it, the entry it resolved to is pinned by descriptor ([`FileRoot::pin`]), and `ServeDir`
//! reads that entry ([`PinnedEntry`]) rather than looking the name up again, so a link swapped in
//! after the check is not followed either. The client derives its route prefix from its own URL,
//! so nothing in `index.html` is rewritten but the name a deployment gives it ([`titled`]). The
//! entry page and every other file of the client's code whose name does not change with its
//! content (`WEB_CODE` outside `assets/`) are sent with `Cache-Control: no-cache`, so a browser
//! revalidates them on every load and never runs an old core under a new page after an upgrade;
//! what the build names by content hash under `assets/`, and the icons and manifest, keep heuristic
//! caching. The image that covers an unfocused page ([`UNFOCUSED_IMAGE`]) is revalidated too, so a
//! deployment's change of it shows. A host that streams its own monitors has an entry page of its own,
//! which brings their panels along ([`entry`]). The entry page is also where a browser that arrived on the IPv6
//! loopback is moved to the IPv4 one ([`super::listen::ipv6_loopback_redirect`]).
//!
//! What a deployment brands is served from its settings rather than from a copy of the client
//! it would otherwise have to keep: the manifest is the client's own with the installed app's
//! name taken from `ui_app_name`, else `ui_title`, where the operator set one ([`manifest`]), the
//! entry page's `<title>` is that name too, so the tab shows it from the first paint and keeps it
//! where the manifest cannot be fetched ([`titled_index`]), and an image `ui_icon` names is served
//! as every icon the client links ([`ICONS`]), the manifest's included, so a single-application
//! image needs no web server or client of its own to carry its name and icon. An image
//! `ui_unfocused_image` names is served the same way, in place of [`UNFOCUSED_IMAGE`], and its
//! `none` as an image with nothing in it, so the client asks for one name whatever is set.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{OriginalUri, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;
#[cfg(target_os = "linux")]
use tower_http::services::fs::{Backend, TokioBackend};
use tower_http::services::{ServeDir, ServeFile};

use super::embedded::{self, EMBEDDED, EmbeddedClient};
use super::listen::{ConnInfo, ipv6_loopback_redirect};
#[cfg(windows)]
use super::pinned_entry::PinnedEntry;
use super::{AppState, WEB_CODE};
use crate::files::confine::{FileRoot, Pinned, realpath};

/// Where the web client is served from.
#[derive(Clone, Debug)]
pub enum WebClient {
    /// A directory holding an `index.html`.
    Directory(PathBuf),
    /// A table compiled into the executable.
    Embedded(&'static EmbeddedClient),
}

impl WebClient {
    /// The client a server with no `web_root` serves: `SELKIES_WEB_BUNDLE`'s directory, the
    /// embedded client, or the tree's `dist/web` in a build that embedded none.
    pub fn bundled() -> Option<WebClient> {
        let configured = std::env::var("SELKIES_WEB_BUNDLE").ok();
        choose("", configured.as_deref(), &EMBEDDED, &tree_bundle()).map(|(client, _)| client)
    }
}

/// `dist/web` in the tree this crate was built from.
fn tree_bundle() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dist/web")
}

fn holds_index(dir: &Path) -> bool {
    dir.is_dir() && dir.join("index.html").is_file()
}

/// The client by precedence, and what to call where it came from: `web_root`, then the
/// `bundle` directory (`SELKIES_WEB_BUNDLE`), each when it holds an `index.html`, then
/// `embedded` unless empty, then `tree`. A configured directory without an `index.html` is
/// passed over with a warning.
fn choose(
    web_root: &str,
    bundle: Option<&str>,
    embedded: &'static EmbeddedClient,
    tree: &Path,
) -> Option<(WebClient, String)> {
    if !web_root.is_empty() {
        let path = crate::core::expand_user(web_root);
        if holds_index(&path) {
            let origin = format!("web_root {}", path.display());
            return Some((WebClient::Directory(path), origin));
        }
        log::warn!(target: "server", "web_root directory {} not found or missing index.html", path.display());
    }
    if let Some(dir) = bundle.map(str::trim).filter(|dir| !dir.is_empty()) {
        let path = PathBuf::from(dir);
        if holds_index(&path) {
            let origin = format!("SELKIES_WEB_BUNDLE {}", path.display());
            return Some((WebClient::Directory(path), origin));
        }
        log::warn!(target: "server", "SELKIES_WEB_BUNDLE directory {} not found or missing index.html", path.display());
    }
    if !embedded.is_empty() {
        let count = embedded.len();
        let origin = format!(
            "this executable, which embeds {count} file{}",
            if count == 1 { "" } else { "s" }
        );
        return Some((WebClient::Embedded(embedded), origin));
    }
    holds_index(tree).then(|| {
        let origin = format!("{}, this build embedding none", tree.display());
        (WebClient::Directory(tree.to_path_buf()), origin)
    })
}

/// Settle the client the server serves, saying which at start; none, with a warning, where
/// no source has one.
pub fn resolve(web_root: &str) -> Option<WebClient> {
    let configured = std::env::var("SELKIES_WEB_BUNDLE").ok();
    match choose(web_root, configured.as_deref(), &EMBEDDED, &tree_bundle()) {
        Some((client, origin)) => {
            log::info!(target: "server", "Serving the web client from {origin}");
            Some(client)
        }
        None => {
            log::warn!(target: "server", "No web client: this build embedded none and no web_root holds one; serving the API alone");
            None
        }
    }
}

/// Whether a file of the client, by its root-relative name, is code a browser must
/// revalidate on every load.
pub fn revalidates(name: &str) -> bool {
    !name.starts_with("assets/") && WEB_CODE.iter().any(|ext| name.ends_with(ext))
}

fn no_cache(response: &mut Response) {
    response
        .headers_mut()
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-cache"));
}

/// The route for everything no API route took: `{prefix}/` is the entry page, after the
/// IPv6-loopback check, `{prefix}/pelorus/` the Pelorus page where Pelorus is on, and
/// `{prefix}/<file>` a file of the client; anything outside the prefix, under `pelorus` with
/// Pelorus off, or with no web client, is 404. Under the prefix, a method other than `GET` and
/// `HEAD` is 405, as the client's catch-all route answered it in 2.2.1. Each of these is
/// decided on the percent-decoded name the file is looked up by, never on the path as spelled,
/// so an encoded letter reaches nothing the plain one would not.
pub async fn fallback(
    State(state): State<AppState>,
    OriginalUri(original): OriginalUri,
    request: Request,
) -> Response {
    let prefix = state.config.subfolder.as_str();
    let Some(client) = state.web_client.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let path = original.path();
    let Some(rel) = path.strip_prefix(prefix).and_then(|r| r.strip_prefix('/')) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let decoded = percent_encoding::percent_decode_str(rel)
        .decode_utf8_lossy()
        .into_owned();
    let pelorus = decoded == PELORUS || decoded.starts_with(PELORUS_DIR);
    if pelorus && !state.config.pelorus {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (parts, _body) = request.into_parts();
    if parts.method != Method::GET && parts.method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, HeaderValue::from_static("GET, HEAD"))],
        )
            .into_response();
    }
    if decoded.is_empty() || decoded == INDEX {
        let page = entry(client, cfg!(windows)).await;
        if let Some(titled) = titled_index(&state.config, client, page).await {
            return titled;
        }
        if decoded.is_empty() || page != INDEX {
            return index(client, &parts, page).await;
        }
    }
    if decoded == MANIFEST {
        return manifest(&state.config, client).await;
    }
    if decoded == UNFOCUSED_IMAGE && state.config.ui_unfocused_image == "none" {
        let kind = HeaderValue::from_static("image/svg+xml");
        let mut response = ([(header::CONTENT_TYPE, kind)], EMPTY_IMAGE).into_response();
        no_cache(&mut response);
        return response;
    }
    if let Some((setting, image)) = deployment_image(&state.config, &decoded) {
        let mut response = serve(ServeFile::new(image), &parts, &decoded).await;
        if response.status() != StatusCode::NOT_FOUND {
            if decoded == UNFOCUSED_IMAGE {
                no_cache(&mut response);
            }
            return response;
        }
        log::debug!(target: "http", "{setting} {image} cannot be read; serving the client's own image");
    }
    if decoded == PELORUS {
        return (
            StatusCode::PERMANENT_REDIRECT,
            [(header::LOCATION, HeaderValue::from_static(PELORUS_DIR))],
        )
            .into_response();
    }
    let (rel, decoded) = if decoded == PELORUS_DIR {
        (PELORUS_PAGE, PELORUS_PAGE.to_string())
    } else {
        (rel, decoded)
    };
    let mut response = match client {
        WebClient::Embedded(table) => embedded::serve(table, &parts, &decoded).await,
        WebClient::Directory(root) => {
            let (check_root, check_name) = (root.clone(), decoded.clone());
            let pinned = tokio::task::spawn_blocking(move || {
                resolves_inside(&check_root, &check_name)
                    .then(|| pin_inside(&check_root, &check_name))
                    .flatten()
            });
            let Ok(Some(pinned)) = pinned.await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let entry = PinnedEntry(Arc::new(pinned));
            serve(
                ServeDir::with_backend(root, entry).append_index_html_on_directories(false),
                &parts,
                rel,
            )
            .await
        }
    };
    if revalidates(&decoded) || decoded == PELORUS_PAGE || decoded == UNFOCUSED_IMAGE {
        no_cache(&mut response);
    }
    response
}

/// The client's web app manifest.
const MANIFEST: &str = "manifest.json";
/// The client's icons by the names its page and manifest link them under, each served from
/// `ui_icon` where that is set.
pub const ICONS: [&str; 3] = ["icon.png", "icon-512.png", "favicon.ico"];
/// The image the dashboard covers an unfocused page with, the Selkies logo, by the name it asks
/// for it under, served from the file `ui_unfocused_image` names, whatever type that is.
pub const UNFOCUSED_IMAGE: &str = "unfocused.svg";
/// The image `ui_unfocused_image`'s `none` is served as.
const EMPTY_IMAGE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#;

/// The setting that replaces the client's image `name`, and the file it gives; none where
/// `name` is no such image or the setting leaves the client's own.
fn deployment_image<'a>(
    config: &'a super::HttpConfig,
    name: &str,
) -> Option<(&'static str, &'a str)> {
    let (setting, file) = if ICONS.contains(&name) {
        ("ui_icon", &config.ui_icon)
    } else if name == UNFOCUSED_IMAGE && config.ui_unfocused_image != "logo" {
        ("ui_unfocused_image", &config.ui_unfocused_image)
    } else {
        return None;
    };
    (!file.is_empty()).then_some((setting, file.as_str()))
}

/// The client's manifest with the installed app named after the deployment
/// ([`super::HttpConfig::app_name`]) and, where `ui_icon` is set, that image as its one icon,
/// sized as the file is: an installed app takes the deployment's name and icon rather than
/// Selkies'. Where the operator named nothing, the manifest keeps the name its web root gave it.
/// A client without a readable manifest gets the fields the client's own carries.
pub async fn manifest(config: &super::HttpConfig, client: &WebClient) -> Response {
    let raw = match client {
        WebClient::Embedded(table) => table.read(MANIFEST).map(|b| b.to_vec()),
        WebClient::Directory(root) => tokio::fs::read(root.join(MANIFEST)).await.ok(),
    };
    let mut doc = raw
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| {
            serde_json::json!({
                "display": "fullscreen",
                "start_url": ".",
                "background_color": "#000000",
                "theme_color": "#000000",
            })
        });
    let title = config.app_name();
    if !title.is_empty() {
        doc["name"] = title.into();
        doc["short_name"] = title.into();
    }
    if !config.ui_icon.is_empty() {
        let path = PathBuf::from(&config.ui_icon);
        let kind = mime_guess::from_path(&path).first_or_octet_stream();
        let mut icon = serde_json::json!({"src": ICONS[0], "type": kind.essence_str()});
        let size = tokio::task::spawn_blocking(move || image::image_dimensions(&path).ok())
            .await
            .ok()
            .flatten();
        if let Some((width, height)) = size {
            icon["sizes"] = format!("{width}x{height}").into();
        }
        doc["icons"] = serde_json::json!([icon]);
    }
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/manifest+json"),
        )],
        doc.to_string(),
    )
        .into_response()
}

/// Where the Pelorus page lives in the client: `pelorus` moves a browser to `pelorus/`, the
/// directory the page's relative addresses resolve against (its API is `../api/pelorus`), and
/// `pelorus/` is the page. With `pelorus` off nothing under it is served: the page is closed
/// with its API.
const PELORUS: &str = "pelorus";
const PELORUS_DIR: &str = "pelorus/";
const PELORUS_PAGE: &str = "pelorus/index.html";

/// Whether `name` under `root` resolves to a file inside it: a symlink leading out of the
/// web root is not served, whatever it names.
fn resolves_inside(root: &Path, name: &str) -> bool {
    let (Ok(root), Ok(target)) = (root.canonicalize(), root.join(name).canonicalize()) else {
        return false;
    };
    target.starts_with(root)
}

/// The entry `name` under `root` resolves to, pinned by descriptor ([`FileRoot::pin`]), or
/// `None` where it is gone or was swapped for a link since [`resolves_inside`] checked it.
fn pin_inside(root: &Path, name: &str) -> Option<Pinned> {
    let root = FileRoot::new(realpath(root));
    let resolved = root.resolve_file_path(name)?;
    root.pin(&resolved).ok()
}

/// `ServeDir`'s filesystem for one request: the entry the check pinned, whatever path it is
/// asked for. With the index and the default extension off, `ServeDir` asks for the requested
/// file alone, so its answers (the directory's 404, the type from the request's name, `HEAD`,
/// a `Range`, the conditionals) read the object the check resolved, through its
/// [`Pinned::proc_path`], and never a name looked up again.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct PinnedEntry(Arc<Pinned>);

#[cfg(target_os = "linux")]
impl Backend for PinnedEntry {
    type File = <TokioBackend as Backend>::File;
    type Metadata = <TokioBackend as Backend>::Metadata;
    type OpenFuture = <TokioBackend as Backend>::OpenFuture;
    type MetadataFuture = <TokioBackend as Backend>::MetadataFuture;

    fn open(&self, _path: PathBuf) -> Self::OpenFuture {
        TokioBackend.open(self.0.proc_path())
    }

    fn metadata(&self, _path: PathBuf) -> Self::MetadataFuture {
        TokioBackend.metadata(self.0.proc_path())
    }
}

/// Move a browser on the IPv6 loopback asking for the entry page to the IPv4 literal
/// ([`ipv6_loopback_redirect`]), ahead of the auth gate.
///
/// The login and a certificate exception belong to an origin, and `localhost` and `127.0.0.1`
/// are two, so a redirect answered behind the gate would ask a user who just signed in at
/// `localhost` to sign in again. Answered first, the browser signs in once, where the page
/// stays. The redirect names only this listener's own literal, port, and the entry path, so
/// it tells an unauthenticated request nothing it did not send.
pub async fn loopback_redirect(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let entry = format!("{}/", state.config.subfolder);
    if matches!(*request.method(), Method::GET | Method::HEAD)
        && request.uri().path() == entry
        && let Some(conn) = request.extensions().get::<ConnInfo>()
        && let Some(target) =
            ipv6_loopback_redirect(conn, request.headers(), &entry, request.uri().query())
    {
        return (StatusCode::FOUND, [(header::LOCATION, target)]).into_response();
    }
    next.run(request).await
}

/// The client's entry page.
const INDEX: &str = "index.html";
/// The entry page that brings the panels of a host's own monitors along
/// (`web/selkies-dashboard/src/monitors.tsx`).
const MONITORS_PAGE: &str = "monitors.html";

/// The entry page `client` has for this host: the one with the panels of a host's own monitors
/// where the displays are those (`host_monitors`) and the client has one, else [`INDEX`]. No page
/// loads code later than it opens, since the server may have been replaced by then, so what only
/// some hosts have comes with a page of theirs.
async fn entry(client: &WebClient, host_monitors: bool) -> &'static str {
    if !host_monitors {
        return INDEX;
    }
    let has = match client {
        WebClient::Embedded(table) => table.get(MONITORS_PAGE).is_some(),
        WebClient::Directory(root) => tokio::fs::metadata(root.join(MONITORS_PAGE))
            .await
            .is_ok_and(|page| page.is_file()),
    };
    if has { MONITORS_PAGE } else { INDEX }
}

/// The entry page, by the `name` [`entry`] gives it.
async fn index(client: &WebClient, parts: &Parts, name: &'static str) -> Response {
    let mut response = match client {
        WebClient::Embedded(table) => embedded::serve(table, parts, name).await,
        WebClient::Directory(root) => serve(ServeFile::new(root.join(name)), parts, name).await,
    };
    no_cache(&mut response);
    response
}

/// The entry page named after the deployment ([`super::HttpConfig::app_name`]), as [`titled`]
/// names it; `None` where the operator named nothing, or the page is no UTF-8 text with a
/// `<title>` or `<head>` to name it in, which leaves the page to be served as it is.
///
/// The page is built anew for every request, uncompressed and with no validator of the file's:
/// those describe the file as it is stored, so a browser holding them would keep a page named
/// by an earlier start of the server.
async fn titled_index(
    config: &super::HttpConfig,
    client: &WebClient,
    page: &'static str,
) -> Option<Response> {
    let name = config.app_name();
    if name.is_empty() {
        return None;
    }
    let raw = match client {
        WebClient::Embedded(table) => table.read(page)?.to_vec(),
        WebClient::Directory(root) => tokio::fs::read(root.join(page)).await.ok()?,
    };
    let page = titled(std::str::from_utf8(&raw).ok()?, name)?;
    let kind = HeaderValue::from_static("text/html; charset=utf-8");
    let mut response = ([(header::CONTENT_TYPE, kind)], page).into_response();
    no_cache(&mut response);
    Some(response)
}

/// `page` with `name`, escaped, as the text of its first `<title>`, or in a `<title>` put at the
/// start of its `<head>` where it has none; `None` where it has neither, or a `<title>` that is
/// never closed.
fn titled(page: &str, name: &str) -> Option<String> {
    // ASCII case folding keeps every byte where it was, so an offset in it is one in `page`.
    let folded = page.to_ascii_lowercase();
    let name = crate::files::index::html_escape(name);
    if let Some(text) = after_start_tag(&folded, "title") {
        let end = text + folded[text..].find("</title")?;
        return Some(format!("{}{name}{}", &page[..text], &page[end..]));
    }
    let head = after_start_tag(&folded, "head")?;
    Some(format!(
        "{}<title>{name}</title>{}",
        &page[..head],
        &page[head..]
    ))
}

/// Where the content after the first `<tag>` start tag of the lowercase `html` begins, its
/// attributes included; a longer tag that `tag` begins (`<header>` for `head`) is passed over.
fn after_start_tag(html: &str, tag: &str) -> Option<usize> {
    let open = format!("<{tag}");
    let mut from = 0;
    while let Some(at) = html[from..].find(&open) {
        let after = from + at + open.len();
        if html[after..].starts_with(|c: char| c == '>' || c == '/' || c.is_ascii_whitespace()) {
            return html[after..].find('>').map(|end| after + end + 1);
        }
        from = after;
    }
    None
}

/// Run a tower-http file service on a copy of the request whose path is `rel`, keeping the
/// method and the conditional and range headers.
async fn serve<S>(service: S, parts: &Parts, rel: &str) -> Response
where
    S: tower::Service<
            Request,
            Response = Response<tower_http::services::fs::ServeFileSystemResponseBody>,
        >,
    S::Error: std::fmt::Debug,
{
    let uri: Uri = match format!("/{rel}").parse() {
        Ok(uri) => uri,
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let mut copy = Request::builder().method(parts.method.clone()).uri(uri);
    for (name, value) in &parts.headers {
        copy = copy.header(name, value);
    }
    let Ok(copy) = copy.body(Body::empty()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    match service.oneshot(copy).await {
        Ok(response) => response.map(Body::new),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The name, escaped, is the text of the page's first `<title>` whatever the tag's case and
    /// attributes, or of a `<title>` put first in its `<head>`; a page with neither, or with a
    /// `<title>` never closed, is left to be served as it is.
    #[test]
    fn the_entry_page_takes_the_name_in_its_title() {
        let name = r#"</title><script>alert("$1 & 'x'")</script>"#;
        let escaped =
            "&lt;/title&gt;&lt;script&gt;alert(&quot;$1 &amp; &#x27;x&#x27;&quot;)&lt;/script&gt;";
        assert_eq!(
            titled(
                "<html lang=\"ä\"><head><TITLE id=t>Selkies</TITLE><title>2</title></head>",
                name
            ),
            Some(format!(
                "<html lang=\"ä\"><head><TITLE id=t>{escaped}</TITLE><title>2</title></head>"
            ))
        );
        assert_eq!(
            titled("<html><header></header><head lang=ä><meta></head>", "Ü"),
            Some("<html><header></header><head lang=ä><title>Ü</title><meta></head>".into())
        );
        assert_eq!(titled("<html><header>x</header></html>", "Desk"), None);
        assert_eq!(
            titled("<head><titles></titles><title>Selkies", "Desk"),
            None
        );
    }

    #[test]
    fn revalidation_rule() {
        assert!(revalidates("index.html"));
        assert!(revalidates("selkies-core.js"));
        assert!(revalidates("codecs/x.wasm"));
        assert!(!revalidates("assets/app-abc123.js"));
        assert!(!revalidates("favicon.ico"));
        assert!(!revalidates("manifest.json"));
    }

    #[tokio::test]
    async fn a_host_of_monitors_alone_opens_with_their_panels() {
        let root = crate::http::testing::tempfile_dir("selkies-web-entry-");
        std::fs::write(root.join("index.html"), "<html>").unwrap();
        let directory = WebClient::Directory(root.clone());
        let plain = WebClient::Embedded(embedded::leak(&[("index.html", b"<html>")], 0));
        let both = [("index.html", &b"<html>"[..]), ("monitors.html", b"<html>")];
        let both = WebClient::Embedded(embedded::leak(&both, 0));
        assert_eq!(
            entry(&directory, true).await,
            "index.html",
            "a client without one"
        );
        assert_eq!(entry(&plain, true).await, "index.html");
        std::fs::write(root.join("monitors.html"), "<html>").unwrap();
        for client in [&directory, &both] {
            assert_eq!(entry(client, true).await, "monitors.html");
            assert_eq!(entry(client, false).await, "index.html");
        }
    }

    fn origin_of(chosen: Option<(WebClient, String)>) -> String {
        chosen.map(|(_, origin)| origin).unwrap_or_default()
    }

    #[test]
    fn web_root_wins_over_the_bundle_directory_which_wins_over_the_embedded_client() {
        let root = crate::http::testing::tempfile_dir("selkies-web-choose-");
        let (web_root, bundle, tree, empty) = (
            root.join("web_root"),
            root.join("bundle"),
            root.join("tree"),
            root.join("empty"),
        );
        for dir in [&web_root, &bundle, &tree] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("index.html"), "<html>").unwrap();
        }
        std::fs::create_dir_all(&empty).unwrap();
        let table = embedded::leak(&[("index.html", b"<html>")], 0);
        let none = embedded::leak(&[], 0);
        let (web_root_s, bundle_s, empty_s) = (
            web_root.to_string_lossy(),
            bundle.to_string_lossy(),
            empty.to_string_lossy(),
        );

        let chosen = choose(&web_root_s, Some(&bundle_s), table, &tree);
        assert!(matches!(&chosen, Some((WebClient::Directory(d), _)) if *d == web_root));
        assert!(origin_of(chosen).starts_with("web_root "));

        let chosen = choose(&empty_s, Some(&bundle_s), table, &tree);
        assert!(
            matches!(&chosen, Some((WebClient::Directory(d), _)) if *d == bundle),
            "a web_root without an index.html is passed over"
        );
        assert!(origin_of(chosen).starts_with("SELKIES_WEB_BUNDLE "));

        let chosen = choose("", Some(&empty_s), table, &tree);
        assert!(
            matches!(&chosen, Some((WebClient::Embedded(t), _)) if std::ptr::eq(*t, table)),
            "so is a bundle directory without one"
        );
        assert_eq!(
            origin_of(chosen),
            "this executable, which embeds 1 file",
            "the embedded client wins over the tree"
        );

        let chosen = choose("", None, none, &tree);
        assert!(
            matches!(&chosen, Some((WebClient::Directory(d), _)) if *d == tree),
            "a build that embedded none serves the tree's"
        );
        assert!(choose("", None, none, &empty).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What the web root's `ServeDir` answers, status, headers, and body.
    async fn answer<S>(
        service: S,
        method: &Method,
        rel: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>)
    where
        S: tower::Service<
                Request,
                Response = Response<tower_http::services::fs::ServeFileSystemResponseBody>,
            >,
        S::Error: std::fmt::Debug,
    {
        use http_body_util::BodyExt;
        let mut request = Request::builder().method(method.clone()).uri("/");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let (parts, _) = request.body(Body::empty()).unwrap().into_parts();
        let response = serve(service, &parts, rel).await;
        let (status, headers) = (response.status(), response.headers().clone());
        let body = response.into_body().collect().await;
        let body = body.unwrap_or_else(|e| panic!("{method} {rel} {status} {headers:?}: {e}"));
        (status, headers, body.to_bytes().to_vec())
    }

    /// `ServeDir` reading the pinned entry answers as it does looking the name up itself: a
    /// file, a type whose name has capitals, `HEAD`, a `Range`, one past the end, the
    /// conditionals, an in-tree link, a directory with and without its slash, and a `..` it
    /// refuses.
    #[tokio::test]
    async fn the_pinned_entry_is_served_as_the_name_was() {
        let web =
            std::fs::canonicalize(crate::http::testing::tempfile_dir("selkies-web-pin-")).unwrap();
        std::fs::write(web.join("index.html"), "<html>").unwrap();
        std::fs::write(web.join("core.js"), "let core = 1;").unwrap();
        std::fs::write(web.join("macro.docm"), vec![7u8; 4096]).unwrap();
        std::fs::create_dir_all(web.join("sub")).unwrap();
        #[cfg(target_os = "linux")]
        std::os::unix::fs::symlink("core.js", web.join("alias.js")).unwrap();
        #[cfg(windows)]
        std::fs::copy(web.join("core.js"), web.join("alias.js")).unwrap();
        let plain = || ServeDir::new(&web).append_index_html_on_directories(false);
        let (_, first, _) = answer(plain(), &Method::GET, "core.js", &[]).await;
        let etag = first.get("etag").unwrap().to_str().unwrap().to_string();
        let modified = first
            .get("last-modified")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let unmodified = [("if-unmodified-since", "Thu, 01 Jan 1970 00:00:00 GMT")];
        type Case<'a> = (&'a str, Method, Vec<(&'a str, &'a str)>);
        let cases: Vec<Case> = vec![
            ("core.js", Method::GET, vec![]),
            ("core.js", Method::HEAD, vec![]),
            ("core.js", Method::GET, vec![("range", "bytes=2-5")]),
            ("core.js", Method::GET, vec![("range", "bytes=999-")]),
            ("core.js", Method::GET, vec![("if-none-match", &etag)]),
            (
                "core.js",
                Method::GET,
                vec![("if-modified-since", &modified)],
            ),
            ("core.js", Method::GET, unmodified.to_vec()),
            ("macro.docm", Method::GET, vec![]),
            ("alias.js", Method::GET, vec![]),
            ("sub", Method::GET, vec![]),
            ("sub/", Method::GET, vec![]),
            ("sub/../core.js", Method::GET, vec![]),
        ];
        for (rel, method, headers) in &cases {
            assert!(resolves_inside(&web, rel), "{rel}");
            let pinned = pin_inside(&web, rel).expect("pinned");
            let pinned = ServeDir::with_backend(&web, PinnedEntry(Arc::new(pinned)))
                .append_index_html_on_directories(false);
            assert_eq!(
                answer(pinned, method, rel, headers).await,
                answer(plain(), method, rel, headers).await,
                "{method} {rel} {headers:?}"
            );
        }
        std::fs::remove_dir_all(&web).unwrap();
    }
}
