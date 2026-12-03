//! EBMS 클라이언트 코어. UI·OS와 무관한 로직을 모두 담는다.
//!
//! - [`api`]: 서버 HTTP API (세션키는 `Authorization: Bearer`)
//! - [`auth`]: 브라우저 로그인 (루프백 리다이렉트 + PKCE)
//! - [`config`]: 연결한 서버(하나)와 앱 데이터 폴더
//! - [`session`]: 서버별 세션키 저장 (OS 키체인, 안 되면 파일)
//! - [`sync`]: 차트 청크·매니페스트 동기화
//! - [`dbfile`]: DB 불러오기 (서버가 내보낸 DB 폴더로 동기화, 서버 없이 쓰는 로컬 티켓)
//! - [`index`]: 로컬 SQLite 인덱스
//! - [`tree`]: 가상 드라이브에 보여줄 곡/파일 트리
//! - [`fetch`]: 요청 시 다운로드 (사전 파일은 파일 하나, 플레이 파일은 곡 zip 전체)
//! - [`cache`]: 받은 에셋 캐시
//! - [`pixeldrain`]: 프록시 캐시에 없는 곡을 gingerrush 패키지(pixeldrain)에서 받기
//! - [`personal`]: 사용자가 곡에 연결한 개인 채보 (서버에 올리지 않음)
//! - [`fs`]: OS 가상 FS 백엔드가 호출하는 읽기 전용 파일시스템
//! - [`drive`]: 서버 이름 폴더 아래에 곡을 둔 가상 드라이브
//! - [`players`]: BMS 구동기 판별. 곡 전체 다운로드는 구동기만 일으킨다
//! - [`preview`]: Qwilight 미리듣기 동안 플레이 파일을 받지 않기
//! - [`openlog`]: 개발자 도구에 보여줄 파일 열기 기록 (메모리에만)
//! - [`hub`]: 연결한 서버 (추가·삭제, 로그인, 동기화). 상주 앱이 쓴다
//! - [`table`]: 사용자가 고른 난이도표 (이 PC가 직접 읽고 해시만 서버로)
//! - [`notice`]: 서버 공지. 상주 앱이 켜질 때 아직 확인하지 않은 공지를 띄운다
//! - [`update`]: 클라이언트 자동 업데이트 (GitHub Releases)

pub mod access_log;
pub mod api;
pub mod auth;
pub mod cache;
pub mod client;
pub mod config;
pub mod dbfile;
pub mod drive;
pub mod error;
pub mod fetch;
pub mod fs;
pub mod hub;
pub mod index;
pub mod manifest;
pub mod notice;
pub mod openlog;
pub mod paths;
pub mod personal;
pub mod pixeldrain;
pub mod players;
pub mod preview;
pub mod session;
pub mod sync;
pub mod table;
pub mod tree;
pub mod update;

pub use client::{Client, Options};
pub use error::{Error, Result};

/// 서버가 차트로 취급하는 확장자 (소문자).
pub const CHART_EXTS: &[&str] = &["bms", "bme", "bml", "pms", "bmson"];

/// 지원하는 서버 API 버전(`/api/version`의 `api`).
pub const API_VERSION: u32 = 3;

pub(crate) fn is_chart_path(path: &str) -> bool {
    extension(path).is_some_and(|e| CHART_EXTS.contains(&e.as_str()))
}

pub(crate) fn extension(path: &str) -> Option<String> {
    let name = path.rsplit('/').next()?;
    let (_, ext) = name.rsplit_once('.')?;
    Some(ext.to_ascii_lowercase())
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}
