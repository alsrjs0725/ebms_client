//! 개발자 도구의 파일 열기 기록. 가상 드라이브에서 열린 파일을 최근 [`CAPACITY`]개까지 메모리에만 둔다.
//!
//! 개발자 도구 창이 떠 있는 동안([`OpenLog::set_enabled`])만 기록한다. 꺼져 있으면 마운트 쪽은
//! [`OpenLog::enabled`]만 보고 프로세스 정보도 읽지 않는다.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::access_log::{AccessStatus, in_server, key};

/// 메모리에 두는 최대 개수. 넘으면 오래된 것부터 버린다.
pub const CAPACITY: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OpenEntry {
    /// 1부터 늘어나는 번호. 창은 마지막으로 받은 번호 뒤만 가져간다.
    pub seq: u64,
    /// 연 시각 (유닉스 밀리초)
    pub at_ms: u64,
    /// 드라이브 안 경로 (`\서버\곡\파일`)
    pub path: String,
    pub size: u64,
    pub pid: u32,
    /// 연 프로세스의 실행 파일. 못 읽으면 None
    pub process: Option<String>,
    /// 이 열기 뒤 읽기 판정(색). 아직 읽지 않았으면 None
    pub status: Option<AccessStatus>,
    /// 빨강이면 이유, 초록·노랑이면 곡을 받은 곳
    pub note: Option<String>,
    /// 읽기 기록과 맞출 키(곡부터, 소문자)
    #[serde(skip)]
    key: String,
}

/// 읽기 판정을 붙일 열기 기록을 뒤에서부터 찾는 최대 개수
const MARK_SCAN: usize = 20_000;

#[derive(Default)]
struct Inner {
    enabled: AtomicBool,
    entries: Mutex<Entries>,
}

#[derive(Default)]
struct Entries {
    next_seq: u64,
    list: VecDeque<OpenEntry>,
}

/// 마운트한 드라이브와 개발자 도구 창이 같이 쓰는 기록.
#[derive(Clone, Default)]
pub struct OpenLog(Arc<Inner>);

impl OpenLog {
    pub fn enabled(&self) -> bool {
        self.0.enabled.load(Ordering::Relaxed)
    }

    pub fn set_enabled(&self, on: bool) {
        self.0.enabled.store(on, Ordering::Relaxed);
    }

    /// 기록한다. 꺼져 있으면 버린다. `process`는 켜져 있을 때만 부른다.
    pub fn record(
        &self,
        path: String,
        size: u64,
        pid: u32,
        process: impl FnOnce() -> Option<String>,
    ) {
        if !self.enabled() {
            return;
        }
        let process = process();
        let at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or_default();
        let mut e = self.lock();
        e.next_seq += 1;
        let seq = e.next_seq;
        if e.list.len() >= CAPACITY {
            e.list.pop_front();
        }
        let key = in_server(&path).map(key).unwrap_or_default();
        e.list.push_back(OpenEntry {
            seq,
            at_ms,
            path,
            size,
            pid,
            process,
            status: None,
            note: None,
            key,
        });
    }

    /// 읽기 판정을 그 파일의 가장 최근 열기에 붙인다. `path`는 곡부터의 경로.
    /// `Cached`(캐시에서 읽음)는 그 곡을 받은 시각(`downloaded_at`, 유닉스 밀리초)이 열기 뒤면
    /// 초록(열어 둔 채 받기를 기다림), 아니면 회색. 한 열기 안에서 초록·노랑은 회색으로 덮지 않는다.
    pub fn mark(
        &self,
        path: &str,
        status: AccessStatus,
        note: Option<String>,
        downloaded_at: Option<u64>,
    ) {
        if !self.enabled() {
            return;
        }
        let k = key(path);
        let mut e = self.lock();
        let Some(entry) = e.list.iter_mut().rev().take(MARK_SCAN).find(|x| x.key == k) else {
            return;
        };
        let status = match status {
            AccessStatus::Cached if downloaded_at.is_some_and(|t| t >= entry.at_ms) => {
                AccessStatus::Downloaded
            }
            AccessStatus::Cached => AccessStatus::Local,
            s => s,
        };
        let keep = matches!(status, AccessStatus::Local | AccessStatus::Downloaded)
            && matches!(
                entry.status,
                Some(AccessStatus::Downloaded | AccessStatus::Triggered)
            );
        if !keep {
            entry.status = Some(status);
            entry.note = note;
        }
    }

    /// `after`번 뒤의 기록. 0이면 남아 있는 전부.
    pub fn since(&self, after: u64) -> Vec<OpenEntry> {
        let e = self.lock();
        let skip = e.list.partition_point(|x| x.seq <= after);
        e.list.iter().skip(skip).cloned().collect()
    }

    /// 최근 것부터 `filter`에 맞는 기록의 `page`(0부터)쪽과 맞는 전체 수.
    pub fn page(
        &self,
        page: usize,
        per_page: usize,
        mut filter: impl FnMut(&OpenEntry) -> bool,
    ) -> (Vec<OpenEntry>, usize) {
        let e = self.lock();
        let start = page.saturating_mul(per_page);
        let mut total = 0;
        let mut out = Vec::new();
        for x in e.list.iter().rev() {
            if !filter(x) {
                continue;
            }
            if total >= start && out.len() < per_page {
                out.push(x.clone());
            }
            total += 1;
        }
        (out, total)
    }

    pub fn clear(&self) {
        self.lock().list.clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.0.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(log: &OpenLog, path: &str) {
        log.record(path.into(), 1, 7, || Some("x.exe".into()));
    }

    #[test]
    fn records_only_when_enabled() {
        let log = OpenLog::default();
        log.record("a".into(), 1, 7, || panic!("process read while disabled"));
        assert!(log.since(0).is_empty());
        log.set_enabled(true);
        add(&log, "b");
        log.set_enabled(false);
        add(&log, "c");
        let got = log.since(0);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, "b");
        assert_eq!(got[0].process.as_deref(), Some("x.exe"));
    }

    #[test]
    fn marks_latest_open_of_the_file() {
        let log = OpenLog::default();
        log.set_enabled(true);
        add(&log, "\\srv\\Song\\bgm.wav");
        // 열어 둔 채 곡을 받음(받은 시각이 열기 뒤) → 초록, 이어지는 캐시 읽기도 초록 유지
        log.mark(
            "song/BGM.wav",
            AccessStatus::Triggered,
            Some("홈서버".into()),
            None,
        );
        log.mark("song/bgm.wav", AccessStatus::Cached, None, Some(u64::MAX));
        assert_eq!(log.since(0)[0].status, Some(AccessStatus::Triggered));
        // 받은 뒤 다시 열면 회색
        add(&log, "\\srv\\Song\\bgm.wav");
        log.mark("song/bgm.wav", AccessStatus::Cached, None, Some(0));
        let all = log.since(0);
        assert_eq!(all[0].status, Some(AccessStatus::Triggered));
        assert_eq!(all[0].note.as_deref(), Some("홈서버"));
        assert_eq!(all[1].status, Some(AccessStatus::Local));
        // 실패는 덮어씀
        log.mark(
            "song/bgm.wav",
            AccessStatus::Refused,
            Some("no ticket".into()),
            None,
        );
        assert_eq!(log.since(0)[1].status, Some(AccessStatus::Refused));
    }

    #[test]
    fn keeps_latest_capacity() {
        let log = OpenLog::default();
        log.set_enabled(true);
        for i in 0..CAPACITY + 5 {
            add(&log, &i.to_string());
        }
        let all = log.since(0);
        assert_eq!(all.len(), CAPACITY);
        assert_eq!(all[0].path, "5");
        assert_eq!(all[0].seq, 6);
        let tail = log.since(CAPACITY as u64 + 3);
        assert_eq!(
            tail.iter().map(|e| e.seq).collect::<Vec<_>>(),
            [CAPACITY as u64 + 4, CAPACITY as u64 + 5]
        );
        let (page, total) = log.page(1, 2, |e| e.path.ends_with('7'));
        assert_eq!(total, CAPACITY / 10);
        assert_eq!(page[0].path, (CAPACITY - 23).to_string());
        log.clear();
        assert!(log.since(0).is_empty());
        add(&log, "next");
        assert_eq!(log.since(0)[0].seq, CAPACITY as u64 + 6);
    }
}
