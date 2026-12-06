mod settings;

use std::sync::{Mutex, OnceLock};

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

const APP_TITLE: &str = "CoinGlass";
/// Where the program goes on a fresh install. The address actually opened is
/// read from the settings file, so a site move never bricks the program.
const DEFAULT_HOME: &str = "https://www.coinglass.com/zh";
/// Probed in order when the saved address stops answering.
const CANDIDATES: &[&str] = &[
    "https://www.coinglass.com/zh",
    "https://coinglass.com/zh",
    "https://www.coinglass.com",
    "https://coinglass.com",
];
/// This machine's security software kills Chromium sandboxed child processes,
/// which leaves the page blank and the window unclosable. Verified fix.
///
/// The throttling switches keep the quote updates alive: Chromium slows timers
/// down and stops painting a window it believes is hidden or covered by another
/// one, which makes the prices look frozen after the window has been left in
/// the background. CoinGlass refreshes them from a timer, so that slowdown is
/// visible as "the numbers stopped moving".
const BROWSER_ARGS: &str = concat!(
    "--no-sandbox --disable-gpu-sandbox ",
    "--disable-background-timer-throttling ",
    "--disable-backgrounding-occluded-windows ",
    "--disable-renderer-backgrounding ",
    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,",
    "CalculateNativeWinOcclusion,IntensiveWakeUpThrottling"
);
/// Marks a process that was started to host a popup window.
const OPEN_FLAG: &str = "--open";

/// The site puts the live price in `document.title` (the chart page titles
/// itself "$44,900.81 BTCUSDT ..."), which is how a browser tab shows a
/// ticking price. A webview window has its own native title that the page
/// cannot reach, so the title string is mirrored to the window: the taskbar
/// button then shows the same ticking price as a browser tab would.
const TITLE_SYNC_SCRIPT: &str = r#"
(() => {
  if (window.__coinGlassTitleSync) { return; }
  window.__coinGlassTitleSync = true;
  let last = '';
  const push = () => {
    const title = (document.title || '').trim();
    if (!title || title === last) { return; }
    last = title;
    try {
      const bridge = window.__TAURI_INTERNALS__;
      if (bridge && bridge.invoke) {
        bridge.invoke('sync_title', { title: title });
      }
    } catch (error) { /* a failed title update must never break the page */ }
  };
  const start = () => {
    push();
    try {
      new MutationObserver(push).observe(document.head || document.documentElement, {
        childList: true, subtree: true, characterData: true,
      });
    } catch (error) {}
    setInterval(push, 700);
  };
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', start, { once: true });
  } else {
    start();
  }
})();
"#;

static CURRENT: OnceLock<Mutex<settings::Settings>> = OnceLock::new();

/// The settings window does not load the page from the bundled asset protocol
/// (a window created after start-up did not navigate there), so the page is
/// compiled in and served by this process on its own scheme instead.
const SETTINGS_HTML: &str = include_str!("../../dist/settings.html");
const SETTINGS_SCHEME: &str = "cgset";
const SETTINGS_URL: &str = "http://cgset.localhost/settings";

fn current() -> settings::Settings {
    CURRENT
        .get()
        .map(|lock| lock.lock().map(|s| s.clone()).unwrap_or_default())
        .unwrap_or_default()
}

fn store(next: settings::Settings) {
    match CURRENT.get() {
        Some(lock) => {
            if let Ok(mut guard) = lock.lock() {
                *guard = next;
            }
        }
        None => {
            let _ = CURRENT.set(Mutex::new(next));
        }
    }
}

/// Child windows run in their own process so the window belongs to the app:
/// windows created by WebView2 itself take the site favicon as their icon, and
/// an icon handle cannot be handed across processes. Nothing ties the child
/// process to this one — a popup is a standalone window and outlives the main
/// window.
fn spawn_child(url: &str) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    // The popup inherits the environment untouched: WebView2 environments that
    // share a user data folder must be created with *identical* browser
    // arguments, so whatever the parent got, the child must get too. Dropping
    // switches here would make the child's environment differ and the popup
    // would die on start with 0x8007139F.
    match std::process::Command::new(exe)
        .arg(OPEN_FLAG)
        .arg(url)
        .spawn()
    {
        // The process is deliberately left on its own: a popup is a real
        // window of its own, so closing the main window must not take it down.
        // It ends when its own window is closed.
        Ok(_) => {}
        Err(e) => eprintln!("failed to spawn child window: {e}"),
    }
}

fn show_window(app: &AppHandle, label: &str) {
    if let Some(window) = app.get_webview_window(label) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn open_settings(app: &AppHandle) {
    // The window is created together with the main window and kept hidden: a
    // webview created after start-up did not navigate, so only show/hide here.
    show_window(app, "settings");
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "地址与行为设置", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&show, &settings, &separator, &quit])?;

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .tooltip(APP_TITLE)
        .menu(&menu)
        // Left click opens the window, the menu stays on the right button.
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_window(app, "main"),
            "settings" => open_settings(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_window(tray.app_handle(), "main");
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

#[tauri::command]
fn app_info() -> AppInfo {
    AppInfo {
        name: APP_TITLE.into(),
        publisher: "Chinax-c".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

#[derive(serde::Serialize)]
struct AppInfo {
    name: String,
    publisher: String,
    version: String,
}

/// Mirrors the page title onto the native window, so the taskbar button and
/// the title bar carry the live price the site keeps in `document.title`.
#[tauri::command]
fn sync_title(window: tauri::WebviewWindow, title: String) {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return;
    }
    let clipped: String = trimmed.chars().take(120).collect();
    let _ = window.set_title(&clipped);
}

/// Sends the main window to `url` through the page itself: `navigate()` from
/// a worker thread did nothing, while an eval inside the page always does.
fn goto_main(app: &AppHandle, url: &str) {
    if let Some(window) = app.get_webview_window("main") {
        let encoded = serde_json::to_string(url).unwrap_or_else(|_| "\"\"".into());
        let _ = window.eval(&format!("location.replace({encoded});"));
    }
}

fn apply_home(app: &AppHandle, url: &str) {
    let next = settings::Settings {
        home_url: url.to_string(),
        ..current()
    };
    settings::save(app, &next).ok();
    store(next);
    goto_main(app, url);
}

#[tauri::command]
fn get_settings() -> settings::SettingsView {
    let saved = current();
    settings::SettingsView {
        home_url: saved.home_url,
        minimize_to_tray: saved.minimize_to_tray,
        close_to_tray: saved.close_to_tray,
        autostart: settings::autostart_enabled(),
        candidates: CANDIDATES.iter().map(|c| c.to_string()).collect(),
        version: env!("CARGO_PKG_VERSION").into(),
        name: APP_TITLE.into(),
    }
}

#[tauri::command]
fn save_settings(
    app: AppHandle,
    home_url: String,
    minimize_to_tray: bool,
    close_to_tray: bool,
    autostart: bool,
) -> Result<String, String> {
    let url = settings::normalize_url(&home_url)?;
    let previous = current().home_url;
    let next = settings::Settings {
        home_url: url.clone(),
        minimize_to_tray,
        close_to_tray,
    };
    settings::save(&app, &next)?;
    store(next);
    settings::set_autostart(autostart)?;
    // Follow the new address immediately instead of waiting for a restart.
    if url != previous {
        goto_main(&app, &url);
    }
    Ok(url)
}

#[tauri::command]
fn open_settings_window(app: AppHandle) {
    open_settings(&app);
}

/// Re-checks the saved address and moves to a live candidate when it is gone.
#[tauri::command]
fn recheck_address(app: AppHandle) -> Option<String> {
    let saved = current().home_url;
    let resolved = settings::resolve(&saved)?;
    if resolved == saved {
        return None;
    }
    apply_home(&app, &resolved);
    Some(resolved)
}

pub fn run() {
    let args: Vec<String> = std::env::args().collect();
    let popup_url = args
        .iter()
        .position(|a| a == OPEN_FLAG)
        .and_then(|i| args.get(i + 1).cloned());
    let is_popup = popup_url.is_some();

    tauri::Builder::default()
        .register_uri_scheme_protocol(SETTINGS_SCHEME, |_ctx, _request| {
            let body: &'static [u8] = SETTINGS_HTML.as_bytes();
            tauri::http::Response::builder()
                .header("Content-Type", "text/html; charset=utf-8")
                .header("Cache-Control", "no-store")
                .body(std::borrow::Cow::Borrowed(body))
                .expect("valid settings response")
        })
        .invoke_handler(tauri::generate_handler![
            app_info,
            sync_title,
            get_settings,
            save_settings,
            open_settings_window,
            recheck_address
        ])
        .setup(move |app| {
            let saved = settings::load(app.handle());
            store(saved.clone());

            let start_url = popup_url
                .clone()
                .or_else(|| Some(saved.home_url.clone()))
                .unwrap_or_else(|| DEFAULT_HOME.to_string());
            let url: tauri::Url = start_url.parse().unwrap_or_else(|_| {
                DEFAULT_HOME.parse().expect("default address is valid")
            });
            let title = if is_popup { APP_TITLE } else { APP_TITLE };
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                .title(title)
                .inner_size(1280.0, 860.0)
                .min_inner_size(760.0, 520.0)
                .center()
                .additional_browser_args(BROWSER_ARGS)
                .initialization_script(TITLE_SYNC_SCRIPT)
                // Popups are handed to a separate process of this same app, so
                // they get the app icon instead of the site favicon while the
                // original window stays open, just like a browser tab.
                .on_new_window(|url, _features| {
                    spawn_child(url.as_str());
                    NewWindowResponse::<tauri::Wry>::Deny
                })
                .build()?;

            // Only the main window owns a tray icon; every popup is its own
            // process and would otherwise add one more icon.
            if !is_popup {
                if let Err(e) = build_tray(app.handle()) {
                    eprintln!("tray icon unavailable: {e}");
                }
                // The settings window is created up front and kept hidden; a
                // webview created later in the run loop does not navigate.
                if let Ok(url) = SETTINGS_URL.parse() {
                    if let Err(e) = WebviewWindowBuilder::new(app, "settings", WebviewUrl::External(url))
                        .title(format!("设置 - {APP_TITLE}"))
                        .inner_size(560.0, 660.0)
                        .resizable(false)
                        .center()
                        .visible(false)
                        // Same user data folder: identical browser arguments.
                        .additional_browser_args(BROWSER_ARGS)
                        .build()
                    {
                        eprintln!("failed to create settings window: {e}");
                    }
                }
                // A dead address must not leave a blank window: probe the known
                // addresses in the background and switch over if one answers.
                let handle = app.handle().clone();
                let saved_url = saved.home_url.clone();
                std::thread::spawn(move || {
                    let Some(live) = settings::resolve(&saved_url) else {
                        return;
                    };
                    if live == saved_url {
                        return;
                    }
                    apply_home(&handle, &live);
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::ThemeChanged(_) => {
                // Follow the system theme: reload so the site re-reads
                // prefers-color-scheme after a light/dark switch.
                if let Some(webview) = window.app_handle().get_webview_window(window.label()) {
                    let _ = webview.eval("location.reload();");
                }
            }
            tauri::WindowEvent::CloseRequested { api, .. } => {
                // Popups have no tray icon to come back from, so they close
                // for real; the main window follows the user's choice and the
                // settings window is only hidden.
                match window.label() {
                    "main" => {
                        if current().close_to_tray {
                            api.prevent_close();
                            let _ = window.hide();
                        }
                    }
                    "settings" => {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                    _ => {}
                }
            }
            tauri::WindowEvent::Resized(_) => {
                if window.label() == "main"
                    && current().minimize_to_tray
                    && window.is_minimized().unwrap_or(false)
                {
                    let _ = window.hide();
                }
            }
            tauri::WindowEvent::Destroyed => {
                // Every window lives in its own process, so ending this one
                // leaves the other windows running — closing the main window
                // does not take the popups with it.
                window.app_handle().exit(0);
            }
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("failed to start CoinGlass");
}
