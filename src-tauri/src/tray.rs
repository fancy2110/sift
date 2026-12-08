//! System tray: direct interaction without opening the window.
//!
//! Exposes window control, the full scan lifecycle (start, pause, resume,
//! cancel), a one-pass cleanup of remembered safe items, the background
//! monitor switch, the auto-clean switch, login autostart and quit. While a
//! scan runs, a refresh thread keeps the menu and tooltip current.

use std::time::Duration;

use sift_analyze::Safety;
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager,
};

use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_notification::NotificationExt;

/// Build the tray icon and its menu. Called once during startup.
pub fn build(app: &AppHandle) -> tauri::Result<()> {
    let menu = build_menu(app)?;

    // macOS menu bar requires a monochrome template glyph; the full-colour
    // app icon would render as a dark tile ringed by its own outline. Other
    // platforms use the regular application icon.
    let mut builder = TrayIconBuilder::with_id("sift-tray")
        .tooltip(tray_text(app, "tray.tooltip"))
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(handle_menu_event);

    builder = if cfg!(target_os = "macos") {
        let png = include_bytes!("../icons/tray-template.png");
        builder
            .icon(tauri::image::Image::from_bytes(png)?)
            .icon_as_template(true)
    } else {
        // A missing bundled icon should cost the tray, not the whole app: the
        // window is already up by the time this runs, and the menu's "open"
        // path is only a convenience.
        match app.default_window_icon().cloned() {
            Some(icon) => builder.icon(icon),
            None => {
                eprintln!("tray: no default window icon bundled; skipping the tray icon");
                return Ok(());
            }
        }
    };

    builder
        .on_tray_icon_event(|tray, event| {
            // Left click toggles the main window.
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_window(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}

/// Build the menu with labels reflecting the current runtime state.
fn build_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::DynRuntime>> {
    let services = app.state::<crate::analyze::AppServices>();
    let manager = app.state::<crate::scanner::ScanManager>();
    let auto_on = services.store.settings().monitor.auto_mode.may_delete();
    let monitor_on = services.monitor_running();
    let autostart_on = app.autolaunch().is_enabled().unwrap_or(false);

    let open = MenuItem::with_id(app, "open", tray_text(app, "tray.open"), true, None::<&str>)?;
    let sep_settings = PredefinedMenuItem::separator(app)?;
    let sep_quit = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, "quit", tray_text(app, "tray.quit"), true, None::<&str>)?;
    let autostart = MenuItem::with_id(
        app,
        "autostart",
        tray_text(
            app,
            if autostart_on {
                "tray.autostartOn"
            } else {
                "tray.autostartOff"
            },
        ),
        true,
        None::<&str>,
    )?;
    let auto = MenuItem::with_id(
        app,
        "auto",
        tray_text(
            app,
            if auto_on {
                "tray.autoOn"
            } else {
                "tray.autoOff"
            },
        ),
        true,
        None::<&str>,
    )?;
    let monitor = MenuItem::with_id(
        app,
        "monitor",
        tray_text(
            app,
            if monitor_on {
                "tray.monitorOn"
            } else {
                "tray.monitorOff"
            },
        ),
        true,
        None::<&str>,
    )?;

    if manager.is_running() {
        // Scan in progress: pause/resume and cancel replace the start action.
        let pause_or_resume = if manager.is_paused() {
            MenuItem::with_id(
                app,
                "resume",
                tray_text(app, "tray.resume"),
                true,
                None::<&str>,
            )?
        } else {
            MenuItem::with_id(
                app,
                "pause",
                tray_text(app, "tray.pause"),
                true,
                None::<&str>,
            )?
        };
        let cancel = MenuItem::with_id(
            app,
            "cancel",
            tray_text(app, "tray.cancelScan"),
            true,
            None::<&str>,
        )?;
        let clean = MenuItem::with_id(
            app,
            "clean",
            tray_text(app, "tray.clean"),
            false,
            None::<&str>,
        )?;

        Menu::with_items(
            app,
            &[
                &open,
                &pause_or_resume,
                &cancel,
                &sep_settings,
                &clean,
                &auto,
                &monitor,
                &sep_quit,
                &autostart,
                &quit,
            ],
        )
    } else {
        let scan = MenuItem::with_id(app, "scan", tray_text(app, "tray.scan"), true, None::<&str>)?;
        let clean = MenuItem::with_id(
            app,
            "clean",
            tray_text(app, "tray.clean"),
            true,
            None::<&str>,
        )?;

        Menu::with_items(
            app,
            &[
                &open,
                &scan,
                &sep_settings,
                &clean,
                &auto,
                &monitor,
                &sep_quit,
                &autostart,
                &quit,
            ],
        )
    }
}

/// Render a tray string in the persisted interface language. The tray is a
/// native surface, so it reads the shared JSON dictionaries directly rather
/// than going through the webview's `t()` helper.
fn tray_text(app: &AppHandle, key: &str) -> std::borrow::Cow<'static, str> {
    let language = app
        .state::<crate::analyze::AppServices>()
        .store
        .settings()
        .language;
    let tables = tray_tables();
    let table = tables
        .get(language.as_str())
        .or_else(|| tables.get("zh"));
    table
        .and_then(|table| table.get(key))
        .cloned()
        .map(std::borrow::Cow::Owned)
        .unwrap_or_else(|| key.to_owned().into())
}

/// The native tray reads the same JSON dictionaries as the web UI. Parsing
/// happens once; a missing/broken locale falls back to Chinese, not to a
/// hard-coded table in this file.
static TRAY_TABLES: std::sync::OnceLock<
    std::collections::HashMap<&'static str, std::collections::HashMap<String, String>>,
> = std::sync::OnceLock::new();

fn tray_tables() -> &'static std::collections::HashMap<
    &'static str,
    std::collections::HashMap<String, String>,
> {
    TRAY_TABLES.get_or_init(|| {
        let mut tables = std::collections::HashMap::new();
        for (tag, json) in [
            ("zh", include_str!("../../src/lib/locales/zh.json")),
            ("en", include_str!("../../src/lib/locales/en.json")),
            ("zh-TW", include_str!("../../src/lib/locales/zh-TW.json")),
            ("ja", include_str!("../../src/lib/locales/ja.json")),
            ("ko", include_str!("../../src/lib/locales/ko.json")),
            ("hi", include_str!("../../src/lib/locales/hi.json")),
            ("id", include_str!("../../src/lib/locales/id.json")),
            ("ru", include_str!("../../src/lib/locales/ru.json")),
        ] {
            if let Ok(table) = serde_json::from_str(json) {
                tables.insert(tag, table);
            }
        }
        tables
    })
}

fn handle_menu_event(app: &AppHandle, event: tauri::menu::MenuEvent) {
    match event.id().as_ref() {
        "open" => show_window(app),
        "scan" => trigger_scan(app),
        "pause" => pause_scan(app),
        "resume" => resume_scan(app),
        "cancel" => cancel_scan(app),
        "clean" => clean_safe_items(app),
        "auto" => toggle_auto(app),
        "monitor" => toggle_monitor(app),
        "autostart" => toggle_autostart(app),
        "quit" => app.exit(0),
        _ => {}
    }
}

pub(crate) fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn toggle_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false) {
            let _ = window.hide();
        } else {
            show_window(app);
        }
    }
}

/// Start a scan of the last-scanned root, falling back to the system volume.
///
/// Runs on a dedicated background thread: the menu event callback is the
/// platform main thread, and starting a scan refreshes every disk and runs
/// blocking journal I/O (a resume restores hundreds of thousands of nodes), so
/// an inline start freezes the whole UI, the same reason `clean_safe_items`
/// spawns its own thread.
fn trigger_scan(app: &AppHandle) {
    let app = app.clone();
    let started = std::thread::Builder::new()
        .name("sift-tray-scan".into())
        .spawn(move || {
            trigger_scan_blocking(&app);
        });
    if let Err(err) = started {
        eprintln!("tray scan thread failed: {err}");
    }
}

fn trigger_scan_blocking(app: &AppHandle) {
    let manager = app.state::<crate::scanner::ScanManager>();
    if manager.is_running() {
        return;
    }

    let root = manager.last_root().or_else(|| {
        sift_platform::volume::list_volumes()
            .into_iter()
            .find(|volume| volume.is_system())
            .map(|volume| volume.mount_point.to_path_buf())
    });

    let Some(root) = root else {
        show_window(app);
        return;
    };
    let root_text = root.to_string_lossy().to_string();
    if crate::scanner::start_scan_with(app, &manager, root_text.clone(), root_text).is_ok() {
        spawn_menu_refresh(app);
    }
}

fn pause_scan(app: &AppHandle) {
    app.state::<crate::scanner::ScanManager>().pause_current();
    sync_menu_state(app);
}

fn resume_scan(app: &AppHandle) {
    app.state::<crate::scanner::ScanManager>().resume_current();
    sync_menu_state(app);
}

fn cancel_scan(app: &AppHandle) {
    app.state::<crate::scanner::ScanManager>().cancel_current();
}

/// Analyse the last scan (if any) and move every remembered safe item inside the
/// home directory to the trash. The same guardrails the UI and the scheduler
/// use apply here, and the outcome is reported as a native notification.
///
/// Runs on a dedicated background thread: the menu event callback is the
/// platform main thread, and this pass both analyzes (tree walks) and removes
/// (a synchronous Finder Apple Event per item), so doing it inline freezes the
/// whole UI for seconds.
fn clean_safe_items(app: &AppHandle) {
    use std::sync::atomic::{AtomicBool, Ordering};

    static CLEAN_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

    if CLEAN_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        // A previous menu click is still running; never overlap two cleanups.
        return;
    }
    let app = app.clone();
    let started = std::thread::Builder::new()
        .name("sift-tray-clean".into())
        .spawn(move || {
            clean_safe_items_blocking(&app);
            CLEAN_IN_FLIGHT.store(false, Ordering::SeqCst);
        });
    if started.is_err() {
        CLEAN_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

/// The analyze → filter → remove body of [`clean_safe_items`], off the main
/// thread. All outcome reporting happens through native notifications.
fn clean_safe_items_blocking(app: &AppHandle) {
    let services = app.state::<crate::analyze::AppServices>();
    let manager = app.state::<crate::scanner::ScanManager>();

    if manager.is_running() {
        return;
    }

    if manager.last_tree().is_some() {
        if let Err(error) = crate::analyze::analyze_current_with(&services, &manager) {
            notify(app, "tray.cleanFailed", &error);
            return;
        }
    }

    let home = dirs::home_dir();
    let cleanable = services.store.cleanable();
    let entries: Vec<_> = cleanable
        .entries()
        .iter()
        .filter(|entry| entry.safety == Safety::Safe)
        .filter(|entry| {
            home.as_deref()
                .map(|home| entry.path.starts_with(home))
                .unwrap_or(false)
        })
        .collect();

    if entries.is_empty() {
        // The scan tree is released after analysis; a persisted root still
        // means a scan happened, so "nothing safe" is the honest message.
        let key = if manager.last_root().is_some() {
            "tray.nothingSafe"
        } else {
            "tray.noScanYet"
        };
        notify(app, key, "");
        return;
    }

    let paths: Vec<String> = entries
        .iter()
        .map(|entry| entry.path.to_string_lossy().into_owned())
        .collect();
    let results = crate::analyze::perform_cleanup(&services, &paths, false);

    let freed_bytes: u64 = entries
        .iter()
        .zip(results.iter())
        .filter(|(_, result)| result.ok)
        .map(|(entry, _)| entry.size)
        .sum();
    notify(app, "tray.cleanDone", &sift_core::format_bytes(freed_bytes));
    sync_menu_state(app);
}

fn toggle_auto(app: &AppHandle) {
    let services = app.state::<crate::analyze::AppServices>();
    let next_is_auto = !services.store.settings().monitor.auto_mode.may_delete();

    let new_mode = if next_is_auto {
        sift_store::AutoCleanMode::AutoApproved
    } else {
        sift_store::AutoCleanMode::NotifyOnly
    };
    services
        .store
        .update_settings(|settings| settings.monitor.auto_mode = new_mode);
    let _ = services.store.flush_if_dirty();

    if next_is_auto && !services.monitor_running() {
        let manager = app.state::<crate::scanner::ScanManager>();
        let _ = crate::analyze::start_monitor_with(app, &services, &manager);
    }
    sync_menu_state(app);
}

fn toggle_monitor(app: &AppHandle) {
    let services = app.state::<crate::analyze::AppServices>();
    if services.monitor_running() {
        if let Some(control) = services.monitor.lock().unwrap().take() {
            control.cancel();
        }
        sync_menu_state(app);
        return;
    }

    let manager = app.state::<crate::scanner::ScanManager>();
    if let Err(error) = crate::analyze::start_monitor_with(app, &services, &manager) {
        notify(app, "tray.cleanFailed", &error);
        return;
    }
    sync_menu_state(app);
}

fn toggle_autostart(app: &AppHandle) {
    let manager = app.autolaunch();
    let enabled = manager.is_enabled().unwrap_or(false);
    let result = if enabled {
        manager.disable()
    } else {
        manager.enable()
    };
    if result.is_ok() {
        sync_menu_state(app);
    }
}

/// Rebuild the tray menu so its labels match the new runtime state.
fn sync_menu_state(app: &AppHandle) {
    let Some(tray) = app.tray_by_id("sift-tray") else {
        return;
    };
    if let Ok(menu) = build_menu(app) {
        let _ = tray.set_menu(Some(menu));
    }
}

/// While a scan runs, periodically refresh the menu and tooltip so progress is
/// visible without opening the window (R7.1).
fn spawn_menu_refresh(app: &AppHandle) {
    let manager = app.state::<crate::scanner::ScanManager>();
    if !manager.try_start_menu_refresh() {
        return;
    }

    let handle = app.clone();
    std::thread::Builder::new()
        .name("sift-tray-refresh".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(1500));
            let manager = handle.state::<crate::scanner::ScanManager>();
            if !manager.is_running() {
                manager.finish_menu_refresh();
                sync_menu_state(&handle);
                return;
            }

            let Some(tray) = handle.tray_by_id("sift-tray") else {
                continue;
            };
            let count = manager.file_count().to_string();
            let key = if manager.is_paused() {
                "tray.pausedTip"
            } else {
                "tray.scanning"
            };
            let tooltip = tray_text(&handle, key).replace("{0}", &count);
            let _ = tray.set_tooltip(Some(tooltip));
            if let Ok(menu) = build_menu(&handle) {
                let _ = tray.set_menu(Some(menu));
            }
        })
        .expect("spawn tray refresh");
}

/// Show a native notification with a tray message, substituting `{0}`.
fn notify(app: &AppHandle, key: &str, param: &str) {
    let body = tray_text(app, key).replace("{0}", param);
    let _ = app.notification().builder().title("Sift").body(body).show();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_locale_has_the_tray_keys() {
        let tables = tray_tables();
        assert_eq!(tables.len(), 8);
        for (tag, table) in tables {
            for key in [
                "tray.tooltip",
                "tray.open",
                "tray.scan",
                "tray.clean",
                "tray.quit",
            ] {
                assert!(
                    table.get(key).is_some_and(|text| !text.trim().is_empty()),
                    "{tag} is missing {key}"
                );
            }
        }
    }
}
