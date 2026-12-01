use std::collections::BTreeMap;
use std::path::Path;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::{Method, StatusCode, Url, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tracing::warn;

use crate::manifest::SongManifest;
use crate::{Error, Result};

/// 서버가 Retry-After를 주지 않았을 때 기다릴 시간(초).
const DEFAULT_RETRY_AFTER: u64 = 60;

/// Retry-After 상한(초). 서버 버그나 악의적인 값으로 오래 멈추거나 시각 계산이 넘치지 않게 자른다.
pub const MAX_RETRY_AFTER: u64 = 60 * 60;

/// 응답 바이트가 이만큼 오지 않으면 연결이 멈춘 것으로 본다.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// 플레이 다운로드가 중간에 끊겼을 때 이어받기를 시도할 횟수.
const MAX_RESUME: u32 = 3;

/// 사전 파일 하나를 받는 전체 시간 상한. 감속 중에도 프리뷰 몇 MB는 받을 수 있게 넉넉히.
const PRE_FILE_TIMEOUT: Duration = Duration::from_secs(300);
/// `POST /api/pre/song_chunks` 한 번에 보내는 곡 수(서버 한도 20000).
const SONG_CHUNKS_MAX: usize = 10_000;

/// 메모리로 받는 JSON 응답의 크기 상한. 악의적이거나 고장 난 서버가 메모리를 다 쓰게 하지 않는다.
const MAX_JSON: u64 = 64 << 20;
/// 매니페스트 청크(JSON) 하나의 크기 상한. 곡 수천 개의 파일 목록이 들어 있어 넉넉히 둔다.
const MAX_MANIFEST: u64 = 512 << 20;

#[derive(Debug, Deserialize)]
pub struct Version {
    pub api: u32,
    pub server: Option<String>,
    /// 로그인에 쓸 수 있는 OAuth. 비어 있으면 로그인을 받지 않는 서버.
    #[serde(default)]
    pub auth: Vec<String>,
}

/// `GET /api/notices`의 공지 하나.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub id: u64,
    pub title: String,
    /// 일반 텍스트
    #[serde(default)]
    pub body: String,
    /// `info` | `warning`
    #[serde(default)]
    pub level: String,
    /// unix 초. 공지를 고치면 바뀐다.
    pub updated_at: i64,
}

/// `POST /api/auth/client/token` 응답.
#[derive(Deserialize)]
pub struct Token {
    pub session_key: String,
    /// unix 초
    pub expires_at: i64,
    pub user: User,
}

/// 로그에 세션키가 새지 않게 가린다.
impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Token")
            .field("session_key", &REDACTED)
            .field("expires_at", &self.expires_at)
            .field("user", &self.user)
            .finish()
    }
}

/// `Debug`에서 세션키 대신 보여준다.
pub(crate) const REDACTED: &str = "<redacted>";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct User {
    /// 서버 안의 계정 UUID. 서버마다 다르다.
    pub id: String,
    pub display_name: String,
    pub role: String,
}

/// `GET /api/me` 응답.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Me {
    #[serde(flatten)]
    pub user: User,
    /// 이 계정에 연결된 OAuth(Google, Discord)
    #[serde(default)]
    pub oauths: Vec<LinkedOAuth>,
    pub tickets: Tickets,
    pub pre: PreUsage,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LinkedOAuth {
    pub oauth: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tickets {
    pub available: u32,
    pub max: u32,
    pub refill_seconds: u64,
    /// 다음 티켓이 차는 시각(unix 초, 이 PC 시계 기준). 가득 찼으면 None.
    pub next_refill_at: Option<i64>,
    /// 다음 티켓이 찰 때까지 남은 초(서버가 계산). 가득 찼으면 None.
    pub next_refill_in: Option<i64>,
}

impl Tickets {
    /// 서버 시각인 `next_refill_at`을 남은 초로 이 PC 시계에 맞춘다.
    /// PC와 서버 시계가 어긋나면(시간대 설정 오류 등) 서버 시각을 그대로 빼면 남은 시간이 엉뚱하게 나온다.
    fn localize(&mut self, now: i64) {
        if let (Some(_), Some(secs)) = (self.next_refill_at, self.next_refill_in) {
            self.next_refill_at = Some(now.saturating_add(secs.max(0)));
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreUsage {
    /// `YYYY-MM`
    pub month: String,
    pub used_bytes: u64,
    pub limit_bytes: u64,
    pub throttled_kbps: u64,
    pub throttled: bool,
}

/// `GET /api/pre/tables`의 난이도표 하나.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DifficultyTable {
    pub id: u32,
    pub name: String,
    pub symbol: String,
    #[serde(default)]
    pub url: String,
    /// 표에 실린 차트 수
    #[serde(default)]
    pub charts: u32,
    /// 그중 서버에 있는 차트 수
    #[serde(default)]
    pub matched_charts: u32,
    /// 그 차트가 든 곡 수
    #[serde(default)]
    pub songs: u32,
}

/// `GET /api/pre/tables` 응답. 사전 청크마다 그 청크에 곡이 있는 난이도표 태그가 붙는다.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreTables {
    pub tables: Vec<DifficultyTable>,
    /// 사전 청크 id → 난이도표 id들. 난이도표의 곡이 없는 청크는 없다.
    pub chunks: BTreeMap<u32, Vec<u32>>,
    /// 차트 청크도 사전 청크와 같은 번호로 묶여 있는지(`chart_layout: "pre"`). 그러면 차트 청크도 같은 번호만 받으면 된다.
    pub charts_by_pre: bool,
}

impl PreTables {
    /// 고른 난이도표 중 하나라도 태그로 붙은 사전 청크.
    pub fn chunks_for(&self, tables: &[u32]) -> std::collections::BTreeSet<u32> {
        self.chunks
            .iter()
            .filter(|(_, tags)| tags.iter().any(|t| tables.contains(t)))
            .map(|(&id, _)| id)
            .collect()
    }
}

/// `POST /api/tables/match`의 곡 하나.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct MatchedSong {
    pub id: u32,
    /// 곡 zip 크기
    pub size: u64,
}

/// `POST /api/tables/match` 응답. 보낸 차트 해시에 맞는 서버 곡.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct TableMatch {
    pub songs: Vec<MatchedSong>,
    #[serde(default)]
    pub matched_md5: Vec<String>,
    #[serde(default)]
    pub matched_sha256: Vec<String>,
}

/// `GET /api/pre/sizes`의 청크 하나.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ChunkSize {
    pub sha256: String,
    pub size: u64,
}

/// `GET /api/pre/sizes` 응답. 차트·사전 청크별 해시와 바이트 크기.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChunkSizes {
    pub chart: BTreeMap<u32, ChunkSize>,
    pub asset: BTreeMap<u32, ChunkSize>,
}

/// `/api/play/song/{id}/source`가 알려준 pixeldrain 패키지 하나.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PixeldrainPackage {
    pub name: String,
    pub size: u64,
    pub url: String,
}

/// 이 PC가 pixeldrain으로 받을 수 있는지. 서버가 홈서버 전송 슬롯을 정할 때 쓴다.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixeldrainMode {
    /// 할당량이 남음: 서버 일반 슬롯이 차면 pixeldrain으로 받는다.
    Quota,
    /// 할당량 없음: 서버 전용 슬롯을 먼저 쓴다.
    NoQuota,
    /// 사용자가 pixeldrain을 끔: 서버 일반 슬롯만 쓸 수 있다(다 차면 `busy`).
    Disabled,
}

impl PixeldrainMode {
    fn header(self) -> &'static str {
        match self {
            Self::Quota => "1",
            Self::NoQuota => "0",
            Self::Disabled => "off",
        }
    }
}

/// 곡 zip을 어디서 받을지(`HEAD /api/play/song/{id}/source`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaySource {
    /// 캐싱 프록시(VM)에 곡 zip이 있음. 서버 API로 받으면 프록시 캐시에서 나간다.
    pub cached: bool,
    /// 곡 차트와 많이 겹치는 순
    pub pixeldrain: Vec<PixeldrainPackage>,
    /// 서버가 바빠 지금은 받을 수 없음(pixeldrain을 끈 사용자, `X-Ebms-Route: busy`).
    pub busy: bool,
}

/// 서버 HTTP API 클라이언트. 세션키가 있으면 모든 요청에 `Authorization: Bearer`로 싣는다.
pub struct Api {
    base: String,
    http: reqwest::Client,
    session: RwLock<Option<String>>,
    /// 401을 받았음. 다시 로그인할 때까지 켜져 있다.
    unauthorized: AtomicBool,
}

/// 세션키는 가리고 있는지만 보여준다.
impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("base", &self.base)
            .field("session", &self.has_session().then_some(REDACTED))
            .field("unauthorized", &self.unauthorized.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl Api {
    pub fn new(base: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("ebms-client/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(READ_TIMEOUT)
            .build()?;
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            http,
            session: RwLock::new(None),
            unauthorized: AtomicBool::new(false),
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// 요청에 실을 세션키를 바꾼다.
    pub fn set_session(&self, key: Option<String>) {
        *self.session.write().unwrap_or_else(|e| e.into_inner()) = key;
        self.unauthorized.store(false, Ordering::SeqCst);
    }

    pub fn has_session(&self) -> bool {
        self.session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// 세션키가 없거나 서버가 401로 거절했으면 true. 설정 창에 "다시 로그인 필요"로 보여준다.
    pub fn needs_login(&self) -> bool {
        !self.has_session() || self.unauthorized.load(Ordering::SeqCst)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    fn request(&self, method: Method, url: impl reqwest::IntoUrl) -> reqwest::RequestBuilder {
        let req = self.http.request(method, url);
        match &*self.session.read().unwrap_or_else(|e| e.into_inner()) {
            Some(key) => req.bearer_auth(key),
            None => req,
        }
    }

    async fn get(&self, path: &str) -> Result<reqwest::Response> {
        let resp = self.request(Method::GET, self.url(path)).send().await?;
        self.check(resp, StatusCode::OK)
    }

    fn check(&self, resp: reqwest::Response, expected: StatusCode) -> Result<reqwest::Response> {
        match resp.status() {
            s if s == expected => Ok(resp),
            StatusCode::UNAUTHORIZED => {
                // 조용히 로그아웃 상태로 바꾼다. 알림은 띄우지 않는다.
                if !self.unauthorized.swap(true, Ordering::SeqCst) {
                    warn!(server = %self.base, "session rejected, login required");
                }
                Err(Error::Unauthorized)
            }
            StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = resp
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(DEFAULT_RETRY_AFTER)
                    .min(MAX_RETRY_AFTER);
                Err(Error::NoTicket { retry_after })
            }
            s => Err(Error::Status {
                status: s.as_u16(),
                url: resp.url().to_string(),
            }),
        }
    }

    pub async fn version(&self) -> Result<Version> {
        json(self.get("/api/version").await?).await
    }

    /// 지금 게시 중인 공지.
    pub async fn notices(&self) -> Result<Vec<Notice>> {
        json(self.get("/api/notices").await?).await
    }

    // ---- 로그인 ----

    /// 브라우저로 열 클라이언트 로그인 주소.
    pub fn authorize_url(
        &self,
        redirect_uri: &str,
        state: &str,
        code_challenge: &str,
    ) -> Result<String> {
        let mut url = Url::parse(&self.url("/auth/client/authorize"))
            .map_err(|e| Error::Config(format!("bad server url {}: {e}", self.base)))?;
        url.query_pairs_mut()
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", state)
            .append_pair("code_challenge", code_challenge)
            .append_pair("code_challenge_method", "S256");
        Ok(url.into())
    }

    /// 1회용 코드와 PKCE verifier를 세션키로 바꾼다.
    pub async fn exchange_code(&self, code: &str, code_verifier: &str) -> Result<Token> {
        let resp = self
            .http
            .post(self.url("/api/auth/client/token"))
            .json(&serde_json::json!({"code": code, "code_verifier": code_verifier}))
            .send()
            .await?;
        if resp.status().is_client_error() {
            #[derive(Deserialize)]
            struct Detail {
                detail: String,
            }
            let status = resp.status();
            let detail = json::<Detail>(resp)
                .await
                .map(|d| d.detail)
                .unwrap_or_else(|_| status.to_string());
            return Err(Error::Auth(detail));
        }
        let token: Token = json(self.check(resp, StatusCode::OK)?).await?;
        self.set_session(Some(token.session_key.clone()));
        Ok(token)
    }

    /// 서버에서 현재 세션키를 폐기한다. 이미 무효인 세션키면 그대로 성공으로 본다.
    pub async fn logout(&self) -> Result<()> {
        let resp = self
            .request(Method::POST, self.url("/api/auth/client/logout"))
            .send()
            .await?;
        let result = match self.check(resp, StatusCode::NO_CONTENT) {
            Ok(_) | Err(Error::Unauthorized) => Ok(()),
            Err(e) => Err(e),
        };
        self.set_session(None);
        result
    }

    pub async fn me(&self) -> Result<Me> {
        let mut me: Me = json(self.get("/api/me").await?).await?;
        me.tickets.localize(crate::hub::unix_now());
        Ok(me)
    }

    // ---- 사전 다운로드 ----

    pub async fn chart_hash(&self) -> Result<BTreeMap<u32, String>> {
        self.hash_map("/api/pre/charthash").await
    }

    pub async fn pre_hash(&self) -> Result<BTreeMap<u32, String>> {
        self.hash_map("/api/pre/assethash").await
    }

    /// 난이도표와 사전 청크별 태그.
    pub async fn pre_tables(&self) -> Result<PreTables> {
        #[derive(Deserialize)]
        struct Raw {
            tables: Vec<DifficultyTable>,
            chunks: BTreeMap<String, Vec<u32>>,
            #[serde(default)]
            chart_layout: Option<String>,
        }
        let raw: Raw = json(self.get("/api/pre/tables").await?).await?;
        let chunks = raw
            .chunks
            .into_iter()
            .map(|(k, v)| {
                k.parse()
                    .map(|k| (k, v))
                    .map_err(|_| Error::Other(format!("bad chunk id {k:?} from /api/pre/tables")))
            })
            .collect::<Result<_>>()?;
        Ok(PreTables {
            tables: raw.tables,
            chunks,
            charts_by_pre: raw.chart_layout.as_deref() == Some("pre"),
        })
    }

    /// 곡들이 든 사전 청크 번호. 지운 곡은 빠진다. [`PreTables::charts_by_pre`]인 서버에만 있다.
    pub async fn song_chunks(&self, songs: &[u32]) -> Result<BTreeMap<u32, u32>> {
        #[derive(Deserialize)]
        struct Raw {
            chunks: BTreeMap<String, u32>,
        }
        let mut out = BTreeMap::new();
        for part in songs.chunks(SONG_CHUNKS_MAX) {
            let resp = self
                .request(Method::POST, self.url("/api/pre/song_chunks"))
                .json(&serde_json::json!({ "songs": part }))
                .send()
                .await?;
            let raw: Raw = json(self.check(resp, StatusCode::OK)?).await?;
            for (k, v) in raw.chunks {
                let id = k.parse().map_err(|_| {
                    Error::Other(format!("bad song id {k:?} from /api/pre/song_chunks"))
                })?;
                out.insert(id, v);
            }
        }
        Ok(out)
    }

    /// 사용자가 고른 난이도표의 차트 해시에 맞는 곡. 표 주소는 보내지 않는다([`crate::table`]).
    pub async fn match_table(&self, md5: &[String], sha256: &[String]) -> Result<TableMatch> {
        let resp = self
            .request(Method::POST, self.url("/api/tables/match"))
            .json(&serde_json::json!({ "md5": md5, "sha256": sha256 }))
            .send()
            .await?;
        json(self.check(resp, StatusCode::OK)?).await
    }

    /// 차트·사전 청크의 크기.
    pub async fn chunk_sizes(&self) -> Result<ChunkSizes> {
        #[derive(Deserialize)]
        struct Raw {
            chart: BTreeMap<String, ChunkSize>,
            asset: BTreeMap<String, ChunkSize>,
        }
        let raw: Raw = json(self.get("/api/pre/sizes").await?).await?;
        let keyed = |map: BTreeMap<String, ChunkSize>| {
            map.into_iter()
                .map(|(k, v)| {
                    k.parse().map(|k| (k, v)).map_err(|_| {
                        Error::Other(format!("bad chunk id {k:?} from /api/pre/sizes"))
                    })
                })
                .collect::<Result<BTreeMap<_, _>>>()
        };
        Ok(ChunkSizes {
            chart: keyed(raw.chart)?,
            asset: keyed(raw.asset)?,
        })
    }

    pub async fn manifest_hash(&self) -> Result<BTreeMap<u32, String>> {
        self.hash_map("/api/pre/manifest/hash").await
    }

    async fn hash_map(&self, path: &str) -> Result<BTreeMap<u32, String>> {
        // JSON 키는 문자열이다.
        let raw: BTreeMap<String, String> = json(self.get(path).await?).await?;
        raw.into_iter()
            .map(|(k, v)| {
                k.parse()
                    .map(|k| (k, v))
                    .map_err(|_| Error::Other(format!("bad chunk id {k:?} from {path}")))
            })
            .collect()
    }

    /// 매니페스트 청크를 받아 압축 해제된 JSON의 sha256과 함께 돌려준다.
    pub async fn manifest(&self, chunk_id: u32) -> Result<(String, Vec<SongManifest>)> {
        let resp = self.get(&format!("/api/pre/manifest/{chunk_id}")).await?;
        let body = read_limited(resp, MAX_MANIFEST).await?;
        Ok((crate::sha256_hex(&body), serde_json::from_slice(&body)?))
    }

    /// 차트 청크 zip을 `dest`에 저장하고 sha256을 돌려준다.
    pub async fn download_chart_chunk(&self, chunk_id: u32, dest: &Path) -> Result<String> {
        let resp = self.get(&format!("/api/pre/chart/{chunk_id}")).await?;
        save(resp, dest).await
    }

    /// 사전 청크 zip을 `dest`에 저장하고 sha256을 돌려준다.
    pub async fn download_pre_chunk(&self, chunk_id: u32, dest: &Path) -> Result<String> {
        let resp = self.get(&format!("/api/pre/asset/{chunk_id}")).await?;
        save(resp, dest).await
    }

    /// 사전 청크에 아직 없는 곡의 사전 파일(배너·프리뷰 등) 하나를 압축 푼 내용으로 받는다.
    /// `max`(매니페스트의 파일 크기)보다 크면 받다가 멈춘다.
    pub async fn pre_file(&self, song_id: u32, path: &str, max: u64) -> Result<Bytes> {
        let mut url = Url::parse(&self.url(&format!("/api/pre/song/{song_id}/file")))
            .map_err(|e| Error::Config(format!("bad server url {}: {e}", self.base)))?;
        url.query_pairs_mut().append_pair("path", path);
        let resp = self
            .request(Method::GET, url)
            .timeout(PRE_FILE_TIMEOUT)
            .send()
            .await?;
        read_limited(self.check(resp, StatusCode::OK)?, max).await
    }

    // ---- 플레이 다운로드 ----

    /// 곡 zip을 어디서 받을지 묻는다. 티켓을 쓰지 않는다.
    /// 프록시 캐시에 있으면 프록시가 바로 `200 + X-Cache-Status: HIT`로 답하고, 없으면 서버가 `204`와
    /// `X-Ebms-Pixeldrain`(JSON)으로 pixeldrain 패키지를 알려준다. 이 경로가 없는 옛 서버(404·405)는 빈 값.
    pub async fn play_source(
        &self,
        song_id: u32,
        zip_sha256: &str,
        mode: PixeldrainMode,
    ) -> Result<PlaySource> {
        let path = format!("/api/play/song/{song_id}/source?sha256={zip_sha256}");
        let resp = self
            .request(Method::HEAD, self.url(&path))
            .header("X-Ebms-Pixeldrain-Quota", mode.header())
            .timeout(Duration::from_secs(15))
            .send()
            .await?;
        let header_str = |name: &str| {
            resp.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        match resp.status() {
            StatusCode::OK => Ok(PlaySource {
                cached: header_str("x-cache-status").is_some_and(|v| v.eq_ignore_ascii_case("HIT")),
                ..PlaySource::default()
            }),
            StatusCode::NO_CONTENT => {
                let pixeldrain = match header_str("x-ebms-pixeldrain") {
                    Some(v) => serde_json::from_str(&v)?,
                    None => Vec::new(),
                };
                let busy = header_str("x-ebms-route").is_some_and(|v| v == "busy");
                Ok(PlaySource {
                    cached: false,
                    pixeldrain,
                    busy,
                })
            }
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => Ok(PlaySource::default()),
            _ => self
                .check(resp, StatusCode::NO_CONTENT)
                .map(|_| PlaySource::default()),
        }
    }

    /// 곡을 pixeldrain에서 받기 직전에 티켓 1개를 쓴다(서버에서 받을 때와 같은 티켓, grant 안 같은 곡은 재차감 없음).
    /// 티켓이 없으면 `NoTicket`.
    pub async fn claim_pixeldrain(&self, song_id: u32) -> Result<()> {
        let resp = self
            .request(
                Method::POST,
                self.url(&format!("/api/play/song/{song_id}/pixeldrain")),
            )
            .send()
            .await?;
        self.check(resp, StatusCode::NO_CONTENT).map(|_| ())
    }

    /// 곡 zip 전체를 `dest`에 저장하고 sha256을 돌려준다. 서버에서 티켓 1개가 빠진다.
    /// `max`(매니페스트의 zip 크기)보다 많이 보내면 받다가 멈춘다. 0이면 상한 없음.
    ///
    /// 전송이 중간에 끊기면 `Range` + `If-Range: <ETag>`로 받은 데까지 이어받는다.
    /// 서버는 grant 시간 안의 이어받기(206)에는 티켓을 더 쓰지 않는다.
    /// 돌려주는 값: (받은 zip의 sha256, 첫 응답의 `X-Cache-Status`(프록시를 거치면 HIT/MISS, 아니면 None)).
    pub async fn play_song(
        &self,
        song_id: u32,
        dest: &Path,
        max: u64,
    ) -> Result<(String, Option<String>)> {
        let path = format!("/api/play/song/{song_id}");
        let url = self.url(&path);
        let resp = self.get(&path).await?;
        let cache_status = resp
            .headers()
            .get("x-cache-status")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.to_ascii_uppercase());
        // ETag가 없는 서버면 이어받지 않는다.
        let etag = resp.headers().get(header::ETAG).cloned();
        let mut file = tokio::fs::File::create(dest).await?;
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        let mut next: Result<reqwest::Response> = Ok(resp);
        let mut attempt = 0;
        loop {
            let err = match next {
                Ok(r) => match copy_body(r, &mut file, &mut hasher, &mut written, max).await {
                    Ok(()) => break,
                    Err(e) => e,
                },
                Err(e) => e,
            };
            // 네트워크 오류만 이어받는다. 상태 코드·디스크 오류는 그대로 돌려준다.
            let Some(etag) = etag.as_ref().filter(|_| matches!(err, Error::Http(_))) else {
                return Err(err);
            };
            if attempt >= MAX_RESUME {
                return Err(err);
            }
            attempt += 1;
            warn!(song_id, written, attempt, %err, "play download interrupted, resuming");
            tokio::time::sleep(Duration::from_millis(250 << attempt)).await;
            let r = match self
                .request(Method::GET, &url)
                .header(header::RANGE, format!("bytes={written}-"))
                .header(header::IF_RANGE, etag.clone())
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    next = Err(e.into());
                    continue;
                }
            };
            if r.status() == StatusCode::PARTIAL_CONTENT {
                if content_range_start(&r) != Some(written) {
                    return Err(Error::Other(format!(
                        "song {song_id}: unexpected Content-Range on resume"
                    )));
                }
                next = Ok(r);
            } else {
                // 200이면 서버가 처음부터 다시 보냈다(If-Range 불일치 등). 받은 것을 버린다.
                let r = self.check(r, StatusCode::OK)?;
                file.set_len(0).await?;
                file.seek(std::io::SeekFrom::Start(0)).await?;
                hasher = Sha256::new();
                written = 0;
                next = Ok(r);
            }
        }
        file.flush().await?;
        file.sync_all().await?;
        Ok((hex::encode(hasher.finalize()), cache_status))
    }
}

/// 응답 본문을 `file` 끝에 덧붙이고 해시·받은 크기를 갱신한다.
/// 모두 합쳐 `max` 바이트를 넘으면 멈춘다. 0이면 상한 없음.
async fn copy_body(
    resp: reqwest::Response,
    file: &mut tokio::fs::File,
    hasher: &mut Sha256,
    written: &mut u64,
    max: u64,
) -> Result<()> {
    let url = resp.url().to_string();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if max > 0 && *written + chunk.len() as u64 > max {
            return Err(too_large(&url, max));
        }
        file.write_all(&chunk).await?;
        hasher.update(&chunk);
        *written += chunk.len() as u64;
    }
    Ok(())
}

fn too_large(url: &str, max: u64) -> Error {
    Error::Integrity(format!("{url}: response larger than {max} bytes"))
}

/// 응답 본문을 최대 `max` 바이트까지 메모리로 읽는다. 더 크면 받다가 멈추고 에러.
async fn read_limited(resp: reqwest::Response, max: u64) -> Result<Bytes> {
    let url = resp.url().to_string();
    if resp.content_length().is_some_and(|n| n > max) {
        return Err(too_large(&url, max));
    }
    let mut buf = Vec::with_capacity(resp.content_length().unwrap_or(0) as usize);
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if (buf.len() + chunk.len()) as u64 > max {
            return Err(too_large(&url, max));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf.into())
}

/// JSON 응답을 [`MAX_JSON`]까지만 읽어 푼다.
async fn json<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
    Ok(serde_json::from_slice(
        &read_limited(resp, MAX_JSON).await?,
    )?)
}

/// `Content-Range: bytes <start>-<end>/<total>`의 시작 위치.
fn content_range_start(resp: &reqwest::Response) -> Option<u64> {
    let v = resp.headers().get(header::CONTENT_RANGE)?.to_str().ok()?;
    let range = v.trim().strip_prefix("bytes ")?;
    range.split('-').next()?.trim().parse().ok()
}

async fn save(resp: reqwest::Response, dest: &Path) -> Result<String> {
    let mut file = tokio::fs::File::create(dest).await?;
    let mut hasher = Sha256::new();
    let mut written = 0;
    copy_body(resp, &mut file, &mut hasher, &mut written, 0).await?;
    file.flush().await?;
    file.sync_all().await?;
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::Tickets;

    fn tickets(next_refill_at: Option<i64>, next_refill_in: Option<i64>) -> Tickets {
        Tickets {
            available: 0,
            max: 5,
            refill_seconds: 60,
            next_refill_at,
            next_refill_in,
        }
    }

    #[test]
    fn localize_uses_remaining_seconds() {
        // 서버 시계가 PC보다 9시간 앞서도 남은 시간은 서버가 계산한 42초다.
        let now = 1_000_000;
        let mut t = tickets(Some(now + 9 * 3600 + 42), Some(42));
        t.localize(now);
        assert_eq!(t.next_refill_at, Some(now + 42));
    }

    #[test]
    fn localize_keeps_old_server_and_full() {
        let mut old = tickets(Some(123), None);
        old.localize(1_000_000);
        assert_eq!(old.next_refill_at, Some(123));

        let mut full = tickets(None, None);
        full.localize(1_000_000);
        assert_eq!(full.next_refill_at, None);
    }
}
