// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The child only returns text from a user-initiated pick. WebKit's isolated
//! world keeps page-defined functions and globals out of the collector.

use javascriptcore::ValueExt as _;
use tauminus_app::PreviewHostError;
use tauri::{Runtime, Webview};
use tokio::sync::oneshot;
use webkit2gtk::WebViewExt as _;

pub(super) fn pick<R: Runtime>(
    webview: Webview<R>,
    port: u16,
    reply: oneshot::Sender<Result<Option<String>, PreviewHostError>>,
) -> Result<(), PreviewHostError> {
    let script = format!(
        "{}\nreturn await pickDesignElement('http://127.0.0.1:{port}');",
        include_str!("design-pick.js"),
    );
    webview
        .with_webview(move |native| {
            native.inner().call_async_javascript_function(
                &script,
                None,
                Some("TauminusDesignPick"),
                None,
                None::<&webkit2gtk::gio::Cancellable>,
                move |result| {
                    let value = result.ok().filter(|v| v.is_string()).map(|v| v.to_str());
                    let outcome = match value.as_deref() {
                        Some("") | None => Ok(None),
                        Some(text) if text.len() <= 24 * 1024 => Ok(Some(text.to_owned())),
                        Some(_) => Err(PreviewHostError(
                            "The element exceeds the preview size limit.".into(),
                        )),
                    };
                    let _ = reply.send(outcome);
                },
            );
        })
        .map_err(super::host_error)
}

pub(super) fn cancel<R: Runtime>(webview: &Webview<R>) -> Result<(), PreviewHostError> {
    webview
        .with_webview(|native| {
            native.inner().evaluate_javascript(
                "globalThis.cancelDesignPick?.()",
                Some("TauminusDesignPick"),
                None,
                None::<&webkit2gtk::gio::Cancellable>,
                |_| {},
            );
        })
        .map_err(super::host_error)
}
