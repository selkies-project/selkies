/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

//! `selkies mcp`: the way in for an agent whose client starts a program and speaks the Model Context
//! Protocol with it over its input and output (the protocol's `stdio` transport).
//!
//! It offers nothing of its own. Each line that comes in is one message, which goes as it is to a
//! session's server ([`crate::pelorus`]'s `/api/pelorus/mcp`, its Streamable HTTP transport), and
//! what the server answers is one line back. Requests run beside each other, so that one that waits
//! holds up none, and one that the client cancels is ended by closing its connection, which ends the
//! call in the session. As its input ends, the command answers what is under way and ends.
//!
//! The agent's key comes from a file or the environment ([`KEY`]), never from the arguments, which
//! every account on the computer can read. It goes to the address that was given and, as no redirect
//! is followed, to no other.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde_json::{Value as Json, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinSet};

type Https = hyper_rustls::HttpsConnector<HttpConnector>;

/// The variable of the environment the key is read from.
const KEY: &str = "SELKIES_MCP_KEY";

/// The most bytes of one answer, which a picture of a large screen stays well under.
const ANSWER_MOST: usize = 64 * 1024 * 1024;

/// The protocol's `_meta` member a client of its current revision names the revision in.
const VERSION_MEMBER: &str = "io.modelcontextprotocol/protocolVersion";

/// JSON-RPC's codes of a line that is no message, and of a server that gave no answer to one.
const NO_MESSAGE: i64 = -32700;
const NO_ANSWER: i64 = -32000;

const USAGE: &str = "\
usage: selkies mcp [--key-file FILE] [--certificate FILE] ADDRESS

Carries the Model Context Protocol between an agent's client, which starts this command and speaks
over its input and output, and the session at ADDRESS, such as https://HOST/api/pelorus/mcp.

--key-file FILE      read the agent's key from FILE; without it the key is in SELKIES_MCP_KEY
--certificate FILE   take the server's own certificate in FILE (PEM), and that one alone, for a
                     server whose certificate no authority signed";

/// What the command was asked to do.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
    address: String,
    key: String,
    certificate: Option<String>,
}

impl Asked {
    /// Reads the arguments, `None` where they ask for help.
    fn parse(
        args: &[String],
        env: impl Fn(&str) -> Option<String>,
        read: impl Fn(&str) -> std::io::Result<String>,
    ) -> Result<Option<Asked>, String> {
        let (mut address, mut key_file, mut certificate) = (None, None, None);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (name, joined) = match arg.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
                _ => (arg.as_str(), None),
            };
            let kept = match name {
                "--help" | "-h" => return Ok(None),
                "--key-file" => &mut key_file,
                "--certificate" => &mut certificate,
                // What it was is not repeated: it could be the key.
                _ if name.starts_with('-') => return Err("there is no such option".to_string()),
                _ if address.is_some() => return Err("more than one address".to_string()),
                _ => {
                    address = Some(arg.clone());
                    continue;
                }
            };
            let value = joined.or_else(|| args.next().cloned());
            *kept = Some(value.ok_or_else(|| format!("{name} takes a file"))?);
        }
        let address = address.ok_or("the session's address is missing")?;
        let key = match key_file {
            Some(file) => read(&file).map_err(|e| format!("the key file cannot be read: {e}"))?,
            None => env(KEY).ok_or_else(|| {
                format!("the agent's key is missing: name a file with --key-file, or set {KEY}")
            })?,
        };
        let key = key.trim().to_string();
        if key.is_empty() {
            return Err("the agent's key is empty".to_string());
        }
        Ok(Some(Asked {
            address,
            key,
            certificate,
        }))
    }
}

/// Runs `selkies mcp`; its exit status. What it has to say goes to the error output, as the other
/// one is the protocol's.
pub fn main(args: &[String], prog: &str) -> i32 {
    let env = |name: &str| std::env::var(name).ok();
    let asked = match Asked::parse(args, env, |file| std::fs::read_to_string(file)) {
        Ok(Some(asked)) => asked,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(why) => {
            eprintln!("{prog}: {why}\n{USAGE}");
            return 2;
        }
    };
    let bridge = match Bridge::new(&asked) {
        Ok(bridge) => bridge,
        Err(why) => {
            eprintln!("{prog}: {why}");
            return 1;
        }
    };
    if bridge.is_open_to_readers() {
        eprintln!("{prog}: the address is not https, so the key can be read on the way there");
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("{prog}: {e}");
            return 1;
        }
    };
    runtime.block_on(Arc::new(bridge).run(tokio::io::stdin(), tokio::io::stdout()));
    // A read of the input cannot be ended, and would be waited for.
    runtime.shutdown_background();
    0
}

/// Takes one certificate and no other, whoever signed it and whatever name is in it.
#[derive(Debug)]
struct Pinned {
    certificate: CertificateDer<'static>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if *end_entity == self.certificate {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::CertificateError::ApplicationVerificationFailure.into())
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The way to the server, by the certificates this computer trusts or the one in `certificate`. An
/// address that takes none asks the computer for none, which may have none.
fn connector(certificate: Option<&str>, secure: bool) -> Result<Https, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let builder = hyper_rustls::HttpsConnectorBuilder::new();
    let config = || {
        rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())
    };
    let builder = match certificate {
        Some(file) => {
            let certificate = CertificateDer::from_pem_file(file)
                .map_err(|e| format!("the certificate cannot be read: {e}"))?;
            let pinned = Pinned {
                certificate,
                provider: provider.clone(),
            };
            let config = config()?
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(pinned))
                .with_no_client_auth();
            builder.with_tls_config(config)
        }
        None if !secure => {
            let none = rustls::RootCertStore::empty();
            builder.with_tls_config(config()?.with_root_certificates(none).with_no_client_auth())
        }
        None => builder
            .with_provider_and_native_roots(provider.clone())
            .map_err(|e| format!("no root certificates: {e}"))?,
    };
    Ok(builder.https_or_http().enable_http1().build())
}

/// The protocol's error answer to the request `id`.
fn refusal(id: &Json, code: i64, why: &str) -> Json {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": why}})
}

/// A way to one server with one agent's key.
struct Bridge {
    address: hyper::Uri,
    authorization: HeaderValue,
    client: Client<Https, Full<Bytes>>,
    /// The revision a client of an earlier one settled on with the server, which names it in no
    /// later message.
    settled: Mutex<Option<HeaderValue>>,
}

impl Bridge {
    fn new(asked: &Asked) -> Result<Bridge, String> {
        let address: hyper::Uri = asked
            .address
            .parse()
            .map_err(|e| format!("the address is not usable: {e}"))?;
        if !matches!(address.scheme_str(), Some("http" | "https")) {
            return Err("the address begins with https:// or http://".to_string());
        }
        let secure = address.scheme_str() == Some("https");
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", asked.key))
            .map_err(|_| "the agent's key is none".to_string())?;
        authorization.set_sensitive(true);
        Ok(Bridge {
            address,
            authorization,
            client: Client::builder(TokioExecutor::new())
                .build(connector(asked.certificate.as_deref(), secure)?),
            settled: Mutex::new(None),
        })
    }

    /// Whether the key goes over a network without TLS.
    fn is_open_to_readers(&self) -> bool {
        let host = self.address.host().unwrap_or("").trim_matches(['[', ']']);
        let local = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        self.address.scheme_str() == Some("http") && !local
    }

    /// Carries messages until `input` ends or `output` is closed.
    async fn run(
        self: Arc<Self>,
        input: impl AsyncRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
    ) {
        let (answers, mut answered) = mpsc::channel::<Json>(16);
        let read = async move {
            let mut lines = BufReader::new(input).lines();
            let mut running = JoinSet::new();
            let mut requests: HashMap<String, AbortHandle> = HashMap::new();
            while let Ok(Some(line)) = lines.next_line().await {
                while running.try_join_next().is_some() {}
                requests.retain(|_, request| !request.is_finished());
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(message) = serde_json::from_str::<Json>(&line) else {
                    let refused = refusal(&Json::Null, NO_MESSAGE, "the line is no JSON");
                    if answers.send(refused).await.is_err() {
                        return;
                    }
                    continue;
                };
                if message["method"] == "notifications/cancelled" {
                    let id = message["params"]["requestId"].to_string();
                    if let Some(request) = requests.remove(&id) {
                        request.abort();
                    }
                    continue;
                }
                let id = message.get("id").map(Json::to_string);
                let (bridge, answers) = (self.clone(), answers.clone());
                let request = running.spawn(async move {
                    if let Some(answer) = bridge.carry(message).await {
                        let _ = answers.send(answer).await;
                    }
                });
                if let Some(id) = id {
                    requests.insert(id, request);
                }
            }
            drop(answers);
            while running.join_next().await.is_some() {}
        };
        let write = async {
            while let Some(answer) = answered.recv().await {
                let line = format!("{answer}\n");
                if output.write_all(line.as_bytes()).await.is_err() || output.flush().await.is_err()
                {
                    return false;
                }
            }
            true
        };
        tokio::pin!(read, write);
        tokio::select! {
            () = &mut read => {
                write.await;
            }
            // Closed by who reads it, so nobody is there to be answered.
            _ = &mut write => {}
        }
    }

    /// Hands the server one message, and returns the answer where it is a request.
    async fn carry(&self, message: Json) -> Option<Json> {
        let id = message.get("id").filter(|_| message["method"].is_string());
        let (status, body) = match self.post(&message).await {
            Ok(answer) => answer,
            Err(why) => return Some(refusal(id?, NO_ANSWER, &why)),
        };
        let id = id?;
        let answer = serde_json::from_slice::<Json>(&body).unwrap_or_default();
        if answer.get("jsonrpc").is_none() {
            let why = answer["message"].as_str().unwrap_or("no answer to it");
            let why = format!("the server answered {status}: {why}");
            return Some(refusal(id, NO_ANSWER, &why));
        }
        if message["method"] == "initialize"
            && let Some(version) = answer["result"]["protocolVersion"].as_str()
        {
            let mut settled = self.settled.lock().unwrap_or_else(PoisonError::into_inner);
            *settled = HeaderValue::from_str(version).ok();
        }
        Some(answer)
    }

    /// One message in a request of its own, with what the protocol has a client say of it in the
    /// headers; the status and the body of the answer.
    async fn post(&self, message: &Json) -> Result<(u16, Bytes), String> {
        let params = &message["params"];
        let text = |value: &Json| HeaderValue::from_str(value.as_str()?).ok();
        let settled = || {
            let settled = self.settled.lock().unwrap_or_else(PoisonError::into_inner);
            settled.clone()
        };
        let mut request = hyper::Request::post(&self.address)
            .header(AUTHORIZATION, &self.authorization)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream");
        let named = [&params["name"], &params["uri"]];
        for (header, value) in [
            (
                "mcp-protocol-version",
                text(&params["_meta"][VERSION_MEMBER]).or_else(settled),
            ),
            ("mcp-method", text(&message["method"])),
            ("mcp-name", named.into_iter().find_map(text)),
        ] {
            if let Some(value) = value {
                request = request.header(header, value);
            }
        }
        let request = request
            .body(Full::new(Bytes::from(message.to_string())))
            .map_err(|e| e.to_string())?;
        let response = self.client.request(request).await.map_err(|e| {
            let cause = std::error::Error::source(&e).map_or(String::new(), |c| format!(": {c}"));
            format!("the server could not be reached: {e}{cause}")
        })?;
        let status = response.status().as_u16();
        let body = Limited::new(response.into_body(), ANSWER_MOST)
            .collect()
            .await
            .map_err(|e| format!("the server's answer broke off: {e}"))?;
        Ok((status, body.to_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], env: Option<&str>) -> Result<Option<Asked>, String> {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let env = |name: &str| (name == KEY).then(|| env.map(str::to_string)).flatten();
        Asked::parse(&args, env, |file| match file {
            "key" => Ok(" from-file\n".to_string()),
            _ => Err(std::io::ErrorKind::NotFound.into()),
        })
    }

    #[test]
    fn the_key_comes_from_a_file_or_the_environment_and_never_from_the_arguments() {
        let key = |args: &[&str], env| parse(args, env).map(|asked| asked.unwrap().key);
        assert_eq!(key(&["https://h/"], Some("k")).unwrap(), "k");
        let from_file = key(&["--key-file", "key", "https://h/"], Some("k"));
        assert_eq!(from_file.unwrap(), "from-file");
        assert!(key(&["https://h/", "--key-file=key"], None).is_ok());
        assert!(key(&["https://h/"], None).is_err());
        assert!(key(&["https://h/"], Some(" ")).is_err());
        assert!(key(&["https://h/", "--key-file=other"], None).is_err());
        assert!(key(&["https://h/", "--key-file"], None).is_err());
        let given = key(&["https://h/", "--key=hunter2"], Some("k")).unwrap_err();
        assert!(!given.contains("hunter2"), "{given}");
        assert!(key(&["https://h/", "hunter2"], Some("k")).is_err());
        assert!(key(&[], Some("k")).is_err());
        assert_eq!(parse(&["--help"], None), Ok(None));
    }

    fn bridge(address: &str, key: &str) -> Result<Arc<Bridge>, String> {
        let asked = Asked {
            address: address.to_string(),
            key: key.to_string(),
            certificate: None,
        };
        Bridge::new(&asked).map(Arc::new)
    }

    #[test]
    fn a_key_that_others_can_read_on_its_way_is_said() {
        for (address, open) in [
            ("http://desk.example/mcp", true),
            ("http://192.0.2.1:8080/mcp", true),
            ("https://desk.example/mcp", false),
            ("http://localhost:8080/mcp", false),
            ("http://127.0.0.1/mcp", false),
            ("http://[::1]:8080/mcp", false),
        ] {
            let bridge = bridge(address, "k").unwrap();
            assert_eq!(bridge.is_open_to_readers(), open, "{address}");
        }
        for address in ["ftp://h/", "h/mcp", "https://", "not an address"] {
            assert!(bridge(address, "k").is_err(), "{address}");
        }
    }

    #[test]
    fn one_certificate_is_taken_and_no_other() {
        let made = || {
            let key = rcgen::KeyPair::generate().unwrap();
            let params = rcgen::CertificateParams::new(vec!["elsewhere".to_string()]).unwrap();
            params.self_signed(&key).unwrap().der().clone()
        };
        let (own, other) = (made(), made());
        let pinned = Pinned {
            certificate: own.clone(),
            provider: Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
        };
        let takes = |certificate: &CertificateDer<'_>| {
            let name = ServerName::try_from("desk.example").unwrap();
            pinned.verify_server_cert(certificate, &[], &name, &[], UnixTime::now())
        };
        assert!(takes(&own).is_ok());
        assert!(takes(&other).is_err());
    }

    /// Speaks `lines` to the command and returns what it answers before it ends, by the answers' ids.
    #[cfg(target_os = "linux")]
    async fn spoken(bridge: &Arc<Bridge>, lines: &[Json]) -> HashMap<String, Json> {
        let said: String = lines.iter().map(|line| format!("{line}\n")).collect();
        let mut heard = Vec::new();
        bridge.clone().run(said.as_bytes(), &mut heard).await;
        let heard = String::from_utf8(heard).unwrap();
        let answers = heard
            .lines()
            .map(|line| serde_json::from_str::<Json>(line).unwrap());
        answers.map(|one| (one["id"].to_string(), one)).collect()
    }

    /// The test server is Linux's alone.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_client_that_speaks_lines_reaches_the_tools() {
        use crate::http::supervisor::FixedSupervisor;
        use crate::http::testing::TestServer;
        use crate::http::{AppState, HttpConfig, build};
        crate::settings::install(crate::settings::Settings::parse(&[], &|_| None));
        let state = AppState::new(HttpConfig::default(), FixedSupervisor::new(None, &[]));
        let routes = crate::pelorus::agent_routes().with_state(state.clone());
        let app = TestServer::start(build(state, vec![routes])).await;
        let made = app
            .call_body(
                "POST",
                "/api/pelorus/agents",
                &[],
                br#"{"name":"Lines","acts":true}"#,
            )
            .await;
        let made: Json = serde_json::from_str(&made.body).unwrap();
        let address = format!("{}/api/pelorus/mcp", app.origin());
        let bridge_to = |key: &str| bridge(&address, key).unwrap();
        let own = bridge_to(made["token"].as_str().unwrap());

        // An earlier revision, which settles the revision first.
        let opening = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": {"name": "tests", "version": "1"},
        }});
        let heard = spoken(&own, &[opening]).await;
        assert_eq!(heard["0"]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(
            own.settled.lock().unwrap().as_ref().unwrap(),
            "2025-06-18",
            "and is said from then on"
        );
        let heard = spoken(
            &own,
            &[
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                json!({"jsonrpc": "2.0", "id": "list", "method": "tools/list"}),
                json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                    "name": "wait", "arguments": {"seconds": 0},
                }}),
                json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                    "name": "wait", "arguments": {"seconds": 30},
                }}),
                json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 3}}),
            ],
        )
        .await;
        assert_eq!(heard.len(), 2, "no answer to the two others: {heard:?}");
        let tools = heard["\"list\""]["result"]["tools"].to_string();
        assert!(tools.contains("request_help"), "{tools}");
        assert_eq!(heard["2"]["result"]["isError"], false, "{heard:?}");

        // The current revision names itself and the tool in each message.
        let meta = json!({VERSION_MEMBER: "2026-07-28",
            "io.modelcontextprotocol/clientInfo": {"name": "tests", "version": "1"},
            "io.modelcontextprotocol/clientCapabilities": {}});
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "check_answer", "arguments": {}, "_meta": meta}});
        let heard = spoken(&own, std::slice::from_ref(&call)).await;
        assert_eq!(heard["1"]["result"]["isError"], true, "{heard:?}");

        let heard = spoken(&bridge_to("another"), std::slice::from_ref(&call)).await;
        let why = heard["1"]["error"]["message"].as_str().unwrap();
        assert!(why.contains("401"), "{why}");
        let heard = spoken(&own, &[json!("no message")]).await;
        assert!(heard.is_empty(), "nobody to answer: {heard:?}");
        app.stop().await;
        let heard = spoken(&own, &[call]).await;
        let why = heard["1"]["error"]["message"].as_str().unwrap();
        assert!(why.contains("could not be reached"), "{why}");
    }

    #[tokio::test]
    async fn a_line_that_is_no_message_is_answered_as_one() {
        let bridge = bridge("http://127.0.0.1:9/", "k").unwrap();
        let mut heard = Vec::new();
        bridge.run(&b"{\n\n"[..], &mut heard).await;
        let heard: Json = serde_json::from_slice(&heard).unwrap();
        assert_eq!(heard["error"]["code"], NO_MESSAGE);
    }
}
