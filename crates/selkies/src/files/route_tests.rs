/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The route cases of the confinement rules, the index's parent link, and printing, driven through
//! the router under a fixed auth.

use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::http::{Method, StatusCode};
use serde_json::Value as Json;

use super::testing::{Recorder, Who, call, get, json, scratch, state};

fn names(body: &Json) -> Vec<String> {
    body["entries"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|e| e["name"].as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn zip_entries(bytes: &[u8]) -> Vec<(String, u32)> {
    let mut archive = match zip::ZipArchive::new(std::io::Cursor::new(bytes)) {
        Ok(a) => a,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).unwrap();
        out.push((
            entry.name().unwrap().to_string(),
            entry.unix_mode().unwrap_or(0) & 0o7777,
        ));
    }
    out.sort();
    out
}

#[tokio::test]
async fn browse_mkdir_upload_and_zip_hold_to_the_root() {
    let root = scratch("selkies-confinement");
    let recorder = Arc::new(Recorder::default());
    let server = state(&root, recorder.clone());
    std::fs::create_dir_all(root.join("real")).unwrap();
    std::fs::write(root.join("real/plain.txt"), b"payload").unwrap();
    symlink("real", root.join("docs")).unwrap();
    std::fs::write(root.join("plain.txt"), b"payload").unwrap();
    std::fs::create_dir_all(root.join("missing/deep")).unwrap();
    let outside = root.parent().unwrap().to_path_buf();

    let (status, _, _) = get(&server, Who::Viewer, "/file-manager/browse", &[]).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "browse: a viewer is refused the listing"
    );
    let (status, _, body) = get(&server, Who::Controller, "/file-manager/browse", &[]).await;
    let listed = names(&json(&body));
    assert_eq!(status, StatusCode::OK);
    for expected in ["real", "docs", "plain.txt", "missing"] {
        assert!(
            listed.iter().any(|n| n == expected),
            "browse: the root lists {expected}: {listed:?}"
        );
    }
    let (status, _, body) = get(
        &server,
        Who::Controller,
        "/file-manager/browse?path=docs",
        &[],
    )
    .await;
    assert_eq!(
        (status, names(&json(&body))),
        (StatusCode::OK, vec!["plain.txt".to_string()]),
        "an in-tree link lists"
    );
    let (status, _, _) = get(
        &server,
        Who::Controller,
        "/file-manager/browse?path=plain.txt",
        &[],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "browse: a file is not a directory"
    );
    let (status, _, _) = get(
        &server,
        Who::Controller,
        "/file-manager/browse?path=../..",
        &[],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "browse: a traversal is refused"
    );
    let (status, _, _) = get(
        &server,
        Who::Controller,
        "/file-manager/browse?path=real%00x",
        &[],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "browse: a NUL byte is refused, not a 500"
    );
    let (status, _, body) = get(
        &server,
        Who::Controller,
        "/file-manager/browse?path=.//real/",
        &[],
    )
    .await;
    let body = json(&body);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["path"], "real", "entry paths are the normalized ones");
    assert_eq!(body["entries"][0]["path"], "real/plain.txt");

    let mkdir = |who: Who, path: &str, extra: Vec<(&'static str, &'static str)>| {
        let server = server.clone();
        let body = format!("{{\"path\": {}}}", serde_json::to_string(path).unwrap());
        async move {
            let mut headers = vec![("content-type", "application/json")];
            headers.extend(extra);
            call(
                &server,
                who,
                Method::POST,
                "/file-manager/mkdir",
                &headers,
                Body::from(body),
            )
            .await
            .0
        }
    };
    assert_eq!(
        mkdir(Who::Controller, "", vec![]).await,
        StatusCode::BAD_REQUEST,
        "mkdir: an empty path is refused"
    );
    assert_eq!(
        mkdir(Who::Controller, "sub dir/..", vec![]).await,
        StatusCode::BAD_REQUEST,
        "mkdir: a root spelling"
    );
    assert_eq!(
        mkdir(Who::Viewer, "viewer-dir", vec![]).await,
        StatusCode::FORBIDDEN,
        "mkdir: a viewer is refused"
    );
    assert_eq!(
        mkdir(Who::Controller, "deep/nested/dir", vec![]).await,
        StatusCode::OK
    );
    assert!(
        root.join("deep/nested/dir").is_dir(),
        "mkdir: the missing intermediates are made with the leaf"
    );
    assert_eq!(
        mkdir(Who::Controller, "deep/nested/dir", vec![]).await,
        StatusCode::CONFLICT,
        "one that exists"
    );
    assert_eq!(
        mkdir(Who::Controller, "plain.txt/below", vec![]).await,
        StatusCode::CONFLICT,
        "a file in the way"
    );
    assert_eq!(
        mkdir(
            Who::Controller,
            "cross-site-dir",
            vec![("sec-fetch-site", "cross-site")]
        )
        .await,
        StatusCode::FORBIDDEN,
        "mkdir: another site's page is refused"
    );
    assert!(!root.join("cross-site-dir").exists());
    symlink(&outside, root.join("away")).unwrap();
    assert_eq!(
        mkdir(Who::Controller, "away/evil", vec![]).await,
        StatusCode::BAD_REQUEST,
        "a link out of the tree"
    );
    assert!(
        !outside.join("evil").exists(),
        "mkdir: the creation did not follow the link out"
    );

    let payload = b"plain upload bytes".to_vec();
    let (status, _, _) = call(
        &server,
        Who::Controller,
        Method::POST,
        "/upload",
        &[("x-upload-path", "up%20dir/file.bin")],
        Body::from(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        std::fs::read(root.join("up dir/file.bin")).unwrap(),
        payload,
        "upload: a plain body lands under its name"
    );
    let (status, _, _) = call(
        &server,
        Who::Controller,
        Method::POST,
        "/upload",
        &[("x-upload-path", "away/evil.bin")],
        Body::from("x"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "upload: a link out of the tree is refused"
    );
    assert!(!outside.join("evil.bin").exists());
    let (status, _, _) = call(
        &server,
        Who::Viewer,
        Method::POST,
        "/upload",
        &[("x-upload-path", "viewer.bin")],
        Body::from("x"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "upload: a viewer is refused");

    let (head, tail) = (b"hello ".to_vec(), b"world!!".to_vec());
    let total = (head.len() + tail.len()).to_string();
    let (status, _, body) = call(
        &server,
        Who::Controller,
        Method::POST,
        "/upload",
        &[
            ("x-upload-path", "chunked.bin"),
            ("x-upload-id", "t1"),
            ("x-upload-offset", "0"),
            ("x-upload-total", &total),
        ],
        Body::from(head.clone()),
    )
    .await;
    assert_eq!(
        (status, json(&body)["complete"].as_bool()),
        (StatusCode::OK, Some(false)),
        "the first slice is banked"
    );
    let offset = head.len().to_string();
    let (status, _, _) = call(
        &server,
        Who::Controller,
        Method::POST,
        "/upload",
        &[
            ("x-upload-path", "chunked.bin"),
            ("x-upload-id", "t1"),
            ("x-upload-offset", &offset),
            ("x-upload-total", &total),
            ("x-upload-final", "1"),
        ],
        Body::from(tail.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        std::fs::read(root.join("chunked.bin")).unwrap(),
        [head, tail].concat(),
        "the final slice renames the staged file"
    );

    let (status, _, archived) =
        get(&server, Who::Controller, "/file-manager/zip?path=real", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        archived.starts_with(b"PK") && zip_entries(&archived).iter().any(|(n, _)| n == "plain.txt"),
        "zip: one archive"
    );
    let (status, headers, _) = get(
        &server,
        Who::Controller,
        "/file-manager/zip?path=real",
        &[("range", "bytes=3-")],
    )
    .await;
    assert_eq!(
        (status, headers.get("allow").map(|v| v.to_str().unwrap())),
        (StatusCode::METHOD_NOT_ALLOWED, Some("GET"))
    );
    let (status, _, _) = get(&server, Who::Controller, "/file-manager/zip", &[]).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "zip: the root itself is refused"
    );
    let (status, _, archived) =
        get(&server, Who::Controller, "/file-manager/zip?path=docs", &[]).await;
    assert!(
        status == StatusCode::OK && archived.starts_with(b"PK"),
        "zip: an in-tree link is followed"
    );
    let (status, _, _) = get(&server, Who::Viewer, "/file-manager/zip?path=real", &[]).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "zip: a viewer is refused the archive"
    );
    let (status, _, _) = get(
        &server,
        Who::Controller,
        "/file-manager/zip?path=real",
        &[("sec-fetch-site", "cross-site")],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "zip: another site's page is refused before anything is packed"
    );
    let (status, _, _) = get(
        &server,
        Who::Controller,
        "/file-manager/zip?path=plain.txt",
        &[],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "zip: a file rather than a folder is not found"
    );

    let secret_file = outside.join("zip-outside.txt");
    std::fs::write(&secret_file, b"OUTSIDE-SECRET").unwrap();
    symlink(&secret_file, root.join("real/out-link")).unwrap();
    symlink("plain.txt", root.join("real/in-link")).unwrap();
    nix::unistd::mkfifo(
        &root.join("real/pipe"),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .unwrap();
    std::fs::write(root.join("real/old.txt"), b"old").unwrap();
    std::fs::File::options()
        .write(true)
        .open(root.join("real/old.txt"))
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    let (status, _, archived) =
        get(&server, Who::Controller, "/file-manager/zip?path=real", &[]).await;
    let packed: Vec<String> = zip_entries(&archived).into_iter().map(|(n, _)| n).collect();
    assert_eq!(
        (status, packed),
        (
            StatusCode::OK,
            vec!["old.txt".to_string(), "plain.txt".to_string()]
        ),
        "links and a FIFO out"
    );
    assert!(!archived.windows(14).any(|w| w == b"OUTSIDE-SECRET"));
    for name in ["real/out-link", "real/in-link", "real/pipe", "real/old.txt"] {
        std::fs::remove_file(root.join(name)).unwrap();
    }
    std::fs::remove_file(&secret_file).unwrap();

    let secret = outside.join("listing-outside.bin");
    std::fs::write(&secret, vec![b'x'; 12345]).unwrap();
    symlink(&secret, root.join("out-file")).unwrap();
    symlink(&outside, root.join("out-dir")).unwrap();
    let (status, _, body) = get(&server, Who::Controller, "/file-manager/browse", &[]).await;
    let body = json(&body);
    let entry = |name: &str| {
        body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == name)
            .cloned()
            .unwrap()
    };
    assert_eq!(status, StatusCode::OK);
    assert!(
        entry("out-file")["size"]
            .as_u64()
            .is_some_and(|s| s != 12345),
        "a link out is listed as itself"
    );
    assert_eq!(entry("out-dir")["is_dir"], false);
    assert_eq!(entry("docs")["is_dir"], true);
    std::fs::remove_file(root.join("out-file")).unwrap();
    std::fs::remove_file(root.join("out-dir")).unwrap();
    std::fs::remove_file(&secret).unwrap();

    server.listing_limit.store(1, Ordering::Relaxed);
    let (status, _, _) = get(&server, Who::Controller, "/file-manager/browse", &[]).await;
    server
        .listing_limit
        .store(super::confine::FILE_LISTING_MAX_ENTRIES, Ordering::Relaxed);
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "browse: a folder past the listing bound is refused with 413"
    );

    std::fs::create_dir_all(root.join("line\nbreak")).unwrap();
    let tool = root.join("line\nbreak/tool");
    std::fs::write(&tool, b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o4755)).unwrap();
    let odd = std::ffi::OsString::from_vec_lossless(b"odd-\xff.bin");
    std::fs::write(root.join("line\nbreak").join(&odd), b"odd").unwrap();
    let (status, headers, archived) = get(
        &server,
        Who::Controller,
        "/file-manager/zip?path=line%0Abreak",
        &[],
    )
    .await;
    let modes = zip_entries(&archived);
    assert_eq!(status, StatusCode::OK);
    assert!(
        modes.iter().any(|(n, m)| n == "tool" && *m == 0o755),
        "no set-ID bit rides into the archive: {modes:?}"
    );
    assert!(
        modes.iter().any(|(n, _)| n == "odd-\u{fffd}.bin"),
        "a name that is not UTF-8 is packed: {modes:?}"
    );
    let disposition = headers
        .get("content-disposition")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        disposition.contains("filename=\"line_break.zip\"") && !disposition.contains('\n'),
        "{disposition}"
    );
    std::fs::remove_dir_all(root.join("line\nbreak")).unwrap();

    let long = "n".repeat(300);
    let body = format!("{{\"path\": \"{long}\"}}");
    let (status, _, body) = call(
        &server,
        Who::Controller,
        Method::POST,
        "/file-manager/mkdir",
        &[("content-type", "application/json")],
        Body::from(body),
    )
    .await;
    let message = json(&body)["message"].as_str().unwrap_or("").to_string();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        !message.is_empty() && !message.contains(root.to_str().unwrap()),
        "an error names the failure, not the paths"
    );

    server.archive_entry_limit.store(0, Ordering::Relaxed);
    let (status, _, _) = get(&server, Who::Controller, "/file-manager/zip?path=real", &[]).await;
    server
        .archive_entry_limit
        .store(super::archive::ARCHIVE_MAX_ENTRIES, Ordering::Relaxed);
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "zip: a folder past the bound is refused with 413"
    );

    let events = recorder.events.lock().clone();
    assert!(events.iter().any(|(e, f)| e == "file.upload.end"
        && f["filename"] == "up dir/file.bin"
        && f["size_bytes"] == 18));
    assert!(
        events
            .iter()
            .any(|(e, f)| e == "file.mkdir" && f["filename"] == "deep/nested/dir")
    );
    assert!(
        events
            .iter()
            .any(|(e, f)| e == "file.upload.error" && f["filename"] == "viewer.bin")
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// `std::ffi::OsString` from raw bytes, for a name that is not UTF-8.
trait FromBytes {
    fn from_vec_lossless(bytes: &[u8]) -> std::ffi::OsString;
}

impl FromBytes for std::ffi::OsString {
    fn from_vec_lossless(bytes: &[u8]) -> std::ffi::OsString {
        std::os::unix::ffi::OsStringExt::from_vec(bytes.to_vec())
    }
}

#[tokio::test]
async fn the_index_carries_a_parent_row_below_the_root_alone() {
    let root = scratch("selkies-file-index");
    let server = state(&root, Arc::new(Recorder::default()));
    std::fs::create_dir_all(root.join("sub/inner")).unwrap();
    std::fs::write(root.join("sub/a.txt"), "x").unwrap();
    let parent_rows = |body: &[u8]| {
        String::from_utf8_lossy(body)
            .matches("<a href=\"../\"")
            .count()
    };

    let (status, _, body) = get(&server, Who::Controller, "/files/", &[]).await;
    assert_eq!(status, StatusCode::OK, "root listing answers 200");
    assert_eq!(parent_rows(&body), 0, "root listing has no parent row");
    assert!(
        String::from_utf8_lossy(&body).contains("<a href=\"sub/\">"),
        "root listing shows the subdirectory"
    );

    let (status, _, body) = get(&server, Who::Controller, "/files/sub/", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        parent_rows(&body),
        1,
        "subdirectory listing has exactly one parent row"
    );
    let text = String::from_utf8_lossy(&body);
    assert!(
        text.find("href=\"../\"").unwrap() < text.find("a.txt").unwrap(),
        "parent row precedes the entries"
    );

    let (_, _, body) = get(&server, Who::Controller, "/files/sub/inner/", &[]).await;
    assert_eq!(
        parent_rows(&body),
        1,
        "nested listing has exactly one parent row"
    );

    let (status, headers, _) = get(&server, Who::Controller, "/files/sub?token=abc", &[]).await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    assert_eq!(
        headers.get("location").unwrap(),
        "/api/files/sub/?token=abc",
        "slashless directory redirects to its slash form"
    );

    let (status, _, _) = get(&server, Who::Controller, "/files/..%2f", &[]).await;
    assert!(
        matches!(status, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN),
        "traversal stays refused: {status}"
    );

    let (status, headers, body) = get(&server, Who::Controller, "/files/sub/a.txt", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"x");
    assert!(
        headers
            .get("content-disposition")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("attachment; filename=\"a.txt\"")
    );
    let (status, _, _) = get(&server, Who::Viewer, "/files/", &[]).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_footer_function_is_the_nginx_footers() {
    let body = |text: &str| {
        let start = text.find("function processDirectoryListing()").unwrap();
        let end = text[start..].find("let attempts = 0;").unwrap() + start;
        text[start..end].to_string()
    };
    let nginx = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../web/selkies-web-core/nginx/footer.html"
    ))
    .expect("the nginx footer beside the crate");
    assert_eq!(
        body(&nginx),
        body(super::index_html::FILE_INDEX_FOOTER),
        "both footer copies carry the same function"
    );
}

#[tokio::test]
async fn printed_documents_are_served_once_and_taken_from_the_spool() {
    let root = scratch("selkies-printing-route");
    let recorder = Arc::new(Recorder::default());
    let server = state(&root, recorder.clone());
    let spool = server.print_spool().clone();
    std::fs::create_dir_all(&spool).unwrap();
    server.set_print_watching(true);
    let body: Vec<u8> = [
        b"%PDF-1.4 ".to_vec(),
        (0..2048u32).map(|i| (i % 251) as u8).collect(),
    ]
    .concat();
    std::fs::write(spool.join("Report.pdf"), &body).unwrap();

    let (status, _, _) = call(
        &server,
        Who::Controller,
        Method::HEAD,
        "/print/Report.pdf",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "HEAD answers");
    assert!(
        spool.join("Report.pdf").exists() && recorder.events.lock().is_empty(),
        "without taking the document"
    );
    let (status, headers, got) = get(&server, Who::Controller, "/print/Report.pdf", &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got, body, "the document is served");
    assert_eq!(headers.get("content-type").unwrap(), "application/pdf");
    assert_eq!(headers.get("content-disposition").unwrap(), "inline");
    assert_eq!(
        recorder.events.lock().clone(),
        vec![(
            "print.document".to_string(),
            serde_json::json!({"filename": "Report.pdf", "size_bytes": body.len(), "partial": false})
        )],
        "the audit records it with the bytes served"
    );
    assert!(
        !spool.join("Report.pdf").exists(),
        "a document that went out whole leaves the spool"
    );
    let (status, _, _) = get(&server, Who::Controller, "/print/Report.pdf", &[]).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "and is gone the second time");
    assert!(
        server.pending_print_documents().is_empty(),
        "pending is empty once taken"
    );

    std::fs::write(spool.join("Range.pdf"), &body).unwrap();
    let (status, _, _) = get(
        &server,
        Who::Controller,
        "/print/Range.pdf",
        &[("range", "bytes=0-99")],
    )
    .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        recorder.events.lock().last().cloned(),
        Some((
            "print.document".to_string(),
            serde_json::json!({"filename": "Range.pdf", "size_bytes": 100, "partial": true})
        )),
        "a range is recorded as partial"
    );
    assert!(spool.join("Range.pdf").exists(), "and the document stays");
    assert_eq!(
        server.pending_print_documents(),
        vec![("Range.pdf".to_string(), body.len() as u64)],
        "pending names it"
    );

    let (status, _, body) = get(&server, Who::Viewer, "/print/Range.pdf", &[]).await;
    assert_eq!(
        (status, body.as_slice()),
        (
            StatusCode::FORBIDDEN,
            &b"View-only credentials cannot take printed documents"[..]
        ),
        "view-only credentials are refused"
    );
    let cross_site = [("sec-fetch-site", "cross-site")];
    let (status, _, body) = get(&server, Who::Viewer, "/print/Range.pdf", &cross_site).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::FORBIDDEN, &b"Forbidden origin"[..]),
        "another site's page is refused before the role is read"
    );
    for headers in [
        vec![("sec-fetch-site", "cross-site")],
        vec![("sec-fetch-site", "same-site")],
        vec![
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://elsewhere.example"),
        ],
        vec![("origin", "https://elsewhere.example")],
    ] {
        let (status, _, _) = get(&server, Who::Controller, "/print/Range.pdf", &headers).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "another site's page is refused ({headers:?})"
        );
        assert!(spool.join("Range.pdf").exists());
    }
    let (status, _, _) = call(
        &server,
        Who::Controller,
        Method::HEAD,
        "/print/Range.pdf",
        &[("sec-fetch-site", "same-origin")],
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the session's own page is not");
    for bad in ["..%2FRange.pdf", "notes.txt", ".hidden.pdf", "missing.pdf"] {
        let (status, _, _) = get(&server, Who::Controller, &format!("/print/{bad}"), &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{bad} is not served");
    }
    server.set_print_watching(false);
    assert!(
        server.pending_print_documents().is_empty(),
        "without a watcher nothing is pending"
    );

    let disabled = {
        let config = super::FilesConfig {
            printing_enabled: false,
            ..server.config().clone()
        };
        Arc::new(super::FilesState::new(config, super::Hooks::default()))
    };
    let (status, _, _) = get(&disabled, Who::Controller, "/print/Range.pdf", &[]).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a disabled policy refuses every document"
    );
    let (status, _, body) = get(&disabled, Who::Viewer, "/print/Range.pdf", &[]).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::FORBIDDEN, &b"Forbidden: printing disabled"[..]),
        "a disabled policy is the answer whatever the role"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn recording_status_reports_none_before_any_recording() {
    let root = scratch("selkies-recording-route");
    let server = state(&root, Arc::new(Recorder::default()));
    let (status, _, body) = get(&server, Who::Viewer, "/recording", &[]).await;
    assert_eq!(
        (status, json(&body)["active"].as_bool()),
        (StatusCode::OK, Some(false)),
        "a viewer may read it"
    );
    let (status, _, _) = call(
        &server,
        Who::Viewer,
        Method::POST,
        "/recording",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer cannot record");
    let (status, _, body) = call(
        &server,
        Who::Controller,
        Method::POST,
        "/recording",
        &[],
        Body::from("{\"path\": \"../out.mp4\"}"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        String::from_utf8_lossy(&body),
        "Recording path leaves the file-manager directory"
    );
    let (status, _, body) = call(
        &server,
        Who::Controller,
        Method::POST,
        "/recording",
        &[],
        Body::from("not json"),
    )
    .await;
    assert_eq!(
        (status, String::from_utf8_lossy(&body).into_owned()),
        (StatusCode::BAD_REQUEST, "Body is not JSON".into())
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// A stop the recorder refuses, as it does one of a recording that took no frame, still ends the
/// audio capture that ran for that recording.
#[tokio::test]
async fn a_refused_stop_ends_the_recording_audio() {
    let root = scratch("selkies-recording-audio");
    let server = state(&root, Arc::new(Recorder::default()));
    *server.recording_audio.lock().await = Some(pcmflux::AudioCapture::new());
    let (status, _, _) = call(
        &server,
        Who::Controller,
        Method::DELETE,
        "/recording",
        &[],
        Body::empty(),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(server.recording_audio.lock().await.is_none());
    std::fs::remove_dir_all(&root).unwrap();
}

/// A stop that arrives while a recording starts waits for the start, so it never takes the audio
/// of a recording the recorder does not know yet.
#[tokio::test]
async fn a_stop_waits_for_the_start_in_progress() {
    let root = scratch("selkies-recording-race");
    let server = state(&root, Arc::new(Recorder::default()));
    let starting = server.recording_audio.lock().await;
    let mut stop = Box::pin(call(
        &server,
        Who::Controller,
        Method::DELETE,
        "/recording",
        &[],
        Body::empty(),
    ));
    let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut stop).await;
    assert!(early.is_err(), "the stop answered during the start");
    drop(starting);
    assert_eq!(stop.await.0, StatusCode::CONFLICT);
    std::fs::remove_dir_all(&root).unwrap();
}

/// A recording a request names is an MP4: a name without the extension, with another, or that
/// a link in the tree resolves to another's is refused before anything is made. An MP4's name
/// in any case of the letters goes on to pixelflux, which the test below sees.
#[tokio::test]
async fn a_recording_named_in_a_request_is_an_mp4() {
    let root = scratch("selkies-recording-mp4");
    let server = state(&root, Arc::new(Recorder::default()));
    std::fs::write(root.join("notes.txt"), b"the user's notes").unwrap();
    symlink("notes.txt", root.join("linked.mp4")).unwrap();
    let start = |name: &'static str| {
        let server = server.clone();
        async move {
            let (status, _, body) = call(
                &server,
                Who::Controller,
                Method::POST,
                "/recording",
                &[],
                Body::from(format!("{{\"path\": \"{name}\"}}")),
            )
            .await;
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };
    for name in [
        "take",
        "take.txt",
        "take.mp4.txt",
        ".mp4",
        "sub/.mp4",
        "notes.txt",
        "linked.mp4",
    ] {
        assert_eq!(
            start(name).await,
            (
                StatusCode::BAD_REQUEST,
                "Recording name must end in .mp4".to_string()
            ),
            "{name}"
        );
    }
    let mut made: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    made.sort();
    assert_eq!(made, ["linked.mp4", "notes.txt"], "nothing was made");
    assert_eq!(
        std::fs::read(root.join("notes.txt")).unwrap(),
        b"the user's notes"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
#[ignore = "needs an X display (DISPLAY) for pixelflux to shoot"]
async fn a_screenshot_is_a_png_on_the_audit_trail() {
    let root = scratch("selkies-screenshot-route");
    let recorder = Arc::new(Recorder::default());
    let server = state(&root, recorder.clone());
    let (status, headers, png) = get(&server, Who::Viewer, "/screenshot", &[]).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&png));
    assert_eq!(headers.get("content-type").unwrap(), "image/png");
    assert!(png.starts_with(b"\x89PNG"));
    let events = recorder.events.lock().clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, "screenshot");
    assert_eq!(events[0].1["display"], "primary");
    assert_eq!(events[0].1["role"], "viewer");
    assert_eq!(events[0].1["size_bytes"].as_u64(), Some(png.len() as u64));
    std::fs::remove_dir_all(&root).unwrap();
}

/// Every route that takes a path, given one that leaves the root: absolute, by `..`, through a
/// link out of the tree, and by `..` past a directory that does not exist yet, which the
/// filesystem resolves differently once it does. Each is refused, or confined to a path
/// under the root, and nothing outside it is written, served, or taken.
#[tokio::test]
async fn a_path_out_of_the_root_is_refused_or_confined_by_every_route() {
    let root = scratch("selkies-escape");
    let outside = scratch("selkies-escape-outside");
    std::fs::write(outside.join("secret.txt"), b"OUTSIDE-SECRET").unwrap();
    std::fs::write(outside.join("secret.pdf"), b"%PDF OUTSIDE-SECRET").unwrap();
    let listing = |dir: &std::path::Path| {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = listing(&outside);
    let catalog = root.join("catalog");
    std::fs::create_dir_all(catalog.join("img")).unwrap();
    std::fs::write(catalog.join("metadata.yml"), "include: []\n").unwrap();
    let server = {
        let base = state(&root, Arc::new(Recorder::default()));
        let config = super::FilesConfig {
            apps_catalog: crate::settings::AppsCatalog::File(
                catalog.join("metadata.yml").to_string_lossy().into_owned(),
            ),
            ..base.config().clone()
        };
        Arc::new(super::FilesState::new(config, super::Hooks::default()))
    };
    let spool = server.print_spool().clone();
    std::fs::create_dir_all(&spool).unwrap();
    symlink(&outside, root.join("away")).unwrap();
    symlink(outside.join("secret.pdf"), spool.join("out.pdf")).unwrap();
    symlink(outside.join("secret.txt"), catalog.join("img/out.svg")).unwrap();

    let name = outside.file_name().unwrap().to_str().unwrap().to_string();
    let absolute = outside.to_str().unwrap().to_string();
    let up = format!("../{name}");
    let enc = |s: &str| {
        percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
    };
    let leaked = |body: &[u8]| body.windows(14).any(|w| w == b"OUTSIDE-SECRET");

    for (rel, how) in [
        (format!("{absolute}/evil"), "absolute"),
        (format!("{up}/evil"), "traversal"),
        ("away/evil".to_string(), "a link out"),
        (
            format!("gone/../{up}/evil"),
            "traversal past a missing directory",
        ),
    ] {
        let (status, _, _) = call(
            &server,
            Who::Controller,
            Method::POST,
            "/upload",
            &[("x-upload-path", &enc(&rel))],
            Body::from("x"),
        )
        .await;
        assert!(
            status == StatusCode::BAD_REQUEST || root.join(rel.trim_start_matches('/')).is_file(),
            "upload, {how}: refused or written under the root ({status})"
        );
        let body = format!(
            "{{\"path\": {}}}",
            serde_json::to_string(&format!("{rel}-dir")).unwrap()
        );
        let (status, _, _) = call(
            &server,
            Who::Controller,
            Method::POST,
            "/file-manager/mkdir",
            &[("content-type", "application/json")],
            Body::from(body),
        )
        .await;
        assert!(
            status == StatusCode::BAD_REQUEST
                || root
                    .join(format!("{}-dir", rel.trim_start_matches('/')))
                    .is_dir(),
            "mkdir, {how}: refused or made under the root ({status})"
        );
        let dir = rel.trim_end_matches("/evil");
        let (status, _, body) = get(
            &server,
            Who::Controller,
            &format!("/file-manager/browse?path={}", enc(dir)),
            &[],
        )
        .await;
        assert!(
            !names(&json(&body)).iter().any(|n| n.starts_with("secret")),
            "browse, {how}: the outside directory is not listed ({status})"
        );
        let (status, _, body) = get(
            &server,
            Who::Controller,
            &format!("/file-manager/zip?path={}", enc(dir)),
            &[],
        )
        .await;
        assert!(
            !leaked(&body),
            "zip, {how}: nothing from outside is packed ({status})"
        );
        let (status, _, body) = get(
            &server,
            Who::Controller,
            &format!("/files/{}", enc(&format!("{dir}/secret.txt"))),
            &[],
        )
        .await;
        assert!(
            status != StatusCode::OK && !leaked(&body),
            "files, {how}: nothing from outside is served ({status})"
        );
        let (status, _, body) = call(
            &server,
            Who::Controller,
            Method::POST,
            "/recording",
            &[],
            Body::from(format!(
                "{{\"path\": {}}}",
                serde_json::to_string(&format!("{rel}.mp4")).unwrap()
            )),
        )
        .await;
        assert_eq!(
            (status, String::from_utf8_lossy(&body).into_owned()),
            (
                StatusCode::BAD_REQUEST,
                "Recording path leaves the file-manager directory".into()
            ),
            "recording, {how}"
        );
    }
    for name in [
        enc(&format!("{absolute}/secret.pdf")),
        enc(&format!("{up}/secret.pdf")),
        "out.pdf".to_string(),
    ] {
        let (status, _, body) = get(&server, Who::Controller, &format!("/print/{name}"), &[]).await;
        assert!(
            status == StatusCode::NOT_FOUND && !leaked(&body),
            "print: {name} is not served ({status})"
        );
        let (status, _, body) =
            get(&server, Who::Controller, &format!("/apps/img/{name}"), &[]).await;
        assert!(
            status == StatusCode::NOT_FOUND && !leaked(&body),
            "icon: {name} is not served ({status})"
        );
    }
    let (status, _, body) = get(&server, Who::Controller, "/apps/img/out.svg", &[]).await;
    assert!(
        status == StatusCode::NOT_FOUND && !leaked(&body),
        "icon: a link out of the image directory is not served ({status})"
    );
    assert_eq!(
        listing(&outside),
        before,
        "nothing outside the root was written or taken"
    );
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::remove_dir_all(&outside).unwrap();
}

/// Arm a swap of `at` for a link to `to` right after the next check resolves `at`, the instant a
/// concurrent writer races for; what `at` named moves aside first.
fn swap_after_check(at: &std::path::Path, to: &std::path::Path) {
    let (at, to) = (at.to_path_buf(), to.to_path_buf());
    super::confine::seam::arm(&at.clone(), move || {
        let mut aside = at.clone().into_os_string();
        aside.push(".moved");
        std::fs::rename(&at, &aside).unwrap();
        symlink(&to, &at).unwrap();
    });
}

/// A state for `root` whose catalog is `root/catalog/metadata.yml`, its transfers capped at
/// `limit_mbps` (0 for none), auditing into `recorder`.
fn with_catalog(
    root: &std::path::Path,
    limit_mbps: f64,
    recorder: Arc<Recorder>,
) -> Arc<super::FilesState> {
    let catalog = root.join("catalog");
    std::fs::create_dir_all(catalog.join("img")).unwrap();
    std::fs::write(catalog.join("metadata.yml"), "include: []\n").unwrap();
    let base = state(root, recorder.clone());
    let config = super::FilesConfig {
        apps_catalog: crate::settings::AppsCatalog::File(
            catalog.join("metadata.yml").to_string_lossy().into_owned(),
        ),
        file_transfer_limit_mbps: limit_mbps,
        ..base.config().clone()
    };
    Arc::new(super::FilesState::new(
        config,
        super::Hooks {
            audit: Some(recorder),
            ..super::Hooks::default()
        },
    ))
}

/// A name swapped for a link out of the root between a route's check and its act: the file
/// download (paced, and the plain file response a `Range`, a `HEAD`, or an uncapped transfer
/// gets), the index listing, a printed document, and a catalog icon act on what the check
/// resolved or on nothing, never on what the link leads to.
#[tokio::test]
async fn a_name_swapped_after_the_check_is_not_followed() {
    let root = scratch("selkies-swap");
    let outside = scratch("selkies-swap-outside");
    std::fs::write(outside.join("secret.txt"), b"OUTSIDE-SECRET").unwrap();
    std::fs::create_dir_all(outside.join("listed")).unwrap();
    std::fs::write(outside.join("listed/OUTSIDE-SECRET.txt"), b"x").unwrap();
    let leaked = |body: &[u8]| body.windows(14).any(|w| w == b"OUTSIDE-SECRET");
    let recorder = Arc::new(Recorder::default());
    let uncapped = with_catalog(&root, 0.0, recorder.clone());
    let capped = with_catalog(&root, 1000.0, recorder.clone());
    let secret = outside.join("secret.txt");
    let mut followed = Vec::new();

    let downloads = [
        (&uncapped, Method::GET, None, "a plain GET"),
        (
            &uncapped,
            Method::GET,
            Some(("range", "bytes=0-")),
            "a Range",
        ),
        (&uncapped, Method::HEAD, None, "a HEAD"),
        (&capped, Method::GET, None, "a paced GET"),
    ];
    for (n, (server, method, header, how)) in downloads.into_iter().enumerate() {
        let name = format!("doc-{n}.txt");
        std::fs::write(root.join(&name), b"inside").unwrap();
        swap_after_check(&root.join(&name), &secret);
        let headers: Vec<_> = header.into_iter().collect();
        let (status, response, body) = call(
            server,
            Who::Controller,
            method.clone(),
            &format!("/files/{name}"),
            &headers,
            Body::empty(),
        )
        .await;
        let answer = if method == Method::HEAD {
            &b""[..]
        } else {
            b"Not Found"
        };
        if (status, body.as_slice()) != (StatusCode::NOT_FOUND, answer) {
            followed.push(format!(
                "files, {how}: {status}, {:?} bytes, leaked: {}",
                response.get("content-length"),
                leaked(&body)
            ));
        }
    }

    std::fs::create_dir_all(root.join("folder")).unwrap();
    std::fs::write(root.join("folder/inside.txt"), b"x").unwrap();
    swap_after_check(&root.join("folder"), &outside.join("listed"));
    let (status, _, body) = get(&uncapped, Who::Controller, "/files/folder/", &[]).await;
    if status != StatusCode::NOT_FOUND || leaked(&body) {
        followed.push(format!(
            "files, a listing: {status}, leaked: {}",
            leaked(&body)
        ));
    }

    let spool = uncapped.print_spool().clone();
    std::fs::create_dir_all(&spool).unwrap();
    std::fs::write(spool.join("doc.pdf"), b"%PDF inside").unwrap();
    swap_after_check(&spool.join("doc.pdf"), &secret);
    let (status, _, body) = get(&uncapped, Who::Controller, "/print/doc.pdf", &[]).await;
    if status != StatusCode::NOT_FOUND || leaked(&body) {
        followed.push(format!("print: {status}, leaked: {}", leaked(&body)));
    }

    let img = root.join("catalog/img");
    std::fs::write(img.join("icon.svg"), b"<svg/>").unwrap();
    swap_after_check(&img.join("icon.svg"), &secret);
    let (status, _, body) = get(&uncapped, Who::Controller, "/apps/img/icon.svg", &[]).await;
    if status != StatusCode::NOT_FOUND || leaked(&body) {
        followed.push(format!("icon: {status}, leaked: {}", leaked(&body)));
    }

    assert_eq!(
        followed,
        Vec::<String>::new(),
        "each route refuses the link swapped in"
    );
    assert_eq!(
        recorder.events.lock().clone(),
        Vec::new(),
        "nothing was handed out"
    );
    assert_eq!(std::fs::read(&secret).unwrap(), b"OUTSIDE-SECRET");
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::remove_dir_all(&outside).unwrap();
}

/// A recording's folder swapped for a link out of the root between the check and the open: no
/// file is created through the link, while the same request unswapped creates its file in the
/// folder. pixelflux refuses a recording before it creates the file where no capture backend is
/// set, so the test needs `DISPLAY` named; an X11 capture of a display that does not answer
/// fails after the file is created, which is the act under test.
#[tokio::test]
#[ignore = "needs DISPLAY set (any value): pixelflux's X11 recorder creates the file before it connects"]
async fn a_recording_folder_swapped_after_the_check_is_not_followed() {
    let root = scratch("selkies-swap-recording");
    let outside = scratch("selkies-swap-recording-outside");
    let server = state(&root, Arc::new(Recorder::default()));
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let record = |name: &'static str, made: std::path::PathBuf| {
        let server = server.clone();
        async move {
            let body = format!("{{\"path\": \"sub/{name}\"}}");
            let (status, _, _) = call(
                &server,
                Who::Controller,
                Method::POST,
                "/recording",
                &[],
                Body::from(body),
            )
            .await;
            // A recording stopped before a frame removes its file, so it is looked for first.
            let exists = made.exists();
            if status == StatusCode::OK {
                call(
                    &server,
                    Who::Controller,
                    Method::DELETE,
                    "/recording",
                    &[],
                    Body::empty(),
                )
                .await;
            }
            (status, exists)
        }
    };
    let (status, exists) = record("first.mp4", root.join("sub/first.mp4")).await;
    assert!(
        exists,
        "unswapped, the recording is created in the folder ({status})"
    );
    super::confine::seam::arm(&root.join("sub/take.mp4"), {
        let root = root.clone();
        let outside = outside.clone();
        move || {
            std::fs::rename(root.join("sub"), root.join("sub.moved")).unwrap();
            symlink(&outside, root.join("sub")).unwrap();
        }
    });
    let (status, through) = record("take.mp4", outside.join("take.mp4")).await;
    assert!(
        root.join("sub").is_symlink() && !through && !outside.join("take.mp4").exists(),
        "no recording was created through the link ({status})"
    );
    std::fs::remove_dir_all(&root).unwrap();
    std::fs::remove_dir_all(&outside).unwrap();
}

/// A recording onto a name already taken leaves that file as it was, whether or not the start
/// goes on to fail: with uploads off, a recording named after a document empties nothing, and
/// one named after an earlier take is made at the next free name. As in the test above,
/// pixelflux refuses before it creates anything where no capture backend is set, so `DISPLAY`
/// has to name one that does not answer: the start fails after its file is made.
#[tokio::test]
#[ignore = "needs DISPLAY set (any value): pixelflux's X11 recorder creates the file before it connects"]
async fn a_recording_never_replaces_a_file_already_there() {
    let root = scratch("selkies-recording-kept");
    let config = super::FilesConfig {
        file_manager_path: root.to_string_lossy().into_owned(),
        uploads: false,
        downloads: true,
        ..super::FilesConfig::default()
    };
    let server = Arc::new(super::FilesState::new(config, super::Hooks::default()));
    std::fs::write(root.join("notes.txt"), b"the user's notes").unwrap();
    std::fs::write(root.join("take.mp4"), b"an earlier take").unwrap();
    for (name, refused) in [
        ("notes.txt", StatusCode::BAD_REQUEST),
        ("take.mp4", StatusCode::CONFLICT),
        ("Other.MP4", StatusCode::CONFLICT),
    ] {
        let (status, _, body) = call(
            &server,
            Who::Controller,
            Method::POST,
            "/recording",
            &[],
            Body::from(format!("{{\"path\": \"{name}\"}}")),
        )
        .await;
        assert_eq!(
            status,
            refused,
            "{name}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    assert_eq!(
        std::fs::read(root.join("notes.txt")).unwrap(),
        b"the user's notes"
    );
    assert_eq!(
        std::fs::read(root.join("take.mp4")).unwrap(),
        b"an earlier take"
    );
    assert!(
        root.join("take-2.mp4").exists()
            && root.join("Other.MP4").exists()
            && !root.join("notes-2.txt").exists(),
        "each start made its file, at the next free name where the one asked for is taken, and \
         the refused one made none"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// The status and headers `ServeFile` answers for `path` itself, from a handler as the routes
/// answer.
async fn serve_file_on(
    path: &std::path::Path,
    method: Method,
    headers: &[(&str, &str)],
) -> (StatusCode, axum::http::HeaderMap) {
    use tower::ServiceExt;
    let mut request = axum::http::Request::builder().method(method).uri("/");
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    let path = path.to_path_buf();
    let app = axum::Router::new().fallback(move |request: axum::extract::Request| async move {
        let served = tower_http::services::ServeFile::new(&path).oneshot(request);
        served.await.unwrap().map(Body::new)
    });
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    (response.status(), response.headers().clone())
}

/// The download, print, and icon routes answer as the file response on the resolved path does:
/// a type whose name has capitals, a `HEAD`, a `Range`, one past the end, and the conditionals
/// carry its status and headers. An in-tree link downloads under its target's name with the
/// request's on the audit trail, paced or not, and a printed document linked to another in the
/// spool takes that one. A file that cannot be read, a folder that can be searched but not
/// read, a FIFO, and a dangling link get the answers they get by path.
#[tokio::test]
async fn downloads_answer_as_the_file_response_on_the_resolved_path() {
    let root = scratch("selkies-parity");
    let recorder = Arc::new(Recorder::default());
    let uncapped = with_catalog(&root, 0.0, recorder.clone());
    let capped = with_catalog(&root, 1000.0, recorder.clone());
    let doc: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(root.join("macro.docm"), &doc).unwrap();
    // One file under both names, so the two routes carry the same modification time in an ETag.
    std::fs::hard_link(root.join("macro.docm"), root.join("catalog/img/macro.docm")).unwrap();

    let (_, first) = serve_file_on(&root.join("macro.docm"), Method::GET, &[]).await;
    let etag = first.get("etag").unwrap().to_str().unwrap().to_string();
    let modified = first
        .get("last-modified")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let cases: Vec<(Method, Vec<(&str, &str)>)> = vec![
        (Method::GET, vec![]),
        (Method::HEAD, vec![]),
        (Method::GET, vec![("range", "bytes=2-5")]),
        (Method::GET, vec![("range", "bytes=999999-")]),
        (Method::GET, vec![("if-none-match", &etag)]),
        (Method::GET, vec![("if-modified-since", &modified)]),
        (
            Method::GET,
            vec![("if-unmodified-since", "Thu, 01 Jan 1970 00:00:00 GMT")],
        ),
    ];
    for (method, headers) in &cases {
        let expected = serve_file_on(&root.join("macro.docm"), method.clone(), headers).await;
        let (status, mut got, _) = call(
            &uncapped,
            Who::Controller,
            method.clone(),
            "/files/macro.docm",
            headers,
            Body::empty(),
        )
        .await;
        got.remove("content-disposition");
        assert_eq!((status, got), expected, "files: {method} {headers:?}");
        let (status, got, _) = call(
            &uncapped,
            Who::Controller,
            method.clone(),
            "/apps/img/macro.docm",
            headers,
            Body::empty(),
        )
        .await;
        assert_eq!((status, got), expected, "icon: {method} {headers:?}");
    }
    let (_, headers, _) = get(&uncapped, Who::Controller, "/files/macro.docm", &[]).await;
    assert_eq!(
        headers.get("content-type").unwrap(),
        "application/vnd.ms-word.document.macroEnabled.12"
    );

    std::fs::create_dir_all(root.join("real")).unwrap();
    std::fs::write(root.join("real/plain.txt"), b"payload").unwrap();
    symlink("real/plain.txt", root.join("link.txt")).unwrap();
    for server in [&uncapped, &capped] {
        let (status, headers, body) = get(server, Who::Controller, "/files/link.txt", &[]).await;
        assert_eq!((status, body.as_slice()), (StatusCode::OK, &b"payload"[..]));
        assert!(
            headers
                .get("content-disposition")
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("attachment; filename=\"plain.txt\""),
            "an in-tree link is offered under its target's name"
        );
        assert_eq!(
            recorder.events.lock().last().cloned(),
            Some((
                "file.download".to_string(),
                serde_json::json!({"filename": "link.txt", "size_bytes": 7, "partial": false})
            ))
        );
    }

    // A connection reads as much as the length says and not on to the end; one that is cut has
    // no whole file to record.
    use http_body_util::BodyExt;
    for (taken, recorded) in [(7, true), (0, false)] {
        recorder.events.lock().clear();
        let who = Who::Controller;
        let none = axum::body::Body::empty();
        let answer =
            super::testing::send(&capped, who, Method::GET, "/files/link.txt", &[], none).await;
        let mut body = answer.into_body();
        let mut had = 0;
        while had < taken {
            had += body
                .frame()
                .await
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap()
                .len();
        }
        drop(body);
        assert_eq!(
            recorder.events.lock().len(),
            usize::from(recorded),
            "{taken}"
        );
    }

    let spool = uncapped.print_spool().clone();
    std::fs::create_dir_all(&spool).unwrap();
    std::fs::write(spool.join("b.pdf"), b"%PDF target").unwrap();
    symlink("b.pdf", spool.join("a.pdf")).unwrap();
    let (status, _, body) = get(&uncapped, Who::Controller, "/print/a.pdf", &[]).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, &b"%PDF target"[..])
    );
    assert_eq!(
        recorder.events.lock().last().cloned(),
        Some((
            "print.document".to_string(),
            serde_json::json!({"filename": "a.pdf", "size_bytes": 11, "partial": false})
        ))
    );
    assert!(
        !spool.join("b.pdf").exists() && spool.join("a.pdf").is_symlink(),
        "the document the link resolved to is the one taken"
    );

    symlink("nowhere", root.join("dangling")).unwrap();
    let (status, _, body) = get(&uncapped, Who::Controller, "/files/dangling", &[]).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::NOT_FOUND, &b"Not Found"[..])
    );
    nix::unistd::mkfifo(
        &root.join("pipe"),
        nix::sys::stat::Mode::from_bits_truncate(0o600),
    )
    .unwrap();
    let (status, _, _) = get(&uncapped, Who::Controller, "/files/pipe", &[]).await;
    assert_eq!(status, StatusCode::MOVED_PERMANENTLY);
    let (status, _, body) = get(&uncapped, Who::Controller, "/files/pipe/", &[]).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::INTERNAL_SERVER_ERROR, &b"Not a directory"[..])
    );

    if !nix::unistd::geteuid().is_root() {
        let mode = |path: &std::path::Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        std::fs::write(root.join("locked.txt"), b"locked").unwrap();
        mode(&root.join("locked.txt"), 0o000);
        for (method, answer) in [(Method::GET, &b"Not Found"[..]), (Method::HEAD, b"")] {
            let (status, _, body) = call(
                &uncapped,
                Who::Controller,
                method.clone(),
                "/files/locked.txt",
                &[],
                Body::empty(),
            )
            .await;
            assert_eq!(
                (status, body.as_slice()),
                (StatusCode::FORBIDDEN, answer),
                "files: {method} of a file that cannot be read"
            );
        }
        std::fs::write(spool.join("locked.pdf"), b"%PDF locked").unwrap();
        mode(&spool.join("locked.pdf"), 0o000);
        std::fs::write(root.join("catalog/img/locked.svg"), b"<svg/>").unwrap();
        mode(&root.join("catalog/img/locked.svg"), 0o000);
        for uri in ["/print/locked.pdf", "/apps/img/locked.svg"] {
            let (status, _, _) = call(
                &uncapped,
                Who::Controller,
                Method::HEAD,
                uri,
                &[],
                Body::empty(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{uri}: HEAD reads no bytes");
            let (status, _, body) = get(&uncapped, Who::Controller, uri, &[]).await;
            assert_eq!(
                (status, body.as_slice()),
                (StatusCode::NOT_FOUND, &b""[..]),
                "{uri}: GET of a file that cannot be read"
            );
        }
        assert!(spool.join("locked.pdf").exists());
        std::fs::create_dir_all(root.join("search-only")).unwrap();
        std::fs::write(root.join("search-only/inner.txt"), b"inner").unwrap();
        mode(&root.join("search-only"), 0o311);
        let (status, _, body) = get(
            &uncapped,
            Who::Controller,
            "/files/search-only/inner.txt",
            &[],
        )
        .await;
        assert_eq!(
            (status, body.as_slice()),
            (StatusCode::OK, &b"inner"[..]),
            "a folder that can be searched but not read"
        );
        let (status, _, body) = get(&uncapped, Who::Controller, "/files/search-only/", &[]).await;
        assert_eq!(
            (status, body.as_slice()),
            (StatusCode::FORBIDDEN, &b"Permission Denied"[..])
        );
        mode(&root.join("search-only"), 0o755);
    }
    std::fs::remove_dir_all(&root).unwrap();
}

/// Files under `root` other than `keep`: the staging files a transfer left behind.
fn leftovers(root: &std::path::Path, keep: &[&str]) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !keep.contains(&n.as_str()))
        .collect();
    names.sort();
    names
}

/// A body that sends `head` and then never ends, as a client whose connection stalls mid-body.
fn stalled_body(head: &'static [u8]) -> Body {
    let first =
        futures::stream::once(
            async move { Ok::<_, std::io::Error>(bytes::Bytes::from_static(head)) },
        );
    Body::from_stream(futures::StreamExt::chain(first, futures::stream::pending()))
}

/// A request dropped mid-body (its connection closed) leaves neither its staging file nor, for
/// a chunked slice, its path held busy: the next transfer to the same path starts at once.
#[tokio::test]
async fn an_upload_dropped_mid_body_leaves_nothing_behind() {
    let root = scratch("selkies-upload-dropped");
    let server = state(&root, Arc::new(Recorder::default()));
    let wait = std::time::Duration::from_millis(300);

    let first_slice = [
        ("x-upload-path", "chunked.bin"),
        ("x-upload-id", "t1"),
        ("x-upload-offset", "0"),
        ("x-upload-total", "64"),
    ];
    let dropped = tokio::time::timeout(
        wait,
        call(
            &server,
            Who::Controller,
            Method::POST,
            "/upload",
            &first_slice,
            stalled_body(b"half"),
        ),
    )
    .await;
    assert!(
        dropped.is_err(),
        "the stalled slice is still reading when it is dropped"
    );
    assert_eq!(
        leftovers(&root, &[]),
        Vec::<String>::new(),
        "no staging file is left"
    );
    let (status, _, body) = call(
        &server,
        Who::Controller,
        Method::POST,
        "/upload",
        &[
            ("x-upload-path", "chunked.bin"),
            ("x-upload-id", "t2"),
            ("x-upload-offset", "0"),
            ("x-upload-total", "4"),
            ("x-upload-final", "1"),
        ],
        Body::from("done"),
    )
    .await;
    assert_eq!(
        (status, json(&body)["complete"].as_bool()),
        (StatusCode::OK, Some(true)),
        "the path is not held busy by the dropped slice"
    );

    // A later slice of a transfer, dropped mid-body, discards the transfer and frees the path.
    let (status, _, _) = call(
        &server,
        Who::Controller,
        Method::POST,
        "/upload",
        &[
            ("x-upload-path", "later.bin"),
            ("x-upload-id", "t3"),
            ("x-upload-offset", "0"),
            ("x-upload-total", "64"),
        ],
        Body::from("head"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let later_slice = [
        ("x-upload-path", "later.bin"),
        ("x-upload-id", "t3"),
        ("x-upload-offset", "4"),
        ("x-upload-total", "64"),
    ];
    let dropped = tokio::time::timeout(
        wait,
        call(
            &server,
            Who::Controller,
            Method::POST,
            "/upload",
            &later_slice,
            stalled_body(b"more"),
        ),
    )
    .await;
    assert!(dropped.is_err());
    assert_eq!(leftovers(&root, &["chunked.bin"]), Vec::<String>::new());
    assert!(
        server.chunked.lock().is_empty(),
        "the transfer's entry is gone"
    );

    // A plain upload dropped mid-body leaves no staging file either.
    let dropped = tokio::time::timeout(
        wait,
        call(
            &server,
            Who::Controller,
            Method::POST,
            "/upload",
            &[("x-upload-path", "plain.bin")],
            stalled_body(b"part"),
        ),
    )
    .await;
    assert!(dropped.is_err());
    assert_eq!(leftovers(&root, &["chunked.bin"]), Vec::<String>::new());
    std::fs::remove_dir_all(&root).unwrap();
}
