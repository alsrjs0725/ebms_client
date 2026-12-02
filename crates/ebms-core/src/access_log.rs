//! 디버그용 파일 읽기 기록. 프로그램이 가상 드라이브에서 읽으려 한 파일마다 마지막 판정을 남겨,
//! 개발자 도구(F12)의 열린 파일 목록을 색으로 나눈다. 앱을 끄면 사라진다.
//!
//! 같은 파일의 잇단 읽기(조각 읽기)는 한 줄로 합치고 마지막 시각·횟수만 바꾼다.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::openlog::OpenLog;

/// 남기는 파일 수. 넘으면 가장 오래 안 읽은 줄부터 지운다(줄당 수백 바이트, 최대 수십 MB).
pub const MAX_ENTRIES: usize = 100_000;

/// 읽기 결과(설정 창의 색)
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccessStatus {
    /// 빨강: 열지 못함(구동기 아님, 티켓 없음, 서버 바쁨, 미리듣기 중, 오류)
    Refused,
    /// 초록: 받은 뒤 열림(다른 파일이 일으킨 곡 다운로드를 기다렸거나, 이 파일만 받음)
    Downloaded,
    /// 노랑: 이 파일이 곡 다운로드를 일으킴
    Triggered,
    /// 회색: 받지 않고 바로 열림(이미 캐시에 있음, 차트, 사전 청크, 개인 채보)
    Local,
    /// 캐시에 있던 에셋(기록할 때만 씀). 이번 실행에서 받은 곡이면 초록, 아니면 회색으로 남긴다.
    #[serde(skip)]
    Cached,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccessEntry {
    /// 가상 드라이브 안 경로(곡 폴더/파일)
    pub path: String,
    pub song_id: u32,
    pub program: String,
    pub status: AccessStatus,
    /// 처음·마지막 읽기(unix 밀리초)
    pub first_at: u64,
    pub last_at: u64,
    /// 읽기 횟수(조각 단위)
    pub reads: u32,
    /// 빨강일 때 이유
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct AccessPage {
    /// 최근 읽은 순(최신이 앞)
    pub entries: Vec<AccessEntry>,
    /// 조건에 맞는 전체 줄 수
    pub total: usize,
}

#[derive(Default)]
struct Inner {
    /// 경로 → (순번, 줄)
    entries: HashMap<String, (u64, AccessEntry)>,
    /// 순번 → 경로. 마지막으로 읽은 순서
    order: BTreeMap<u64, String>,
    next: u64,
    /// 이번 실행에서 곡 zip을 받은 곡: (받은 시각 유닉스 밀리초, 받은 곳 VM 캐시/홈서버/pixeldrain)
    downloaded: HashMap<u32, (u64, String)>,
}

#[derive(Default)]
pub struct AccessLog {
    inner: Mutex<Inner>,
    /// 개발자 도구의 열기 기록. 붙어 있으면 읽기 판정을 그 열기 줄에도 남긴다.
    open_log: Mutex<Option<OpenLog>>,
}

/// 경로를 기록 키로 바꾼다. 구분자는 `/`, 대소문자 무시(Windows 드라이브는 대소문자를 가리지 않음).
pub fn key(path: &str) -> String {
    path.trim_start_matches(['/', '\\'])
        .replace('\\', "/")
        .to_lowercase()
}

/// 드라이브 경로(`\\서버\\곡\\파일`)에서 서버 폴더를 뺀 곡부터의 경로.
pub fn in_server(drive_path: &str) -> Option<&str> {
    drive_path
        .trim_start_matches(['\\', '/'])
        .split_once(['\\', '/'])
        .map(|(_, rest)| rest)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl AccessLog {
    /// 곡 zip을 받았다. 이 곡의 파일을 처음 열면 캐시에서 열려도 초록(받은 뒤 열림)으로 남긴다.
    pub fn mark_downloaded(&self, song_id: u32) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .downloaded
            .entry(song_id)
            .or_insert_with(|| (now_ms(), String::new()));
    }

    /// 곡 zip을 받은 곳을 남긴다(초록·노랑 줄에 같이 보여준다).
    pub fn set_source(&self, song_id: u32, source: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .downloaded
            .insert(song_id, (now_ms(), source.to_string()));
    }

    /// 개발자 도구의 열기 기록을 붙인다.
    pub fn attach(&self, open_log: OpenLog) {
        *self.open_log.lock().unwrap_or_else(|e| e.into_inner()) = Some(open_log);
    }

    pub fn record(
        &self,
        path: &str,
        song_id: u32,
        program: &str,
        status: AccessStatus,
        error: Option<String>,
    ) {
        let open_log = self
            .open_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|l| l.enabled());
        if let Some(open_log) = open_log {
            let (downloaded_at, source) = {
                let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner
                    .downloaded
                    .get(&song_id)
                    .map(|(at, s)| (Some(*at), Some(s.clone()).filter(|s| !s.is_empty())))
                    .unwrap_or_default()
            };
            let note = match status {
                AccessStatus::Refused => error.clone(),
                _ => source,
            };
            open_log.mark(path, status, note, downloaded_at);
        }
        self.record_at(path, song_id, program, status, error, now_ms());
    }

    fn record_at(
        &self,
        path: &str,
        song_id: u32,
        program: &str,
        status: AccessStatus,
        error: Option<String>,
        at: u64,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let status = match status {
            AccessStatus::Cached if inner.downloaded.contains_key(&song_id) => {
                AccessStatus::Downloaded
            }
            AccessStatus::Cached => AccessStatus::Local,
            s => s,
        };
        let seq = inner.next;
        inner.next += 1;
        let k = key(path);
        let old = inner.entries.remove(&k);
        let entry = match old {
            Some((old_seq, mut e)) => {
                inner.order.remove(&old_seq);
                e.last_at = at;
                e.reads = e.reads.saturating_add(1);
                e.program = program.to_string();
                // 받은 뒤 이어지는 캐시 읽기는 처음 판정(초록·노랑)을 그대로 둔다.
                let keep = matches!(status, AccessStatus::Local | AccessStatus::Downloaded)
                    && matches!(e.status, AccessStatus::Downloaded | AccessStatus::Triggered);
                if !keep {
                    e.status = status;
                    e.error = error;
                }
                e
            }
            None => AccessEntry {
                path: path.to_string(),
                song_id,
                program: program.to_string(),
                status,
                first_at: at,
                last_at: at,
                reads: 1,
                error,
            },
        };
        inner.order.insert(seq, k.clone());
        inner.entries.insert(k, (seq, entry));
        while inner.entries.len() > MAX_ENTRIES {
            let Some((_, oldest)) = inner.order.pop_first() else {
                break;
            };
            inner.entries.remove(&oldest);
        }
    }

    /// 경로(가상 드라이브 안, 곡 폴더부터)의 마지막 판정과 이유.
    /// 초록·노랑이면 이유 대신 곡을 받은 곳.
    pub fn status(&self, path: &str) -> Option<(AccessStatus, Option<String>)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (_, e) = inner.entries.get(&key(path))?;
        let note = match e.status {
            AccessStatus::Downloaded | AccessStatus::Triggered => inner
                .downloaded
                .get(&e.song_id)
                .map(|(_, s)| s.clone())
                .filter(|s| !s.is_empty()),
            _ => e.error.clone(),
        };
        Some((e.status, note))
    }

    /// 최근 읽은 순으로 `page`(0부터)쪽. `status`를 주면 그 색만, `query`를 주면 경로·프로그램에 든 줄만.
    pub fn page(
        &self,
        page: usize,
        per_page: usize,
        status: Option<AccessStatus>,
        query: &str,
    ) -> AccessPage {
        let per_page = per_page.clamp(1, 1000);
        let query = query.to_lowercase();
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matches = inner.order.values().rev().filter_map(|path| {
            let (_, e) = inner.entries.get(path)?;
            let ok = status.is_none_or(|s| s == e.status)
                && (query.is_empty()
                    || e.path.to_lowercase().contains(&query)
                    || e.program.to_lowercase().contains(&query));
            ok.then_some(e)
        });
        let mut total = 0;
        let mut entries = Vec::new();
        let start = page.saturating_mul(per_page);
        for e in matches {
            if total >= start && entries.len() < per_page {
                entries.push(e.clone());
            }
            total += 1;
        }
        AccessPage { entries, total }
    }

    /// 줄만 비운다(받은 곡 목록은 둔다).
    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.entries.clear();
        inner.order.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AccessStatus::*;

    #[test]
    fn merges_reads_and_keeps_download_color() {
        let log = AccessLog::default();
        log.record_at("a/bgm.wav", 1, "p", Triggered, None, 1);
        log.record_at("a/x.wav", 1, "p", Downloaded, None, 2);
        log.record_at("a/bgm.wav", 1, "p", Local, None, 3);
        log.record_at("a/c.bms", 1, "p", Local, None, 4);
        let p = log.page(0, 10, None, "");
        assert_eq!(p.total, 3);
        let paths: Vec<_> = p.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a/c.bms", "a/bgm.wav", "a/x.wav"]);
        assert_eq!(p.entries[1].status, Triggered);
        assert_eq!(p.entries[1].reads, 2);
        // 실패는 덮어쓴다
        log.record_at("a/x.wav", 1, "p", Refused, Some("no ticket".into()), 5);
        // 이번 실행에서 받은 곡의 캐시 파일은 처음 열면 초록
        log.mark_downloaded(2);
        log.record_at("b/k.wav", 2, "p", Cached, None, 6);
        log.record_at("c/k.wav", 3, "p", Cached, None, 7);
        let p = log.page(0, 2, None, "");
        assert_eq!(p.entries[0].status, Local);
        assert_eq!(p.entries[1].status, Downloaded);
        let p = log.page(0, 10, Some(Refused), "");
        assert_eq!(p.total, 1);
        assert_eq!(p.entries[0].error.as_deref(), Some("no ticket"));
        assert_eq!(log.page(0, 10, None, "C.BMS").total, 1);
        assert_eq!(log.status("A\\BGM.WAV").map(|s| s.0), Some(Triggered));
    }

    #[test]
    fn drive_path_matches_tree_path() {
        let log = AccessLog::default();
        log.record_at("곡/Sub/BGM.wav", 1, "p", Triggered, None, 1);
        let inner = in_server("\\서버\\곡\\sub\\bgm.WAV").unwrap();
        assert_eq!(log.status(inner).map(|s| s.0), Some(Triggered));
        assert_eq!(in_server("\\서버"), None);
    }

    #[test]
    fn pages_and_caps() {
        let log = AccessLog::default();
        for i in 0..(MAX_ENTRIES + 5) {
            log.record_at(&format!("s/{i}"), 1, "p", Local, None, i as u64);
        }
        let p = log.page(1, 100, None, "");
        assert_eq!(p.total, MAX_ENTRIES);
        assert_eq!(p.entries.len(), 100);
        assert_eq!(p.entries[0].path, format!("s/{}", MAX_ENTRIES + 5 - 101));
        // 가장 오래된 5개는 지워짐
        assert_eq!(
            log.page(0, 10, None, "s/4")
                .entries
                .iter()
                .filter(|e| e.path == "s/4")
                .count(),
            0
        );
    }
}
