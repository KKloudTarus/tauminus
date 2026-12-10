// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Slack Events API intake for a single operator-configured local project.
use std::convert::Infallible;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt as _, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::{Method, Request, Response, StatusCode, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use ring::hmac;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

type Reply = Response<Full<Bytes>>;
type Error = Box<dyn std::error::Error>;
const MAX_BODY: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);

const ACTIVATION_NOTICE: &str = "\
Enabling Slack intake. The Hub reads the full request body, which can include message text. \
While running, it holds the Slack signing secret in memory to verify the signature and checks the timestamp.
For signed URL verification, the Hub returns the challenge. Only non-bot app mentions from \
the configured workspace, app and user can queue a request for the configured local project.
For accepted mentions, the Hub uses the configured database account and optional password to connect to local PostgreSQL. \
Each request row contains the workspace ID, app ID, event ID, project ID and acceptance time.";

struct Route {
    key: hmac::Key,
    team: String,
    app: String,
    actor: String,
    project: String,
}

fn id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn setting(name: &str) -> Result<String, Error> {
    std::env::var(name)
        .ok()
        .filter(|s| id(s))
        .ok_or_else(|| format!("set a valid {name}").into())
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Envelope {
    #[serde(rename = "url_verification")]
    Challenge { challenge: String },
    #[serde(rename = "event_callback")]
    Event {
        team_id: String,
        api_app_id: String,
        event_id: String,
        event: Event,
    },
}

#[derive(Deserialize)]
struct Event {
    #[serde(rename = "type")]
    kind: String,
    user: String,
    bot_id: Option<String>,
}

fn reply(status: StatusCode, body: Bytes) -> Reply {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    response
}

fn empty(status: StatusCode) -> Reply {
    reply(status, Bytes::new())
}

fn single_header<'a>(r: &'a Request<Incoming>, name: &str) -> Option<&'a str> {
    let mut values = r.headers().get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

async fn receive(req: Request<Incoming>, route: Arc<Route>) -> Result<Reply, Infallible> {
    if req.method() != Method::POST
        || req.uri().path() != "/hooks/slack"
        || req.uri().query().is_some()
    {
        return Ok(empty(StatusCode::NOT_FOUND));
    }
    let Some(ts) = single_header(&req, "x-slack-request-timestamp") else {
        return Ok(empty(StatusCode::UNAUTHORIZED));
    };
    let Some(timestamp) = ts
        .parse::<u64>()
        .ok()
        .filter(|_| ts.bytes().all(|c| c.is_ascii_digit()))
    else {
        return Ok(empty(StatusCode::UNAUTHORIZED));
    };
    let Some(sig) = single_header(&req, "x-slack-signature")
        .and_then(|s| s.strip_prefix("v0="))
        .and_then(super::parse_hex::<32>)
    else {
        return Ok(empty(StatusCode::UNAUTHORIZED));
    };
    let mut signed = format!("v0:{ts}:").into_bytes();
    let Ok(Ok(collected)) =
        tokio::time::timeout(TIMEOUT, Limited::new(req.into_body(), MAX_BODY).collect()).await
    else {
        return Ok(empty(StatusCode::PAYLOAD_TOO_LARGE));
    };
    let body = collected.to_bytes();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok();
    if now.is_none_or(|t| timestamp.abs_diff(t.as_secs()) > 300) {
        return Ok(empty(StatusCode::UNAUTHORIZED));
    }
    signed.extend_from_slice(&body);
    if hmac::verify(&route.key, &signed, &sig).is_err() {
        return Ok(empty(StatusCode::UNAUTHORIZED));
    }
    Ok(match serde_json::from_slice(&body) {
        Ok(Envelope::Challenge { challenge }) if id(&challenge) => {
            reply(StatusCode::OK, challenge.into())
        }
        Ok(Envelope::Event {
            team_id,
            api_app_id,
            event_id,
            event,
        }) if team_id == route.team
            && api_app_id == route.app
            && event.user == route.actor
            && event.kind == "app_mention"
            && event.bot_id.is_none()
            && id(&event_id) =>
        {
            let saved = tokio::task::spawn_blocking(move || {
                let Ok(mut db) = super::receiver::database() else { return false };
                db.execute(
                    "INSERT INTO tauminus_hub.slack_supervised_requests (team_id,app_id,event_id,project_id)
                     VALUES ($1,$2,$3,$4) ON CONFLICT (team_id,app_id,event_id) DO NOTHING",
                    &[&team_id, &api_app_id, &event_id, &route.project],
                ).is_ok()
            }).await;
            empty(if matches!(saved, Ok(true)) {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            })
        }
        Ok(_) => empty(StatusCode::FORBIDDEN),
        Err(_) => empty(StatusCode::BAD_REQUEST),
    })
}

pub(super) fn serve(address: &str, target: &str, project: &str) -> Result<(), Error> {
    let address: SocketAddr = address.parse()?;
    if !address.ip().is_loopback() || target != "local" || !id(project) {
        return Err("Slack intake requires a loopback bind and a local supervised project".into());
    }
    let secret = std::env::var("TAUMINUS_HUB_SLACK_SIGNING_SECRET")
        .map_err(|_| "set the Slack signing secret")?;
    if secret.len() < 16 {
        return Err("Slack signing secret is too short".into());
    }
    let route = Arc::new(Route {
        key: hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes()),
        team: setting("TAUMINUS_HUB_SLACK_TEAM")?,
        app: setting("TAUMINUS_HUB_SLACK_APP")?,
        actor: setting("TAUMINUS_HUB_SLACK_ACTOR")?,
        project: project.to_owned(),
    });
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(listen(address, route))
}

async fn listen(address: SocketAddr, route: Arc<Route>) -> Result<(), Error> {
    // Keep stdout reserved for readiness. Disclose access before opening the socket.
    writeln!(io::stderr().lock(), "{ACTIVATION_NOTICE}")?;
    let listener = TcpListener::bind(address).await?;
    writeln!(io::stdout().lock(), "{}", listener.local_addr()?)?;
    io::stdout().flush()?;
    let permits = Arc::new(Semaphore::new(16));
    loop {
        let permit = Arc::clone(&permits).acquire_owned().await?;
        let (stream, _) = listener.accept().await?;
        let route = Arc::clone(&route);
        tokio::spawn(async move {
            let _permit = permit;
            let _ = http1::Builder::new()
                .keep_alive(false)
                .timer(TokioTimer::new())
                .header_read_timeout(TIMEOUT)
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |req| receive(req, Arc::clone(&route))),
                )
                .await;
        });
    }
}
