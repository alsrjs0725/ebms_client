//! 요청 시 다운로드.
//!
//! - 사전 파일(배너·프리뷰 등)은 보통 동기화 때 사전 청크로 받아 두므로 여기 오지 않는다.
//!   사전 청크에 아직 없는 곡(서버가 만드는 중, 고르지 않은 난이도표의 곡)만 사전 API로 그 파일을 받는다.
//! - 플레이 파일(키음·BGA 등)을 처음 열면 플레이 API로 곡 zip 전체를 받는다(티켓 1개).
//!   구동기가 아닌 프로그램의 읽기는 받지 않고 거절한다.
//! - 티켓이 없어 `429`를 받으면 `Retry-After` 동안 이 서버의 어느 곡도 플레이 다운로드를 다시
//!   요청하지 않는다. 티켓은 계정 단위라 다른 곡을 요청해도 같은 `429`가 온다.
//!   대기 시각은 데이터 폴더에 적어 두어 재시작해도 이어진다.
//! - 같은 파일·곡을 동시에 요청하면 한 번만 받는다.
//! - 곡 zip을 받을 곳은 서버가 정한다. 어느 경로든 곡 1개에 티켓 1개다.
//!   ① 캐싱 프록시(VM)에 캐시돼 있으면 서버 API로(프록시 캐시에서 나감)
//!   ② 아니면 이 PC의 pixeldrain 할당량 여부를 알리고, 서버가 홈서버 전송 슬롯을 보고 server/pixeldrain을 정한다.
//!   pixeldrain이면 티켓을 먼저 쓰고 gingerrush 패키지를 받는다([`crate::pixeldrain`]).
//!   ③ server이거나 ②로 플레이 파일을 다 채우지 못하면 서버 API로(②에서 쓴 곡은 grant 안이라 재차감 없음).

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tracing::{info, warn};

use crate::access_log::{AccessLog, AccessStatus};
use crate::api::{Api, MAX_RETRY_AFTER, PixeldrainMode, PixeldrainPackage};
use crate::cache::Cache;
use crate::dbfile::{DbFolder, LocalTicketStatus, LocalTickets, TicketRules};
use crate::fs::Caller;
use crate::manifest::{FileEntry, FileKind};
use crate::paths::Paths;
use crate::pixeldrain::{self, Pixeldrain};
use crate::tree::SongInfo;
use crate::{Error, Result};

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
enum Key {
    File(u32, u64), // (song_id, entry offset)
    Song(u32),
}

pub struct Fetcher {
    api: Arc<Api>,
    cache: Arc<Cache>,
    paths: Paths,
    locks: Mutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
    /// 티켓이 없어 플레이 다운로드를 멈춘 경우 다시 시도할 시각(unix 초). 서버(계정) 단위.
    retry_at: Mutex<Option<u64>>,
    /// 마지막으로 로그에 남긴 비구동기 읽기 거절 (곡, 프로그램). 인덱서·썸네일러가 한 곡의 파일을
    /// 잇달아 읽을 때 읽기마다 남기지 않는다.
    last_refused: Mutex<Option<(u32, String)>>,
    /// 프록시 캐시에 없는 곡을 받을 pixeldrain. None이면 쓰지 않는다.
    pixeldrain: Option<Pixeldrain>,
    /// pixeldrain으로 받지 못한 곡과 그 시각(unix 초). [`PIXELDRAIN_RETRY`] 동안 다시 묻지 않는다
    /// (티켓이 없을 때 구동기가 같은 곡을 거듭 읽어도 매번 확인 요청을 보내지 않게).
    pixeldrain_skip: Mutex<HashMap<u32, u64>>,
    /// 사용자 설정: pixeldrain으로 받기(기본 켜짐)
    pixeldrain_enabled: AtomicBool,
    /// 최근 곡 다운로드와 그 출처(디버그용, 최신이 앞). 앱을 끄면 사라진다.
    recent: Mutex<VecDeque<DownloadRecord>>,
    /// 프로그램이 열려고 한 파일 기록(디버그용)
    access_log: AccessLog,
    /// DB 불러오기 모드면 곡의 pixeldrain 링크와 티켓 규칙. 서버에 묻지 않고 pixeldrain을 먼저 쓴다.
    db_play: std::sync::RwLock<Option<Arc<DbPlay>>>,
    /// DB 모드에서 pixeldrain으로 받을 때 쓰는 로컬 티켓
    local_tickets: Mutex<LocalTickets>,
}

/// DB 불러오기 모드의 플레이 다운로드 정보([`crate::dbfile`]).
#[derive(Clone, Debug, Default)]
pub struct DbPlay {
    /// 곡 id → pixeldrain 패키지(겹치는 차트가 많은 순)
    pub sources: HashMap<u32, Vec<PixeldrainPackage>>,
    pub tickets: TicketRules,
}

impl From<&DbFolder> for DbPlay {
    fn from(db: &DbFolder) -> Self {
        Self {
            sources: db.sources(),
            tickets: db.index.tickets,
        }
    }
}

/// 디버그 화면에 남기는 최근 곡 다운로드 수
const RECENT_DOWNLOADS: usize = 1000;

/// 곡 zip(플레이 파일)을 실제로 받은 곳
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DownloadSource {
    /// VM 캐싱 프록시에 있던 것(X-Cache-Status: HIT)
    VmCache,
    /// 홈서버에서 받음(프록시 MISS로 캐시를 채우며, 또는 프록시 없이)
    HomeServer,
    /// pixeldrain(gingerrush 패키지)
    Pixeldrain,
    /// 받지 못함
    Failed,
}

/// 곡 다운로드 하나의 기록(디버그용)
#[derive(Clone, Debug, Serialize)]
pub struct DownloadRecord {
    pub song_id: u32,
    /// 끝난 시각(unix 초)
    pub at: u64,
    pub source: DownloadSource,
    /// 서버가 정한 경로(server/pixeldrain/busy/cached). 판정을 못 받았으면 None
    pub route: Option<String>,
    /// pixeldrain을 시도했다가 실패해 서버로 넘어갔으면 true
    pub pixeldrain_fallback: bool,
    pub bytes: u64,
    pub millis: u64,
    pub program: String,
    pub trigger: String,
    pub error: Option<String>,
}

/// pixeldrain으로 받지 못한 곡을 다시 시도하기까지(초)
const PIXELDRAIN_RETRY: u64 = 10 * 60;
/// pixeldrain 시도 결과
enum PixeldrainOutcome {
    /// 플레이 파일을 모두 채움
    Done,
    /// 서버에서 받으라는 판정(프록시 캐시에 있음, 서버 슬롯이 비었음, 할당량 없음, 패키지 없음).
    Server,
    /// pixeldrain으로 받다가 실패(할당량 부족, 받기·풀기 실패, 내용 다름 등). 이 곡은 한동안 다시 묻지 않는다.
    Failed,
    /// 서버가 바빠 지금은 받을 수 없음(pixeldrain을 끈 사용자). 읽기를 실패로 돌린다.
    Busy,
    /// 티켓이 없음(서버가 429). 서버 경로도 같은 티켓을 쓰므로 그대로 돌려준다.
    NoTicket(u64),
}

impl Fetcher {
    pub fn new(api: Arc<Api>, cache: Arc<Cache>, paths: Paths) -> Self {
        // 지난 실행에서 받은 429 대기를 이어간다. 읽지 못하면 대기 없음으로 본다.
        let retry_at = std::fs::read_to_string(paths.no_ticket())
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&at| at > unix_now());
        Self {
            api,
            cache,
            locks: Mutex::new(HashMap::new()),
            retry_at: Mutex::new(retry_at),
            last_refused: Mutex::new(None),
            pixeldrain: Pixeldrain::new()
                .inspect_err(|e| warn!(%e, "pixeldrain client unavailable"))
                .ok(),
            pixeldrain_skip: Mutex::new(HashMap::new()),
            pixeldrain_enabled: AtomicBool::new(true),
            recent: Mutex::new(VecDeque::new()),
            access_log: AccessLog::default(),
            db_play: std::sync::RwLock::new(None),
            local_tickets: Mutex::new(LocalTickets::load(&paths.local_tickets())),
            paths,
        }
    }

    /// DB 불러오기 모드를 켜거나(링크·티켓 규칙) 끈다(None).
    pub fn set_db_play(&self, play: Option<DbPlay>) {
        *self.db_play.write().unwrap_or_else(|e| e.into_inner()) = play.map(Arc::new);
    }

    fn db_play(&self) -> Option<Arc<DbPlay>> {
        self.db_play
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// DB 모드의 로컬 티켓. DB 모드가 아니면 None.
    pub fn local_tickets(&self) -> Option<LocalTicketStatus> {
        let play = self.db_play()?;
        let tickets = self.local_tickets.lock().unwrap_or_else(|e| e.into_inner());
        Some(tickets.status(&play.tickets, unix_now() as i64))
    }

    /// 로컬 티켓 1개를 쓴다(같은 곡은 grant 안에서 다시 쓰지 않음).
    fn charge_local(&self, rules: &TicketRules, song_id: u32) -> Result<()> {
        let mut tickets = self.local_tickets.lock().unwrap_or_else(|e| e.into_inner());
        if tickets.charge(rules, song_id, unix_now() as i64)? {
            tickets.save(&self.paths.local_tickets());
        }
        Ok(())
    }

    /// 프로그램이 열려고 한 파일 기록(디버그용).
    pub fn access_log(&self) -> &AccessLog {
        &self.access_log
    }

    /// 최근 곡 다운로드 기록(최신이 앞).
    pub fn recent_downloads(&self) -> Vec<DownloadRecord> {
        let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.iter().cloned().collect()
    }

    fn record(&self, rec: DownloadRecord) {
        info!(
            song_id = rec.song_id,
            source = ?rec.source,
            route = rec.route.as_deref().unwrap_or("-"),
            fallback = rec.pixeldrain_fallback,
            bytes = rec.bytes,
            millis = rec.millis,
            program = rec.program,
            error = rec.error.as_deref().unwrap_or(""),
            "song download source"
        );
        let source = match rec.source {
            DownloadSource::VmCache => "VM 캐시",
            DownloadSource::HomeServer => "홈서버",
            DownloadSource::Pixeldrain => "pixeldrain",
            DownloadSource::Failed => "",
        };
        if !source.is_empty() {
            let source = if rec.pixeldrain_fallback {
                format!("{source} (pixeldrain 실패 후)")
            } else {
                source.to_string()
            };
            self.access_log.set_source(rec.song_id, &source);
        }
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.push_front(rec);
        recent.truncate(RECENT_DOWNLOADS);
    }

    /// pixeldrain 다운로드 사용자 설정을 바꾼다.
    pub fn set_pixeldrain_enabled(&self, enabled: bool) {
        self.pixeldrain_enabled.store(enabled, Ordering::SeqCst);
    }

    /// pixeldrain을 쓰지 않거나(None) 다른 할당량 API를 쓴다(테스트).
    pub fn with_pixeldrain(mut self, pixeldrain: Option<Pixeldrain>) -> Self {
        self.pixeldrain = pixeldrain;
        self
    }

    pub fn cache(&self) -> &Arc<Cache> {
        &self.cache
    }

    /// 파일이 캐시에 있도록 하고 경로를 돌려준다.
    /// 플레이 파일이 캐시에 없으면 `caller`가 구동기일 때만 곡 전체를 받는다.
    pub async fn ensure(
        &self,
        song: &SongInfo,
        entry: &FileEntry,
        caller: &dyn Caller,
    ) -> Result<PathBuf> {
        self.ensure_status(song, entry, caller)
            .await
            .map(|(p, _)| p)
    }

    /// [`Self::ensure`]와 같고, 어떻게 열렸는지(디버그 기록의 색)도 돌려준다.
    pub async fn ensure_status(
        &self,
        song: &SongInfo,
        entry: &FileEntry,
        caller: &dyn Caller,
    ) -> Result<(PathBuf, AccessStatus)> {
        if let Some(p) = self.cache.get(song.song_id, &entry.path, entry.size)? {
            return Ok((p, AccessStatus::Cached));
        }

        if entry.kind == FileKind::Play {
            if !caller.is_player() {
                let program = caller.name();
                let refused = Some((song.song_id, program.clone()));
                let mut last = self.last_refused.lock().unwrap_or_else(|e| e.into_inner());
                if *last != refused {
                    info!(
                        song_id = song.song_id,
                        program,
                        path = entry.path,
                        "play file read by a non-player, refused (not logged again for this song)"
                    );
                    *last = refused;
                }
                return Err(Error::NotPlayer { program });
            }
            let triggered = self
                .download_song(song, &caller.name(), &entry.path)
                .await?;
            self.access_log.mark_downloaded(song.song_id);
            let status = if triggered {
                AccessStatus::Triggered
            } else {
                AccessStatus::Downloaded
            };
            return self
                .cache
                .get(song.song_id, &entry.path, entry.size)?
                .map(|p| (p, status))
                .ok_or_else(|| {
                    Error::Integrity(format!(
                        "song {}: {} not in song zip",
                        song.song_id, entry.path
                    ))
                });
        }

        let lock = self.lock(Key::File(song.song_id, entry.offset));
        let _guard = lock.lock().await;
        if let Some(p) = self.cache.get(song.song_id, &entry.path, entry.size)? {
            return Ok((p, AccessStatus::Downloaded));
        }
        let data = self
            .api
            .pre_file(song.song_id, &entry.path, entry.size)
            .await?;
        verify_entry(entry, &data)?;
        let path = self
            .cache
            .put(song.song_id, &song.zip_sha256, &entry.path, &data)?;
        self.evict_in_background();
        Ok((path, AccessStatus::Downloaded))
    }

    /// 곡 zip 전체를 받아 모든 파일을 캐시에 넣는다.
    /// `program`(요청 프로그램)과 `trigger`(다운로드를 일으킨 곡 안 파일 경로)는 로그용.
    pub async fn ensure_song(&self, song: &SongInfo, program: &str, trigger: &str) -> Result<()> {
        self.download_song(song, program, trigger).await.map(|_| ())
    }

    /// [`Self::ensure_song`]. 이 호출이 곡을 받았으면 true, 이미 있었으면(다른 읽기가 받는 동안 기다림 포함) false.
    async fn download_song(&self, song: &SongInfo, program: &str, trigger: &str) -> Result<bool> {
        self.check_backoff()?;
        let lock = self.lock(Key::Song(song.song_id));
        let _guard = lock.lock().await;
        if self.has_all(song, |_| true) {
            return Ok(false);
        }
        let started = std::time::Instant::now();
        let mut route = None;
        let mut fallback = false;
        let rec =
            |source, route: &Option<String>, fallback, error: Option<String>| DownloadRecord {
                song_id: song.song_id,
                at: unix_now(),
                source,
                route: route.clone(),
                pixeldrain_fallback: fallback,
                bytes: song.zip_size,
                millis: started.elapsed().as_millis() as u64,
                program: program.to_string(),
                trigger: trigger.to_string(),
                error,
            };
        if self.pixeldrain_due(song.song_id) {
            let outcome = match self.db_play() {
                Some(play) => {
                    self.try_pixeldrain_db(&play, song, program, trigger, &mut route)
                        .await
                }
                None => {
                    self.try_pixeldrain(song, program, trigger, &mut route)
                        .await
                }
            };
            match outcome {
                PixeldrainOutcome::Done => {
                    self.record(rec(DownloadSource::Pixeldrain, &route, false, None));
                    return Ok(true);
                }
                PixeldrainOutcome::Server => {}
                PixeldrainOutcome::Busy => {
                    self.record(rec(
                        DownloadSource::Failed,
                        &route,
                        false,
                        Some("server busy (pixeldrain off)".into()),
                    ));
                    warn!(
                        song_id = song.song_id,
                        program,
                        trigger,
                        "server busy and pixeldrain is disabled, song not downloaded"
                    );
                    return Err(Error::Other(
                        "server busy (pixeldrain download is off), try again later".into(),
                    ));
                }
                PixeldrainOutcome::NoTicket(retry_after) => {
                    warn!(
                        song_id = song.song_id,
                        retry_after,
                        program,
                        trigger,
                        "no download ticket, pausing play downloads from this server"
                    );
                    self.pause(retry_after);
                    return Err(Error::NoTicket { retry_after });
                }
                PixeldrainOutcome::Failed => {
                    fallback = true;
                    let mut skip = self
                        .pixeldrain_skip
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    let now = unix_now();
                    skip.retain(|_, at| now.saturating_sub(*at) < PIXELDRAIN_RETRY);
                    skip.insert(song.song_id, now);
                }
            }
        }
        // 잠금이나 pixeldrain을 기다리는 동안 앞선 요청이 429를 받았을 수 있다.
        self.check_backoff()?;

        info!(
            song_id = song.song_id,
            size = song.zip_size,
            program,
            trigger,
            "downloading whole song (uses a ticket)"
        );
        let tmp = self.paths.tmp_file(&format!("song_{}", song.song_id));
        let mut cache_status = None;
        let result = async {
            let (sha, status) = self
                .api
                .play_song(song.song_id, tmp.path(), song.zip_size)
                .await?;
            cache_status = status;
            if sha != song.zip_sha256 {
                return Err(Error::Integrity(format!(
                    "song {}: expected {}, got {sha}",
                    song.song_id, song.zip_sha256
                )));
            }
            let cache = self.cache.clone();
            let song = song.clone();
            let tmp = tmp.path().to_path_buf();
            tokio::task::spawn_blocking(move || extract_song(&cache, &song, &tmp))
                .await
                .map_err(|e| Error::Other(e.to_string()))?
        }
        .await;
        // 풀어 넣었으면 곡 zip은 필요 없다. 실패해도 지운다.
        drop(tmp);
        let source = match (&result, cache_status.as_deref()) {
            (Err(_), _) => DownloadSource::Failed,
            (Ok(()), Some("HIT")) => DownloadSource::VmCache,
            (Ok(()), _) => DownloadSource::HomeServer,
        };
        let error = result.as_ref().err().map(|e| e.to_string());
        self.record(rec(source, &route, fallback, error));
        match &result {
            Ok(()) => {}
            Err(Error::NoTicket { retry_after }) => {
                // 알림 없이 로그에만 남긴다.
                warn!(
                    song_id = song.song_id,
                    retry_after,
                    program,
                    trigger,
                    "no download ticket, pausing play downloads from this server"
                );
                self.pause(*retry_after);
            }
            Err(e) => warn!(
                song_id = song.song_id,
                program,
                trigger,
                %e,
                "whole song download failed"
            ),
        }
        result?;
        self.evict_in_background();
        Ok(true)
    }

    fn pixeldrain_due(&self, song_id: u32) -> bool {
        let skip = self
            .pixeldrain_skip
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        skip.get(&song_id)
            .is_none_or(|&at| unix_now().saturating_sub(at) >= PIXELDRAIN_RETRY)
    }

    fn has_all(&self, song: &SongInfo, filter: impl Fn(&FileEntry) -> bool) -> bool {
        song.files
            .iter()
            .filter(|f| filter(f))
            .all(|f| self.cache.contains(song.song_id, &f.path, f.size))
    }

    /// 프록시 캐시에 없는 곡을 pixeldrain에서 받는다. 플레이 파일을 모두 채웠으면 `Done`.
    /// 캐시에 있거나, 패키지가 없거나, 할당량이 모자라거나, 받은 패키지로 다 채우지 못하면 `Failed`,
    /// 연속 다운로드 한도를 다 썼으면 `Limited`(둘 다 서버에서 받는다).
    async fn try_pixeldrain(
        &self,
        song: &SongInfo,
        program: &str,
        trigger: &str,
        route: &mut Option<String>,
    ) -> PixeldrainOutcome {
        // 할당량 여부는 서버에 알리고, 경로는 서버가 홈서버 전송 슬롯을 보고 정한다.
        // 사용자가 pixeldrain을 껐으면 서버 일반 슬롯만 쓸 수 있다(서버가 바쁘면 받지 못함).
        // pixeldrain을 쓸 수 없는 PC(클라이언트를 못 만듦)면 할당량 없음으로 알려 서버 전용 슬롯을 먼저 쓰게 한다.
        let enabled = self.pixeldrain_enabled.load(Ordering::SeqCst);
        let mode = match &self.pixeldrain {
            _ if !enabled => PixeldrainMode::Disabled,
            Some(pd) if pd.has_quota(song.zip_size).await => PixeldrainMode::Quota,
            _ => PixeldrainMode::NoQuota,
        };
        let quota = mode == PixeldrainMode::Quota;
        let source = match self
            .api
            .play_source(song.song_id, &song.zip_sha256, mode)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                warn!(song_id = song.song_id, %e, "play source check failed, using server");
                return PixeldrainOutcome::Server;
            }
        };
        if source.cached {
            *route = Some("cached".into());
            info!(song_id = song.song_id, "song zip cached on proxy");
            return PixeldrainOutcome::Server;
        }
        if source.busy {
            *route = Some("busy".into());
            return PixeldrainOutcome::Busy;
        }
        *route = Some(
            if source.pixeldrain.is_empty() {
                "server"
            } else {
                "pixeldrain"
            }
            .into(),
        );
        let Some(pd) = self.pixeldrain.as_ref().filter(|_| quota) else {
            return PixeldrainOutcome::Server;
        };
        if source.pixeldrain.is_empty() {
            info!(song_id = song.song_id, "server chose to send the song");
            return PixeldrainOutcome::Server;
        }
        self.pixeldrain_packages(pd, song, source.pixeldrain, None, program, trigger)
            .await
    }

    /// DB 불러오기 모드: 서버에 묻지 않고 DB의 링크로 pixeldrain에서 먼저 받는다. 티켓은 로컬 티켓을 쓴다.
    /// pixeldrain을 껐거나, 패키지가 없거나, 할당량이 모자라면 서버에서 받는다(로그인돼 있고 서버가 살아 있을 때).
    async fn try_pixeldrain_db(
        &self,
        play: &DbPlay,
        song: &SongInfo,
        program: &str,
        trigger: &str,
        route: &mut Option<String>,
    ) -> PixeldrainOutcome {
        let packages = play.sources.get(&song.song_id).cloned().unwrap_or_default();
        let pd = self
            .pixeldrain
            .as_ref()
            .filter(|_| self.pixeldrain_enabled.load(Ordering::SeqCst));
        let Some(pd) = pd.filter(|_| !packages.is_empty()) else {
            *route = Some("db: server".into());
            return PixeldrainOutcome::Server;
        };
        if !pd.has_quota(song.zip_size).await {
            *route = Some("db: server (no quota)".into());
            return PixeldrainOutcome::Server;
        }
        *route = Some("db: pixeldrain".into());
        self.pixeldrain_packages(pd, song, packages, Some(&play.tickets), program, trigger)
            .await
    }

    /// 패키지를 차례로 받아 플레이 파일을 채운다. 처음 받기 직전에 티켓 1개를 쓴다
    /// (`local`이면 로컬 티켓, 아니면 서버 `POST /api/play/song/{id}/pixeldrain`).
    async fn pixeldrain_packages(
        &self,
        pd: &Pixeldrain,
        song: &SongInfo,
        packages: Vec<PixeldrainPackage>,
        local: Option<&TicketRules>,
        program: &str,
        trigger: &str,
    ) -> PixeldrainOutcome {
        let mut claimed = false;
        for pkg in packages {
            if !pd.has_quota(pkg.size).await {
                info!(
                    song_id = song.song_id,
                    size = pkg.size,
                    "pixeldrain quota low, using server"
                );
                return PixeldrainOutcome::Failed;
            }
            // 서버에서 받을 때와 같은 티켓 1개. 같은 곡은 grant 안이라 서버로 넘어가도 다시 쓰지 않는다.
            if !claimed {
                let claim = match local {
                    Some(rules) => self.charge_local(rules, song.song_id),
                    None => self.api.claim_pixeldrain(song.song_id).await,
                };
                match claim {
                    Ok(()) => claimed = true,
                    Err(Error::NoTicket { retry_after }) => {
                        return PixeldrainOutcome::NoTicket(retry_after);
                    }
                    Err(e) => {
                        warn!(song_id = song.song_id, %e, "pixeldrain ticket claim failed, using server");
                        return PixeldrainOutcome::Failed;
                    }
                }
            }
            info!(
                song_id = song.song_id,
                package = pkg.name,
                size = pkg.size,
                program,
                trigger,
                "downloading song package from pixeldrain (uses a ticket)"
            );
            let tmp = self.paths.tmp_file(&format!("song_{}_7z", song.song_id));
            let result = async {
                pd.download(&pkg.url, pkg.size, tmp.path()).await?;
                let cache = self.cache.clone();
                let song = song.clone();
                let path = tmp.path().to_path_buf();
                tokio::task::spawn_blocking(move || {
                    pixeldrain::extract_package(&cache, &song, &path)
                })
                .await
                .map_err(|e| Error::Other(e.to_string()))?
            }
            .await;
            drop(tmp);
            match result {
                Ok(put) => info!(
                    song_id = song.song_id,
                    package = pkg.name,
                    put,
                    "pixeldrain package extracted"
                ),
                Err(e) => {
                    warn!(song_id = song.song_id, package = pkg.name, %e, "pixeldrain download failed");
                    continue;
                }
            }
            self.evict_in_background();
            if self.has_all(song, |f| f.kind == FileKind::Play) {
                return PixeldrainOutcome::Done;
            }
            info!(
                song_id = song.song_id,
                package = pkg.name,
                "package differs from song zip, trying next"
            );
        }
        PixeldrainOutcome::Failed
    }

    /// 티켓을 기다리는 중이면 서버에 묻지 않고 바로 `NoTicket`을 돌려준다.
    fn check_backoff(&self) -> Result<()> {
        let mut retry_at = self.retry_at.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut at) = *retry_at else {
            return Ok(());
        };
        let now = unix_now();
        if at <= now {
            *retry_at = None;
            let _ = std::fs::remove_file(self.paths.no_ticket());
            return Ok(());
        }
        // 시계가 뒤로 가거나 파일이 바뀌어도 상한보다 오래 기다리지 않는다.
        if at - now > MAX_RETRY_AFTER {
            at = now + MAX_RETRY_AFTER;
            *retry_at = Some(at);
        }
        Err(Error::NoTicket {
            retry_after: at - now,
        })
    }

    /// `retry_after`초 동안 이 서버의 플레이 다운로드를 멈추고 데이터 폴더에 적어 둔다.
    fn pause(&self, retry_after: u64) {
        let at = unix_now().saturating_add(retry_after.clamp(1, MAX_RETRY_AFTER));
        *self.retry_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(at);
        if let Err(e) = std::fs::write(self.paths.no_ticket(), at.to_string()) {
            warn!(%e, "failed to save no-ticket backoff");
        }
    }

    fn lock(&self, key: Key) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        // 아무도 쓰지 않는 잠금은 정리한다.
        if locks.len() > 1024 {
            locks.retain(|_, l| Arc::strong_count(l) > 1);
        }
        locks.entry(key).or_default().clone()
    }

    fn evict_in_background(&self) {
        let cache = self.cache.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(e) = cache.evict() {
                warn!(%e, "cache eviction failed");
            }
        });
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 사전 API로 받은 파일이 매니페스트와 같은지 확인한다.
fn verify_entry(entry: &FileEntry, data: &[u8]) -> Result<()> {
    if data.len() as u64 != entry.size {
        return Err(Error::Integrity(format!(
            "{}: size {} != {}",
            entry.path,
            data.len(),
            entry.size
        )));
    }
    if Some(crc32fast::hash(data)) != entry.crc32_value() {
        return Err(Error::Integrity(format!("{}: crc32 mismatch", entry.path)));
    }
    Ok(())
}

/// 곡 zip에서 매니페스트(`song.files`)에 있는 파일만 캐시에 푼다.
///
/// zip 항목의 크기 정보는 믿지 않고 매니페스트 크기만큼만 읽는다. 크기·CRC가 다르면 그 파일은
/// 넣지 않는다(압축 폭탄·바꿔치기 방지). 매니페스트에 없는 항목은 풀지 않는다.
fn extract_song(cache: &Cache, song: &SongInfo, zip_path: &std::path::Path) -> Result<()> {
    let file = std::fs::File::open(zip_path)?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file))?;
    let entries: HashMap<&str, &FileEntry> =
        song.files.iter().map(|e| (e.path.as_str(), &**e)).collect();
    for i in 0..zip.len() {
        let f = zip.by_index(i)?;
        if f.is_dir() {
            continue;
        }
        let name = f.name().to_string();
        let Some(&entry) = entries.get(name.as_str()) else {
            warn!(
                song_id = song.song_id,
                name, "file not in manifest in song zip, skipped"
            );
            continue;
        };
        if cache.path(song.song_id, &name).is_err() {
            warn!(
                song_id = song.song_id,
                name, "unsafe path in song zip, skipped"
            );
            continue;
        }
        if cache.contains(song.song_id, &name, entry.size) {
            continue;
        }
        // 매니페스트 크기보다 1바이트 더 읽어 보아 크면 거른다.
        let mut data = Vec::with_capacity(entry.size.min(f.size()) as usize);
        f.take(entry.size + 1).read_to_end(&mut data)?;
        // CRC가 없는 옛 매니페스트는 크기만 맞춰 본다.
        let crc_ok = entry
            .crc32_value()
            .is_none_or(|want| crc32fast::hash(&data) == want);
        if data.len() as u64 != entry.size || !crc_ok {
            warn!(
                song_id = song.song_id,
                name,
                size = data.len(),
                expected = entry.size,
                crc_ok,
                "song zip file differs from manifest, skipped"
            );
            continue;
        }
        cache.put(song.song_id, &song.zip_sha256, &name, &data)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::index::Index;
    use std::io::Write;

    fn entry(path: &str, data: &[u8]) -> Arc<FileEntry> {
        Arc::new(FileEntry {
            path: path.into(),
            size: data.len() as u64,
            offset: 0,
            comp_size: 0,
            crc32: format!("{:08x}", crc32fast::hash(data)),
            method: 8,
            kind: FileKind::Play,
        })
    }

    #[test]
    fn extract_song_only_manifest_files_with_matching_size() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let index = Arc::new(Index::open(&dir.path().join("index.db"))?);
        std::fs::create_dir_all(dir.path().join("tmp"))?;
        let cache = Cache::new(
            dir.path().join("cache"),
            dir.path().join("tmp"),
            index,
            1 << 30,
        );

        let zip_path = dir.path().join("song.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&zip_path)?);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let big = vec![0u8; 1 << 20];
        for (name, data) in [
            ("a.wav", &b"good"[..]),
            ("extra.exe", &b"not in manifest"[..]),
            ("bomb.wav", &big[..]),
            ("swapped.wav", &b"evil"[..]),
        ] {
            zip.start_file(name, opts)?;
            zip.write_all(data)?;
        }
        zip.finish()?;

        let song = SongInfo {
            song_id: 1,
            zip_size: 0,
            zip_sha256: "z".into(),
            files: vec![
                entry("a.wav", b"good"),
                // 매니페스트는 작다고 했는데 zip은 1MB
                entry("bomb.wav", b"tiny"),
                // 크기는 같고 내용이 다르다
                entry("swapped.wav", b"good"),
            ],
        };
        extract_song(&cache, &song, &zip_path)?;
        assert!(cache.contains(1, "a.wav", 4));
        assert!(!cache.contains(1, "extra.exe", 15));
        assert!(!cache.contains(1, "bomb.wav", 4));
        assert!(!cache.contains(1, "bomb.wav", 1 << 20));
        assert!(!cache.contains(1, "swapped.wav", 4));
        Ok(())
    }
}
