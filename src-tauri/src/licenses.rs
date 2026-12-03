//! 라이선스 창. exe 안에 넣어 둔 EBMS 라이선스(`LICENSE`)와 서드파티 고지(`THIRD_PARTY_LICENSES.html`,
//! cargo-about이 만든 것)를 `licenses` 프로토콜로 보여 준다. 단일 exe로 배포하므로 고지를 파일로
//! 따로 두지 않는다. 이 창에는 명령 권한(capabilities)을 주지 않는다.

use std::borrow::Cow;

use tauri::http::{Request, Response, StatusCode, header};
use tauri::{AppHandle, Manager, Runtime, UriSchemeContext, WebviewUrl, WebviewWindowBuilder};

pub const SCHEME: &str = "licenses";
const WINDOW: &str = "licenses";
const THIRD_PARTY: &str = include_str!(concat!(env!("OUT_DIR"), "/third_party_licenses.html"));
const LICENSE: &str = include_str!("../../LICENSE");
/// 고지 페이지는 인라인 스타일만 쓴다. 스크립트·외부 자원은 막는다.
const CSP: &str = "default-src 'none'; style-src 'unsafe-inline'";

/// `licenses` 프로토콜. `/`는 서드파티 고지, `/LICENSE`는 EBMS 라이선스.
pub fn protocol<R: Runtime>(
    _ctx: UriSchemeContext<'_, R>,
    request: Request<Vec<u8>>,
) -> Response<Cow<'static, [u8]>> {
    let (body, mime) = match request.uri().path() {
        "/" | "" => (THIRD_PARTY, "text/html; charset=utf-8"),
        "/LICENSE" => (LICENSE, "text/plain; charset=utf-8"),
        _ => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Cow::Borrowed(&b""[..]))
                .unwrap();
        }
    };
    Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_SECURITY_POLICY, CSP)
        .body(Cow::Borrowed(body.as_bytes()))
        .unwrap()
}

fn url() -> tauri::Url {
    // Windows의 사용자 프로토콜 주소는 `http://<scheme>.localhost/`다.
    let url = if cfg!(windows) {
        format!("http://{SCHEME}.localhost/")
    } else {
        format!("{SCHEME}://localhost/")
    };
    url.parse().expect("valid url")
}

/// 라이선스 창을 연다. 이미 열려 있으면 앞으로 가져온다.
#[tauri::command]
pub fn open_licenses(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(WINDOW) {
        let _ = window.unminimize();
        let _ = window.set_focus();
        return Ok(());
    }
    WebviewWindowBuilder::new(&app, WINDOW, WebviewUrl::CustomProtocol(url()))
        .title("EBMS 라이선스")
        .inner_size(720.0, 720.0)
        .min_inner_size(420.0, 360.0)
        .build()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn notices_embedded() {
        assert!(super::LICENSE.contains("MIT"));
        assert!(super::THIRD_PARTY.contains("EBMS 서드파티 라이선스"));
    }
}
