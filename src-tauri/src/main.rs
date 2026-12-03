//! 앱과 설정 창.
//!
//! 켜지면 등록된 서버를 동기화하고 가상 드라이브를 띄운다. 설정 창을 닫으면(X) 창만 숨고
//! 트레이에 남아 가상 드라이브도 계속 연결된다. 트레이 메뉴의 "종료"로만 끝나며, 그때 드라이브를 내린다.
//! 자동 시작은 없다.
//! 켜질 때 서버 공지 중 확인하지 않은 것이 있으면 공지 창을 띄운다([`notices`]).
//! 이미 떠 있을 때 다시 실행하면 떠 있는 설정 창을 앞으로 가져온다.
//! 앱 데이터는 실행 파일 옆 `data` 폴더에 둔다([`AppDir::default_root`]).
//! 설정 창에서 F12를 누르면 숨은 개발자 도구 창이 열린다([`devtools`]).
//! 로그는 콘솔과 앱 데이터 폴더의 `logs/`에 함께 남긴다([`logging`]).
//! 라이선스 고지는 exe 안에 넣어 두고 설정 창에서 연다([`licenses`]).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod devtools;
mod licenses;
mod logging;
mod mount;
mod notices;
mod update;

use std::path::PathBuf;
use std::sync::Arc;

use ebms_core::config::AppDir;
use ebms_core::hub::Hub;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent};

const SETTINGS: &str = "settings";

pub struct AppState {
    pub hub: Arc<Hub>,
    /// 파일 로그 폴더. 파일 로그를 못 열었으면 None
    pub log_dir: Option<PathBuf>,
    pub mount: mount::Mount,
    pub notices: notices::Notices,
}

fn main() {
    let root = std::env::var_os("EBMS_DATA")
        .map(PathBuf::from)
        .or_else(AppDir::default_root);
    let log_dir = logging::init(root.as_deref());
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "starting");

    if let Err(e) = run(root, log_dir) {
        tracing::error!("{e}");
        std::process::exit(1);
    }
}

fn run(root: Option<PathBuf>, log_dir: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    // 단일 인스턴스 확인 전에 업데이트 전 프로세스가 끝나기를 기다린다.
    update::finish_previous();
    // 코어(다운로드, 가상 FS)와 Tauri가 같은 tokio 런타임을 쓴다.
    let rt = Box::leak(Box::new(tokio::runtime::Runtime::new()?));
    tauri::async_runtime::set(rt.handle().clone());

    let root = root.ok_or("no app data folder, set EBMS_DATA")?;
    let use_keyring = std::env::var_os("EBMS_NO_KEYRING").is_none();
    let hub = Arc::new(Hub::open(
        AppDir::new(root),
        use_keyring,
        rt.handle().clone(),
    )?);
    let app = tauri::Builder::default()
        // 이미 떠 있으면 새로 실행한 쪽은 끝나고, 떠 있는 앱이 설정 창을 연다.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            open_settings(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            mount: mount::Mount::default(),
            notices: notices::Notices::new(&hub),
            hub: hub.clone(),
            log_dir,
        })
        .manage(update::Update::default())
        .register_uri_scheme_protocol(licenses::SCHEME, licenses::protocol)
        .invoke_handler(tauri::generate_handler![
            commands::server_info,
            commands::add_server,
            commands::add_server_db,
            commands::set_download_source,
            commands::remove_server,
            commands::clear_cache,
            commands::login,
            commands::logout,
            commands::open_account,
            commands::sync_now,
            commands::pre_tables,
            commands::set_pre_tables,
            commands::user_tables,
            commands::add_user_table,
            commands::remove_user_table,
            commands::refresh_user_tables,
            commands::start_table_download,
            commands::stop_table_download,
            commands::personal_charts,
            commands::search_songs,
            commands::add_personal_charts,
            commands::remove_personal_chart,
            commands::pending_download,
            commands::cache_limit_gb,
            commands::set_cache_limit_gb,
            commands::pixeldrain_enabled,
            commands::set_pixeldrain_enabled,
            commands::players,
            commands::add_custom_player,
            commands::remove_custom_player,
            commands::drive_info,
            commands::set_mount_point,
            commands::log_info,
            commands::open_log_dir,
            devtools::open_devtools,
            devtools::devtools_page,
            devtools::devtools_clear,
            licenses::open_licenses,
            notices::pending_notices,
            notices::ack_notices,
            update::update_info,
            update::dismiss_update,
            update::apply_update,
        ])
        .setup(move |app| {
            let state = app.state::<AppState>();
            state.mount.start(&state.hub);
            // 자동 동기화는 켜질 때 한 번만 한다. 동기화 트래픽도 사전 다운로드 한도에서 빠지므로
            // 실행 중 주기적으로 다시 받지 않는다. 그 뒤로는 "지금 동기화"로만 받는다.
            let hub = hub.clone();
            tauri::async_runtime::spawn(async move { hub.sync().await });
            build_settings(app.handle())?;
            build_tray(app.handle())?;
            notices::check_on_start(app.handle(), state.hub.clone());
            update::check_on_start(app.handle());
            Ok(())
        })
        // 설정 창을 닫으면 숨기기만 한다(트레이에 남음). 종료는 트레이 메뉴에서 하고,
        // 가상 드라이브는 아래 `RunEvent::Exit`에서 내린다.
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } if window.label() == SETTINGS => {
                api.prevent_close();
                let _ = window.hide();
            }
            WindowEvent::Destroyed if window.label() == devtools::WINDOW => {
                devtools::on_closed(window.app_handle())
            }
            _ => {}
        })
        .build(tauri::generate_context!())?;

    app.run(|app, event| {
        if let RunEvent::Exit = event {
            app.state::<AppState>().mount.stop();
        }
    });
    Ok(())
}

/// 설정 창을 연다. 이미 열려 있으면 앞으로 가져온다.
pub fn open_settings(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(SETTINGS) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return;
    }
    if let Err(e) = build_settings(app) {
        tracing::warn!(%e, "could not open settings window");
    }
}

fn build_settings(app: &AppHandle) -> tauri::Result<()> {
    WebviewWindowBuilder::new(app, SETTINGS, WebviewUrl::App("index.html".into()))
        .title("EBMS")
        .inner_size(560.0, 720.0)
        .min_inner_size(420.0, 480.0)
        .build()
        .map(|_| ())
}

/// 트레이 아이콘. 왼쪽 클릭은 창 열기, 메뉴는 열기·지금 동기화·종료.
fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "열기", true, None::<&str>)?;
    let sync = MenuItem::with_id(app, "sync", "지금 동기화", true, None::<&str>)?;
    let quit = MenuItem::with_id(
        app,
        "quit",
        "종료 (가상 드라이브도 내림)",
        true,
        None::<&str>,
    )?;
    let menu = Menu::with_items(app, &[&open, &sync, &quit])?;
    let mut tray = TrayIconBuilder::with_id("ebms")
        .tooltip("EBMS")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => open_settings(app),
            "sync" => {
                let hub = app.state::<AppState>().hub.clone();
                tauri::async_runtime::spawn(async move { hub.sync().await });
            }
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
                open_settings(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app).map(|_| ())
}
