//! vizitor drop: a small window to drop files on. They go up to the vizitor tárhely
//! (Saját meghajtó, marked „Új”), to be sorted later in the web app.

mod auth;
mod upload;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuBuilder, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt as _};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use auth::Auth;
use upload::Uploader;

const DEFAULT_API: &str = "https://api.tarhely.vizitor.hu";
const DEFAULT_APP: &str = "https://tarhely.vizitor.hu";
/// Passed by the login item: start in the tray, without the window.
const AUTOSTART_ARG: &str = "--autostart";

#[derive(Serialize, Deserialize, Default)]
struct Settings {
    /// "Mindig felül".
    #[serde(default)]
    pinned: bool,
    /// Another server, for testing (the VIZITOR_API environment variable wins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api: Option<String>,
}

struct Menus {
    menu: Menu<tauri::Wry>,
    account: MenuItem<tauri::Wry>,
    pinned: CheckMenuItem<tauri::Wry>,
    autostart: CheckMenuItem<tauri::Wry>,
}

struct Shared {
    auth: Arc<Auth>,
    uploader: Arc<Uploader>,
    settings: Mutex<Settings>,
    settings_path: PathBuf,
    pending: AtomicBool,
    /// Why the last sign-in failed, shown under the button.
    login_error: Mutex<Option<String>>,
    app_url: Mutex<String>,
    /// Files handed over before signing in.
    waiting: Mutex<Vec<PathBuf>>,
    menus: Menus,
}

// ---- Commands for the window ------------------------------------------------------------

#[tauri::command]
fn ui_state(state: State<'_, Shared>) -> serde_json::Value {
    serde_json::json!({
        "auth": auth_state(&state),
        "snapshot": state.uploader.snapshot(),
        "platform": std::env::consts::OS,
        "pinned": state.settings.lock().unwrap().pinned,
    })
}

#[tauri::command]
fn upload(state: State<'_, Shared>, paths: Vec<String>) {
    if state.auth.signed_in() {
        state
            .uploader
            .add(paths.into_iter().map(PathBuf::from).collect());
    }
}

#[tauri::command]
fn pick(app: AppHandle) {
    pick_files(&app);
}

#[tauri::command]
fn login(app: AppHandle) {
    start_login(&app);
}

#[tauri::command]
fn logout(app: AppHandle) {
    sign_out(&app);
}

#[tauri::command]
fn open_web(app: AppHandle) {
    open_tarhely(&app);
}

#[tauri::command]
fn retry(state: State<'_, Shared>) {
    state.uploader.retry();
}

#[tauri::command]
fn clear(state: State<'_, Shared>) {
    state.uploader.clear();
}

#[tauri::command]
fn toggle_pin(app: AppHandle) {
    let pinned = !app.state::<Shared>().settings.lock().unwrap().pinned;
    set_pinned(&app, pinned);
}

#[tauri::command]
fn minimize(window: WebviewWindow) {
    // Without a taskbar button a minimised window has nowhere to go on
    // Windows: it hides instead and comes back from the tray icon.
    #[cfg(target_os = "macos")]
    let _ = window.minimize();
    #[cfg(not(target_os = "macos"))]
    let _ = window.hide();
}

#[tauri::command]
fn hide(window: WebviewWindow) {
    let _ = window.hide();
}

#[tauri::command]
fn menu(window: WebviewWindow, state: State<'_, Shared>) {
    let _ = window.popup_menu(&state.menus.menu);
}

// ---- Actions ---------------------------------------------------------------------------

fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn pick_files(app: &AppHandle) {
    let shared = app.state::<Shared>();
    if !shared.auth.signed_in() {
        return start_login(app);
    }
    let uploader = Arc::clone(&shared.uploader);
    app.dialog()
        .file()
        .set_title("Feltöltés a tárhelyre")
        .pick_files(move |picked| {
            let paths: Vec<PathBuf> = picked
                .unwrap_or_default()
                .into_iter()
                .filter_map(|path| path.into_path().ok())
                .collect();
            uploader.add(paths);
        });
}

/// Files given on the command line ("Open with", scripts, a second launch).
fn upload_args(app: &AppHandle, paths: Vec<PathBuf>) {
    let paths: Vec<PathBuf> = paths.into_iter().filter(|path| path.exists()).collect();
    if paths.is_empty() {
        return;
    }
    let shared = app.state::<Shared>();
    if shared.auth.signed_in() {
        shared.uploader.add(paths);
    } else {
        // They go up right after the sign-in.
        shared.waiting.lock().unwrap().extend(paths);
        start_login(app);
    }
}

fn open_tarhely(app: &AppHandle) {
    let url = app.state::<Shared>().app_url.lock().unwrap().clone();
    let _ = app.opener().open_url(url, None::<&str>);
}

fn auth_state(shared: &Shared) -> serde_json::Value {
    serde_json::json!({
        "signedIn": shared.auth.signed_in(),
        "pending": shared.pending.load(Ordering::SeqCst),
        "error": *shared.login_error.lock().unwrap(),
    })
}

fn emit_auth(app: &AppHandle) {
    let shared = app.state::<Shared>();
    let signed_in = shared.auth.signed_in();
    let _ = shared.menus.account.set_text(if signed_in {
        "Kijelentkezés"
    } else {
        "Bejelentkezés…"
    });
    let _ = app.emit("auth", auth_state(&shared));
}

fn start_login(app: &AppHandle) {
    let shared = app.state::<Shared>();
    if shared.pending.swap(true, Ordering::SeqCst) {
        return;
    }
    *shared.login_error.lock().unwrap() = None;
    emit_auth(app);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let shared = app.state::<Shared>();
        let opener = app.clone();
        let result = shared
            .auth
            .login(move |url| {
                let _ = opener.opener().open_url(url, None::<&str>);
            })
            .await;
        shared.pending.store(false, Ordering::SeqCst);
        if let Err(error) = &result {
            *shared.login_error.lock().unwrap() = Some(error.to_string());
        }
        emit_auth(&app);
        show_window(&app);
        if result.is_ok() {
            fetch_info(&app).await;
            // Files that stopped because the sign-in ran out go up now, and those that waited for it.
            shared.uploader.retry();
            let waiting = std::mem::take(&mut *shared.waiting.lock().unwrap());
            shared.uploader.add(waiting);
        }
    });
}

fn sign_out(app: &AppHandle) {
    let auth = Arc::clone(&app.state::<Shared>().auth);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        auth.logout().await;
        emit_auth(&app);
    });
}

/// Where the web app lives (for "Tárhely megnyitása"); also checks that the token works.
async fn fetch_info(app: &AppHandle) {
    let shared = app.state::<Shared>();
    let Ok(token) = shared.auth.token(false).await else {
        emit_auth(app);
        return;
    };
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Info {
        app_url: String,
    }
    let http = app.state::<reqwest::Client>();
    let response = http
        .get(format!("{}/api/v1/desktop/info", shared.auth.api))
        .bearer_auth(token)
        .send()
        .await;
    if let Ok(response) = response {
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            if shared.auth.token(true).await.is_err() {
                emit_auth(app);
            }
            return;
        }
        if let Ok(info) = response.json::<Info>().await {
            if info.app_url.starts_with("https://") {
                *shared.app_url.lock().unwrap() = info.app_url;
            }
        }
    }
}

fn save_settings(shared: &Shared) {
    if let Ok(json) = serde_json::to_vec_pretty(&*shared.settings.lock().unwrap()) {
        let _ = std::fs::write(&shared.settings_path, json);
    }
}

fn set_pinned(app: &AppHandle, pinned: bool) {
    let shared = app.state::<Shared>();
    shared.settings.lock().unwrap().pinned = pinned;
    save_settings(&shared);
    let _ = shared.menus.pinned.set_checked(pinned);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_always_on_top(pinned);
    }
    let _ = app.emit("pinned", pinned);
}

// ---- Menu (tray icon and right click) -----------------------------------------------------

fn build_menu(app: &AppHandle, pinned: bool) -> tauri::Result<Menus> {
    let show = MenuItem::with_id(app, "show", "Ablak megnyitása", true, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Tárhely megnyitása", true, None::<&str>)?;
    let pick = MenuItem::with_id(app, "pick", "Fájlok kiválasztása…", true, None::<&str>)?;
    let pinned = CheckMenuItem::with_id(app, "pinned", "Mindig felül", true, pinned, None::<&str>)?;
    let autostart_on = app.autolaunch().is_enabled().unwrap_or(false);
    let autostart = CheckMenuItem::with_id(
        app,
        "autostart",
        "Indítás bejelentkezéskor",
        true,
        autostart_on,
        None::<&str>,
    )?;
    let account = MenuItem::with_id(app, "account", "Bejelentkezés…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Kilépés", true, None::<&str>)?;
    let menu = MenuBuilder::new(app)
        .item(&show)
        .item(&open)
        .item(&pick)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&pinned)
        .item(&autostart)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&account)
        .item(&quit)
        .build()?;
    Ok(Menus {
        menu,
        account,
        pinned,
        autostart,
    })
}

fn on_menu(app: &AppHandle, id: &str) {
    match id {
        "show" => show_window(app),
        "open" => open_tarhely(app),
        "pick" => pick_files(app),
        "pinned" => {
            let pinned = !app.state::<Shared>().settings.lock().unwrap().pinned;
            set_pinned(app, pinned);
        }
        "autostart" => {
            let launcher = app.autolaunch();
            let on = launcher.is_enabled().unwrap_or(false);
            let _ = if on {
                launcher.disable()
            } else {
                launcher.enable()
            };
            let _ = app
                .state::<Shared>()
                .menus
                .autostart
                .set_checked(launcher.is_enabled().unwrap_or(!on));
        }
        "account" => {
            if app.state::<Shared>().auth.signed_in() {
                sign_out(app);
            } else {
                start_login(app);
            }
        }
        "quit" => app.exit(0),
        _ => {}
    }
}

// ---- Start ----------------------------------------------------------------------------------

fn file_args<I: IntoIterator<Item = String>>(args: I, cwd: Option<&PathBuf>) -> Vec<PathBuf> {
    args.into_iter()
        .skip(1)
        .filter(|arg| !arg.starts_with("--"))
        .map(|arg| match cwd {
            Some(cwd) => cwd.join(arg),
            None => PathBuf::from(arg),
        })
        .collect()
}

pub fn run() {
    let app = tauri::Builder::default()
        // A second launch shows the window and hands its files (if any) to the running one.
        .plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            show_window(app);
            upload_args(app, file_args(args, Some(&PathBuf::from(cwd))));
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![AUTOSTART_ARG]),
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            ui_state, upload, pick, login, logout, open_web, retry, clear, toggle_pin, minimize,
            hide, menu
        ])
        .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
        .on_window_event(|window, event| {
            // Closing the window keeps the app in the tray; "Kilépés" quits.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(|app| {
            let handle = app.handle().clone();
            let config_dir = app.path().app_config_dir()?;
            std::fs::create_dir_all(&config_dir)?;
            let settings_path = config_dir.join("settings.json");
            let settings: Settings = std::fs::read(&settings_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            let api = std::env::var("VIZITOR_API")
                .ok()
                .or_else(|| settings.api.clone())
                .unwrap_or_else(|| DEFAULT_API.to_string());
            let api = api.trim_end_matches('/').to_string();

            let http = reqwest::Client::builder()
                .user_agent(concat!("vizitor-drop/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(180))
                .build()?;
            app.manage(http.clone());

            let auth = Arc::new(Auth::new(api, http.clone(), app.path().app_data_dir()?));
            let emitter = handle.clone();
            let uploader = Uploader::new(Arc::clone(&auth), http, move |snapshot| {
                let busy = snapshot.busy;
                let _ = emitter.emit("progress", snapshot);
                if !busy {
                    emit_auth(&emitter);
                }
            });

            let pinned = settings.pinned;
            let menus = build_menu(&handle, pinned)?;
            let tray = TrayIconBuilder::with_id("tray");
            // macOS draws the glyph in the menu bar's own colour.
            #[cfg(target_os = "macos")]
            let tray = tray.icon_templated(Image::from_bytes(TRAY_ICON)?);
            #[cfg(not(target_os = "macos"))]
            let tray = tray.icon(Image::from_bytes(TRAY_ICON)?);
            tray.tooltip("vizitor drop")
                .menu(&menus.menu)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_window(tray.app_handle());
                    }
                })
                .build(app)?;

            app.manage(Shared {
                auth,
                uploader,
                settings: Mutex::new(settings),
                settings_path,
                pending: AtomicBool::new(false),
                login_error: Mutex::new(None),
                app_url: Mutex::new(DEFAULT_APP.to_string()),
                waiting: Mutex::new(Vec::new()),
                menus,
            });
            emit_auth(&handle);

            let window = app.get_webview_window("main").expect("main window");
            let _ = window.set_always_on_top(pinned);
            if !std::env::args().any(|arg| arg == AUTOSTART_ARG) {
                window.show()?;
                let _ = window.set_focus();
            }

            let info = handle.clone();
            tauri::async_runtime::spawn(async move { fetch_info(&info).await });
            upload_args(&handle, file_args(std::env::args(), None));
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("vizitor drop");

    app.run(|_app, _event| {
        // Clicking the Dock icon brings the window back.
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = _event {
            show_window(_app);
        }
    });
}

#[cfg(target_os = "macos")]
const TRAY_ICON: &[u8] = include_bytes!("../icons/tray-template.png");
#[cfg(not(target_os = "macos"))]
const TRAY_ICON: &[u8] = include_bytes!("../icons/tray.png");
