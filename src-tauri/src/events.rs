//! Guarded event emission.
//!
//! On macOS, Tauri dispatches events and command responses by evaluating
//! JavaScript on the WKWebView. WebKit transfers scripts larger than ~16 KiB
//! through a shared-memory VM object owned by this process. If the WebView's
//! WebContent process has exited (crash, memory pressure, idle termination),
//! `evaluateJavaScript` reports an error and wry ignores it; the shared-memory
//! object is never released and stays charged to this process as "owned
//! physical footprint (unmapped)". A background emitter that keeps sending
//! large payloads to a dead WebContent can therefore accumulate gigabytes of
//! unreclaimable memory.
//!
//! This module keeps a cheap liveness verdict for the main WebView: a tiny
//! `1` evaluation every couple of seconds with a callback. A live page returns
//! `"1"`; a terminated page returns an empty result (or the call errors), and
//! the page is considered gone after two consecutive misses. While it is gone,
//! application events are dropped instead of leaking shared-memory objects.
//!
//! Known boundary: Tauri sends asynchronous command responses through
//! `webview.eval` inside the IPC protocol, outside this module. A response
//! larger than ~16 KiB that is already in flight when WebContent dies can
//! still leak one shared-memory object. The page cannot issue new commands
//! after dying, so this is a bounded one-shot residual path, not the
//! sustained leak this guard addresses; intercepting it would require a
//! Tauri/wry IPC hook we cannot safely patch here.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};

struct Liveness {
    alive: AtomicBool,
    misses: AtomicU32,
}

impl Liveness {
    const fn new() -> Self {
        Self {
            alive: AtomicBool::new(true),
            misses: AtomicU32::new(0),
        }
    }

    /// `Some("")` means the page failed to answer; `Some(non-empty)` means it
    /// answered; `None` means the probe timed out (a busy page is still alive).
    fn observe(&self, result: Option<&str>) {
        match result {
            Some(value) if !value.is_empty() => {
                self.alive.store(true, Ordering::Release);
                self.misses.store(0, Ordering::Release);
            }
            Some(_) => {
                let misses = self.misses.fetch_add(1, Ordering::AcqRel) + 1;
                if misses >= 2 {
                    self.alive.store(false, Ordering::Release);
                }
            }
            None => {}
        }
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
}

static WEBVIEW: Liveness = Liveness::new();

/// Emit an application event unless the main WebView process is known dead.
pub(crate) fn emit<S: Serialize + Clone>(
    app: &AppHandle,
    event: &str,
    payload: S,
) -> tauri::Result<()> {
    if !WEBVIEW.is_alive() {
        return Ok(());
    }
    app.emit(event, payload)
}

/// Start the WebView liveness probe. Tiny scripts stay below WebKit's
/// shared-memory transfer threshold, so probing a dead page is free.
pub(crate) fn start_probe(app: AppHandle) {
    // Start probing early and keep the interval short so a dead WebContent is
    // noticed within a few seconds instead of ~10s. Probes are tiny (`"1"`,
    // far below the shared-memory threshold) and a timeout still counts as
    // alive, so a busy page is never misclassified.
    const INITIAL_DELAY: Duration = Duration::from_secs(1);
    const INTERVAL: Duration = Duration::from_secs(1);
    const TIMEOUT: Duration = Duration::from_secs(2);
    let _ = std::thread::Builder::new()
        .name("sift-webview-probe".into())
        .spawn(move || {
            std::thread::sleep(INITIAL_DELAY);
            loop {
                if let Some(window) = app.get_webview_window("main") {
                    let (tx, rx) = mpsc::channel();
                    let sent = window.eval_with_callback("1", move |value| {
                        let _ = tx.send(value);
                    });
                    if sent.is_err() {
                        WEBVIEW.observe(Some(""));
                    } else {
                        match rx.recv_timeout(TIMEOUT) {
                            Ok(value) => WEBVIEW.observe(Some(value.as_str())),
                            Err(_) => WEBVIEW.observe(None),
                        }
                    }
                }
                std::thread::sleep(INTERVAL);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn liveness_marks_dead_after_two_misses_and_recovers() {
        let state = Liveness::new();
        assert!(state.is_alive());
        state.observe(Some("1"));
        state.observe(Some("1"));
        assert!(state.is_alive());

        state.observe(Some(""));
        assert!(state.is_alive());
        state.observe(Some(""));
        assert!(!state.is_alive());

        // A timeout (busy page) keeps the current verdict.
        state.observe(None);
        assert!(!state.is_alive());

        state.observe(Some("1"));
        assert!(state.is_alive());
        assert_eq!(state.misses.load(Ordering::Acquire), 0);
    }

    #[test]
    fn liveness_timeout_keeps_alive_and_single_miss_recovers() {
        let state = Liveness::new();
        // A timeout means the page is busy, not dead: keep the current verdict.
        state.observe(None);
        state.observe(None);
        assert!(state.is_alive());
        assert_eq!(state.misses.load(Ordering::Acquire), 0);

        // One miss followed by a healthy response must reset the miss count.
        state.observe(Some(""));
        assert_eq!(state.misses.load(Ordering::Acquire), 1);
        state.observe(Some("1"));
        assert_eq!(state.misses.load(Ordering::Acquire), 0);
        state.observe(Some(""));
        assert!(state.is_alive(), "two non-consecutive misses must not kill");
        state.observe(Some("1"));
        assert!(state.is_alive());

        // A dead page (two consecutive empty responses) stays dead across
        // timeouts, then recovers immediately on a non-empty answer.
        state.observe(Some(""));
        state.observe(Some(""));
        assert!(!state.is_alive());
        state.observe(None);
        assert!(!state.is_alive());
        state.observe(Some("1"));
        assert!(state.is_alive());
    }
}
