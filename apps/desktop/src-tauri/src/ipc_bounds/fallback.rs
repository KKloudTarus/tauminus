// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A native message wakes the receiver without reading the message body. Each
//! eval result is a length-checked primitive from the originating main page.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use sha2::Sha256;
use tauri::http::{HeaderMap, Request, Uri};
use tauri::ipc::{CallbackFn, InvokeBody, InvokeResponse, InvokeResponseBody};
use tauri::webview::InvokeRequest;
use tauri::{AppHandle, Manager as _, Url, Webview, Wry};
use tokio::sync::{oneshot, watch};

use super::ingress::Body;

const FRAME: usize = 24 * 1024;
const META: usize = 48 * 1024;
static WAKE: Mutex<Option<watch::Sender<Option<Url>>>> = Mutex::new(None);

pub(crate) fn configure(builder: tauri::Builder<Wry>) -> tauri::Builder<Wry> {
    wry::protocol_body::set_reader(super::read_body, wake);
    builder.invoke_system(include_str!("transport.js"))
}

fn wake(label: &str, uri: &Uri) {
    if label == "main"
        && let Ok(url) = Url::parse(&uri.to_string())
        && let Some(sender) = WAKE.lock().unwrap_or_else(PoisonError::into_inner).as_ref()
    {
        sender.send_replace(Some(url));
    }
}

pub(crate) fn attach(app: &AppHandle<Wry>) {
    let (sender, ordinary) = watch::channel(None);
    let checkpoints = sender.subscribe();
    *WAKE.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
    // Each lane has one receiver. A control wake can be served between two
    // checkpoint frames; callbacks within each lane retain dispatch order.
    for (checkpoint, mut receiver) in [(false, ordinary), (true, checkpoints)] {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            while receiver.changed().await.is_ok() {
                let Some(source) = receiver.borrow_and_update().clone() else {
                    continue;
                };
                if let Some(view) = app.get_webview("main")
                    && view.url().is_ok_and(|loaded| loaded == source)
                    && app_origin(&source, &app)
                {
                    receive(&view, source, checkpoint).await;
                }
            }
        });
    }
}

fn app_origin(url: &Url, app: &AppHandle<Wry>) -> bool {
    matches!(
        (url.scheme(), url.host_str(), url.port()),
        ("tauri", Some("localhost"), None) | ("http" | "https", Some("tauri.localhost"), None)
    ) || cfg!(debug_assertions)
        && app
            .config()
            .build
            .dev_url
            .as_ref()
            .is_some_and(|dev| dev.origin() == url.origin())
}

#[derive(Deserialize)]
struct Meta {
    ticket: String,
    cmd: String,
    callback: u32,
    error: u32,
    size: usize,
    headers: BTreeMap<String, String>,
}

// Apply the bound in the webview execution context before *any* host string
// conversion. This uses only primitive type and length checks on the value.
async fn pull(
    view: &Webview<Wry>,
    ticket: &str,
    permit: &str,
    offset: i64,
    limit: usize,
    checkpoint: bool,
) -> Option<String> {
    let script = format!(
        "(()=>{{const s=window.__TAUMINUS_PULL__?.({ticket},{offset},{permit},{checkpoint});return typeof s==='string'&&s.length<={limit}?s:null}})()"
    );
    let (done, wait) = oneshot::channel();
    let done = Mutex::new(Some(done));
    view.eval_with_callback(script, move |result| {
        if let Some(done) = done.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = done.send(result);
        }
    })
    .ok()?;
    let reply = tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .ok()?
        .ok()?;
    serde_json::from_str(&reply).ok()
}

fn reply(view: &Webview<Wry>, source: &Url, epoch: &str, id: CallbackFn, response: InvokeResponse) {
    let (id, value) = match response {
        InvokeResponse::Ok(InvokeResponseBody::Json(json)) => (
            id,
            format!("JSON.parse({})", serde_json::Value::String(json)),
        ),
        InvokeResponse::Ok(InvokeResponseBody::Raw(bytes)) => (
            id,
            format!(
                "Uint8Array.from(atob('{}'),c=>c.charCodeAt(0)).buffer",
                STANDARD.encode(bytes)
            ),
        ),
        InvokeResponse::Err(err) => (
            id,
            format!(
                "JSON.parse({})",
                serde_json::Value::String(err.0.to_string())
            ),
        ),
    };
    // Check the URL and document generation in the same evaluation that
    // delivers the reply. A reload at the same URL has a different epoch.
    let url = serde_json::Value::String(source.as_str().to_owned());
    let _ = view.eval(format!(
        include_str!("dispatch-reply.js.in"),
        url = url,
        epoch = serde_json::Value::String(epoch.to_owned()),
        id = id.0,
        value = value,
    ));
}

async fn receive(view: &Webview<Wry>, source: Url, checkpoint: bool) {
    let Some(head) = pull(view, "null", "null", 0, META, checkpoint).await else {
        return;
    };
    let Ok((descriptor, proof)) = serde_json::from_str::<(String, String)>(&head) else {
        return;
    };
    let Ok(tag) = STANDARD.decode(proof) else {
        return;
    };
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(view.app_handle().invoke_key().as_bytes())
    else {
        return;
    };
    mac.update(descriptor.as_bytes());
    if mac.verify_slice(&tag).is_err() {
        return;
    }
    let Ok(meta) = serde_json::from_str::<Meta>(&descriptor) else {
        return;
    };
    if (meta.cmd == "recording_save_checkpoints") != checkpoint
        || meta.ticket.is_empty()
        || meta.ticket.len() > 128
        || !meta.ticket.bytes().all(|b| b == b'-' || b.is_ascii_digit())
    {
        return;
    }
    let ticket = serde_json::Value::String(meta.ticket.clone()).to_string();
    let serial = meta.ticket.clone();
    let Some((epoch, sequence)) = serial.rsplit_once('-') else {
        return;
    };
    if epoch.is_empty() || sequence.is_empty() {
        return;
    }
    let Ok(mut proof) = Hmac::<Sha256>::new_from_slice(view.app_handle().invoke_key().as_bytes())
    else {
        return;
    };
    proof.update(b"pull:");
    proof.update(serial.as_bytes());
    let permit =
        serde_json::Value::String(STANDARD.encode(proof.finalize().into_bytes())).to_string();
    let error = CallbackFn(meta.error);
    let result = request(view, meta, &ticket, &permit, source.clone()).await;
    if pull(view, &ticket, &permit, -1, 128, checkpoint)
        .await
        .as_deref()
        != Some(serial.as_str())
        || !view.url().is_ok_and(|loaded| loaded == source)
    {
        return;
    }
    match result {
        Ok((request, receipt)) => {
            let epoch = epoch.to_owned();
            view.clone().on_message(
                request,
                Box::new(move |view, _, response, callback, error| {
                    let _receipt = receipt;
                    let id = if matches!(response, InvokeResponse::Err(_)) {
                        error
                    } else {
                        callback
                    };
                    reply(&view, &source, &epoch, id, response);
                }),
            );
        }
        Err(()) => reply(
            view,
            &source,
            epoch,
            error,
            InvokeResponse::Err(tauri::ipc::InvokeError(
                serde_json::json!({"code":"invalid_argument", "message":"Invalid or oversized IPC request"}),
            )),
        ),
    }
}

async fn request(
    view: &Webview<Wry>,
    meta: Meta,
    ticket: &str,
    permit: &str,
    source: Url,
) -> Result<(InvokeRequest, Option<super::ingress::Receipt>), ()> {
    if meta.cmd.len() > 256
        || !meta
            .cmd
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-:|".contains(&b))
        || meta.headers.len() > 64
    {
        return Err(());
    }
    // Tauri's channel fetch uses a plugin name with URI-reserved characters.
    let wire = meta.cmd.replace(':', "%3A").replace('|', "%7C");
    let mut builder = Request::builder().uri(format!("ipc://localhost/{wire}"));
    for (name, value) in meta.headers {
        builder = builder.header(name, value);
    }
    let mut body = Body::new(&builder, Some(meta.size)).map_err(|_| ())?;
    let headers: HeaderMap = std::mem::take(builder.headers_mut().ok_or(())?);
    while body.len < meta.size {
        let remaining = meta.size - body.len;
        let chunk = pull(
            view,
            ticket,
            permit,
            i64::try_from(body.len).map_err(|_| ())?,
            FRAME / 3 * 4,
            meta.cmd == "recording_save_checkpoints",
        )
        .await
        .ok_or(())?;
        let bytes = STANDARD.decode(chunk).map_err(|_| ())?;
        if bytes.len() != FRAME.min(remaining) {
            return Err(());
        }
        body.push(&bytes).map_err(|_| ())?;
    }
    let (bytes, receipt) = body.finish().map_err(|_| ())?;
    if !view.url().is_ok_and(|loaded| loaded == source) {
        return Err(());
    }
    let payload = match headers.get("content-type").and_then(|v| v.to_str().ok()) {
        Some("application/json") => {
            InvokeBody::Json(serde_json::from_slice(&bytes).map_err(|_| ())?)
        }
        Some("application/octet-stream") => InvokeBody::Raw(bytes),
        _ => return Err(()),
    };
    Ok((
        InvokeRequest {
            cmd: meta.cmd,
            callback: CallbackFn(meta.callback),
            error: CallbackFn(meta.error),
            body: payload,
            headers,
            invoke_key: view.app_handle().invoke_key().to_owned(),
            url: source,
        },
        receipt,
    ))
}
