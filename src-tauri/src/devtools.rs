//! 숨은 개발자 도구 창. 설정 창에서 F12를 누를 때만 열린다 (화면에 여는 버튼은 없다).
//!
//! 가상 드라이브에서 열리는 파일을 실시간으로, 읽기 판정(색)과 함께 보여준다. 기록은 이 창이 떠 있는 동안만 쌓이고
//! 최근 [`ebms_core::openlog::CAPACITY`]개만 메모리에 둔다.

use ebms_core::access_log::AccessStatus;
use ebms_core::hub::DevtoolsPage;
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindowBuilder};

use crate::AppState;

pub const WINDOW: &str = "devtools";

/// 개발자 도구 창을 연다. 이미 열려 있으면 앞으로 가져온다.
/// Windows에서 동기 명령으로 창을 만들면 멈추므로 async로 둔다.
#[tauri::command]
pub async fn open_devtools(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.unminimize();
        let _ = window.set_focus();
        return Ok(());
    }
    let built = WebviewWindowBuilder::new(&app, WINDOW, WebviewUrl::App("devtools.html".into()))
        .title("EBMS 개발자 도구")
        .inner_size(900.0, 560.0)
        .min_inner_size(480.0, 300.0)
        .build();
    match built {
        Ok(_) => {
            app.state::<AppState>().hub.open_log().set_enabled(true);
            Ok(())
        }
        Err(e) => {
            tracing::warn!(%e, "could not open devtools window");
            Err(e.to_string())
        }
    }
}

/// 창이 닫히면 기록을 멈춘다.
pub fn on_closed(app: &AppHandle) {
    app.state::<AppState>().hub.open_log().set_enabled(false);
}

/// 열린 파일 한 쪽(최근 것부터, 읽기 판정 색과 함께).
/// `status`: 빈 값이면 전체, `unread`면 열기만 한 것, 그 밖에는 색(refused·downloaded·triggered·local).
#[tauri::command]
pub fn devtools_page(
    state: State<'_, AppState>,
    page: usize,
    per_page: usize,
    query: String,
    status: String,
) -> Result<DevtoolsPage, String> {
    let status = match status.as_str() {
        "" => None,
        "unread" => Some(None),
        "refused" => Some(Some(AccessStatus::Refused)),
        "downloaded" => Some(Some(AccessStatus::Downloaded)),
        "triggered" => Some(Some(AccessStatus::Triggered)),
        "local" => Some(Some(AccessStatus::Local)),
        s => return Err(format!("unknown status: {s}")),
    };
    Ok(state.hub.devtools_page(page, per_page, &query, status))
}

#[tauri::command]
pub fn devtools_clear(state: State<'_, AppState>) {
    state.hub.open_log().clear();
}
