//! vizitor feltöltő: a small badge at the bottom of the screen. Drop files on it and they go up
//! to the vizitor tárhely (Saját meghajtó, marked „Új”), to be sorted later in the web app.

mod auth;
mod upload;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuBuilder, MenuItem, PredefinedMenuItem, SubmenuBuilder};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, State, WebviewWindow};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt as _};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use auth::Auth;
use upload::Uploader;

const DEFAULT_API: &str = "https://api.tarhely.vizitor.hu";
const DEFAULT_APP: &str = "https://tarhely.vizitor.hu";
/// The badge window (logical px). Only the capsule inside it takes the pointer; see `track_pointer`.
const WINDOW: (f64, f64) = (360.0, 110.0);
/// Distance from the edge of the usable screen area (above the Dock / taskbar).
const INSET: f64 = 4.0;

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum Place {
    Left,
    Center,
    #[default]
    Right,
}

impl Place {
    fn name(self) -> &'static str {
        match self {
            Place::Left => "left",
            Place::Center => "center",
            Place::Right => "right",
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Settings {
    #[serde(default)]
    place: Place,
    /// Another server, for testing (the VIZITOR_API environment variable wins).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api: Option<String>,
}

struct Menus {
    menu: Menu<tauri::Wry>,
    account: MenuItem<tauri::Wry>,
    places: Vec<(Place, CheckMenuItem<tauri::Wry>)>,
    autostart: CheckMenuItem<tauri::Wry>,
}

struct Shared {
    auth: Arc<Auth>,
    uploader: Arc<Uploader>,
    settings: Mutex<Settings>,
    settings_path: PathBuf,
    /// The capsule's rectangle in the window (logical px): x, y, width, height.
    hit: Mutex<(f64, f64, f64, f64)>,
    pending: AtomicBool,
    app_url: Mutex<String>,
    /// Files handed over before signing in.
    waiting: Mutex<Vec<PathBuf>>,
    menus: Menus,
}

// ---- Commands for the badge ------------------------------------------------------------

#[tauri::command]
fn ui_state(state: State<'_, Shared>) -> serde_json::Value {
    serde_json::json!({
        "signedIn": state.auth.signed_in(),
        "pending": state.pending.load(Ordering::SeqCst),
        "position": state.settings.lock().unwrap().place.name(),
        "snapshot": state.uploader.snapshot(),
    })
}

#[tauri::command]
fn set_hit(state: State<'_, Shared>, x: f64, y: f64, w: f64, h: f64) {
    *state.hit.lock().unwrap() = (x, y, w, h);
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
fn open_web(app: AppHandle) {
    open_tarhely(&app);
}

#[tauri::command]
fn retry(state: State<'_, Shared>) {
    state.uploader.retry();
}

#[tauri::command]
fn dismiss(state: State<'_, Shared>) {
    state.uploader.dismiss();
}

#[tauri::command]
fn menu(window: WebviewWindow, state: State<'_, Shared>) {
    let _ = window.popup_menu(&state.menus.menu);
}

// ---- Actions ---------------------------------------------------------------------------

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

fn emit_auth(app: &AppHandle) {
    let shared = app.state::<Shared>();
    let signed_in = shared.auth.signed_in();
    let pending = shared.pending.load(Ordering::SeqCst);
    let _ = shared.menus.account.set_text(if signed_in {
        "Kijelentkezés"
    } else {
        "Bejelentkezés…"
    });
    let _ = app.emit(
        "auth",
        serde_json::json!({ "signedIn": signed_in, "pending": pending }),
    );
}

fn start_login(app: &AppHandle) {
    let shared = app.state::<Shared>();
    if shared.pending.swap(true, Ordering::SeqCst) {
        return;
    }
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
        emit_auth(&app);
        if result.is_ok() {
            fetch_info(&app).await;
            // Files that stopped because the sign-in ran out go up now, and those that waited for it.
            shared.uploader.retry();
            let waiting = std::mem::take(&mut *shared.waiting.lock().unwrap());
            shared.uploader.add(waiting);
        }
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

fn set_place(app: &AppHandle, place: Place) {
    let shared = app.state::<Shared>();
    {
        let mut settings = shared.settings.lock().unwrap();
        settings.place = place;
        if let Ok(json) = serde_json::to_vec_pretty(&*settings) {
            let _ = std::fs::write(&shared.settings_path, json);
        }
    }
    for (each, item) in &shared.menus.places {
        let _ = item.set_checked(*each == place);
    }
    if let Some(window) = app.get_webview_window("badge") {
        position(&window, place);
    }
    let _ = app.emit("position", place.name());
}

/// Bottom of the usable area of the primary screen: left, centre or right.
fn position(window: &WebviewWindow, place: Place) {
    let Ok(Some(monitor)) = window.primary_monitor() else {
        return;
    };
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    let width = (WINDOW.0 * scale).round() as i32;
    let height = (WINDOW.1 * scale).round() as i32;
    let inset = (INSET * scale).round() as i32;
    let x = match place {
        Place::Left => area.position.x + inset,
        Place::Center => area.position.x + (area.size.width as i32 - width) / 2,
        Place::Right => area.position.x + area.size.width as i32 - width - inset,
    };
    let y = area.position.y + area.size.height as i32 - height - inset;
    let target = PhysicalPosition::new(x, y);
    if window.outer_position().ok() != Some(target) {
        let _ = window.set_size(PhysicalSize::new(width as u32, height as u32));
        let _ = window.set_position(target);
    }
}

/// The window is wider than the capsule, so the transparent rest of it must not swallow clicks
/// or drops meant for the desktop below. The pointer is watched instead: over the capsule the
/// window takes events, elsewhere they pass through. This also works during a file drag.
fn track_pointer(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let Some(window) = app.get_webview_window("badge") else {
            return;
        };
        let mut ignoring = true;
        let _ = window.set_ignore_cursor_events(true);
        let mut tick = 0u32;
        loop {
            tokio::time::sleep(Duration::from_millis(30)).await;
            tick = tick.wrapping_add(1);
            // Displays come and go, the Dock moves: keep the badge in its place.
            if tick % 70 == 0 {
                let place = app.state::<Shared>().settings.lock().unwrap().place;
                position(&window, place);
            }
            let (Ok(cursor), Ok(origin), Ok(scale)) = (
                app.cursor_position(),
                window.outer_position(),
                window.scale_factor(),
            ) else {
                continue;
            };
            let (x, y, w, h) = *app.state::<Shared>().hit.lock().unwrap();
            let px = (cursor.x - origin.x as f64) / scale;
            let py = (cursor.y - origin.y as f64) / scale;
            let slack = 3.0;
            let inside =
                px >= x - slack && px <= x + w + slack && py >= y - slack && py <= y + h + slack;
            if inside == ignoring {
                ignoring = !inside;
                let _ = window.set_ignore_cursor_events(ignoring);
            }
        }
    });
}

// ---- Menu (tray icon and right click on the badge) -----------------------------------------

fn build_menu(app: &AppHandle, place: Place) -> tauri::Result<Menus> {
    let open = MenuItem::with_id(app, "open", "Tárhely megnyitása", true, None::<&str>)?;
    let pick = MenuItem::with_id(app, "pick", "Fájlok kiválasztása…", true, None::<&str>)?;
    let places = vec![
        (
            Place::Left,
            CheckMenuItem::with_id(
                app,
                "place-left",
                "Balra lent",
                true,
                place == Place::Left,
                None::<&str>,
            )?,
        ),
        (
            Place::Center,
            CheckMenuItem::with_id(
                app,
                "place-center",
                "Középen lent",
                true,
                place == Place::Center,
                None::<&str>,
            )?,
        ),
        (
            Place::Right,
            CheckMenuItem::with_id(
                app,
                "place-right",
                "Jobbra lent",
                true,
                place == Place::Right,
                None::<&str>,
            )?,
        ),
    ];
    let mut where_ = SubmenuBuilder::new(app, "Helye");
    for (_, item) in &places {
        where_ = where_.item(item);
    }
    let where_ = where_.build()?;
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
        .item(&open)
        .item(&pick)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&where_)
        .item(&autostart)
        .item(&PredefinedMenuItem::separator(app)?)
        .item(&account)
        .item(&quit)
        .build()?;
    Ok(Menus {
        menu,
        account,
        places,
        autostart,
    })
}

fn on_menu(app: &AppHandle, id: &str) {
    match id {
        "open" => open_tarhely(app),
        "pick" => pick_files(app),
        "place-left" => set_place(app, Place::Left),
        "place-center" => set_place(app, Place::Center),
        "place-right" => set_place(app, Place::Right),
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
            let shared = app.state::<Shared>();
            if shared.auth.signed_in() {
                let auth = Arc::clone(&shared.auth);
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    auth.logout().await;
                    emit_auth(&app);
                });
            } else {
                start_login(app);
            }
        }
        "quit" => app.exit(0),
        _ => {}
    }
}

// ---- Start ----------------------------------------------------------------------------------

pub fn run() {
    tauri::Builder::default()
        // A second launch hands its files (if any) to the running one.
        .plugin(tauri_plugin_single_instance::init(|app, args, cwd| {
            let cwd = PathBuf::from(cwd);
            upload_args(
                app,
                args.into_iter().skip(1).map(|arg| cwd.join(arg)).collect(),
            );
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            ui_state, set_hit, upload, pick, login, open_web, retry, dismiss, menu
        ])
        .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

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
                .user_agent(concat!("vizitor-feltolto/", env!("CARGO_PKG_VERSION")))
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

            let place = settings.place;
            let menus = build_menu(&handle, place)?;
            let tray = TrayIconBuilder::with_id("tray");
            // macOS draws the glyph in the menu bar's own colour.
            #[cfg(target_os = "macos")]
            let tray = tray.icon_templated(Image::from_bytes(TRAY_ICON)?);
            #[cfg(not(target_os = "macos"))]
            let tray = tray.icon(Image::from_bytes(TRAY_ICON)?);
            tray.tooltip("vizitor feltöltő")
                .menu(&menus.menu)
                .show_menu_on_left_click(true)
                .build(app)?;

            app.manage(Shared {
                auth,
                uploader,
                settings: Mutex::new(settings),
                settings_path,
                hit: Mutex::new((WINDOW.0 - 22.0 - 56.0, WINDOW.1 - 22.0 - 56.0, 56.0, 56.0)),
                pending: AtomicBool::new(false),
                app_url: Mutex::new(DEFAULT_APP.to_string()),
                waiting: Mutex::new(Vec::new()),
                menus,
            });
            emit_auth(&handle);

            let window = app.get_webview_window("badge").expect("badge window");
            position(&window, place);
            window.show()?;
            track_pointer(handle.clone());

            let info = handle.clone();
            tauri::async_runtime::spawn(async move { fetch_info(&info).await });
            upload_args(
                &handle,
                std::env::args().skip(1).map(PathBuf::from).collect(),
            );
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("vizitor feltöltő");
}

#[cfg(target_os = "macos")]
const TRAY_ICON: &[u8] = include_bytes!("../icons/tray-template.png");
#[cfg(not(target_os = "macos"))]
const TRAY_ICON: &[u8] = include_bytes!("../icons/tray.png");
