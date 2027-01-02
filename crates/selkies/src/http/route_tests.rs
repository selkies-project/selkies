/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! The control plane end to end: the gate's matrix over a stub route set, the operator
//! routes, the listener's reachability, and the idle-connection rule, each over a real
//! listener on the loopback.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::access::{Access, Refusal, Routes};
use super::auth::{AUTH_REALM, MASTER_TOKEN_HEADER, Principal, SESSION_TOKEN_COOKIE};
use super::listen::ListenConfig;
use super::static_files::WebClient;
use super::supervisor::FixedSupervisor;
use super::testing::{Reply, TestServer, basic};
use super::{AppState, HttpConfig, MetricsSource, TurnSource, TurnVerdict, build};

const MASTER: &str = "unit-master-token";
const CTRL: &str = "unit-ctrl-token";
const VIEW: &str = "unit-view-token";
const ODD: &str = "unit odd/token;=ü";

/// The Basic password the gate is configured with.
static PASSWORD: LazyLock<String> = LazyLock::new(drawn_password);
/// The view-only Basic password the gate is configured with.
static VIEW_PASSWORD: LazyLock<String> = LazyLock::new(drawn_password);
/// A Basic password the gate is not configured with.
static WRONG_PASSWORD: LazyLock<String> = LazyLock::new(drawn_password);
/// The password of a proxy's own Basic login, which the gate does not know.
static PROXY_PASSWORD: LazyLock<String> = LazyLock::new(drawn_password);

/// A password drawn per run, so no two of the tests' passwords match.
fn drawn_password() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn hdrs(v: &[(String, String)]) -> Vec<(&str, &str)> {
    v.iter()
        .map(|(k, val)| (k.as_str(), val.as_str()))
        .collect()
}

fn bearer_challenge() -> String {
    format!("Bearer realm=\"{AUTH_REALM}\"")
}

fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

fn cookie(token: &str) -> String {
    let encoded: String =
        percent_encoding::utf8_percent_encode(token, percent_encoding::NON_ALPHANUMERIC)
            .to_string();
    format!("{SESSION_TOKEN_COOKIE}={encoded}")
}

/// Every stub route answers 200 with the principal the gate resolved.
async fn ok(principal: Principal) -> Response {
    match principal {
        Principal::Anonymous => "anonymous",
        Principal::Viewer => "viewer",
        Principal::Controller(_) => "controller",
    }
    .into_response()
}

/// A controller's stub route, which answers a viewer `viewer`.
const CONTROLLER: Access = Access::Controller(Refusal::Text("viewer"));

fn secure_config() -> HttpConfig {
    HttpConfig {
        master_token: MASTER.into(),
        basic_auth_user: "user".into(),
        basic_auth_password: PASSWORD.clone(),
        ..HttpConfig::default()
    }
}

/// A stub of the server's route set behind the real gate:
/// the upload, switch, file, TURN, metrics, and WebSocket routes as stubs over the real
/// status, health, and tokens routes.
async fn stub_server(config: HttpConfig) -> (TestServer, AppState) {
    let state = AppState::new(
        config,
        FixedSupervisor::new(Some("websockets"), &["websockets", "webrtc"]),
    );
    state.tokens.provision(
        json!({
            CTRL: {"role": "controller", "slot": 1},
            VIEW: {"role": "viewer", "slot": null},
            ODD: {"role": "controller", "slot": 2},
        })
        .as_object()
        .unwrap(),
    );
    let stubs = Routes::new()
        .post("/api/upload", CONTROLLER, ok)
        .get("/api/files/{*path}", CONTROLLER, ok)
        .get("/api/files/", CONTROLLER, ok)
        .get("/api/turn-stub", Access::Viewer, ok)
        .get("/api/metrics-stub", Access::Viewer, ok)
        .get("/api/recording", Access::Viewer, ok)
        .post("/api/recording", CONTROLLER, ok)
        .delete("/api/recording", CONTROLLER, ok)
        .get("/api/websockets", Access::Socket, ok)
        .get("/api/webrtc/signaling", Access::Socket, ok)
        .get("/", Access::Page, ok)
        .get("/index.html", Access::Page, ok)
        .post("/switch-stub", CONTROLLER, ok);
    let app = build(state.clone(), vec![stubs]);
    (TestServer::start(app).await, state)
}

const GATED: &[(&str, &str)] = &[
    ("POST", "/api/upload"),
    ("GET", "/api/files/"),
    ("GET", "/api/files/sub/a.txt"),
    ("GET", "/api/turn-stub"),
    ("GET", "/api/metrics-stub"),
];

#[tokio::test]
async fn secure_basic_off() {
    let (app, state) = stub_server(secure_config()).await;
    for (method, path) in GATED {
        let r = app.call(method, path, &[]).await;
        assert!(
            r.status == 401 && r.header("www-authenticate") == Some(bearer_challenge().as_str()),
            "no credential: {method} {path} is refused: {} {:?}",
            r.status,
            r.header("www-authenticate")
        );
    }
    for path in ["/api/status", "/api/health", "/", "/index.html"] {
        assert_eq!(
            app.call("GET", path, &[]).await.status,
            200,
            "no credential: GET {path} stays open"
        );
    }
    for path in ["/api/websockets", "/api/webrtc/signaling"] {
        let r = app
            .call(
                "GET",
                path,
                &[("upgrade", "websocket"), ("connection", "Upgrade")],
            )
            .await;
        assert_eq!(
            r.status, 200,
            "WebSocket upgrade to {path} passes the middleware (own token gate)"
        );
        assert_eq!(
            app.call("GET", path, &[]).await.status,
            401,
            "plain GET {path} without a token is refused"
        );
        let r = app
            .call("GET", path, &[("authorization", &bearer(CTRL))])
            .await;
        assert!(
            r.status == 200 && r.body == "controller",
            "plain GET {path} with a token reaches the handler"
        );
    }
    let r = app
        .call(
            "POST",
            "/api/upload",
            &[("upgrade", "websocket"), ("connection", "Upgrade")],
        )
        .await;
    assert_eq!(
        r.status, 401,
        "an Upgrade header on a non-WebSocket route does not skip the token gate"
    );

    let prefix = &CTRL[..CTRL.len() - 1];
    for (method, path) in GATED {
        let r = app
            .call(method, path, &[("authorization", &bearer(CTRL))])
            .await;
        assert!(
            r.status == 200 && r.body == "controller",
            "Bearer controller token: {method} {path} accepted as controller"
        );
        let r = app
            .call(method, path, &[("authorization", &bearer(MASTER))])
            .await;
        assert!(
            r.status == 200 && r.body == "controller",
            "Bearer master token: {method} {path} accepted as controller"
        );
        assert_eq!(
            app.call(method, path, &[("authorization", &bearer(prefix))])
                .await
                .status,
            401,
            "Bearer prefix of a token: {method} {path} refused"
        );
        assert_eq!(
            app.call(method, path, &[("cookie", &cookie(prefix))])
                .await
                .status,
            401,
            "cookie prefix of a token: {method} {path} refused"
        );
    }
    for path in [
        "/api/files/",
        "/api/files/sub/a.txt",
        "/api/turn-stub",
        "/api/metrics-stub",
    ] {
        let r = app.call("GET", path, &[("cookie", &cookie(CTRL))]).await;
        assert!(
            r.status == 200 && r.body == "controller",
            "cookie: GET {path} accepted"
        );
        let r = app.call("GET", &format!("{path}?token={CTRL}"), &[]).await;
        assert!(
            r.status == 200 && r.body == "controller",
            "?token= query: GET {path} accepted"
        );
    }
    assert_eq!(
        app.call("POST", "/api/upload", &[("cookie", &cookie(CTRL))])
            .await
            .status,
        200,
        "cookie: POST /api/upload without an Origin (curl) accepted"
    );
    let origin = app.origin();
    assert_eq!(
        app.call(
            "POST",
            "/api/upload",
            &[("cookie", &cookie(CTRL)), ("origin", &origin)]
        )
        .await
        .status,
        200,
        "cookie: same-origin POST /api/upload accepted"
    );
    assert_eq!(
        app.call(
            "POST",
            "/api/upload",
            &[
                ("cookie", &cookie(CTRL)),
                ("origin", "https://evil.example")
            ]
        )
        .await
        .status,
        403,
        "cookie: cross-site POST /api/upload refused by Origin"
    );
    assert_eq!(
        app.call(
            "POST",
            "/api/upload",
            &[
                ("authorization", &bearer(CTRL)),
                ("origin", "https://evil.example")
            ]
        )
        .await
        .status,
        200,
        "Bearer: cross-site Origin is not the header's business"
    );
    assert_eq!(
        app.call("POST", &format!("/api/upload?token={CTRL}"), &[])
            .await
            .status,
        200,
        "?token= query: POST accepted"
    );
    let r = app
        .call("GET", "/api/files/", &[("cookie", &cookie(ODD))])
        .await;
    assert!(
        r.status == 200 && r.body == "controller",
        "cookie: a URL-encoded token with reserved characters matches"
    );
    assert_eq!(
        app.call(
            "GET",
            "/api/files/",
            &[("cookie", &format!("{SESSION_TOKEN_COOKIE}={CTRL}"))]
        )
        .await
        .status,
        200,
        "cookie: a raw token value matches too"
    );
    assert_eq!(
        app.call(
            "GET",
            "/api/files/",
            &[
                ("authorization", &bearer(prefix)),
                ("cookie", &cookie(CTRL))
            ]
        )
        .await
        .status,
        200,
        "an invalid Bearer beside a valid cookie still authenticates"
    );

    let r = app
        .call("POST", "/api/upload", &[("authorization", &bearer(VIEW))])
        .await;
    assert!(
        r.status == 403 && r.body == "viewer",
        "viewer token: upload refused"
    );
    assert_eq!(
        app.call("POST", "/api/upload", &[("cookie", &cookie(VIEW))])
            .await
            .status,
        403,
        "viewer token (cookie): upload refused"
    );
    let r = app
        .call("GET", "/api/files/", &[("authorization", &bearer(VIEW))])
        .await;
    assert!(
        r.status == 403 && r.body == "viewer",
        "viewer token: the file listing refused"
    );
    for path in ["/api/turn-stub", "/api/metrics-stub"] {
        let r = app
            .call("GET", path, &[("authorization", &bearer(VIEW))])
            .await;
        assert!(
            r.status == 200 && r.body == "viewer",
            "viewer token: GET {path} accepted as viewer"
        );
    }

    let table = r#"{"unit-ctrl-token": {"role": "controller", "slot": 1}, "unit-view-token": {"role": "viewer", "slot": null},
                   "unit odd/token;=ü": {"role": "controller", "slot": 2}}"#;
    let r = app
        .call_body(
            "POST",
            "/api/tokens",
            &[("authorization", &bearer(CTRL))],
            table.as_bytes(),
        )
        .await;
    assert!(
        r.status == 401 && r.header("www-authenticate") == Some(bearer_challenge().as_str()),
        "session token cannot provision tokens"
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/tokens",
            &[("authorization", &bearer(MASTER))],
            table.as_bytes()
        )
        .await
        .status,
        200,
        "master token provisions tokens"
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/tokens",
            &[(MASTER_TOKEN_HEADER, &bearer(MASTER))],
            table.as_bytes()
        )
        .await
        .status,
        200,
        "named-header master token provisions tokens"
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/tokens",
            &[
                (MASTER_TOKEN_HEADER, &bearer(MASTER)),
                ("authorization", &basic("proxyuser", &PROXY_PASSWORD))
            ],
            table.as_bytes()
        )
        .await
        .status,
        200,
        "named-header master token provisions beside a Basic Authorization"
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/tokens",
            &[
                ("authorization", &bearer(MASTER)),
                (MASTER_TOKEN_HEADER, &bearer("junk"))
            ],
            table.as_bytes()
        )
        .await
        .status,
        200,
        "Authorization Bearer is tried before the named header"
    );
    let r = app
        .call_body(
            "POST",
            "/api/tokens",
            &[(MASTER_TOKEN_HEADER, &bearer(CTRL))],
            table.as_bytes(),
        )
        .await;
    assert!(
        r.status == 401 && r.header("www-authenticate") == Some(bearer_challenge().as_str()),
        "named header takes only the master token"
    );
    assert_eq!(
        app.call(
            "POST",
            "/api/upload",
            &[(MASTER_TOKEN_HEADER, &bearer(MASTER))]
        )
        .await
        .status,
        401,
        "named header is a credential only on the control endpoints"
    );
    let switch = br#"{"mode": "webrtc"}"#;
    let dual = HttpConfig {
        enable_dual_mode: true,
        ..secure_config()
    };
    drop(state);
    app.stop().await;
    let (app, _state) = stub_server(dual).await;
    assert_eq!(
        app.call_body(
            "POST",
            "/api/switch",
            &[(MASTER_TOKEN_HEADER, &bearer(MASTER))],
            switch
        )
        .await
        .status,
        200,
        "named-header master token switches modes"
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/switch",
            &[
                (MASTER_TOKEN_HEADER, &bearer(MASTER)),
                ("authorization", &basic("proxyuser", &PROXY_PASSWORD))
            ],
            switch
        )
        .await
        .status,
        200,
        "named-header master token switches modes beside a Basic Authorization"
    );
    let r = app
        .call_body(
            "POST",
            "/api/switch",
            &[(MASTER_TOKEN_HEADER, &bearer(CTRL))],
            switch,
        )
        .await;
    assert!(
        r.status == 401 && r.header("www-authenticate") == Some(bearer_challenge().as_str()),
        "named header on the switch takes only the master token"
    );
    let r = app
        .call_body(
            "POST",
            "/api/switch",
            &[("authorization", &bearer(CTRL))],
            switch,
        )
        .await;
    assert!(
        r.status == 200 && r.json()["mode"] == "webrtc",
        "a controller token switches modes: {} {}",
        r.status,
        r.body
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/switch",
            &[("authorization", &bearer(VIEW))],
            switch
        )
        .await
        .status,
        403,
        "a viewer token cannot switch modes"
    );
    let r = app.call_body("POST", "/api/switch", &[], switch).await;
    assert!(
        r.status == 401 && r.header("www-authenticate") == Some(bearer_challenge().as_str()),
        "no token cannot switch modes"
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/switch",
            &[("authorization", &bearer(MASTER))],
            switch
        )
        .await
        .status,
        200,
        "master token switches modes"
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/switch",
            &[("cookie", &cookie(CTRL)), ("origin", "http://evil.example")],
            switch
        )
        .await
        .status,
        403,
        "a cross-site switch is refused whatever it carries"
    );
    app.stop().await;

    let (app, state) = stub_server(secure_config()).await;
    state.tokens.clear();
    assert_eq!(
        app.call("GET", "/api/files/", &[("authorization", &bearer(CTRL))])
            .await
            .status,
        401,
        "a revoked token is refused"
    );
    app.stop().await;
}

#[tokio::test]
async fn secure_subfolder() {
    let (app, _state) = stub_server(HttpConfig {
        subfolder: "/desk".into(),
        ..secure_config()
    })
    .await;
    assert_eq!(
        app.call("GET", "/desk/api/files/", &[]).await.status,
        401,
        "subfolder: the listing is gated"
    );
    assert_eq!(
        app.call(
            "GET",
            "/desk/api/files/",
            &[("authorization", &bearer(CTRL))]
        )
        .await
        .status,
        200,
        "subfolder: the listing takes the token"
    );
    assert_eq!(
        app.call("GET", "/desk/api/status", &[]).await.status,
        200,
        "subfolder: liveness stays open"
    );
    assert_eq!(
        app.call("GET", "/desk/", &[]).await.status,
        200,
        "subfolder: the static client stays open"
    );
    assert_eq!(
        app.call("GET", "/api/status", &[]).await.status,
        404,
        "outside the prefix nothing is served"
    );
    app.stop().await;
}

/// Every Pelorus route as one request each, the real router's.
const PELORUS: &[(&str, &str)] = &[
    ("GET", "/api/pelorus/desktop"),
    ("GET", "/api/pelorus/window/1/outline"),
    ("GET", "/api/pelorus/window/1/tree"),
    ("POST", "/api/pelorus/window/1/close"),
    ("GET", "/api/pelorus/tools"),
    ("POST", "/api/pelorus/tool"),
    ("GET", "/api/pelorus/models"),
    ("POST", "/api/pelorus/models"),
    ("POST", "/api/pelorus/models/names"),
    ("PUT", "/api/pelorus/models/x"),
    ("DELETE", "/api/pelorus/models/x"),
    ("POST", "/api/pelorus/run"),
    ("DELETE", "/api/pelorus/session/x"),
];

/// The real Pelorus routes behind the real gate, with the stub tokens provisioned.
async fn pelorus_server(config: HttpConfig) -> TestServer {
    let state = AppState::new(
        config,
        FixedSupervisor::new(Some("websockets"), &["websockets", "webrtc"]),
    );
    state.tokens.provision(
        json!({
            CTRL: {"role": "controller", "slot": 1},
            VIEW: {"role": "viewer", "slot": null},
        })
        .as_object()
        .unwrap(),
    );
    TestServer::start(build(state, vec![crate::pelorus::routes()])).await
}

#[tokio::test]
async fn secure_mode_holds_every_pelorus_route_to_a_controller_token() {
    for basic_on in [false, true] {
        let app = pelorus_server(HttpConfig {
            enable_basic_auth: basic_on,
            ..secure_config()
        })
        .await;
        for (method, path) in PELORUS {
            let r = app.call(method, path, &[]).await;
            assert_eq!(
                r.status, 401,
                "basic {basic_on}, no credential: {method} {path}"
            );
            let r = app
                .call(method, path, &[("authorization", &bearer(VIEW))])
                .await;
            assert_eq!(
                r.status, 403,
                "basic {basic_on}, viewer token: {method} {path}"
            );
            let r = app.call(method, path, &[("cookie", &cookie(VIEW))]).await;
            assert_eq!(
                r.status, 403,
                "basic {basic_on}, viewer cookie: {method} {path}"
            );
        }
        if basic_on {
            let login = basic("user", &PASSWORD);
            for (method, path) in PELORUS {
                let r = app.call(method, path, &[("authorization", &login)]).await;
                assert_eq!(
                    r.status, 403,
                    "a Basic login without a token is a viewer: {method} {path}"
                );
            }
        }
        for credential in [
            ("authorization", bearer(CTRL)),
            ("authorization", bearer(MASTER)),
            ("cookie", cookie(CTRL)),
        ] {
            let r = app
                .call(
                    "POST",
                    "/api/pelorus/tool",
                    &[(credential.0, &credential.1)],
                )
                .await;
            assert_eq!(
                r.status, 400,
                "basic {basic_on}, {}: a controller reaches the tool handler",
                credential.0
            );
        }
        app.stop().await;
    }
}

#[tokio::test]
async fn a_pelorus_write_from_another_site_is_refused_on_any_server() {
    let evil = ("origin", "https://evil.example");
    let login = basic("user", &PASSWORD);
    let legacy = pelorus_server(HttpConfig {
        master_token: String::new(),
        enable_basic_auth: true,
        ..secure_config()
    })
    .await;
    let secure = pelorus_server(secure_config()).await;
    for (app, credential) in [
        (&legacy, ("authorization", login.clone())),
        (&secure, ("authorization", bearer(CTRL))),
        (&secure, ("cookie", cookie(CTRL))),
    ] {
        let auth = (credential.0, credential.1.as_str());
        for (method, path) in PELORUS.iter().filter(|(m, _)| *m != "GET") {
            let r = app.call(method, path, &[auth, evil]).await;
            assert_eq!(
                r.status, 403,
                "{} from another site: {method} {path}",
                auth.0
            );
            let r = app
                .call(method, path, &[auth, ("sec-fetch-site", "cross-site")])
                .await;
            assert_eq!(
                r.status, 403,
                "{} from another site naming no Origin: {method} {path}",
                auth.0
            );
        }
        let r = app.call("POST", "/api/pelorus/tool", &[auth]).await;
        assert_eq!(
            r.status, 400,
            "{} with no Origin reaches the handler",
            auth.0
        );
    }
    legacy.stop().await;
    secure.stop().await;
}

#[tokio::test]
async fn secure_basic_on() {
    let (app, _state) = stub_server(HttpConfig {
        enable_basic_auth: true,
        enable_dual_mode: true,
        ..secure_config()
    })
    .await;
    let r = app.call("POST", "/api/upload", &[]).await;
    assert!(
        r.status == 401
            && r.header("www-authenticate")
                .unwrap_or("")
                .starts_with("Basic realm="),
        "Basic+token: no credential gets the Basic challenge"
    );
    let r = app.call("GET", "/", &[]).await;
    assert!(
        r.status == 401
            && r.header("www-authenticate")
                .unwrap_or("")
                .starts_with("Basic"),
        "Basic+token: the page itself wants Basic"
    );
    let r = app
        .call(
            "POST",
            "/api/upload",
            &[("authorization", &basic("user", &PASSWORD))],
        )
        .await;
    assert!(
        r.status == 403 && r.body == "viewer",
        "Basic+token: Basic credentials without a token count as a viewer and cannot upload"
    );
    assert_eq!(
        app.call(
            "GET",
            "/api/files/",
            &[("authorization", &basic("user", &PASSWORD))],
        )
        .await
        .status,
        403,
        "Basic+token: Basic credentials without a token cannot list files"
    );
    let proxy = basic("user", &PASSWORD);
    let r = app
        .call(
            "POST",
            "/api/upload",
            &[("authorization", &proxy), ("cookie", &cookie(CTRL))],
        )
        .await;
    assert!(
        r.status == 200 && r.body == "controller",
        "Basic+token: a proxy's Basic login beside a controller's cookie uploads as controller"
    );
    let r = app
        .call(
            "GET",
            "/api/files/",
            &[("authorization", &proxy), ("cookie", &cookie(VIEW))],
        )
        .await;
    assert!(
        r.status == 403 && r.body == "viewer",
        "Basic+token: a proxy's Basic login beside a viewer's cookie lists no files"
    );
    let r = app
        .call("POST", "/api/upload", &[("authorization", &bearer(CTRL))])
        .await;
    assert!(
        r.status == 200 && r.body == "controller",
        "Basic+token: a session token uploads beside Basic"
    );
    assert_eq!(
        app.call("GET", "/api/files/", &[("cookie", &cookie(CTRL))])
            .await
            .status,
        200,
        "Basic+token: the cookie lists files"
    );
    assert_eq!(
        app.call("POST", "/api/upload", &[("authorization", &bearer(VIEW))])
            .await
            .status,
        403,
        "Basic+token: a viewer token cannot upload"
    );
    let r = app
        .call(
            "POST",
            "/api/upload",
            &[("authorization", &bearer(&CTRL[..CTRL.len() - 1]))],
        )
        .await;
    assert!(
        r.status == 401
            && r.header("www-authenticate")
                .unwrap_or("")
                .starts_with("Basic"),
        "Basic+token: an invalid token falls through to the Basic challenge"
    );
    let switch = br#"{"mode": "webrtc"}"#;
    let r = app
        .call_body(
            "POST",
            "/api/switch",
            &[("authorization", &bearer(CTRL))],
            switch,
        )
        .await;
    assert!(
        r.status == 200,
        "Basic+token: a controller token switches modes: {}",
        r.body
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/switch",
            &[("authorization", &bearer(VIEW))],
            switch
        )
        .await
        .status,
        403,
        "Basic+token: a viewer token still cannot"
    );
    assert_eq!(
        app.call_body(
            "POST",
            "/api/switch",
            &[("authorization", &basic("user", &PASSWORD))],
            switch
        )
        .await
        .status,
        403,
        "Basic+token: Basic credentials without a token cannot switch modes"
    );
    assert_eq!(
        app.call(
            "GET",
            "/api/websockets",
            &[("upgrade", "websocket"), ("connection", "Upgrade")]
        )
        .await
        .status,
        200,
        "Basic+token: WebSocket upgrades skip Basic (own token gate)"
    );
    let r = app
        .call(
            "GET",
            "/api/files/",
            &[("upgrade", "websocket"), ("connection", "Upgrade")],
        )
        .await;
    assert!(
        r.status == 401
            && r.header("www-authenticate")
                .unwrap_or("")
                .starts_with("Basic"),
        "Basic+token: an Upgrade header on another route does not skip Basic"
    );
    app.stop().await;
}

#[tokio::test]
async fn legacy_modes() {
    let open = HttpConfig {
        master_token: String::new(),
        enable_dual_mode: true,
        ..secure_config()
    };
    let (app, _state) = stub_server(open).await;
    let mut cases: Vec<(&str, &str)> = GATED.to_vec();
    cases.push(("POST", "/switch-stub"));
    cases.push(("GET", "/"));
    for (method, path) in cases {
        let r = app
            .call(
                method,
                path,
                &[
                    ("authorization", &bearer("junk")),
                    ("cookie", &cookie("junk")),
                ],
            )
            .await;
        assert!(
            r.status == 200 && r.body == "controller",
            "no master token, Basic off: {method} {path} open to a controller: {} {}",
            r.status,
            r.body
        );
    }
    let r = app.call_body("POST", "/api/tokens", &[], b"{}").await;
    assert!(
        r.status == 404 && r.json()["error"] == "Server not in secure mode",
        "without a master token the token route says so"
    );
    app.stop().await;

    let basic_on = HttpConfig {
        master_token: String::new(),
        enable_basic_auth: true,
        basic_auth_viewonly_password: VIEW_PASSWORD.clone(),
        ..secure_config()
    };
    let (app, _state) = stub_server(basic_on).await;
    let r = app
        .call("POST", "/api/upload", &[("authorization", &bearer(CTRL))])
        .await;
    assert!(
        r.status == 401
            && r.header("www-authenticate")
                .unwrap_or("")
                .starts_with("Basic"),
        "no master token, Basic on: a Bearer token is not a credential"
    );
    assert_eq!(
        app.call("POST", "/api/upload", &[("cookie", &cookie(CTRL))])
            .await
            .status,
        401,
        "no master token, Basic on: the cookie is not a credential"
    );
    let r = app
        .call(
            "POST",
            "/api/upload",
            &[("authorization", &basic("user", &PASSWORD))],
        )
        .await;
    assert!(
        r.status == 200 && r.body == "controller",
        "no master token, Basic on: Basic uploads"
    );
    let r = app
        .call(
            "POST",
            "/api/upload",
            &[("authorization", &basic("user", &VIEW_PASSWORD))],
        )
        .await;
    assert!(
        r.status == 403 && r.body == "viewer",
        "the view-only password cannot upload"
    );
    let r = app
        .call(
            "GET",
            "/api/files/",
            &[("authorization", &basic("user", &VIEW_PASSWORD))],
        )
        .await;
    assert!(
        r.status == 403 && r.body == "viewer",
        "the view-only password cannot list files"
    );
    let r = app
        .call(
            "GET",
            "/api/files/",
            &[("authorization", &basic("user", &WRONG_PASSWORD))],
        )
        .await;
    assert!(
        r.status == 401
            && r.header("www-authenticate")
                == Some(format!("Basic realm=\"{AUTH_REALM}\", charset=\"UTF-8\"").as_str()),
        "wrong credentials carry the challenge again"
    );
    app.stop().await;
}

/// Only a page load, or a client sending no `Sec-Fetch-Mode`, is challenged with the Basic
/// scheme; a background request gets one the browser never prompts for.
#[tokio::test]
async fn basic_challenge_schemes() {
    let config = HttpConfig {
        master_token: String::new(),
        enable_basic_auth: true,
        ..secure_config()
    };
    let (app, _state) = stub_server(config).await;
    let wrong = basic("user", &WRONG_PASSWORD);
    let modes = [
        None,
        Some("navigate"),
        Some("nested-navigate"),
        Some("cors"),
        Some("no-cors"),
        Some("same-origin"),
        Some("websocket"),
    ];
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let wrong_user = basic("other", &PASSWORD);
    let no_colon = format!("Basic {}", STANDARD.encode("user"));
    let valid = basic("user", &PASSWORD);
    for (name, credentials, accepted) in [
        ("no credentials", None, false),
        ("wrong password", Some(wrong.as_str()), false),
        ("wrong user", Some(wrong_user.as_str()), false),
        (
            "decoded credentials without a colon",
            Some(no_colon.as_str()),
            false,
        ),
        ("undecodable credentials", Some("Basic not-base64"), false),
        ("correct credentials", Some(valid.as_str()), true),
    ] {
        for mode in modes {
            let mut headers = Vec::new();
            if let Some(c) = credentials {
                headers.push(("authorization", c));
            }
            if let Some(m) = mode {
                headers.push(("sec-fetch-mode", m));
            }
            let r = app.call("GET", "/", &headers).await;
            if accepted {
                assert!(
                    r.status == 200 && r.header("www-authenticate").is_none(),
                    "correct credentials are not challenged over {mode:?}"
                );
                continue;
            }
            let scheme = match mode {
                None | Some("navigate") | Some("nested-navigate") => "Basic",
                Some(_) => "PageLogin",
            };
            assert!(
                r.status == 401
                    && r.header("www-authenticate")
                        == Some(
                            format!("{scheme} realm=\"{AUTH_REALM}\", charset=\"UTF-8\"").as_str()
                        ),
                "{name}, Sec-Fetch-Mode {mode:?}: {} {:?}",
                r.status,
                r.header("www-authenticate")
            );
        }
    }
    app.stop().await;
}

/// Basic auth without a master token: a Basic-authenticated request is answered with the
/// socket cookie, which a WebSocket handshake carrying no Basic credentials (WebKit's) presents
/// in their place, and which authenticates nothing else.
#[tokio::test]
async fn basic_socket_cookie() {
    use super::auth::{SOCKET_COOKIE, socket_cookie_value};
    use crate::core::Role;

    let config = HttpConfig {
        master_token: String::new(),
        enable_basic_auth: true,
        basic_auth_viewonly_password: VIEW_PASSWORD.clone(),
        ..secure_config()
    };
    let (app, _state) = stub_server(config).await;
    let set_cookie = |r: &super::testing::Reply| -> Option<String> {
        r.headers
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with(&format!("{SOCKET_COOKIE}=")))
            .map(str::to_string)
    };
    let value_of = |cookie: &str| -> String {
        cookie[SOCKET_COOKIE.len() + 1..]
            .split(';')
            .next()
            .unwrap()
            .to_string()
    };
    let carried = |value: &str| format!("{SOCKET_COOKIE}={value}");
    let upgrade = [("upgrade", "websocket"), ("connection", "Upgrade")];

    let r = app
        .call("GET", "/", &[("authorization", &basic("user", &PASSWORD))])
        .await;
    let cookie = set_cookie(&r).expect("a Basic-authenticated page load sets the socket cookie");
    assert!(
        r.status == 200
            && cookie.contains("; HttpOnly")
            && cookie.contains("; SameSite=Strict")
            && cookie.contains("; Path=/;")
            && !cookie.contains("Secure"),
        "HttpOnly, SameSite=Strict, under /, not Secure over http: {cookie}"
    );
    let value = value_of(&cookie);
    for path in ["/api/websockets", "/api/webrtc/signaling"] {
        let c = carried(&value);
        let r = app
            .call("GET", path, &[upgrade[0], upgrade[1], ("cookie", &c)])
            .await;
        assert!(
            r.status == 200 && r.body == "controller",
            "a handshake to {path} carrying it and no Basic credentials passes as controller: {} {}",
            r.status,
            r.body
        );
    }
    let c = carried(&value);
    let r = app
        .call(
            "GET",
            "/api/websockets",
            &[
                upgrade[0],
                upgrade[1],
                ("cookie", &c),
                ("origin", "http://elsewhere.example"),
            ],
        )
        .await;
    assert_eq!(
        r.status, 403,
        "a handshake from another site carrying it is refused by Origin"
    );
    assert_eq!(
        app.call("GET", "/api/websockets", &[("cookie", &c)])
            .await
            .status,
        401,
        "it is no credential for a plain GET of the socket route"
    );
    assert_eq!(
        app.call("GET", "/api/files/", &[("cookie", &c)])
            .await
            .status,
        401,
        "nor for any other route"
    );
    let mut parts = value.splitn(3, '.');
    let (role, expires, mac) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    let expires: u64 = expires.parse().unwrap();
    for (forged, why) in [
        (
            format!("viewer.{expires}.{mac}"),
            "a cookie whose role was changed is refused",
        ),
        (
            format!("{role}.{}.{mac}", expires + 60),
            "a cookie whose time was changed is refused",
        ),
        (
            socket_cookie_value(Role::Controller, expires - super::auth::SOCKET_COOKIE_S - 1),
            "a cookie past its time is refused",
        ),
    ] {
        let c = carried(&forged);
        let r = app
            .call(
                "GET",
                "/api/websockets",
                &[upgrade[0], upgrade[1], ("cookie", &c)],
            )
            .await;
        assert_eq!(r.status, 401, "{why}");
    }
    assert_eq!(
        app.call("GET", "/api/websockets", &upgrade).await.status,
        401,
        "a handshake with neither cookie nor Basic credentials is refused"
    );

    let r = app
        .call(
            "GET",
            "/",
            &[("authorization", &basic("user", &VIEW_PASSWORD))],
        )
        .await;
    let viewer = value_of(&set_cookie(&r).expect("the view-only login sets one too"));
    let c = carried(&viewer);
    let r = app
        .call(
            "GET",
            "/api/websockets",
            &[upgrade[0], upgrade[1], ("cookie", &c)],
        )
        .await;
    assert!(
        r.status == 200 && r.body == "viewer" && viewer.starts_with("viewer."),
        "the view-only password's cookie passes a handshake as a viewer, no more: {} {}",
        r.status,
        r.body
    );
    let r = app
        .call(
            "GET",
            "/",
            &[("authorization", &basic("user", &WRONG_PASSWORD))],
        )
        .await;
    assert!(
        r.status == 401 && set_cookie(&r).is_none(),
        "a refused login sets no cookie"
    );
    let c = carried(&value);
    let r = app
        .call(
            "GET",
            "/",
            &[("authorization", &basic("user", &PASSWORD)), ("cookie", &c)],
        )
        .await;
    assert!(
        r.status == 200 && set_cookie(&r).is_none(),
        "a request carrying a fresh cookie for its role is not answered with another"
    );
    let c = carried(&viewer);
    let r = app
        .call(
            "GET",
            "/",
            &[("authorization", &basic("user", &PASSWORD)), ("cookie", &c)],
        )
        .await;
    assert!(
        r.status == 200 && set_cookie(&r).is_some_and(|c| value_of(&c).starts_with("controller.")),
        "a request carrying another role's cookie is answered with its own"
    );
    let r = app
        .call(
            "GET",
            "/",
            &[
                ("authorization", &basic("user", &PASSWORD)),
                ("x-forwarded-proto", "https"),
            ],
        )
        .await;
    assert!(
        set_cookie(&r).is_some_and(|c| c.ends_with("; Secure")),
        "behind a proxy terminating https the cookie is Secure"
    );
    app.stop().await;
}

/// `POST /api/switch` through the real gate, by Origin.
#[tokio::test]
async fn switch_origin_cases() {
    async fn run(
        config: HttpConfig,
        headers: &[(&str, &str)],
        expect: u16,
        label: &str,
        method: &str,
        path: &str,
    ) {
        let (app, _state) = stub_server(config).await;
        let r = app
            .call_body(method, path, headers, br#"{"mode": "webrtc"}"#)
            .await;
        assert_eq!(r.status, expect, "{label}: {}", r.body);
        app.stop().await;
    }
    let basic_cfg = || HttpConfig {
        master_token: String::new(),
        enable_basic_auth: true,
        enable_dual_mode: true,
        basic_auth_user: "user".into(),
        basic_auth_password: PASSWORD.clone(),
        ..HttpConfig::default()
    };
    let auth = basic("user", &PASSWORD);
    let b = |extra: &[(&str, &str)]| -> Vec<(String, String)> {
        let mut v = vec![("authorization".to_string(), auth.clone())];
        v.extend(
            extra
                .iter()
                .map(|(k, val)| (k.to_string(), val.to_string())),
        );
        v
    };

    let h = b(&[]);
    run(
        basic_cfg(),
        &hdrs(&h),
        200,
        "switch: Basic auth, no Origin (curl) passes",
        "POST",
        "/api/switch",
    )
    .await;
    let h = b(&[("origin", "http://127.0.0.1")]);
    run(
        basic_cfg(),
        &hdrs(&h),
        403,
        "switch: Basic auth, Origin that is not the Host is refused",
        "POST",
        "/api/switch",
    )
    .await;
    let h = b(&[("origin", "https://evil.example")]);
    run(
        basic_cfg(),
        &hdrs(&h),
        403,
        "switch: Basic auth, cross-site Origin refused",
        "POST",
        "/api/switch",
    )
    .await;
    run(
        basic_cfg(),
        &hdrs(&h),
        403,
        "virtual displays: Basic auth, cross-site Origin refused",
        "POST",
        "/api/displays/vdd",
    )
    .await;
    run(
        HttpConfig {
            allowed_origins: "https://evil.example".into(),
            ..basic_cfg()
        },
        &hdrs(&h),
        200,
        "switch: a listed Origin passes",
        "POST",
        "/api/switch",
    )
    .await;
    run(
        HttpConfig {
            allowed_origins: "*".into(),
            ..basic_cfg()
        },
        &hdrs(&h),
        200,
        "switch: allowed_origins=* passes any Origin",
        "POST",
        "/api/switch",
    )
    .await;
    run(
        HttpConfig {
            enable_basic_auth: false,
            ..basic_cfg()
        },
        &[("origin", "https://evil.example")],
        403,
        "switch: open server, cross-site Origin refused",
        "POST",
        "/api/switch",
    )
    .await;
    run(
        HttpConfig {
            master_token: "mt".into(),
            ..basic_cfg()
        },
        &[
            ("origin", "https://evil.example"),
            ("authorization", "Bearer mt"),
        ],
        200,
        "switch: Bearer master token passes regardless of Origin",
        "POST",
        "/api/switch",
    )
    .await;
    run(
        HttpConfig {
            master_token: "mt".into(),
            ..basic_cfg()
        },
        &hdrs(&h),
        403,
        "switch: master token set, Basic fallback still Origin-gated",
        "POST",
        "/api/switch",
    )
    .await;
    run(
        basic_cfg(),
        &hdrs(&h),
        200,
        "non-control route: cross-site Origin is not the switch's business",
        "GET",
        "/",
    )
    .await;

    let (app, _state) = stub_server(basic_cfg()).await;
    let origin = app.origin();
    let r = app
        .call_body(
            "POST",
            "/api/switch",
            &[("authorization", &auth), ("origin", &origin)],
            br#"{"mode": "webrtc"}"#,
        )
        .await;
    assert_eq!(
        r.status, 200,
        "switch: same-origin POST (Origin == Host) passes"
    );
    let r = app
        .call_body(
            "POST",
            "/api/switch",
            &[
                ("authorization", &auth),
                ("origin", &origin),
                ("host", "127.0.0.1"),
            ],
            br#"{"mode": "webrtc"}"#,
        )
        .await;
    assert_eq!(
        r.status, 200,
        "switch: same-origin POST behind a port-stripping proxy passes"
    );
    app.stop().await;
}

struct FixedMetrics;

impl MetricsSource for FixedMetrics {
    fn render(&self) -> (String, String) {
        (
            "# HELP fps\nfps 60\n".to_string(),
            "text/plain; version=1.0.0".to_string(),
        )
    }
}

struct FixedTurn(TurnVerdict);

impl TurnSource for FixedTurn {
    fn rtc_config(&self) -> TurnVerdict {
        self.0.clone()
    }
}

/// A service that has its configuration once it was asked a few times.
struct LateTurn(std::sync::atomic::AtomicUsize);

impl TurnSource for LateTurn {
    fn rtc_config(&self) -> TurnVerdict {
        match self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0..3 => TurnVerdict::Starting,
            _ => TurnVerdict::Config(r#"{"iceServers": []}"#.into()),
        }
    }
}

/// A page asks as soon as it is loaded, and connects without a TURN server where it is refused.
#[tokio::test]
async fn a_page_that_asks_while_webrtc_starts_gets_its_turn_server() {
    let state = AppState::new(
        secure_config(),
        FixedSupervisor::new(Some("webrtc"), &["websockets", "webrtc"]),
    )
    .with_turn(Arc::new(LateTurn(Default::default())));
    state
        .tokens
        .provision(json!({CTRL: {"role": "controller"}}).as_object().unwrap());
    let app = TestServer::start(build(state, Vec::new())).await;
    let r = app
        .call("GET", "/api/turn", &[("authorization", &bearer(CTRL))])
        .await;
    assert_eq!((r.status, r.json()), (200, json!({"iceServers": []})));
    app.stop().await;
}

/// The real operator routes behind the gate with a fixed supervisor.
#[tokio::test]
async fn operator_routes() {
    let supervisor = FixedSupervisor::new(Some("fake"), &["fake"]);
    *supervisor.sessions.lock() = vec![
        json!({"id": "abc", "transport": "fake", "role": "controller", "slot": null,
                                             "display": "primary", "connected_at": "2026-01-01T00:00:00.000Z", "rtt_ms": 1.5}),
    ];
    let config = HttpConfig {
        enable_metrics_http: true,
        enable_dual_mode: true,
        ui_layout_allowed: vec!["default".into()],
        ..secure_config()
    };
    let state = AppState::new(config, supervisor.clone())
        .with_metrics(Arc::new(FixedMetrics))
        .with_turn(Arc::new(FixedTurn(TurnVerdict::Config(
            "{\"iceServers\": []}".into(),
        ))));
    state.tokens.provision(
        json!({CTRL: {"role": "controller", "slot": 1}, VIEW: {"role": "viewer", "slot": null}})
            .as_object()
            .unwrap(),
    );
    let app = TestServer::start(build(state.clone(), Vec::new())).await;

    assert_eq!(
        app.call("GET", "/api/sessions", &[]).await.status,
        401,
        "no credential is challenged"
    );
    let r = app
        .call("GET", "/api/sessions", &[("authorization", &bearer(CTRL))])
        .await;
    assert!(
        r.status == 200 && r.json()["sessions"] == json!(supervisor.sessions.lock().clone()),
        "the listing is what the active transport reports"
    );
    assert_eq!(
        app.call("GET", "/api/sessions", &[("authorization", &bearer(VIEW))])
            .await
            .status,
        200,
        "a viewer may read the listing"
    );
    let r = app
        .call(
            "DELETE",
            "/api/sessions/abc",
            &[("authorization", &bearer(VIEW))],
        )
        .await;
    assert!(
        r.status == 403 && supervisor.closed.lock().is_empty(),
        "a viewer may not disconnect anyone"
    );
    let r = app
        .call(
            "DELETE",
            "/api/sessions/abc",
            &[("authorization", &bearer(CTRL))],
        )
        .await;
    assert!(
        r.status == 204 && *supervisor.closed.lock() == ["abc"],
        "a controller disconnects a page"
    );
    assert_eq!(
        app.call(
            "DELETE",
            "/api/sessions/abc",
            &[
                ("authorization", &bearer(CTRL)),
                ("origin", "http://elsewhere.example")
            ]
        )
        .await
        .status,
        403,
        "a browser's cross-site disconnect is refused"
    );
    assert_eq!(
        app.call(
            "DELETE",
            "/api/sessions/abc",
            &[
                ("authorization", &bearer(MASTER)),
                ("origin", "http://elsewhere.example")
            ]
        )
        .await
        .status,
        204,
        "the master token disconnects from anywhere"
    );
    assert_eq!(
        app.call(
            "DELETE",
            "/api/sessions/nope",
            &[("authorization", &bearer(CTRL))]
        )
        .await
        .status,
        404,
        "an unknown session is not found"
    );
    *supervisor.mode.lock() = None;
    assert_eq!(
        app.call("GET", "/api/sessions", &[("authorization", &bearer(CTRL))])
            .await
            .json(),
        json!({"sessions": []}),
        "no active transport lists nothing"
    );
    let r = app.call("GET", "/api/status", &[]).await;
    assert_eq!(
        r.json(),
        json!({
            "current_mode": null,
            "available_modes": ["fake"],
            "enable_dual_mode": true,
            "ui_layout": "default",
            "ui_layout_allowed": ["default"],
            "ui_rust": false,
            "ui_rust_shell": "pulse",
            "ui_rust_shell_allowed": ["pulse", "tactile", "vector01", "aura", "classic"],
            "pelorus": false,
        }),
        "the status names the mode, the layouts, the pure-Rust UI shell flags, and whether Pelorus is served"
    );
    assert!(
        r.header("content-security-policy") == Some("frame-ancestors 'self'"),
        "every response carries the frame policy"
    );
    *supervisor.mode.lock() = Some("fake".into());
    let r = app.call("GET", "/api/health", &[]).await;
    assert!(r.status == 200 && r.body == "OK");

    let r = app
        .call("GET", "/api/metrics", &[("authorization", &bearer(VIEW))])
        .await;
    assert!(
        r.status == 200
            && r.body.contains("fps 60")
            && r.header("content-type") == Some("text/plain; version=1.0.0")
            && r.header("cache-control") == Some("no-cache, no-store, must-revalidate"),
        "a viewer token may scrape the metrics: {}",
        r.status
    );
    let r = app
        .call("GET", "/api/turn", &[("authorization", &bearer(VIEW))])
        .await;
    assert!(
        r.status == 200
            && r.header("content-type") == Some("application/json")
            && r.json()["iceServers"] == json!([]),
        "the TURN configuration is served as JSON"
    );

    let r = app
        .call_body(
            "POST",
            "/api/switch",
            &[("authorization", &bearer(CTRL))],
            b"[]",
        )
        .await;
    assert!(
        r.status == 400 && r.json()["message"] == "Request body must be a JSON object",
        "{}",
        r.body
    );
    let r = app
        .call_body(
            "POST",
            "/api/switch",
            &[("authorization", &bearer(CTRL))],
            br#"{"mode": "nope"}"#,
        )
        .await;
    assert!(
        r.status == 400 && r.json()["message"] == "Service nope not found",
        "{}",
        r.body
    );
    let r = app
        .call_body(
            "POST",
            "/api/switch",
            &[("authorization", &bearer(CTRL))],
            b"{",
        )
        .await;
    assert_eq!(r.status, 400, "a body that is not JSON is refused");
    app.stop().await;

    let no_dual = HttpConfig {
        enable_dual_mode: false,
        ..secure_config()
    };
    let state = AppState::new(
        no_dual,
        FixedSupervisor::new(Some("websockets"), &["websockets", "webrtc"]),
    )
    .with_turn(Arc::new(FixedTurn(TurnVerdict::Starting)));
    state
        .tokens
        .provision(json!({CTRL: {"role": "controller"}}).as_object().unwrap());
    let app = TestServer::start(build(state, Vec::new())).await;
    let r = app
        .call_body(
            "POST",
            "/api/switch",
            &[("authorization", &bearer(CTRL))],
            br#"{"mode": "webrtc"}"#,
        )
        .await;
    assert!(r.status == 403 && r.json()["message"] == "Dual streaming mode disabled");
    let r = app
        .call("GET", "/api/turn", &[("authorization", &bearer(CTRL))])
        .await;
    assert!(
        r.status == 503 && r.header("retry-after") == Some("1"),
        "a starting WebRTC service asks for a retry"
    );
    assert_eq!(
        app.call("GET", "/api/metrics", &[("authorization", &bearer(CTRL))])
            .await
            .status,
        404,
        "the metrics route exists only when enabled"
    );
    app.stop().await;
}

/// The session mode route takes the master token in either header, refuses a viewer's switch
/// and a body naming no mode, and answers 404 where no window manager runs.
#[tokio::test]
async fn the_session_mode_route_is_a_control_endpoint() {
    let (app, _state) = stub_server(secure_config()).await;
    let r = app.call("GET", "/api/session", &[]).await;
    assert_eq!(r.status, 401, "no credential is challenged");
    let r = app
        .call(
            "GET",
            "/api/session",
            &[(MASTER_TOKEN_HEADER, &bearer(MASTER))],
        )
        .await;
    assert!(
        r.status == 404 && r.json()["message"] == "No window manager runs",
        "the named-header master token reads the mode: {} {}",
        r.status,
        r.body
    );
    let desktop = br#"{"desktop": true}"#;
    let r = app
        .call_body(
            "POST",
            "/api/session",
            &[("authorization", &bearer(VIEW))],
            desktop,
        )
        .await;
    assert_eq!(r.status, 403, "a viewer cannot switch the session");
    for body in [&br#"{"desktop": "yes"}"#[..], b"{}", b"[]", b"not json"] {
        let r = app
            .call_body(
                "POST",
                "/api/session",
                &[("authorization", &bearer(MASTER))],
                body,
            )
            .await;
        assert_eq!(r.status, 400, "{}", String::from_utf8_lossy(body));
    }
    let r = app
        .call_body(
            "POST",
            "/api/session",
            &[("authorization", &bearer(MASTER))],
            desktop,
        )
        .await;
    assert_eq!(r.status, 404, "nothing to switch without a window manager");
    let r = app
        .call_body(
            "POST",
            "/api/session",
            &[("cookie", &cookie(CTRL)), ("origin", "http://evil.example")],
            desktop,
        )
        .await;
    assert_eq!(
        r.status, 403,
        "another site's page cannot switch the session"
    );
    app.stop().await;
}

/// A table POSTed through the real route replaces the table and reconciles.
#[tokio::test]
async fn tokens_route() {
    let state = AppState::new(secure_config(), FixedSupervisor::new(None, &[]));
    let app = TestServer::start(build(state.clone(), Vec::new())).await;
    let r = app
        .call_body(
            "POST",
            "/api/tokens",
            &[("authorization", &bearer(MASTER))],
            b"[1]",
        )
        .await;
    assert!(
        r.status == 400 && r.body == "Bad Request",
        "a table that is not an object is refused with no detail"
    );
    let r = app
        .call_body(
            "POST",
            "/api/tokens",
            &[("authorization", &bearer(MASTER))],
            br#"{"a": "controller"}"#,
        )
        .await;
    assert_eq!(r.status, 400, "an entry that is not an object is refused");
    assert!(
        !state.tokens.is_gate_open(),
        "a refused table opens nothing"
    );
    let r = app.call_body("POST", "/api/tokens", &[("authorization", &bearer(MASTER))],
                          br#"{"t1": {"role": "controller", "slot": "2", "mk_control": true}, "t2": {"slot": [1, 2]}}"#).await;
    assert!(r.status == 200 && r.body == "OK");
    assert!(state.tokens.is_gate_open());
    assert_eq!(state.tokens.lookup("t1").unwrap().slot_json(), json!(2));
    assert_eq!(
        state.tokens.lookup("t2").unwrap().slot_json(),
        json!([1, 2])
    );
    assert_eq!(state.tokens.active_mk_token().as_deref(), Some("t1"));
    app.stop().await;
}

/// The frame policy the operator names is sent on every response, including the page.
#[tokio::test]
async fn frame_ancestors_header() {
    let cases = [
        ("", Some("frame-ancestors 'self'")),
        ("'self'", Some("frame-ancestors 'self'")),
        (
            "self, http://localhost:9000",
            Some("frame-ancestors 'self' http://localhost:9000"),
        ),
        ("*", Some("frame-ancestors *")),
        ("';'", None),
    ];
    for (value, expect) in cases {
        let config = HttpConfig {
            frame_ancestors: value.into(),
            ..HttpConfig::default()
        };
        let state = AppState::new(config, FixedSupervisor::new(None, &[]))
            .with_web_client(embedded_client());
        let app = TestServer::start(build(state, Vec::new())).await;
        let r = app.call("GET", "/", &[]).await;
        assert!(
            r.status == 200 && r.body.contains("<html"),
            "the page is served: {}",
            r.status
        );
        assert_eq!(
            r.header("content-security-policy"),
            expect,
            "frame_ancestors={value:?}"
        );
        assert_eq!(
            r.header("cache-control"),
            Some("no-cache"),
            "the entry page is revalidated on every load"
        );
        let r = app.call("GET", "/api/health", &[]).await;
        assert_eq!(
            r.header("content-security-policy"),
            expect,
            "an API response carries it too"
        );
        app.stop().await;
    }
}

/// A page load's files as `build.rs` embeds them: the entry page, the core, the manifest and
/// an icon under fixed names, and a script and a font the build names by content hash.
fn embedded_client() -> Option<WebClient> {
    let core = "export function connect() { return 'selkies'; }\n".repeat(64);
    let app = "import { connect } from '../selkies-core.js';\nconnect();\n".repeat(64);
    let font: Vec<u8> = (0..256u64)
        .flat_map(|i| (i.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 7).to_le_bytes())
        .collect();
    let table = super::embedded::leak(
        &[
            (
                "index.html",
                b"<!doctype html><html><body>embedded</body></html>",
            ),
            ("selkies-core.js", core.as_bytes()),
            ("manifest.json", b"{\"name\":\"Selkies\"}"),
            ("favicon.ico", b"\x00\x00\x01\x00"),
            ("unfocused.svg", b"<svg/>"),
            ("assets/app-abc123.js", app.as_bytes()),
            ("assets/inter-abc123.woff2", &font),
        ],
        784_111_777,
    );
    Some(WebClient::Embedded(table))
}

/// The embedded client: gzip to whoever takes it, the file as it is to whoever does not, an
/// entity tag per representation and the table's date as validators, the revalidation rule
/// per file, and nothing a request could name outside the table.
#[tokio::test]
async fn the_embedded_client_is_served_from_its_table() {
    let state = AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[]))
        .with_web_client(embedded_client());
    let app = TestServer::start(build(state, Vec::new())).await;
    let gzip = [("accept-encoding", "gzip, deflate, br")];
    let r = app.call("GET", "/selkies-core.js", &gzip).await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.header("content-encoding"),
        Some("gzip"),
        "a compressed file goes out as it is stored"
    );
    assert_eq!(r.header("content-type"), Some("text/javascript"));
    assert_eq!(r.header("vary"), Some("accept-encoding"));
    assert_eq!(
        r.header("cache-control"),
        Some("no-cache"),
        "the core revalidates"
    );
    assert_eq!(
        r.header("last-modified"),
        Some("Sun, 06 Nov 1994 08:49:37 GMT")
    );
    let gzip_tag = r.header("etag").expect("a tag").to_string();
    let identity = app.call("GET", "/selkies-core.js", &[]).await;
    assert_eq!(identity.status, 200);
    assert!(
        identity.header("content-encoding").is_none(),
        "a client naming no gzip gets none"
    );
    assert!(
        identity.body.starts_with("export function connect()"),
        "inflated for it"
    );
    assert_eq!(
        identity.header("content-length"),
        Some(identity.body.len().to_string().as_str())
    );
    assert_eq!(identity.header("vary"), Some("accept-encoding"));
    let identity_tag = identity.header("etag").expect("a tag").to_string();
    assert_ne!(
        gzip_tag, identity_tag,
        "each representation has a tag of its own"
    );

    let r = app
        .call(
            "GET",
            "/selkies-core.js",
            &[("if-none-match", &gzip_tag), gzip[0]],
        )
        .await;
    assert_eq!(
        (r.status, r.header("cache-control"), r.header("etag")),
        (304, Some("no-cache"), Some(gzip_tag.as_str())),
        "revalidation is a 304 keeping the rule"
    );
    assert!(r.body.is_empty());
    let r = app
        .call(
            "GET",
            "/selkies-core.js",
            &[("if-none-match", &identity_tag), gzip[0]],
        )
        .await;
    assert_eq!(
        r.status, 200,
        "the other representation's tag does not match"
    );
    let r = app
        .call(
            "GET",
            "/assets/app-abc123.js",
            &[("if-modified-since", "Sun, 06 Nov 1994 08:49:37 GMT")],
        )
        .await;
    assert_eq!(r.status, 304, "the date validates where no tag is sent");

    let r = app.call("GET", "/assets/app-abc123.js", &gzip).await;
    assert!(
        r.status == 200
            && r.header("content-encoding") == Some("gzip")
            && r.header("cache-control").is_none(),
        "a hashed asset keeps heuristic caching: {} {:?}",
        r.status,
        r.header("cache-control")
    );
    assert!(r.header("last-modified").is_some(), "which its date allows");
    let r = app.call("GET", "/assets/inter-abc123.woff2", &gzip).await;
    assert_eq!(r.status, 200);
    assert!(
        r.header("content-encoding").is_none() && r.header("vary").is_none(),
        "a font gzip cannot shorten is stored and sent as it is"
    );
    assert_eq!(r.header("content-type"), Some("font/woff2"));
    for path in ["/manifest.json", "/favicon.ico"] {
        let r = app.call("GET", path, &gzip).await;
        assert!(
            r.status == 200 && r.header("cache-control").is_none(),
            "{path} keeps heuristic caching"
        );
    }
    let r = app.call("GET", "/", &gzip).await;
    assert!(
        r.status == 200
            && r.body.contains("embedded")
            && r.header("cache-control") == Some("no-cache"),
        "the entry page: {} {:?}",
        r.status,
        r.header("cache-control")
    );
    let r = app.call("GET", "/index.html", &[]).await;
    assert!(r.status == 200 && r.header("cache-control") == Some("no-cache"));
    assert_eq!(r.header("content-type"), Some("text/html"));

    let r = app
        .call("GET", "/selkies-core.js", &[("range", "bytes=0-9")])
        .await;
    assert_eq!(
        (r.status, r.body.len()),
        (200, identity.body.len()),
        "a range request gets the whole file"
    );
    let r = app.call("HEAD", "/selkies-core.js", &[]).await;
    assert_eq!(r.status, 200, "HEAD answers");
    assert_eq!(
        r.header("content-length"),
        Some(identity.body.len().to_string().as_str())
    );
    assert!(r.body.is_empty(), "with no body");
    for path in [
        "/nothing-here.js",
        "/../Cargo.toml",
        "/assets/",
        "/assets",
        "/assets/../index.html",
    ] {
        assert_eq!(
            app.call("GET", path, &[]).await.status,
            404,
            "{path} names no file of the table"
        );
    }
    for path in ["/", "/index.html", "/api/file-manager/rename"] {
        let r = app.call("POST", path, &[]).await;
        assert!(
            r.status == 405 && r.header("allow") == Some("GET, HEAD"),
            "a POST to {path} the client's catch-all takes is 405, not {}",
            r.status
        );
    }
    app.stop().await;
}

/// One listen case: the flags, the addresses the start line must name, and what answers where.
type ListenCase<'a> = (Vec<&'a str>, Vec<String>, [(&'a str, &'a str); 3]);

/// The reachability matrix of the listen settings, as a user passes them.
#[tokio::test]
async fn listen_address_matrix() {
    if super::testing::rerun_alone("http::route_tests::listen_address_matrix") {
        return;
    }
    use super::testing::parse_settings;
    let has_v6 = std::net::TcpListener::bind("[::1]:0").is_ok();
    let lan = lan_address();
    let v6 = |hosts: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = hosts
            .iter()
            .filter(|h| has_v6 || !h.contains("::"))
            .map(|h| h.to_string())
            .collect();
        v.sort();
        v
    };
    let v6_status = if has_v6 { "200" } else { "refused" };
    let cases: Vec<ListenCase> = vec![
        (
            vec![],
            v6(&["127.0.0.1", "[::1]"]),
            [("127.0.0.1", "200"), ("::1", v6_status), ("lan", "refused")],
        ),
        (
            vec!["--addr=0.0.0.0"],
            vec!["0.0.0.0".into()],
            [("127.0.0.1", "200"), ("::1", "refused"), ("lan", "200")],
        ),
        (
            vec!["--public"],
            v6(&["0.0.0.0", "[::]"]),
            [("127.0.0.1", "200"), ("::1", v6_status), ("lan", "200")],
        ),
        (
            vec!["--public=false", "--addr=127.0.0.1"],
            vec!["127.0.0.1".into()],
            [("127.0.0.1", "200"), ("::1", "refused"), ("lan", "refused")],
        ),
    ];
    for (flags, bound, expect) in cases {
        let port = super::testing::free_port();
        let port_flag = format!("--port={port}");
        let mut args = vec![
            "--enable-basic-auth=false",
            "--enable-https=false",
            port_flag.as_str(),
        ];
        args.extend(flags.iter());
        let settings = parse_settings(&args, &[]);
        if flags.is_empty() {
            assert_eq!(
                settings.addr(),
                "localhost",
                "the built-in listen address is localhost"
            );
        }
        let config = HttpConfig::from_settings(&settings);
        let state = AppState::new(config.clone(), FixedSupervisor::new(None, &[]));
        let listener = super::listen::start(build(state, Vec::new()), &config.listen, None)
            .await
            .expect("listen");
        let label = flags.join(" ");
        let mut named: Vec<String> = listener
            .endpoint()
            .split(", ")
            .map(|site| {
                site.trim_start_matches("http://")
                    .rsplit_once(':')
                    .map(|(h, _)| h.to_string())
                    .unwrap_or_default()
            })
            .collect();
        named.sort();
        assert_eq!(
            named, bound,
            "{label}: the start line names every bound address"
        );
        for (where_, want) in expect {
            let host = match where_ {
                "127.0.0.1" => "127.0.0.1".to_string(),
                "::1" => "[::1]".to_string(),
                _ => match &lan {
                    Some(lan) => lan.clone(),
                    None => continue,
                },
            };
            let got = probe_health(&host, port).await;
            assert_eq!(
                got, want,
                "{label}: reachable exactly as documented at {where_}"
            );
        }
        listener.stop().await;
        assert!(
            std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(),
            "{label}: the address is free again after stop"
        );
    }
}

/// `200` when `/api/health` answers at `host:port`, `refused` when nothing does.
async fn probe_health(host: &str, port: u16) -> &'static str {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let connect = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::TcpStream::connect(format!("{host}:{port}")),
    )
    .await;
    let Ok(Ok(mut stream)) = connect else {
        return "refused";
    };
    if stream
        .write_all(
            format!("GET /api/health HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .is_err()
    {
        return "refused";
    }
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut out)).await;
    if out.starts_with(b"HTTP/1.1 200") {
        "200"
    } else {
        "refused"
    }
}

/// A non-loopback address of this host, or none when it has none.
fn lan_address() -> Option<String> {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect("192.0.2.1:9").ok()?;
    let ip = probe.local_addr().ok()?.ip();
    (!ip.is_loopback()).then(|| ip.to_string())
}

/// A connection carrying no request is closed after the idle timeout; one carrying a request
/// is not.
#[tokio::test]
async fn idle_connections() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let timeout = Duration::from_millis(1500);
    let slow = Routes::new().post(
        "/api/slow",
        Access::Viewer,
        |body: axum::body::Bytes| async move { format!("{}", body.len()) },
    );
    let state = AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[]));
    let cfg = ListenConfig {
        addr: "127.0.0.1".into(),
        port: 0,
        idle_timeout: timeout,
        ..ListenConfig::default()
    };
    let app = TestServer::start_with(build(state, vec![slow]), cfg).await;

    async fn closed_within(stream: &mut tokio::net::TcpStream, within: Duration) -> bool {
        let mut buf = [0u8; 4096];
        let deadline = tokio::time::Instant::now() + within;
        loop {
            match tokio::time::timeout_at(deadline, stream.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return true,
                Ok(Ok(_)) => continue,
                Err(_) => return false,
            }
        }
    }

    let cases: [(&str, &[u8]); 3] = [
        ("a connection that sends nothing", b""),
        (
            "a connection stopped inside its request headers",
            b"GET /api/health HTTP/1.1\r\nHost: x\r\n",
        ),
        (
            "a kept-alive connection idle after a response",
            b"GET /api/health HTTP/1.1\r\nHost: x\r\n\r\n",
        ),
    ];
    for (label, sent) in cases {
        let mut stream = app.connect().await;
        if !sent.is_empty() {
            stream.write_all(sent).await.unwrap();
        }
        if sent.ends_with(b"\r\n\r\n") {
            let mut buf = [0u8; 4096];
            let _ = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await;
        }
        assert!(
            !closed_within(&mut stream, timeout / 3).await,
            "{label} stays open before the timeout"
        );
        let started = std::time::Instant::now();
        assert!(
            closed_within(&mut stream, timeout + Duration::from_secs(3)).await,
            "{label} is closed after it"
        );
        let took = started.elapsed();
        assert!(
            took > timeout / 3,
            "{label} was closed at {took:?}, not before the timeout"
        );
    }

    // A request in progress is never idle: a body trickling for twice the timeout still lands.
    let body = b"xxxxxxxx";
    let mut stream = app.connect().await;
    stream.write_all(format!("POST /api/slow HTTP/1.1\r\nHost: x\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
                             body.len()).as_bytes()).await.unwrap();
    let started = std::time::Instant::now();
    for byte in body {
        tokio::time::sleep(timeout * 2 / body.len() as u32).await;
        stream.write_all(&[*byte]).await.unwrap();
    }
    let mut reply = [0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut reply))
        .await
        .unwrap()
        .unwrap();
    let reply = String::from_utf8_lossy(&reply[..n]).into_owned();
    assert!(
        reply.starts_with("HTTP/1.1 200") && reply.ends_with("8") && started.elapsed() > timeout,
        "an upload whose body takes longer than the timeout still lands: {reply:?}"
    );
    app.stop().await;
}

/// A refused request with an unread body closes its connection, so the body is never parsed
/// as the next request.
#[tokio::test]
async fn refusal_closes_an_unread_body() {
    let state = AppState::new(secure_config(), FixedSupervisor::new(None, &[]));
    let app = TestServer::start(build(state, Vec::new())).await;
    let r = app
        .call_body("POST", "/api/tokens", &[], b"{\"a\": {}}")
        .await;
    assert!(
        r.status == 401 && r.header("connection") == Some("close"),
        "{} {:?}",
        r.status,
        r.header("connection")
    );
    let r = app.call("GET", "/api/health", &[]).await;
    assert_eq!(
        r.status, 200,
        "the next request on a fresh connection is served"
    );
    app.stop().await;
}

/// A server on a Unix socket answers on it and leaves no file behind.
#[tokio::test]
async fn unix_socket_server() {
    if super::testing::rerun_alone("http::route_tests::unix_socket_server") {
        return;
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = super::testing::tempfile_dir("selkies-unix-srv-");
    let path = dir.join("srv.sock");
    let state = AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[]));
    let cfg = ListenConfig {
        unix_socket: path.to_string_lossy().into_owned(),
        ..ListenConfig::default()
    };
    let listener = super::listen::start(build(state, Vec::new()), &cfg, None)
        .await
        .expect("listen");
    assert_eq!(listener.endpoint(), format!("unix://{}", path.display()));
    assert_eq!(listener.kind(), "Unix socket listener");
    let mut stream = tokio::net::UnixStream::connect(&path).await.unwrap();
    stream
        .write_all(b"GET /api/health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await.unwrap();
    assert!(
        out.starts_with(b"HTTP/1.1 200"),
        "{:?}",
        String::from_utf8_lossy(&out)
    );
    listener.stop().await;
    assert!(!path.exists(), "the socket file is removed on stop");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The file routes behind the real gate and prefix: what `files::RequestAuth` carries decides
/// them, for every credential, and a redirect keeps the prefix and the token.
#[tokio::test]
async fn file_routes_read_the_gates_verdict() {
    let root = super::testing::tempfile_dir("selkies-http-files-");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    let root_flag = format!("--file-manager-path={}", root.display());
    let settings = super::testing::parse_settings(
        &[root_flag.as_str(), "--file-transfers=upload,download"],
        &[],
    );
    let files = Arc::new(crate::files::FilesState::new(
        crate::files::FilesConfig::from_settings(&settings),
        crate::files::Hooks::default(),
    ));
    let extra = crate::files::routes().with_state(files);
    let config = HttpConfig {
        subfolder: "/desk".into(),
        ..secure_config()
    };
    let state = AppState::new(config, FixedSupervisor::new(None, &[]));
    state.tokens.provision(
        json!({CTRL: {"role": "controller"}, VIEW: {"role": "viewer"}})
            .as_object()
            .unwrap(),
    );
    let app = TestServer::start(build(state, vec![extra])).await;

    assert_eq!(
        app.call("GET", "/desk/api/files/", &[]).await.status,
        401,
        "no credential never reaches the route"
    );
    let r = app
        .call(
            "GET",
            "/desk/api/files/",
            &[("authorization", &bearer(VIEW))],
        )
        .await;
    assert!(
        r.status == 403 && r.body.contains("View-only"),
        "a viewer token is held to the ceiling: {} {}",
        r.status,
        r.body
    );
    let r = app
        .call(
            "GET",
            "/desk/api/files/",
            &[("authorization", &bearer(CTRL))],
        )
        .await;
    assert_eq!(
        r.status, 200,
        "a controller token lists the files: {}",
        r.body
    );
    let r = app
        .call("GET", &format!("/desk/api/files/sub?token={CTRL}"), &[])
        .await;
    assert_eq!(r.status, 301, "a directory without its slash redirects");
    assert_eq!(
        r.header("location"),
        Some(format!("/desk/api/files/sub/?token={CTRL}").as_str()),
        "keeping the prefix the route was reached under, and the token"
    );
    let upload = [
        ("authorization", bearer(CTRL)),
        ("x-upload-path", "landed.bin".to_string()),
    ];
    let r = app
        .call_body("POST", "/desk/api/upload", &hdrs_of(&upload), b"payload")
        .await;
    assert_eq!(
        r.status, 200,
        "an upload through the gate lands: {}",
        r.body
    );
    assert_eq!(std::fs::read(root.join("landed.bin")).unwrap(), b"payload");

    let mkdir = br#"{"path": "made"}"#;
    let r = app
        .call_body(
            "POST",
            "/desk/api/file-manager/mkdir",
            &[
                ("authorization", &bearer(CTRL)),
                ("origin", "https://evil.example"),
            ],
            mkdir,
        )
        .await;
    assert_eq!(
        r.status, 403,
        "the Origin rule's answer reaches the route, past a Bearer token: {}",
        r.body
    );
    assert!(!root.join("made").exists());
    let origin = app.origin();
    let r = app
        .call_body(
            "POST",
            "/desk/api/file-manager/mkdir",
            &[("authorization", &bearer(CTRL)), ("origin", &origin)],
            mkdir,
        )
        .await;
    assert_eq!(r.status, 200, "and a same-origin one passes: {}", r.body);
    assert!(root.join("made").is_dir());
    app.stop().await;

    let open = AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[]));
    let settings = super::testing::parse_settings(
        &[root_flag.as_str(), "--file-transfers=upload,download"],
        &[],
    );
    let files = Arc::new(crate::files::FilesState::new(
        crate::files::FilesConfig::from_settings(&settings),
        crate::files::Hooks::default(),
    ));
    let app = TestServer::start(build(open, vec![crate::files::routes().with_state(files)])).await;
    assert_eq!(
        app.call("GET", "/api/files/", &[]).await.status,
        200,
        "an open server sets no ceiling"
    );
    app.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

fn hdrs_of<'a>(pairs: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    pairs.iter().map(|(k, v)| (*k, v.as_str())).collect()
}

/// A real upgrade through the listener and the gate: the token subprotocol is read, `selkies`
/// is selected, and the socket carries a frame both ways.
#[tokio::test]
async fn websocket_handshake_through_the_listener() {
    use crate::ws::upgrade::{WebSocket, WebSocketUpgrade};
    use axum::http::HeaderMap;
    use base64::Engine;
    use futures::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn echo(mut socket: WebSocket) {
        while let Some(Ok(message)) = socket.next().await {
            if message.is_text() && socket.send(message).await.is_err() {
                return;
            }
        }
    }
    async fn handler(ws: WebSocketUpgrade, headers: HeaderMap) -> Response {
        let token = super::auth::handshake_session_token(&headers, None);
        assert_eq!(token.unwrap().as_deref(), Some(CTRL));
        ws.protocols([super::auth::SESSION_TOKEN_PROTOCOL])
            .on_upgrade(echo)
    }
    let extra = Routes::new().get("/api/websockets", Access::Socket, handler);
    let config = HttpConfig {
        subfolder: "/desk".into(),
        ..secure_config()
    };
    let state = AppState::new(config, FixedSupervisor::new(None, &[]));
    let app = TestServer::start(build(state, vec![extra])).await;

    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(CTRL);
    let handshake = |origin: &str| {
        format!(
            "GET /desk/api/websockets HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\
                 Sec-WebSocket-Protocol: selkies, selkies.token.{encoded}\r\n{origin}\r\n",
            app.port
        )
    };
    let mut refused = app.connect().await;
    refused
        .write_all(handshake("Origin: https://evil.example\r\n").as_bytes())
        .await
        .unwrap();
    let mut buf = [0u8; 2048];
    let n = refused.read(&mut buf).await.unwrap();
    assert!(
        buf[..n].starts_with(b"HTTP/1.1 403"),
        "a foreign Origin never upgrades: {:?}",
        String::from_utf8_lossy(&buf[..n])
    );

    let mut stream = app.connect().await;
    stream.write_all(handshake("").as_bytes()).await.unwrap();
    let n = stream.read(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
    assert!(
        head.starts_with("http/1.1 101"),
        "the upgrade passes its own token gate: {head}"
    );
    assert!(
        head.contains("sec-websocket-protocol: selkies\r\n"),
        "selkies is selected and the token never echoed: {head}"
    );
    assert!(!head.contains("content-security-policy: frame-ancestors 'none'"));

    // One masked text frame "hi" (RFC 6455 5.3), answered unmasked.
    stream
        .write_all(&[0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2])
        .await
        .unwrap();
    let n = stream.read(&mut buf).await.unwrap();
    assert_eq!(
        &buf[..n],
        &[0x81, 0x02, b'h', b'i'],
        "the upgraded socket carries frames"
    );
    app.stop().await;
}

/// A browser on the IPv6 loopback is moved to the IPv4 one by a real 302, and nothing else is.
#[tokio::test]
async fn ipv6_loopback_redirect_on_the_listener() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if std::net::TcpListener::bind("[::1]:0").is_err() {
        eprintln!("SKIP the IPv6 loopback redirect: this host has no ::1");
        return;
    }
    let config = HttpConfig {
        subfolder: "/desk".into(),
        ..HttpConfig::default()
    };
    let state =
        AppState::new(config, FixedSupervisor::new(None, &[])).with_web_client(embedded_client());
    let cfg = ListenConfig {
        addr: "127.0.0.1,::1".into(),
        port: 0,
        ..ListenConfig::default()
    };
    let app = TestServer::start_with(build(state, Vec::new()), cfg).await;
    let port = app.port;
    let ask = |host: &'static str, addr: &'static str, path: &'static str| async move {
        let mut stream = tokio::net::TcpStream::connect((addr, port)).await.unwrap();
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).into_owned()
    };
    let moved = ask("localhost", "::1", "/desk/?token=t").await;
    assert!(moved.starts_with("HTTP/1.1 302"), "{moved}");
    assert!(
        moved.to_ascii_lowercase().contains(&format!(
            "location: http://127.0.0.1:{port}/desk/?token=t\r\n"
        )),
        "{moved}"
    );
    assert!(
        ask("example.com", "::1", "/desk/")
            .await
            .starts_with("HTTP/1.1 200"),
        "a proxy's own name stays"
    );
    assert!(
        ask("localhost", "127.0.0.1", "/desk/")
            .await
            .starts_with("HTTP/1.1 200"),
        "the IPv4 loopback stays"
    );
    app.stop().await;
}

/// Behind a login, a browser on the IPv6 loopback is moved before it is asked to sign in, so
/// it signs in once, at the origin it stays on.
#[tokio::test]
async fn ipv6_loopback_redirect_precedes_the_login() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if std::net::TcpListener::bind("[::1]:0").is_err() {
        eprintln!("SKIP the IPv6 loopback redirect: this host has no ::1");
        return;
    }
    let config = HttpConfig {
        enable_basic_auth: true,
        basic_auth_password: "secret".into(),
        ..HttpConfig::default()
    };
    let state =
        AppState::new(config, FixedSupervisor::new(None, &[])).with_web_client(embedded_client());
    let cfg = ListenConfig {
        addr: "127.0.0.1,::1".into(),
        port: 0,
        ..ListenConfig::default()
    };
    let app = TestServer::start_with(build(state, Vec::new()), cfg).await;
    let port = app.port;
    let ask = |addr: &'static str, path: &'static str| async move {
        let mut stream = tokio::net::TcpStream::connect((addr, port)).await.unwrap();
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).into_owned()
    };
    let moved = ask("::1", "/").await;
    assert!(moved.starts_with("HTTP/1.1 302"), "{moved}");
    assert!(
        moved
            .to_ascii_lowercase()
            .contains(&format!("location: http://127.0.0.1:{port}/\r\n")),
        "{moved}"
    );
    assert!(
        ask("127.0.0.1", "/").await.starts_with("HTTP/1.1 401"),
        "the page it is moved to asks for the login"
    );
    assert!(
        !ask("::1", "/api/health").await.starts_with("HTTP/1.1 302"),
        "nothing but the entry page is moved"
    );
    app.stop().await;
}

/// The access line of a real request carries neither query.
#[tokio::test]
async fn access_log_has_no_query() {
    if super::testing::rerun_alone("http::route_tests::access_log_has_no_query") {
        return;
    }
    let sink = super::testing::Capture::install();
    let mut config = HttpConfig::default();
    config.listen.access_log = true;
    let state = AppState::new(config, FixedSupervisor::new(None, &[]));
    let app = TestServer::start(build(state, Vec::new())).await;
    let referer = "http://example.test/?token=ref-tok";
    app.call(
        "GET",
        "/api/status?token=s3cret-tok",
        &[("referer", referer)],
    )
    .await;
    let served: Vec<String> = sink
        .lines_for("access")
        .into_iter()
        .filter(|l| l.contains("/api/status"))
        .collect();
    assert_eq!(
        served.len(),
        1,
        "the server's access log line names the path: {served:?}"
    );
    assert!(
        !served[0].contains("s3cret-tok") && !served[0].contains("ref-tok"),
        "{}",
        served[0]
    );
    sink.remove();
    app.stop().await;
    let quiet = AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[]));
    assert!(
        !quiet.config.listen.access_log,
        "the access log is off unless asked for"
    );
}

/// The client under a subfolder, its validators, and a link leading out of the web root.
#[tokio::test]
async fn static_client_edges() {
    let web = super::testing::tempfile_dir("selkies-http-web-");
    let outside = super::testing::tempfile_dir("selkies-http-outside-");
    std::fs::write(web.join("index.html"), "<html>custom</html>").unwrap();
    std::fs::write(web.join("core.js"), "x").unwrap();
    std::fs::write(outside.join("secret.txt"), "secret").unwrap();
    std::os::unix::fs::symlink(outside.join("secret.txt"), web.join("away.txt")).unwrap();
    std::os::unix::fs::symlink(web.join("core.js"), web.join("alias.js")).unwrap();
    let root = super::static_files::resolve(&web.to_string_lossy());
    assert!(
        matches!(&root, Some(WebClient::Directory(dir)) if *dir == web),
        "a web_root holding an index.html wins"
    );
    let bundle = super::static_files::resolve(&outside.to_string_lossy());
    assert!(
        !matches!(&bundle, Some(WebClient::Directory(dir)) if *dir == outside),
        "one missing index.html is passed over"
    );

    let config = HttpConfig {
        subfolder: "/desk".into(),
        ..HttpConfig::default()
    };
    let state = AppState::new(config, FixedSupervisor::new(None, &[])).with_web_client(root);
    let app = TestServer::start(build(state, Vec::new())).await;
    let r = app.call("GET", "/desk/", &[]).await;
    assert!(
        r.status == 200 && r.body == "<html>custom</html>",
        "the page is served as is: {} {}",
        r.status,
        r.body
    );
    assert_eq!(r.header("cache-control"), Some("no-cache"));
    assert_eq!(
        app.call("GET", "/desk", &[]).await.status,
        404,
        "only the prefix with its slash is the page"
    );
    assert_eq!(app.call("GET", "/deskfoo/", &[]).await.status, 404);
    assert_eq!(
        app.call("GET", "/core.js", &[]).await.status,
        404,
        "outside the prefix nothing is served"
    );
    let r = app.call("GET", "/desk/core.js", &[]).await;
    let modified = r.header("last-modified").expect("a validator").to_string();
    let r = app
        .call("GET", "/desk/core.js", &[("if-modified-since", &modified)])
        .await;
    assert_eq!(
        (r.status, r.header("cache-control")),
        (304, Some("no-cache")),
        "revalidation is a 304 keeping the rule"
    );
    assert_eq!(
        app.call("GET", "/desk/core.js", &[("range", "bytes=0-0")])
            .await
            .status,
        206
    );
    assert_eq!(
        app.call("GET", "/desk/away.txt", &[]).await.status,
        404,
        "a link out of the web root is not served"
    );
    assert_eq!(
        app.call("GET", "/desk/alias.js", &[]).await.status,
        200,
        "one inside it is"
    );
    assert_eq!(app.call("POST", "/desk/core.js", &[]).await.status, 405);
    app.stop().await;
    let _ = std::fs::remove_dir_all(&web);
    let _ = std::fs::remove_dir_all(&outside);
}

/// A web-root name swapped for a link out of the root between the check and the serve: the
/// seam swaps it right after the check resolves it, and the link's target is not served; a name
/// toggled between a file and such a link while it is requested never serves the target either.
#[tokio::test]
async fn a_web_root_name_swapped_after_the_check_is_not_followed() {
    let web =
        std::fs::canonicalize(super::testing::tempfile_dir("selkies-http-swap-web-")).unwrap();
    let outside = super::testing::tempfile_dir("selkies-http-swap-outside-");
    std::fs::write(web.join("index.html"), "<html>custom</html>").unwrap();
    std::fs::write(outside.join("secret.txt"), "OUTSIDE-SECRET").unwrap();
    std::fs::write(web.join("swapped.txt"), "inside").unwrap();
    std::fs::write(web.join("toggled.txt"), "inside").unwrap();
    let root = super::static_files::resolve(&web.to_string_lossy());
    let state =
        AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[])).with_web_client(root);
    let app = TestServer::start(build(state, Vec::new())).await;

    crate::files::confine::seam::arm(&web.join("swapped.txt"), {
        let (web, outside) = (web.clone(), outside.clone());
        move || {
            std::fs::rename(web.join("swapped.txt"), web.join("swapped.moved")).unwrap();
            std::os::unix::fs::symlink(outside.join("secret.txt"), web.join("swapped.txt"))
                .unwrap();
        }
    });
    let r = app.call("GET", "/swapped.txt", &[]).await;
    assert!(
        web.join("swapped.txt").is_symlink() && r.status == 404 && !r.body.contains("OUTSIDE"),
        "the link swapped in after the check is not served: {} {}",
        r.status,
        r.body
    );

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let toggler = {
        let (web, outside, stop) = (web.clone(), outside.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = std::fs::remove_file(web.join("link.tmp"));
                std::os::unix::fs::symlink(outside.join("secret.txt"), web.join("link.tmp"))
                    .unwrap();
                std::fs::rename(web.join("link.tmp"), web.join("toggled.txt")).unwrap();
                std::fs::write(web.join("file.tmp"), "inside").unwrap();
                std::fs::rename(web.join("file.tmp"), web.join("toggled.txt")).unwrap();
            }
        })
    };
    let (mut leaked, mut served) = (0, 0);
    for _ in 0..1000 {
        let r = app.call("GET", "/toggled.txt", &[]).await;
        leaked += usize::from(r.body.contains("OUTSIDE"));
        served += usize::from(r.status == 200);
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    toggler.join().unwrap();
    assert_eq!(
        leaked, 0,
        "a name toggled to a link out is never served as its target ({served} of 1000 served)"
    );
    app.stop().await;
    let _ = std::fs::remove_dir_all(&web);
    let _ = std::fs::remove_dir_all(&outside);
}

/// A `Server` over the tokens file: a table on disk grants a route with no POST.
#[tokio::test]
async fn server_watches_the_tokens_file() {
    let dir = super::testing::tempfile_dir("selkies-http-server-");
    let path = dir.join("tokens.json");
    std::fs::write(&path, format!(r#"{{"{CTRL}": {{"role": "controller"}}}}"#)).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let mut config = HttpConfig {
        tokens_file: path.to_string_lossy().into_owned(),
        ..secure_config()
    };
    config.listen = ListenConfig {
        addr: "127.0.0.1".into(),
        port: 0,
        ..ListenConfig::default()
    };
    let state = AppState::new(config, FixedSupervisor::new(None, &[]));
    let server = super::Server::start(&state, build(state.clone(), Vec::new()))
        .await
        .expect("server");
    assert!(
        server.endpoint().starts_with("http://127.0.0.1:"),
        "{}",
        server.endpoint()
    );
    tokio::time::timeout(Duration::from_secs(5), state.tokens.wait_gate())
        .await
        .expect("the file opens the gate");
    assert!(state.tokens.lookup(CTRL).is_some());
    server.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A loopback address that nothing else here listens on or connects from, so that a port found free
/// on it stays free until the server under test takes it.
const OWN_ADDRESS: &str = "127.83.75.1";

/// A port that is free at `address`, for a setting that has to name one.
fn free_port_at(address: &str) -> u16 {
    let listener = std::net::TcpListener::bind((address, 0)).unwrap();
    listener.local_addr().unwrap().port()
}

/// An `https_port` opens a listener beside `port` that answers the same routes over TLS on
/// the configured certificate, minted there when the path holds none, while `port` stays plain
/// HTTP with `enable_https` off; the one contract endpoint names both.
#[tokio::test]
async fn an_https_port_serves_tls_beside_a_plain_http_port() {
    use rustls::pki_types::pem::PemObject;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if super::testing::rerun_alone(
        "http::route_tests::an_https_port_serves_tls_beside_a_plain_http_port",
    ) {
        return;
    }
    let dir = super::testing::tempfile_dir("selkies-http-dual-");
    let https_port = free_port_at(OWN_ADDRESS);
    let config = HttpConfig {
        listen: ListenConfig {
            addr: OWN_ADDRESS.into(),
            port: 0,
            ..ListenConfig::default()
        },
        port_given: true,
        https_port,
        tls: super::tls::TlsConfig {
            enable_https: false,
            cert: dir.join("cert.pem").to_string_lossy().into_owned(),
            key: dir.join("cert.key").to_string_lossy().into_owned(),
            reload_interval: 0,
        },
        ..HttpConfig::default()
    };
    let state = AppState::new(config, FixedSupervisor::new(None, &[]));
    let server = super::Server::start(&state, build(state.clone(), Vec::new()))
        .await
        .expect("server");
    let [plain, secure] = server.local_addrs() else {
        panic!("two listeners: {}", server.endpoint());
    };
    assert_eq!(secure.port(), https_port);
    assert_eq!(
        server.endpoint(),
        format!("http://{plain}, https://{secure}")
    );

    let request = b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
    let mut stream = tokio::net::TcpStream::connect(plain).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).await.unwrap();
    assert!(
        reply.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&reply)
    );

    let minted = rustls::pki_types::CertificateDer::from_pem_file(dir.join("cert.pem"))
        .expect("the certificate is minted at the configured path");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(minted).unwrap();
    let client = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let stream = tokio::net::TcpStream::connect(secure).await.unwrap();
    let mut tls = tokio_rustls::TlsConnector::from(Arc::new(client))
        .connect(
            // What the certificate is minted for.
            "127.0.0.1".try_into().unwrap(),
            stream,
        )
        .await
        .expect("the second port speaks TLS");
    tls.write_all(request).await.unwrap();
    let mut reply = Vec::new();
    let _ = tls.read_to_end(&mut reply).await;
    assert!(
        reply.starts_with(b"HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&reply)
    );
    server.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The HTTPS listener settles on the hybrid X25519MLKEM768 with a client that offers it, alone
/// or first as browsers do, so a session recorded today stays sealed against a quantum computer,
/// and still serves a client that offers a classical group alone, over TLS 1.3 or 1.2. TLS 1.2,
/// which has no hybrid, takes the provider's first classical group.
#[tokio::test]
async fn the_https_listener_settles_on_the_hybrid_group_and_serves_classical_clients() {
    use rustls::crypto::aws_lc_rs::{default_provider, kx_group};
    use rustls::pki_types::pem::PemObject;
    use rustls::{NamedGroup, ProtocolVersion};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if super::testing::rerun_alone(
        "http::route_tests::the_https_listener_settles_on_the_hybrid_group_and_serves_classical_clients",
    ) {
        return;
    }
    let classical = default_provider()
        .kx_groups
        .iter()
        .map(|group| group.name())
        .find(|name| *name != NamedGroup::X25519MLKEM768)
        .expect("a classical group");
    let dir = super::testing::tempfile_dir("selkies-http-groups-");
    let config = HttpConfig {
        listen: ListenConfig {
            addr: "127.0.0.1".into(),
            port: 0,
            ..ListenConfig::default()
        },
        tls: super::tls::TlsConfig {
            enable_https: true,
            cert: dir.join("cert.pem").to_string_lossy().into_owned(),
            key: dir.join("cert.key").to_string_lossy().into_owned(),
            reload_interval: 0,
        },
        ..HttpConfig::default()
    };
    let state = AppState::new(config, FixedSupervisor::new(None, &[]));
    let server = super::Server::start(&state, build(state.clone(), Vec::new()))
        .await
        .expect("server");
    let [secure] = server.local_addrs() else {
        panic!("one listener: {}", server.endpoint());
    };
    let secure = *secure;
    let minted = rustls::pki_types::CertificateDer::from_pem_file(dir.join("cert.pem"))
        .expect("the certificate is minted at the configured path");
    let tls13: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];
    let tls12: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS12];
    let clients = [
        (
            "hybrid alone",
            vec![kx_group::X25519MLKEM768],
            tls13,
            (ProtocolVersion::TLSv1_3, NamedGroup::X25519MLKEM768),
        ),
        (
            "every group, the hybrid first",
            default_provider().kx_groups,
            rustls::DEFAULT_VERSIONS,
            (ProtocolVersion::TLSv1_3, NamedGroup::X25519MLKEM768),
        ),
        (
            "X25519 alone",
            vec![kx_group::X25519],
            tls13,
            (ProtocolVersion::TLSv1_3, NamedGroup::X25519),
        ),
        (
            "P-256 alone",
            vec![kx_group::SECP256R1],
            tls13,
            (ProtocolVersion::TLSv1_3, NamedGroup::secp256r1),
        ),
        (
            "TLS 1.2",
            default_provider().kx_groups,
            tls12,
            (ProtocolVersion::TLSv1_2, classical),
        ),
    ];
    for (label, kx_groups, versions, expected) in clients {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(minted.clone()).unwrap();
        let provider = rustls::crypto::CryptoProvider {
            kx_groups,
            ..default_provider()
        };
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(versions)
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let stream = tokio::net::TcpStream::connect(secure).await.unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(Arc::new(client))
            .connect(
                rustls::pki_types::ServerName::IpAddress(secure.ip().into()),
                stream,
            )
            .await
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let (_, connection) = tls.get_ref();
        let settled = (
            connection.protocol_version(),
            connection
                .negotiated_key_exchange_group()
                .map(|group| group.name()),
        );
        assert_eq!(settled, (Some(expected.0), Some(expected.1)), "{label}");
        tls.write_all(b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut reply = Vec::new();
        let _ = tls.read_to_end(&mut reply).await;
        assert!(
            reply.starts_with(b"HTTP/1.1 200"),
            "{label}: {}",
            String::from_utf8_lossy(&reply)
        );
    }
    server.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// An upload over the server's own TLS lands whole under its name, a small one and one large
/// enough to be gauged on the requester's session socket alike, nothing of its staging left.
#[tokio::test]
async fn an_upload_over_the_servers_own_tls_lands_whole() {
    use rustls::pki_types::pem::PemObject;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if super::testing::rerun_alone(
        "http::route_tests::an_upload_over_the_servers_own_tls_lands_whole",
    ) {
        return;
    }
    let dir = super::testing::tempfile_dir("selkies-http-tls-upload-");
    let root = dir.join("files");
    std::fs::create_dir_all(&root).unwrap();
    let files = crate::files::testing::state(&root, Arc::default());
    let sessions = crate::files::testing::AnsweringSessions::new();
    files.set_hooks(crate::files::Hooks {
        sessions: Some(sessions.clone()),
        ..crate::files::Hooks::default()
    });
    let config = HttpConfig {
        listen: ListenConfig {
            addr: "127.0.0.1".into(),
            port: 0,
            ..ListenConfig::default()
        },
        tls: super::tls::TlsConfig {
            enable_https: true,
            cert: dir.join("cert.pem").to_string_lossy().into_owned(),
            key: dir.join("cert.key").to_string_lossy().into_owned(),
            reload_interval: 0,
        },
        ..HttpConfig::default()
    };
    let state = AppState::new(config, FixedSupervisor::new(None, &[]));
    let extra = crate::files::routes().with_state(files);
    let server = super::Server::start(&state, build(state.clone(), vec![extra]))
        .await
        .expect("server");
    let [secure] = server.local_addrs() else {
        panic!("one listener: {}", server.endpoint());
    };
    let secure = *secure;
    let minted = rustls::pki_types::CertificateDer::from_pem_file(dir.join("cert.pem"))
        .expect("the certificate is minted at the configured path");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(minted).unwrap();
    let client = Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth(),
    );
    let upload = |name: &'static str, body: Vec<u8>| {
        let client = client.clone();
        async move {
            let stream = tokio::net::TcpStream::connect(secure).await.unwrap();
            let mut tls = tokio_rustls::TlsConnector::from(client)
                .connect(
                    rustls::pki_types::ServerName::IpAddress(secure.ip().into()),
                    stream,
                )
                .await
                .expect("the port speaks TLS");
            let head = format!(
                "POST /api/upload HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Upload-Path: {name}\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            tls.write_all(head.as_bytes()).await.unwrap();
            tls.write_all(&body).await.unwrap();
            tls.flush().await.unwrap();
            let mut reply = Vec::new();
            let _ = tls.read_to_end(&mut reply).await;
            String::from_utf8_lossy(&reply).into_owned()
        }
    };
    let small = b"a small upload".to_vec();
    let reply = upload("small.bin", small.clone()).await;
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(!sessions.pinged(), "a small upload is not gauged");
    let large: Vec<u8> = (0..crate::files::pacing::TRANSFER_MIN_GAUGED_BYTES)
        .map(|i| u8::try_from(i % 251).expect("under 251"))
        .collect();
    let reply = tokio::time::timeout(Duration::from_secs(30), upload("large.bin", large.clone()))
        .await
        .expect("the gauged upload finishes");
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    assert!(sessions.pinged(), "a large one is gauged");
    assert_eq!(std::fs::read(root.join("small.bin")).unwrap(), small);
    assert_eq!(std::fs::read(root.join("large.bin")).unwrap(), large);
    let staged: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(staged.is_empty(), "{staged:?}");
    server.stop().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// The listeners a server with `config`'s listen settings brings up, as its contract endpoint
/// and its TCP addresses.
async fn listeners_of(config: HttpConfig) -> (String, Vec<std::net::SocketAddr>) {
    let state = AppState::new(config, FixedSupervisor::new(None, &[]));
    let server = super::Server::start(&state, build(state.clone(), Vec::new()))
        .await
        .expect("server");
    let up = (server.endpoint().to_string(), server.local_addrs().to_vec());
    server.stop().await;
    up
}

/// `https_port` with `port` left to its default is the one HTTPS port; a Unix socket takes the
/// default port's place, and a named `port` and an `https_port` are served beside it.
#[tokio::test]
async fn the_listen_settings_choose_the_listeners() {
    if super::testing::rerun_alone("http::route_tests::the_listen_settings_choose_the_listeners") {
        return;
    }
    let dir = super::testing::tempfile_dir("selkies-http-sides-");
    let free_port = || free_port_at(OWN_ADDRESS);
    let socket = dir.join("srv.sock").to_string_lossy().into_owned();
    let config = |unix_socket: &str, port_given, https_port| HttpConfig {
        listen: ListenConfig {
            addr: OWN_ADDRESS.into(),
            port: 0,
            unix_socket: unix_socket.into(),
            ..ListenConfig::default()
        },
        port_given,
        https_port,
        tls: super::tls::TlsConfig {
            enable_https: false,
            cert: dir.join("cert.pem").to_string_lossy().into_owned(),
            key: dir.join("cert.key").to_string_lossy().into_owned(),
            reload_interval: 0,
        },
        ..HttpConfig::default()
    };

    let https_port = free_port();
    let (endpoint, addrs) = listeners_of(config("", false, https_port)).await;
    assert_eq!(endpoint, format!("https://{OWN_ADDRESS}:{https_port}"));
    assert_eq!(addrs.len(), 1, "no plain port beside it");

    let (endpoint, addrs) = listeners_of(config(&socket, false, 0)).await;
    assert_eq!(endpoint, format!("unix://{socket}"));
    assert!(addrs.is_empty(), "the socket alone");

    let (endpoint, addrs) = listeners_of(config(&socket, true, 0)).await;
    assert_eq!(endpoint, format!("unix://{socket}, http://{}", addrs[0]));
    assert_eq!(addrs.len(), 1);

    let https_port = free_port();
    let (endpoint, addrs) = listeners_of(config(&socket, false, https_port)).await;
    assert_eq!(
        endpoint,
        format!("unix://{socket}, https://{OWN_ADDRESS}:{https_port}")
    );
    assert_eq!(addrs.len(), 1);

    let https_port = free_port();
    let (endpoint, addrs) = listeners_of(config(&socket, true, https_port)).await;
    assert_eq!(
        endpoint,
        format!(
            "unix://{socket}, http://{}, https://{OWN_ADDRESS}:{https_port}",
            addrs[0]
        )
    );
    assert_eq!(addrs.len(), 2);
}

/// With Pelorus off nothing under `pelorus` is served, however the path spells it: the gate
/// reads the name the file is looked up by, so a percent-encoded letter or separator does not
/// reach the page. With it on, `pelorus` moves to `pelorus/`, which is the page.
#[tokio::test]
async fn the_pelorus_page_is_closed_with_pelorus_off_however_its_path_is_encoded() {
    let client = || {
        Some(WebClient::Embedded(super::embedded::leak(
            &[
                ("index.html", b"<!doctype html><html>dashboard</html>"),
                ("pelorus/index.html", b"<!doctype html><html>pelorus</html>"),
            ],
            784_111_777,
        )))
    };
    let off = AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[]))
        .with_web_client(client());
    let app = TestServer::start(build(off, Vec::new())).await;
    for path in [
        "/pelorus",
        "/pelorus/",
        "/pelorus/index.html",
        "/%70elorus/",
        "/%70elorus/index.html",
        "/pelorus%2Findex.html",
        "/%70%65%6c%6f%72%75%73/index.html",
    ] {
        let r = app.call("GET", path, &[]).await;
        assert_eq!(r.status, 404, "{path} is closed with Pelorus off");
    }
    app.stop().await;

    let config = HttpConfig {
        pelorus: true,
        ..HttpConfig::default()
    };
    let on = AppState::new(config, FixedSupervisor::new(None, &[])).with_web_client(client());
    let app = TestServer::start(build(on, Vec::new())).await;
    let r = app.call("GET", "/pelorus", &[]).await;
    assert_eq!(
        (r.status, r.header("location")),
        (308, Some("pelorus/")),
        "pelorus moves to its directory"
    );
    for path in ["/pelorus/", "/%70elorus/"] {
        let r = app.call("GET", path, &[]).await;
        assert!(
            r.status == 200 && r.body.contains("pelorus"),
            "{path} is the page: {}",
            r.status
        );
        assert_eq!(r.header("cache-control"), Some("no-cache"), "{path}");
    }
    app.stop().await;
}

static CU_TOKEN: LazyLock<String> = LazyLock::new(drawn_password);

/// The Computer Use token the gate is configured with, drawn for the run.
fn cu() -> &'static str {
    &CU_TOKEN
}
const CU_REFUSAL: &str = r#"{"error":"unauthorized"}"#;

/// The body every refused request on an agents' route gets.
const AGENT_REFUSAL: &str = r#"{"message":"an agent's credential is required","status":"error"}"#;

/// A credential a request may present: what it is, its headers, and its query.
type Credential = (&'static str, Vec<(&'static str, String)>, &'static str);

/// Write `request` on a connection of its own and read the answer until the server closes it.
async fn raw_exchange(app: &TestServer, request: &[u8]) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = app.connect().await;
    let _ = stream.write_all(request).await;
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut answer)).await;
    String::from_utf8_lossy(&answer).into_owned()
}

/// Every credential of the server's own, in each mode it runs in, is refused on the Computer
/// Use routes, which take their token alone; that token opens the recorder beside them and no
/// other route, and is no session token.
#[tokio::test]
async fn computer_use_takes_its_token_and_no_other_credential() {
    use super::auth::{SOCKET_COOKIE, socket_cookie_value};
    use super::computer_use::ROUTES;
    use crate::core::Role;

    let with_token = |config: HttpConfig| HttpConfig {
        computer_use_token: cu().into(),
        basic_auth_viewonly_password: VIEW_PASSWORD.clone(),
        ..config
    };
    let modes = [
        (
            "open",
            HttpConfig {
                master_token: String::new(),
                ..secure_config()
            },
        ),
        (
            "basic",
            HttpConfig {
                master_token: String::new(),
                enable_basic_auth: true,
                ..secure_config()
            },
        ),
        ("secure", secure_config()),
        (
            "secure+basic",
            HttpConfig {
                enable_basic_auth: true,
                ..secure_config()
            },
        ),
    ];
    let socket_cookie = format!(
        "{SOCKET_COOKIE}={}",
        socket_cookie_value(Role::Controller, u64::MAX / 2)
    );
    let credentials: Vec<Credential> = vec![
        ("no credential", vec![], ""),
        (
            "the master token",
            vec![("authorization", bearer(MASTER))],
            "",
        ),
        (
            "the master token in its fallback header",
            vec![(MASTER_TOKEN_HEADER, bearer(MASTER))],
            "",
        ),
        (
            "a controller token",
            vec![("authorization", bearer(CTRL))],
            "",
        ),
        ("a viewer token", vec![("authorization", bearer(VIEW))], ""),
        (
            "the Basic login",
            vec![("authorization", basic("user", &PASSWORD))],
            "",
        ),
        (
            "the view-only Basic login",
            vec![("authorization", basic("user", &VIEW_PASSWORD))],
            "",
        ),
        ("a session cookie", vec![("cookie", cookie(CTRL))], ""),
        ("a socket cookie", vec![("cookie", socket_cookie)], ""),
        ("a query token", vec![], "?token=unit-ctrl-token"),
        (
            "its own token in the query",
            vec![],
            "?token=unit-computer-use-token",
        ),
        (
            "its own token in a cookie",
            vec![("cookie", cookie(cu()))],
            "",
        ),
        (
            "its own token in the master token's fallback header",
            vec![(MASTER_TOKEN_HEADER, bearer(cu()))],
            "",
        ),
        (
            "its own token as a Basic password",
            vec![("authorization", basic("user", cu()))],
            "",
        ),
        (
            "a token it is a prefix of",
            vec![("authorization", format!("Bearer {}x", cu()))],
            "",
        ),
        (
            "its token and more",
            vec![("authorization", format!("Bearer {} x", cu()))],
            "",
        ),
        (
            "its token under another scheme's case",
            vec![("authorization", format!("bearer {}", cu()))],
            "",
        ),
    ];
    for (mode, config) in modes {
        let (app, state) = stub_server(with_token(config)).await;
        for route in ROUTES {
            for (what, headers, query) in &credentials {
                let path = format!("{route}{query}");
                for method in ["POST", "GET"] {
                    let r = app.call(method, &path, &hdrs_of(headers)).await;
                    assert_eq!(
                        (
                            r.status,
                            r.header("www-authenticate"),
                            r.header("content-type"),
                            r.body.as_str()
                        ),
                        (401, Some("Bearer"), Some("application/json"), CU_REFUSAL),
                        "{mode}: {method} {route} with {what}"
                    );
                }
            }
        }
        let r = app
            .call("GET", "/record_status", &[("authorization", &bearer(cu()))])
            .await;
        assert_eq!(
            (r.status, r.header("content-type"), r.body.as_str()),
            (200, Some("application/json"), r#"{"active":false}"#),
            "{mode}: the token is served"
        );
        let granted = bearer(cu());
        let r = app
            .call_body(
                "POST",
                "/api/computer-use",
                &[("authorization", &granted)],
                b"not json",
            )
            .await;
        assert_eq!(
            r.status, 400,
            "{mode}: the action route among the server's own"
        );
        let r = app.call("POST", "/api/computer-use", &[]).await;
        assert_eq!((r.status, r.body.as_str()), (401, CU_REFUSAL), "{mode}");
        for method in ["GET", "POST", "DELETE"] {
            let r = app
                .call(method, "/api/recording", &[("authorization", &granted)])
                .await;
            assert_eq!(
                r.status, 200,
                "{mode}: {method} the recorder takes the token"
            );
            let r = app
                .call(method, "/api/recording", &[(MASTER_TOKEN_HEADER, &granted)])
                .await;
            let anonymous = app.call(method, "/api/recording", &[]).await;
            assert_eq!(
                r.status, anonymous.status,
                "{mode}: {method} the recorder takes it in Authorization alone"
            );
        }

        assert!(
            state.tokens.lookup(cu()).is_none(),
            "{mode}: the token is no session token, so no handshake takes it"
        );
        let elsewhere = GATED.iter().chain(&[
            ("POST", "/switch-stub"),
            ("GET", "/"),
            ("POST", "/api/tokens"),
            ("POST", "/api/switch"),
        ]);
        for (method, path) in elsewhere {
            let anonymous = app.call(method, path, &[]).await;
            for carrier in ["authorization", MASTER_TOKEN_HEADER] {
                let r = app.call(method, path, &[(carrier, &bearer(cu()))]).await;
                assert_eq!(
                    (r.status, &r.body),
                    (anonymous.status, &anonymous.body),
                    "{mode}: {method} {path} answers the token in {carrier} as it answers no credential"
                );
            }
            if mode != "open" && path.starts_with("/api/") {
                assert_eq!(anonymous.status, 401, "{mode}: {method} {path}");
            }
        }
        app.stop().await;
    }
}

/// One message of the Model Context Protocol from `agent`, as a client of the current revision
/// sends it, and what the server answers.
async fn mcp_call(app: &TestServer, agent: &str, query: &str, method: &str, name: &str) -> Reply {
    let mut params = json!({"_meta": {
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "tests", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    }});
    let authorization = bearer(agent);
    let mut headers = vec![
        ("authorization", authorization.as_str()),
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", method),
    ];
    if !name.is_empty() {
        params["name"] = json!(name);
        params["arguments"] = json!({});
        headers.push(("mcp-name", name));
    }
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let path = format!("/api/pelorus/mcp{query}");
    app.call_body("POST", &path, &headers, body.to_string().as_bytes())
        .await
}

fn parsed(reply: &Reply) -> serde_json::Value {
    serde_json::from_str(&reply.body).unwrap_or_else(|e| panic!("{e}: {}", reply.body))
}

/// An agent comes in by the credential a controller made for it, does with it what it was let do,
/// and is out with the next request once that is revoked or its maker is no controller any more.
#[tokio::test]
async fn an_agent_takes_its_own_credential_for_as_long_as_it_holds() {
    crate::settings::install(crate::settings::Settings::parse(&[], &|_| None));
    let state = AppState::new(secure_config(), FixedSupervisor::new(None, &[]));
    let provision = |table: serde_json::Value| state.tokens.provision(table.as_object().unwrap());
    provision(json!({CTRL: {"role": "controller"}, VIEW: {"role": "viewer"}}));
    let routes = crate::pelorus::agent_routes().with_state(state.clone());
    let app = TestServer::start(build(state.clone(), vec![routes])).await;
    let controller = bearer(CTRL);
    let let_in = async |name: &str, acts: bool, by: &str| {
        // The one that acts is given no pictures.
        let body = json!({"name": name, "acts": acts, "sees": !acts}).to_string();
        let by = [("authorization", by)];
        let made = app
            .call_body("POST", "/api/pelorus/agents", &by, body.as_bytes())
            .await;
        assert_eq!(made.status, 200, "{}", made.body);
        let made = parsed(&made);
        let text = |field: &str| made[field].as_str().unwrap().to_string();
        (text("id"), text("token"))
    };
    let (looker_id, looker) = let_in("Looker", false, &controller).await;
    let (_, helper) = let_in("Helper", true, &controller).await;
    let (_, operators) = let_in("Operator's", false, &bearer(MASTER)).await;

    let listed = app
        .call(
            "GET",
            "/api/pelorus/agents",
            &[("authorization", &controller)],
        )
        .await;
    assert!(listed.body.contains("Looker") && !listed.body.contains(&looker));
    assert!(!listed.body.contains("hash"), "{}", listed.body);

    let info = mcp_call(&app, &looker, "", "server/discover", "").await;
    assert_eq!(info.status, 200, "{}", info.body);
    assert!(parsed(&info)["result"]["instructions"].is_string());
    let offers = async |agent: &str, query: &str| -> Vec<String> {
        let reply = parsed(&mcp_call(&app, agent, query, "tools/list", "").await);
        let tools = reply["result"]["tools"].as_array().unwrap().clone();
        let name = |tool: serde_json::Value| tool["name"].as_str().unwrap().to_string();
        tools.into_iter().map(name).collect()
    };
    let looks = offers(&looker, "").await;
    assert!(looks.contains(&"wait".to_string()) && !looks.contains(&"click".to_string()));
    assert!(looks.contains(&"screenshot".to_string()), "{looks:?}");
    let looks = offers(&looker, "?screenshots=0").await;
    assert!(!looks.contains(&"screenshot".to_string()), "{looks:?}");
    let acts = offers(&helper, "?screenshots=1").await;
    assert!(acts.contains(&"click".to_string()));
    assert!(!acts.contains(&"screenshot".to_string()), "{acts:?}");
    let refused = parsed(&mcp_call(&app, &looker, "", "tools/call", "click").await);
    assert_eq!(refused["error"]["code"], -32602, "{refused}");

    // A client of an earlier revision opens with a handshake, and is given no session.
    let helper_bearer = bearer(&helper);
    let earlier = [
        ("authorization", helper_bearer.as_str()),
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
    ];
    let opening = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {},
        "clientInfo": {"name": "tests", "version": "1"},
    }});
    let opened = app
        .call_body(
            "POST",
            "/api/pelorus/mcp",
            &earlier,
            opening.to_string().as_bytes(),
        )
        .await;
    assert_eq!(opened.status, 200, "{}", opened.body);
    assert!(opened.header("mcp-session-id").is_none());
    assert_eq!(parsed(&opened)["result"]["protocolVersion"], "2025-06-18");

    let mut foreign = earlier.to_vec();
    foreign.push(("origin", "https://elsewhere.example"));
    let r = app
        .call_body(
            "POST",
            "/api/pelorus/mcp",
            &foreign,
            opening.to_string().as_bytes(),
        )
        .await;
    assert_eq!(r.status, 403, "another site's page");
    let r = app.call("GET", "/api/pelorus/mcp", &earlier).await;
    assert_eq!(r.status, 405, "{}", r.body);
    let long = vec![b' '; 2 * 1024 * 1024];
    let r = app
        .call_body("POST", "/api/pelorus/mcp", &earlier, &long)
        .await;
    assert_eq!(r.status, 413, "{}", r.body);
    for path in ["/api/pelorus/agents", "/api/sessions", "/api/files/"] {
        let r = app.call("GET", path, &earlier).await;
        assert_eq!(r.status, 401, "{path} takes no agent's credential");
    }

    let revoke = format!("/api/pelorus/agents/{looker_id}");
    let by = [("authorization", controller.as_str())];
    assert_eq!(app.call("DELETE", &revoke, &by).await.status, 200);
    let r = mcp_call(&app, &looker, "", "tools/list", "").await;
    assert_eq!((r.status, r.body.as_str()), (401, AGENT_REFUSAL));
    provision(json!({VIEW: {"role": "viewer"}}));
    let r = mcp_call(&app, &helper, "", "tools/list", "").await;
    assert_eq!(r.status, 401, "whoever let it in is no controller now");
    let r = mcp_call(&app, &operators, "", "tools/list", "").await;
    assert_eq!(r.status, 200, "the operator still is one");
    app.stop().await;
}

/// An agent's question outlives the call that put it, whose client may have given up, and goes as
/// its credential does: revoked, or with what the credential was made under.
#[tokio::test]
async fn a_question_goes_with_the_credential_of_who_asked() {
    if super::testing::rerun_alone(
        "http::route_tests::a_question_goes_with_the_credential_of_who_asked",
    ) {
        return;
    }
    use std::time::Duration;
    crate::settings::install(crate::settings::Settings::parse(&[], &|_| None));
    let state = AppState::new(secure_config(), FixedSupervisor::new(None, &[]));
    let provision = |table: serde_json::Value| state.tokens.provision(table.as_object().unwrap());
    let controller = bearer(CTRL);
    let by = [("authorization", controller.as_str())];
    let routes = crate::pelorus::agent_routes().with_state(state.clone());
    let app = TestServer::start(build(state.clone(), vec![routes])).await;
    let waiting = || {
        let told = crate::pelorus::presence::pending_announcement();
        told.and_then(|(_, told)| told.get("question").cloned())
    };
    let until = async |wanted: bool| {
        let there = async {
            while waiting().is_some() != wanted {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let there = tokio::time::timeout(Duration::from_secs(12), there).await;
        assert!(there.is_ok(), "a question waits: {}", !wanted);
    };
    for revoked in [true, false] {
        provision(json!({CTRL: {"role": "controller"}}));
        let made = app
            .call_body(
                "POST",
                "/api/pelorus/agents",
                &by,
                br#"{"name": "Asks", "acts": true}"#,
            )
            .await;
        let made = parsed(&made);
        let asking = bearer(made["token"].as_str().unwrap());
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "confirm", "arguments": {"question": "Go on?"},
        }})
        .to_string();
        let headers = [
            ("authorization", asking.as_str()),
            ("content-type", "application/json"),
            ("accept", "application/json, text/event-stream"),
        ];
        let called = app.call_body("POST", "/api/pelorus/mcp", &headers, call.as_bytes());
        let left = tokio::time::timeout(Duration::from_millis(700), called).await;
        assert!(left.is_err(), "the call waits for the person");
        until(true).await;
        assert_eq!(waiting().unwrap()["text"], "Go on?");
        if revoked {
            let path = format!("/api/pelorus/agents/{}", made["id"].as_str().unwrap());
            assert_eq!(app.call("DELETE", &path, &by).await.status, 200);
        } else {
            provision(json!({VIEW: {"role": "viewer"}}));
        }
        until(false).await;
    }
    app.stop().await;
}

/// A request whose body does not come keeps no other agent out, and ends as its credential does.
#[tokio::test]
async fn a_body_that_does_not_come_holds_nothing_past_its_credential() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    crate::settings::install(crate::settings::Settings::parse(&[], &|_| None));
    let state = AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[]));
    let routes = crate::pelorus::agent_routes().with_state(state.clone());
    let app = TestServer::start(build(state, vec![routes])).await;
    let let_in = async |name: &str| {
        let body = json!({"name": name}).to_string();
        let made = app
            .call_body("POST", "/api/pelorus/agents", &[], body.as_bytes())
            .await;
        let made = parsed(&made);
        let text = |field: &str| made[field].as_str().unwrap().to_string();
        (text("id"), text("token"))
    };
    let ((id, stalls), (_, other)) = (let_in("Stalls").await, let_in("Other").await);
    let host = app.origin().replace("http://", "");
    let mut held = Vec::new();
    for _ in 0..40 {
        let mut page = tokio::net::TcpStream::connect(&host).await.unwrap();
        let head = format!(
            "POST /api/pelorus/mcp HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {stalls}\r\n\
             Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
             Content-Length: 100\r\n\r\n{{"
        );
        page.write_all(head.as_bytes()).await.unwrap();
        held.push(page);
    }
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let r = mcp_call(&app, &other, "", "tools/list", "").await;
    assert_eq!(r.status, 200, "{}", r.body);
    let revoked = app
        .call("DELETE", &format!("/api/pelorus/agents/{id}"), &[])
        .await;
    assert_eq!(revoked.status, 200);
    let ended = async {
        for page in &mut held {
            let mut head = [0; 12];
            page.read_exact(&mut head).await.unwrap();
            assert!(matches!(&head[9..], b"503" | b"401"), "{head:?}");
        }
    };
    let ended = tokio::time::timeout(std::time::Duration::from_secs(10), ended).await;
    assert!(ended.is_ok(), "a revoked agent's request still waits");
    app.stop().await;
}

/// With no Computer Use token the four paths are 404 for every caller, in every mode, with
/// or without a web client behind them.
#[tokio::test]
async fn computer_use_is_absent_without_a_token() {
    use super::computer_use::ROUTES;
    let configs = [
        HttpConfig::default(),
        secure_config(),
        HttpConfig {
            enable_basic_auth: true,
            ..secure_config()
        },
        HttpConfig {
            master_token: String::new(),
            enable_basic_auth: true,
            ..secure_config()
        },
    ];
    for config in configs {
        for client in [None, embedded_client()] {
            let state = AppState::new(config.clone(), FixedSupervisor::new(None, &[]))
                .with_web_client(client);
            let app = TestServer::start(build(state, Vec::new())).await;
            for route in ROUTES {
                for authorization in [
                    None,
                    Some(bearer(MASTER)),
                    Some(bearer(cu())),
                    Some(bearer("")),
                    Some(basic("user", &PASSWORD)),
                ] {
                    let headers: Vec<(&str, &str)> = authorization
                        .iter()
                        .map(|a| ("authorization", a.as_str()))
                        .collect();
                    for method in ["POST", "GET"] {
                        let r = app.call(method, route, &headers).await;
                        assert_eq!(r.status, 404, "{method} {route} {authorization:?}");
                    }
                }
            }
            app.stop().await;
        }
    }
}

/// The routes answer in the standalone server's formats and status codes: JSON throughout,
/// 400 only for a body that is no action, a recorder command's failure in a 200, and a
/// request refused by its declared size or its framing before its body is read.
#[tokio::test]
async fn computer_use_answers_in_json_and_bounds_its_requests() {
    use super::computer_use::MAX_BODY;
    let config = HttpConfig {
        computer_use_token: cu().into(),
        subfolder: "/desk".into(),
        ..secure_config()
    };
    let state = AppState::new(config, FixedSupervisor::new(None, &[]));
    let app = TestServer::start(build(state, Vec::new())).await;
    let auth = bearer(cu());
    let authed = [("authorization", auth.as_str())];
    let json_of = |r: &super::testing::Reply| {
        assert_eq!(r.header("content-type"), Some("application/json"));
        r.json()
    };

    let r = app.call("POST", "/computer-use", &authed).await;
    assert_eq!(r.status, 404, "outside the prefix nothing is served");

    let r = app
        .call_body("POST", "/desk/computer-use", &authed, b"{\"action\":7}")
        .await;
    let error = json_of(&r)["error"].as_str().unwrap_or("").to_string();
    assert!(
        r.status == 400 && error.starts_with("Invalid JSON: "),
        "a body that is no action is a bad request: {} {error}",
        r.status
    );
    let r = app
        .call_body("GET", "/desk/computer-use", &authed, b"")
        .await;
    assert_eq!(r.status, 400, "an empty body is no action either");
    let r = app
        .call_body("POST", "/desk/computer-use", &authed, b"\xff\xfe")
        .await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (400, r#"{"error":"body is not UTF-8"}"#)
    );

    let r = app
        .call_body(
            "POST",
            "/desk/computer-use",
            &authed,
            b"{\"action\":\"no_such_action\"}",
        )
        .await;
    assert!(
        r.status == 200 && json_of(&r)["error"].is_string(),
        "an action that cannot run says so in a 200: {} {}",
        r.status,
        r.body
    );

    let r = app
        .call_body("POST", "/desk/record_start", &authed, b"{")
        .await;
    let error = json_of(&r)["error"].as_str().unwrap_or("").to_string();
    assert!(
        r.status == 200 && error.starts_with("Invalid JSON: "),
        "the recorder reports a bad start in a 200: {} {error}",
        r.status
    );
    let r = app
        .call_body(
            "POST",
            "/desk/record_start",
            &authed,
            b"{\"path\":\"notes.txt\"}",
        )
        .await;
    assert_eq!(
        (r.status, r.body.as_str()),
        (400, r#"{"error":"a recording's name must end in .mp4"}"#),
        "a recording named other than an MP4 is a bad request"
    );
    let r = app
        .call_body("POST", "/desk/record_stop", &authed, b"")
        .await;
    assert_eq!(
        (r.status, json_of(&r)["error"].as_str()),
        (200, Some("no recording is active"))
    );
    let r = app
        .call_body("GET", "/desk/record_status", &authed, b"")
        .await;
    assert_eq!((r.status, r.body.as_str()), (200, r#"{"active":false}"#));

    let mut large = b"{\"action\":\"no_such_action\",\"text\":\"".to_vec();
    large.resize(3 * 1024 * 1024, b'a');
    large.extend_from_slice(b"\"}");
    let r = app
        .call_body("POST", "/desk/computer-use", &authed, &large)
        .await;
    assert_eq!(r.status, 200, "a body under the bound is read whole");
    let token = cu();
    let declared = format!(
        "POST /desk/computer-use HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY + 1
    );
    let answer = raw_exchange(&app, declared.as_bytes()).await;
    assert!(
        answer.starts_with("HTTP/1.1 413")
            && answer.to_ascii_lowercase().contains("connection: close")
            && answer.ends_with(r#"{"error":"request body too large"}"#),
        "refused on the size it declares, none of it sent: {answer}"
    );
    let chunked = format!(
        "POST /desk/computer-use HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n0\r\n\r\n"
    );
    let answer = raw_exchange(&app, chunked.as_bytes()).await;
    assert!(
        answer.starts_with("HTTP/1.1 411")
            && answer.ends_with(r#"{"error":"a Content-Length is required"}"#),
        "{answer}"
    );
    let unread = format!(
        "POST /desk/computer-use HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY
    );
    let answer = raw_exchange(&app, unread.as_bytes()).await;
    assert!(
        answer.starts_with("HTTP/1.1 401")
            && answer.to_ascii_lowercase().contains("connection: close")
            && answer.ends_with(CU_REFUSAL),
        "refused without the token before any of its body is sent: {answer}"
    );
    let mut huge = b"POST /desk/computer-use HTTP/1.1\r\nHost: x\r\nX-Pad: ".to_vec();
    huge.resize(huge.len() + (1 << 20), b'a');
    let answer = raw_exchange(&app, &huge).await;
    assert!(
        answer.starts_with("HTTP/1.1 431"),
        "a head past the server's bound is refused unread: {}",
        &answer[..answer.len().min(80)]
    );
    app.stop().await;
}

/// A bind's listener serves the four routes at the root behind the token and nothing else,
/// whatever route prefix the server has, and does not come up without a token or on a bind
/// it cannot take.
#[tokio::test]
async fn a_computer_use_bind_serves_only_its_routes() {
    use super::computer_use::{ROUTES, Serving, listen};
    let serving = |bind: &str, token: &str| Serving {
        bind: bind.into(),
        token: token.into(),
    };
    assert!(
        listen(&serving("127.0.0.1:0", "")).await.is_err(),
        "no token, no listener"
    );
    for bind in ["abc", "70000", ",", "127.0.0.1:0,abc"] {
        assert!(listen(&serving(bind, cu())).await.is_err(), "{bind:?}");
    }
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    assert!(
        listen(&serving(&port.to_string(), cu())).await.is_err(),
        "a taken port is an error"
    );
    drop(taken);

    let port = super::testing::free_port();
    let listener = listen(&serving(&format!("{port}, 127.0.0.1:{port}"), cu()))
        .await
        .expect("a bare port binds");
    assert!(
        !listener.local_addrs().is_empty()
            && listener.local_addrs().len() <= 2
            && listener
                .local_addrs()
                .iter()
                .all(|a| a.ip().is_loopback() && a.port() == port),
        "a bare port is the loopback addresses alone, each once: {:?}",
        listener.local_addrs()
    );
    assert!(listener.endpoint().starts_with("http://127.0.0.1:"));
    let fallback = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let app = TestServer::over(listener, fallback);
    let auth = bearer(cu());
    let authed = [("authorization", auth.as_str())];
    let master = bearer(MASTER);
    for path in
        ROUTES
            .iter()
            .copied()
            .chain(["/", "/api/health", "/api/status", "/desk/computer-use"])
    {
        for headers in [&[][..], &[("authorization", master.as_str())][..]] {
            let r = app.call("POST", path, headers).await;
            assert_eq!(
                (
                    r.status,
                    r.header("www-authenticate"),
                    r.header("connection"),
                    r.body.as_str()
                ),
                (401, Some("Bearer"), Some("close"), CU_REFUSAL),
                "{path} without the token"
            );
        }
    }
    for path in ["/", "/api/health", "/api/status", "/desk/computer-use"] {
        let r = app.call("GET", path, &authed).await;
        assert_eq!(r.status, 404, "{path} is not served here");
    }
    let r = app.call_body("GET", "/record_status", &authed, b"").await;
    assert_eq!((r.status, r.body.as_str()), (200, r#"{"active":false}"#));
    let r = app
        .call_body("POST", "/computer-use", &authed, b"not json")
        .await;
    assert_eq!(r.status, 400);
    app.stop().await;
}

/// The routes mounted behind no check at all refuse every request: a handler runs only on
/// the grant the token check makes.
#[tokio::test]
async fn computer_use_handlers_refuse_a_request_nothing_granted() {
    use super::computer_use::{ROUTES, routes};
    let app = TestServer::start(routes().into_router()).await;
    for route in ROUTES {
        let r = app
            .call("POST", route, &[("authorization", &bearer(cu()))])
            .await;
        assert_eq!((r.status, r.body.as_str()), (401, CU_REFUSAL), "{route}");
    }
    app.stop().await;
}

/// A deployment's title names the installed app and its `ui_icon` stands in for every icon
/// the client links, the manifest's sized as the file is; without one the client's own icons
/// are served.
#[tokio::test]
async fn the_deployment_names_and_icons_the_installed_app() {
    let dir = crate::http::testing::tempfile_dir("selkies-ui-icon-");
    let icon = dir.join("app.png");
    image::RgbaImage::new(3, 2).save(&icon).unwrap();
    let config = HttpConfig {
        ui_title: "Firefox".into(),
        ui_icon: icon.to_string_lossy().into_owned(),
        ..HttpConfig::default()
    };
    let state =
        AppState::new(config, FixedSupervisor::new(None, &[])).with_web_client(embedded_client());
    let app = TestServer::start(build(state, Vec::new())).await;
    let r = app.call("GET", "/manifest.json", &[]).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("application/manifest+json"));
    let manifest: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(manifest["name"], "Firefox");
    assert_eq!(manifest["short_name"], "Firefox");
    assert_eq!(
        manifest["icons"],
        json!([{"src": "icon.png", "type": "image/png", "sizes": "3x2"}])
    );
    let png = std::fs::read(&icon).unwrap();
    for path in ["/icon.png", "/favicon.ico", "/icon-512.png"] {
        let r = app.call("GET", path, &[]).await;
        assert_eq!(r.status, 200, "{path}");
        assert_eq!(r.header("content-type"), Some("image/png"), "{path}");
        assert_eq!(
            r.body,
            String::from_utf8_lossy(&png),
            "{path} is the deployment's icon"
        );
    }
    app.stop().await;

    let state = AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[]))
        .with_web_client(embedded_client());
    let app = TestServer::start(build(state, Vec::new())).await;
    let r = app.call("GET", "/favicon.ico", &[]).await;
    assert_eq!(r.body, "\0\0\u{1}\0", "the client's own icon");
    let manifest: serde_json::Value =
        serde_json::from_str(&app.call("GET", "/manifest.json", &[]).await.body).unwrap();
    assert_eq!(manifest["name"], "Selkies");
    app.stop().await;
}

/// `ui_unfocused_image` stands in for the image that covers an unfocused page, as the type its
/// file is and revalidated on every load, and for no other; `none` is an empty image, and
/// `logo`, nothing, or a file that cannot be read the client's own logo.
#[tokio::test]
async fn the_deployment_picks_the_image_that_covers_an_unfocused_page() {
    let dir = crate::http::testing::tempfile_dir("selkies-ui-unfocused-");
    let image = dir.join("cover.png");
    image::RgbaImage::new(3, 2).save(&image).unwrap();
    let png = String::from_utf8_lossy(&std::fs::read(&image).unwrap()).into_owned();
    let image = image.to_string_lossy().into_owned();
    let missing = dir.join("missing.png").to_string_lossy().into_owned();
    for (setting, kind, body) in [
        (image, "image/png", png.as_str()),
        (missing, "image/svg+xml", "<svg/>"),
        (String::new(), "image/svg+xml", "<svg/>"),
        ("logo".into(), "image/svg+xml", "<svg/>"),
        (
            "none".into(),
            "image/svg+xml",
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>"#,
        ),
    ] {
        let config = HttpConfig {
            ui_unfocused_image: setting.clone(),
            ..HttpConfig::default()
        };
        let state = AppState::new(config, FixedSupervisor::new(None, &[]))
            .with_web_client(embedded_client());
        let app = TestServer::start(build(state, Vec::new())).await;
        let r = app.call("GET", "/unfocused.svg", &[]).await;
        assert_eq!(r.status, 200, "{setting:?}");
        assert_eq!(r.header("content-type"), Some(kind), "{setting:?}");
        assert_eq!(r.header("cache-control"), Some("no-cache"), "{setting:?}");
        assert_eq!(r.body, body, "{setting:?}");
        let r = app.call("GET", "/favicon.ico", &[]).await;
        assert_eq!(r.body, "\0\0\u{1}\0", "the icons are left alone");
        app.stop().await;
    }
}

/// A web root that names the app in its manifest and page keeps those names while the operator
/// names nothing, and its page is served as it is. An operator's `ui_app_name` names the installed
/// app and the page over the web root's names and over `ui_title`; left unset or blank, `ui_title`
/// names them where it is set. The page is named at `/` and `/index.html` alike.
#[tokio::test]
async fn ui_app_name_names_the_app_and_its_page_over_ui_title_and_the_web_roots_names() {
    let root = crate::http::testing::tempfile_dir("selkies-manifest-name-");
    let page = r#"<!doctype html><html><head><meta charset="utf-8"><title>Kiosk</title></head><body>kiosk</body></html>"#;
    std::fs::write(root.join("index.html"), page).unwrap();
    std::fs::write(
        root.join("manifest.json"),
        r#"{"name":"Kiosk","short_name":"K"}"#,
    )
    .unwrap();
    for (app_name, ui_title, named) in [
        (None, None, None),
        (None, Some("Board"), Some("Board")),
        (Some(""), Some("Board"), Some("Board")),
        (Some("  "), Some("Board"), Some("Board")),
        (Some("Desk"), Some("Board"), Some("Desk")),
        (Some("Desk"), None, Some("Desk")),
    ] {
        let case = format!("ui_app_name {app_name:?}, ui_title {ui_title:?}");
        let settings = crate::settings::Settings::parse(&[], &move |name| match name {
            "SELKIES_ENABLE_BASIC_AUTH" => Some("false".into()),
            "SELKIES_UI_APP_NAME" => app_name.map(str::to_string),
            "SELKIES_UI_TITLE" => ui_title.map(str::to_string),
            _ => None,
        });
        let state = AppState::new(
            HttpConfig::from_settings(&settings),
            FixedSupervisor::new(None, &[]),
        )
        .with_web_client(Some(WebClient::Directory(root.clone())));
        let app = TestServer::start(build(state, Vec::new())).await;
        let manifest = app.call("GET", "/manifest.json", &[]).await.json();
        let (name, short_name) = named.map_or(("Kiosk", "K"), |name| (name, name));
        assert_eq!(
            (&manifest["name"], &manifest["short_name"]),
            (&json!(name), &json!(short_name)),
            "{case}"
        );
        let titled = page.replace("Kiosk</title>", &format!("{name}</title>"));
        for path in ["/", "/index.html"] {
            let r = app.call("GET", path, &[]).await;
            assert_eq!(r.status, 200, "{case}: {path}");
            assert_eq!(
                r.header("cache-control"),
                Some("no-cache"),
                "{case}: {path}"
            );
            assert_eq!(r.body, titled, "{case}: {path}");
        }
        app.stop().await;
    }
}

/// The page a deployment names goes out whole and uncompressed, with no validator of the stored
/// file's, so neither a browser's gzip nor a copy it holds brings back the client's own title.
#[tokio::test]
async fn a_named_page_is_served_whole_whatever_the_browser_holds() {
    let page = format!(
        "<!doctype html><html><head><title>Selkies</title></head><body>{}</body></html>",
        "<div>embedded</div>".repeat(64)
    );
    let table = super::embedded::leak(&[("index.html", page.as_bytes())], 784_111_777);
    let stored = table.get("index.html").unwrap().gzip_etag;
    let stored = stored.expect("the page is stored compressed");
    let config = HttpConfig {
        ui_app_name: "Desk & Co".into(),
        ..HttpConfig::default()
    };
    let state = AppState::new(config, FixedSupervisor::new(None, &[]))
        .with_web_client(Some(WebClient::Embedded(table)));
    let app = TestServer::start(build(state, Vec::new())).await;
    let held = [
        ("accept-encoding", "gzip"),
        ("if-none-match", stored),
        ("if-modified-since", "Fri, 31 Dec 2100 00:00:00 GMT"),
    ];
    for path in ["/", "/index.html"] {
        let r = app.call("GET", path, &held).await;
        assert_eq!(r.status, 200, "{path}");
        let validators = [r.header("etag"), r.header("last-modified")];
        assert_eq!(validators, [None, None], "{path}");
        assert_eq!(r.header("content-encoding"), None, "{path}");
        assert_eq!(
            r.header("content-type"),
            Some("text/html; charset=utf-8"),
            "{path}"
        );
        assert_eq!(r.header("cache-control"), Some("no-cache"), "{path}");
        assert_eq!(
            r.body,
            page.replace("<title>Selkies</title>", "<title>Desk &amp; Co</title>"),
            "{path}"
        );
    }
    app.stop().await;
}

/// A credential the matrix presents, alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presented {
    Nothing,
    ViewerToken,
    ControllerToken,
    MasterToken,
    BasicMain,
    BasicView,
    ComputerUseToken,
    TokenCookie,
}

/// What a request to a declared route comes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    /// The route ran, for this principal.
    Reached(&'static str),
    BasicChallenge,
    BearerChallenge,
    ComputerUseRefusal,
    AgentRefusal,
    Forbidden,
}

/// The verdict `access` implies for `presented` on a server with or without a master token
/// (`secure`) and a Basic login (`basic`): the rules `docs/secure-mode.md` states.
fn implied(
    secure: bool,
    basic: bool,
    presented: Presented,
    access: Access,
    path: &str,
    upgrade: bool,
) -> Expect {
    use Expect::*;
    let login = match presented {
        Presented::BasicMain => Some("controller"),
        Presented::BasicView => Some("viewer"),
        _ => None,
    };
    let token = match presented {
        Presented::ViewerToken => Some("viewer"),
        Presented::ControllerToken | Presented::MasterToken | Presented::TokenCookie => {
            Some("controller")
        }
        _ => None,
    };
    let page = match (basic, secure) {
        (true, _) => login.map_or(BasicChallenge, Reached),
        (false, true) => Reached("anonymous"),
        (false, false) => Reached("controller"),
    };
    let credentialed = match (secure, token, basic) {
        (false, ..) => page,
        (true, Some(role), _) => Reached(role),
        (true, None, false) => BearerChallenge,
        (true, None, true) => login.map_or(BasicChallenge, |_| Reached("viewer")),
    };
    let verdict = match access {
        Access::Open => Reached("anonymous"),
        Access::Page => page,
        Access::Socket if upgrade && secure => Reached("anonymous"),
        Access::Socket if upgrade => page,
        Access::ComputerUse if presented == Presented::ComputerUseToken => Reached("anonymous"),
        Access::ComputerUse => ComputerUseRefusal,
        Access::Agent => AgentRefusal,
        Access::Master if secure && presented == Presented::MasterToken => Reached("controller"),
        Access::Master if secure => BearerChallenge,
        _ if presented == Presented::ComputerUseToken && path == "/api/recording" => {
            Reached("controller")
        }
        _ => credentialed,
    };
    match (access, verdict) {
        (Access::Controller(_), Reached("viewer")) => Forbidden,
        (_, verdict) => verdict,
    }
}

/// Every route the server declares: the supervisor's, the file routes, Pelorus, both
/// transports, and Computer Use. A route set `server::run` or `build` mounts is listed here,
/// or the tests that read this list do not see it.
fn declared_routes(config: &HttpConfig) -> Vec<super::access::Declared> {
    [
        super::routes::api_routes(config).declarations(),
        crate::files::routes().declarations(),
        crate::pelorus::routes().declarations(),
        crate::pelorus::agent_routes().declarations(),
        crate::ws::routes().declarations(),
        crate::webrtc::routes().declarations(),
        crate::wt::routes().declarations(),
        crate::media::routes().declarations(),
        super::computer_use::api_routes().declarations(),
        super::computer_use::routes().declarations(),
    ]
    .concat()
}

/// Every declared route, served by a probe that answers with the principal, through the real
/// gate, for every credential in every mode, comes to the verdict its declaration implies; a
/// route added to a set `declared_routes` names is covered as it is declared.
#[tokio::test]
async fn every_declared_route_answers_every_credential_as_declared() {
    use axum::http::Method;
    use tower::ServiceExt;

    let config = HttpConfig {
        enable_metrics_http: true,
        computer_use_token: cu().into(),
        basic_auth_viewonly_password: VIEW_PASSWORD.clone(),
        ..secure_config()
    };
    let declared = declared_routes(&config);
    assert!(declared.len() > 40, "{} routes", declared.len());
    let probes = || {
        declared
            .iter()
            .fold(Routes::new(), |routes, d| match d.method.clone() {
                Some(Method::GET) => routes.get(&d.path, d.access, ok),
                Some(Method::POST) => routes.post(&d.path, d.access, ok),
                Some(Method::PUT) => routes.put(&d.path, d.access, ok),
                Some(Method::DELETE) => routes.delete(&d.path, d.access, ok),
                None => routes.any(&d.path, d.access, ok),
                Some(other) => panic!("{other} {}: no probe for the method", d.path),
            })
    };
    let credentials = [
        (Presented::Nothing, None),
        (
            Presented::ViewerToken,
            Some(("authorization", bearer(VIEW))),
        ),
        (
            Presented::ControllerToken,
            Some(("authorization", bearer(CTRL))),
        ),
        (
            Presented::MasterToken,
            Some(("authorization", bearer(MASTER))),
        ),
        (
            Presented::BasicMain,
            Some(("authorization", basic("user", &PASSWORD))),
        ),
        (
            Presented::BasicView,
            Some(("authorization", basic("user", &VIEW_PASSWORD))),
        ),
        (
            Presented::ComputerUseToken,
            Some(("authorization", bearer(cu()))),
        ),
        (Presented::TokenCookie, Some(("cookie", cookie(CTRL)))),
    ];
    let mut mismatches = Vec::new();
    let mut requests = 0;
    for (secure, basic_on) in [(false, false), (false, true), (true, false), (true, true)] {
        let state = AppState::new(
            HttpConfig {
                master_token: if secure { MASTER.into() } else { String::new() },
                enable_basic_auth: basic_on,
                ..config.clone()
            },
            FixedSupervisor::new(Some("websockets"), &["websockets", "webrtc"]),
        );
        state.tokens.provision(
            json!({CTRL: {"role": "controller"}, VIEW: {"role": "viewer"}})
                .as_object()
                .unwrap(),
        );
        let app = super::application(state, probes());
        for d in &declared {
            let path: Vec<&str> = d
                .path
                .split('/')
                .map(|segment| match segment.strip_prefix('{') {
                    Some(rest) if rest.starts_with('*') => "a/b",
                    Some(_) => "1",
                    None => segment,
                })
                .collect();
            let path = path.join("/");
            let method = d.method.clone().unwrap_or(Method::POST);
            let upgrades: &[bool] = if d.access == Access::Socket {
                &[false, true]
            } else {
                &[false]
            };
            for &upgrade in upgrades {
                for (presented, header) in &credentials {
                    let mut request = axum::http::Request::builder()
                        .method(method.clone())
                        .uri(&path);
                    if let Some((name, value)) = header {
                        request = request.header(*name, value);
                    }
                    if upgrade {
                        request = request
                            .header("upgrade", "websocket")
                            .header("connection", "Upgrade");
                    }
                    let request = request.body(axum::body::Body::empty()).unwrap();
                    let response = app.clone().oneshot(request).await.unwrap();
                    requests += 1;
                    let status = response.status().as_u16();
                    let challenge = response
                        .headers()
                        .get("www-authenticate")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                        .await
                        .unwrap();
                    let body = String::from_utf8_lossy(&body);
                    let got = match (status, challenge.as_str()) {
                        (200, _) => Expect::Reached(match body.as_ref() {
                            "anonymous" => "anonymous",
                            "viewer" => "viewer",
                            "controller" => "controller",
                            _ => "?",
                        }),
                        (401, c) if c.starts_with("Basic realm=") => Expect::BasicChallenge,
                        (401, c) if c == bearer_challenge() => Expect::BearerChallenge,
                        (401, "Bearer") if body == CU_REFUSAL => Expect::ComputerUseRefusal,
                        (401, "Bearer") if body == AGENT_REFUSAL => Expect::AgentRefusal,
                        (403, _) => Expect::Forbidden,
                        _ => Expect::Reached("?"),
                    };
                    let want = implied(secure, basic_on, *presented, d.access, &d.path, upgrade);
                    if got != want {
                        mismatches.push(format!(
                            "secure {secure}, basic {basic_on}: {method} {path} ({:?}{}) with \
                             {presented:?}: {status} {challenge:?} {body:?}, want {want:?}",
                            d.access,
                            if upgrade { ", upgrade" } else { "" },
                        ));
                    }
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {requests} requests:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// Every route `declared_routes` holds short of a controller's, and why that is enough. A
/// route added or declared below a controller's fails
/// `every_route_below_a_controllers_access_is_listed` until it is reviewed and listed here.
const BELOW_CONTROLLER: &[(&str, &str)] = &[
    ("GET /api/status Open", "liveness"),
    ("GET /api/health Open", "liveness"),
    ("GET /api/session Viewer", "the mode the page shows"),
    ("POST /api/tokens Master", "the operator's token table"),
    ("GET /api/sessions Viewer", "the pages the dashboards list"),
    ("GET /api/turn Viewer", "the relay pages connect through"),
    (
        "GET /api/ui/presets Viewer",
        "read-only UI quality preset catalog configured by the operator, containing no secrets or session controls",
    ),
    ("GET /api/metrics Viewer", "counters, read only"),
    ("GET /api/apps/metadata.yml Viewer", "the page's catalog"),
    ("GET /api/apps/img/{name} Viewer", "the catalog's icons"),
    ("GET /api/recording Viewer", "the recorder's state"),
    ("GET /api/screenshot Viewer", "what the stream shows"),
    ("GET /api/websockets Socket", "checks its own token"),
    ("GET /api/websockets/ Socket", "checks its own token"),
    ("GET /api/ws Socket", "checks its own token"),
    (
        "POST /api/webtransport Viewer",
        "a ticket for the page's own role",
    ),
    (
        "GET /api/webtransport/line Socket",
        "checks its session's ticket",
    ),
    ("GET /api/webrtc/signaling Socket", "checks its own token"),
    ("GET /api/webrtc/signaling/ Socket", "checks its own token"),
    ("* /api/pelorus/mcp Agent", "an agent's own credential"),
    ("* /api/computer-use ComputerUse", "its own token"),
    ("* /computer-use ComputerUse", "its own token"),
    ("* /record_start ComputerUse", "its own token"),
    ("* /record_stop ComputerUse", "its own token"),
    ("* /record_status ComputerUse", "its own token"),
];

#[test]
fn every_route_below_a_controllers_access_is_listed() {
    let config = HttpConfig {
        enable_metrics_http: true,
        computer_use_token: cu().into(),
        ..secure_config()
    };
    let mut declared: Vec<String> = declared_routes(&config)
        .into_iter()
        .filter(|d| !matches!(d.access, Access::Controller(_)))
        .map(|d| {
            let method = d.method.as_ref().map_or("*", |m| m.as_str());
            format!("{method} {} {:?}", d.path, d.access)
        })
        .collect();
    let mut listed: Vec<String> = BELOW_CONTROLLER
        .iter()
        .map(|(route, _)| route.to_string())
        .collect();
    declared.sort();
    listed.sort();
    assert_eq!(declared, listed);
}

/// A path under `/api/` that no route serves answers a caller with no credential as a served
/// one does, so the caller learns nothing of which routes a deployment serves.
#[tokio::test]
async fn an_unserved_api_path_answers_no_credential_as_a_served_one() {
    let state = AppState::new(secure_config(), FixedSupervisor::new(None, &[]));
    state
        .tokens
        .provision(json!({CTRL: {"role": "controller"}}).as_object().unwrap());
    let app = TestServer::start(build(state, Vec::new())).await;
    let served = app.call("GET", "/api/sessions", &[]).await;
    let unserved = app.call("GET", "/api/no-such-route", &[]).await;
    assert_eq!(
        (unserved.status, unserved.header("www-authenticate")),
        (served.status, served.header("www-authenticate"))
    );
    assert_eq!(served.status, 401);
    let r = app
        .call(
            "GET",
            "/api/no-such-route",
            &[("authorization", &bearer(CTRL))],
        )
        .await;
    assert_eq!(r.status, 404, "{}", r.body);
    app.stop().await;
}

/// A controller's route outside `/api/` takes a controller's token in secure mode with Basic
/// off: the gate reads its declaration, and the route's own check holds it where no gate runs.
#[tokio::test]
async fn a_controllers_route_outside_the_api_takes_a_controllers_credential() {
    use tower::ServiceExt;

    let stand_in = || Routes::new().post("/pelorus/api/tool", CONTROLLER, ok);
    let state = AppState::new(secure_config(), FixedSupervisor::new(None, &[]));
    state.tokens.provision(
        json!({CTRL: {"role": "controller"}, VIEW: {"role": "viewer"}})
            .as_object()
            .unwrap(),
    );
    let app = TestServer::start(build(state, vec![stand_in()])).await;
    let r = app.call("POST", "/pelorus/api/tool", &[]).await;
    assert_eq!(
        (r.status, r.header("www-authenticate")),
        (401, Some(bearer_challenge().as_str())),
        "no credential: {}",
        r.body
    );
    let r = app
        .call(
            "POST",
            "/pelorus/api/tool",
            &[("authorization", &bearer(VIEW))],
        )
        .await;
    assert_eq!((r.status, r.body.as_str()), (403, "viewer"));
    let r = app
        .call(
            "POST",
            "/pelorus/api/tool",
            &[("authorization", &bearer(CTRL))],
        )
        .await;
    assert_eq!((r.status, r.body.as_str()), (200, "controller"));
    app.stop().await;

    let request = axum::http::Request::post("/pelorus/api/tool")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = stand_in().into_router().oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        401,
        "past the gate, the route's own check refuses a request no principal reached"
    );
}

/// `GET /api/diagnostics` refuses anonymous and viewer callers, redacts secrets, and gates the
/// server-log tail to the operator/master token when secure mode is active.
#[tokio::test]
async fn diagnostics_route_enforces_controller_access_and_gates_server_log_in_secure_mode() {
    let state = AppState::new(
        secure_config(),
        FixedSupervisor::new(Some("websockets"), &["websockets", "webrtc"]),
    );
    state.tokens.provision(
        json!({CTRL: {"role": "controller"}, VIEW: {"role": "viewer"}})
            .as_object()
            .unwrap(),
    );
    let app = TestServer::start(build(state.clone(), vec![])).await;

    let anon = app.call("GET", "/api/diagnostics", &[]).await;
    assert_eq!(anon.status, 401);

    let viewer = app
        .call(
            "GET",
            "/api/diagnostics",
            &[("authorization", &bearer(VIEW))],
        )
        .await;
    assert_eq!(viewer.status, 403);

    let ctrl = app
        .call(
            "GET",
            "/api/diagnostics",
            &[("authorization", &bearer(CTRL))],
        )
        .await;
    assert_eq!(ctrl.status, 200, "{}", ctrl.body);
    assert!(
        ctrl.header("cache-control")
            .is_some_and(|v| v.contains("no-store"))
    );
    let ctrl_json: serde_json::Value = serde_json::from_str(&ctrl.body).unwrap();
    assert_eq!(ctrl_json["server"]["mode"], json!("websockets"));
    assert!(ctrl_json["server_log"].is_null());
    assert_eq!(
        ctrl_json["server_log_omitted"],
        json!("owner_only_in_secure_mode")
    );

    let master = app
        .call(
            "GET",
            "/api/diagnostics",
            &[("authorization", &bearer(MASTER))],
        )
        .await;
    assert_eq!(master.status, 200, "{}", master.body);
    let master_json: serde_json::Value = serde_json::from_str(&master.body).unwrap();
    assert!(master_json["server_log"].is_array());
    assert!(master_json["server_log_omitted"].is_null());

    state.tokens.provision(
        json!({CTRL: {"role": "controller"}, VIEW: {"role": "viewer"}, "unit-roleless-token": {}})
            .as_object()
            .unwrap(),
    );
    let path = "/api/diagnostics";
    let (ctrl_query, view_query) = (
        format!("{path}?token={CTRL}"),
        format!("{path}?token={VIEW}"),
    );
    let (ctrl_cookie, view_cookie, roleless) =
        (cookie(CTRL), cookie(VIEW), bearer("unit-roleless-token"));
    for (label, path, headers, status) in [
        (
            "controller cookie",
            path,
            vec![("cookie", ctrl_cookie.as_str())],
            200,
        ),
        (
            "controller cookie from another site",
            path,
            vec![
                ("cookie", ctrl_cookie.as_str()),
                ("origin", "https://evil.example"),
            ],
            200,
        ),
        ("controller ?token=", ctrl_query.as_str(), vec![], 200),
        (
            "viewer cookie",
            path,
            vec![("cookie", view_cookie.as_str())],
            403,
        ),
        ("viewer ?token=", view_query.as_str(), vec![], 403),
        (
            "roleless Bearer",
            path,
            vec![("authorization", roleless.as_str())],
            403,
        ),
    ] {
        let r = app.call("GET", path, &headers).await;
        assert_eq!(r.status, status, "{label}");
        if status == 200 {
            let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
            assert!(
                body["server_log"].is_null(),
                "{label}: only the operator reads the log"
            );
            assert!(
                r.header("access-control-allow-origin").is_none(),
                "{label}: no page of another site reads it"
            );
        }
    }
    app.stop().await;

    let state = AppState::new(
        HttpConfig {
            master_token: String::new(),
            enable_basic_auth: true,
            basic_auth_viewonly_password: VIEW_PASSWORD.clone(),
            ..secure_config()
        },
        FixedSupervisor::new(Some("websockets"), &["websockets"]),
    );
    let app = TestServer::start(build(state, vec![])).await;
    let r = app
        .call(
            "GET",
            path,
            &[("authorization", &basic("user", &VIEW_PASSWORD))],
        )
        .await;
    assert_eq!(
        r.status, 403,
        "the view-only password cannot read diagnostics"
    );
    let r = app
        .call("GET", path, &[("authorization", &basic("user", &PASSWORD))])
        .await;
    assert_eq!(r.status, 200, "Basic reads diagnostics");
    let body: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert!(
        body["server_log"].is_array(),
        "outside secure mode the log comes along"
    );
    app.stop().await;
}

#[tokio::test]
async fn status_reports_rust_ui_defaults_and_single_shell_lock() {
    let default_settings = crate::settings::Settings::parse(&[], &|_| None);
    assert!(!default_settings.ui_rust().on);
    assert_eq!(default_settings.ui_rust_shell(), "pulse");
    assert_eq!(
        default_settings.enum_allowed("ui_rust_shell"),
        vec!["pulse", "tactile", "vector01", "aura", "classic"]
    );
    assert_eq!(default_settings.ui_presets_file(), "");
    assert!(
        !default_settings
            .client_payload()
            .contains_key("ui_presets_file"),
        "ui_presets_file is operator-only and must not leak in serverSettings"
    );

    let default_state = AppState::new(
        HttpConfig::from_settings(&default_settings),
        FixedSupervisor::new(Some("websockets"), &["websockets"]),
    );
    let default_app = TestServer::start(build(default_state, Vec::new())).await;
    let r = default_app.call("GET", "/api/status", &[]).await;
    assert_eq!(r.status, 200);
    let body = r.json();
    assert_eq!(body["ui_rust"], json!(false));
    assert_eq!(body["ui_rust_shell"], json!("pulse"));
    assert_eq!(
        body["ui_rust_shell_allowed"],
        json!(["pulse", "tactile", "vector01", "aura", "classic"])
    );
    default_app.stop().await;

    let locked_args = vec![
        "--ui-rust=true".to_string(),
        "--ui-rust-shell=vector01".to_string(),
    ];
    let locked_settings = crate::settings::Settings::parse(&locked_args, &|_| None);
    let locked_config = HttpConfig::from_settings(&locked_settings);
    assert!(locked_config.ui_rust);
    assert_eq!(locked_config.ui_rust_shell, "vector01");
    assert_eq!(locked_config.ui_rust_shell_allowed, vec!["vector01"]);

    let locked_state = AppState::new(
        locked_config,
        FixedSupervisor::new(Some("websockets"), &["websockets"]),
    );
    let locked_app = TestServer::start(build(locked_state, Vec::new())).await;
    let r = locked_app.call("GET", "/api/status", &[]).await;
    assert_eq!(r.status, 200);
    let body = r.json();
    assert_eq!(body["ui_rust"], json!(true));
    assert_eq!(body["ui_rust_shell"], json!("vector01"));
    assert_eq!(body["ui_rust_shell_allowed"], json!(["vector01"]));
    locked_app.stop().await;
}

#[tokio::test]
async fn ui_presets_serves_placeholders_custom_file_and_safe_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let expected_placeholder_ids = json!([
        "placeholder_crisp",
        "placeholder_balanced",
        "placeholder_low_bandwidth",
        "placeholder_cinema",
    ]);

    // Unset ui_presets_file serves built-in placeholders; viewer token allowed in secure mode.
    let state = AppState::new(
        secure_config(),
        FixedSupervisor::new(Some("websockets"), &["websockets"]),
    );
    state.tokens.provision(
        json!({VIEW: {"role": "viewer", "slot": null}})
            .as_object()
            .unwrap(),
    );
    let app = TestServer::start(build(state, Vec::new())).await;
    assert_eq!(app.call("GET", "/api/ui/presets", &[]).await.status, 401);
    let r = app
        .call(
            "GET",
            "/api/ui/presets",
            &[("authorization", &bearer(VIEW))],
        )
        .await;
    assert_eq!(r.status, 200);
    let body = r.json();
    assert_eq!(body["version"], json!(1));
    let ids: Vec<serde_json::Value> = body["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].clone())
        .collect();
    assert_eq!(json!(ids), expected_placeholder_ids);
    // The interface translates a built-in preset's words where they are its own English ones.
    let words: serde_json::Value =
        serde_json::from_str(include_str!("../../../selkies-ui/locales/en.json")).unwrap();
    for (at, name) in ["crisp", "balanced", "lowBandwidth", "cinema"]
        .iter()
        .enumerate()
    {
        let preset = &body["presets"][at];
        assert_eq!(preset["label"], words[format!("presets.{name}")]);
        assert_eq!(preset["summary"], words[format!("presets.{name}Hint")]);
    }
    app.stop().await;

    // Valid custom JSON file is served cleanly without leaking the filesystem path.
    let valid_path = dir.path().join("custom-presets.json");
    std::fs::write(
        &valid_path,
        br#"{
            "version": 1,
            "presets": [
                {
                    "id": "studio_hdr",
                    "label": "Studio HDR",
                    "summary": "Custom operator profile.",
                    "video_bitrate_kbps": 18000,
                    "framerate": 60,
                    "crf": 18,
                    "encoder": "nvenc",
                    "use_paint_over_quality": false,
                    "ten_bit": true,
                    "chroma_444": false
                }
            ]
        }"#,
    )
    .unwrap();
    let valid_path_str = valid_path.to_string_lossy().into_owned();
    let state = AppState::new(
        HttpConfig {
            ui_presets_file: valid_path_str.clone(),
            ..HttpConfig::default()
        },
        FixedSupervisor::new(Some("websockets"), &["websockets"]),
    );
    let app = TestServer::start(build(state, Vec::new())).await;
    let r = app.call("GET", "/api/ui/presets", &[]).await;
    assert_eq!(r.status, 200);
    assert!(!r.body.contains(&valid_path_str));
    let body = r.json();
    assert_eq!(body["version"], json!(1));
    assert_eq!(body["presets"].as_array().unwrap().len(), 1);
    assert_eq!(body["presets"][0]["id"], json!("studio_hdr"));
    assert_eq!(body["presets"][0]["encoder"], json!("nvenc"));
    assert_eq!(body["presets"][0]["ten_bit"], json!(true));
    app.stop().await;

    // Oversized file (> 256 KiB) falls back safely to placeholders without leaking the path.
    let oversized_path = dir.path().join("oversized-presets.json");
    let oversized_bytes = vec![b' '; (256 * 1024) + 1];
    std::fs::write(&oversized_path, &oversized_bytes).unwrap();
    let oversized_path_str = oversized_path.to_string_lossy().into_owned();
    let state = AppState::new(
        HttpConfig {
            ui_presets_file: oversized_path_str.clone(),
            ..HttpConfig::default()
        },
        FixedSupervisor::new(Some("websockets"), &["websockets"]),
    );
    let app = TestServer::start(build(state, Vec::new())).await;
    let r = app.call("GET", "/api/ui/presets", &[]).await;
    assert_eq!(r.status, 200);
    assert!(!r.body.contains(&oversized_path_str));
    let ids: Vec<serde_json::Value> = r.json()["presets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].clone())
        .collect();
    assert_eq!(json!(ids), expected_placeholder_ids);
    app.stop().await;

    // Invalid JSON and invalid schemas (empty presets, duplicate IDs) fall back to placeholders.
    for (name, content) in [
        ("invalid.json", br#"{not valid json"#.as_slice()),
        ("empty.json", br#"{"version": 1, "presets": []}"#.as_slice()),
        (
            "duplicate.json",
            br#"{"version": 1, "presets": [{"id": "dup", "label": "A"}, {"id": "dup", "label": "B"}]}"#
                .as_slice(),
        ),
        (
            "bad-id.json",
            br#"{"version": 1, "presets": [{"id": "bad id!", "label": "A"}]}"#.as_slice(),
        ),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        let path_str = path.to_string_lossy().into_owned();
        let state = AppState::new(
            HttpConfig {
                ui_presets_file: path_str.clone(),
                ..HttpConfig::default()
            },
            FixedSupervisor::new(Some("websockets"), &["websockets"]),
        );
        let app = TestServer::start(build(state, Vec::new())).await;
        let r = app.call("GET", "/api/ui/presets", &[]).await;
        assert_eq!(r.status, 200, "{name}");
        assert!(!r.body.contains(&path_str), "{name}: must not leak path");
        let ids: Vec<serde_json::Value> = r.json()["presets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].clone())
            .collect();
        assert_eq!(json!(ids), expected_placeholder_ids, "{name}");
        app.stop().await;
    }
}
