//! ebms_server API를 흉내 내는 목 서버로 로그인·동기화·가상 FS·다운로드를 검증한다.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ebms_core::access_log::AccessStatus;
use ebms_core::api::Api;
use ebms_core::auth::LoginRequest;
use ebms_core::config::AppDir;
use ebms_core::fetch::DownloadSource;
use ebms_core::fs::{Caller, Kind, ReadOnlyFs, Trusted};
use ebms_core::hub::Hub;
use ebms_core::manifest::{FileEntry, FileKind, SongManifest};
use ebms_core::{Client, Error, Options};
use serde_json::json;
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;

const KEY: &str = "test-session-key";

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

#[derive(Default)]
struct Server {
    /// `/api/version`의 api
    api: u32,
    chart_chunks: HashMap<u32, Vec<u8>>,
    pre_chunks: HashMap<u32, Vec<u8>>,
    manifests: HashMap<u32, Vec<u8>>,
    songs: HashMap<u32, Vec<u8>>,
    /// 사전 파일 경로
    pre_paths: HashSet<String>,
    /// 유효한 세션키
    sessions: HashSet<String>,
    /// 1회용 코드 → code_challenge
    codes: HashMap<String, String>,
    tickets: u32,
    /// 티켓이 없을 때 보낼 Retry-After. 비어 있으면 "30".
    retry_after: String,
    /// 남은 횟수만큼 청크 다운로드 직전에 그 청크에 차트를 덧붙인다. 곡 추가 중인 서버 흉내.
    appends_on_download: usize,
    /// 남은 횟수만큼 플레이 다운로드를 절반만 보내고 연결을 끊는다.
    play_cuts: usize,
    /// 켜 두면 플레이 다운로드에 캐싱 프록시 HIT 헤더(`X-Cache-Status: HIT`)를 붙인다.
    cache_hit: bool,
    /// 켜 두면 청크 본문을 해시 목록과 다르게 망가뜨려 보낸다.
    corrupt_chart: bool,
    /// `/api/pre/tables` 응답
    tables: serde_json::Value,
    /// 난이도표 사이트(`/table/...`) 요청에 실려 온 Authorization 헤더 수. 0이어야 한다.
    table_auth_headers: usize,
    /// `/api/tables/match`로 받은 sha256
    matched_requests: Vec<Vec<String>>,
    /// `/api/pre/song_chunks`: 곡 → 사전 청크
    song_chunks: HashMap<u32, u32>,
    /// 차트 청크를 보내기 직전에 한 번 부른다. 받는 도중 사용자가 설정을 바꾸는 흉내.
    on_chart_download: Option<Box<dyn FnOnce() + Send>>,
}

#[derive(Default)]
struct Counters {
    /// 티켓을 쓰는 플레이 다운로드 요청(이어받기 제외)
    play: AtomicUsize,
    /// 플레이 다운로드 이어받기(206) 요청
    play_resume: AtomicUsize,
    pre_file: AtomicUsize,
    chart_chunk: AtomicUsize,
    pre_chunk: AtomicUsize,
    pre_hash: AtomicUsize,
    manifest: AtomicUsize,
}

/// 켜 두면 사전 파일 응답을 `release`까지 붙잡는다. 멈춘 다운로드 흉내.
#[derive(Default)]
struct Gate {
    hold_pre: AtomicBool,
    release: tokio::sync::Notify,
}

#[derive(Clone)]
struct AppState {
    server: Arc<Mutex<Server>>,
    counters: Arc<Counters>,
    gate: Arc<Gate>,
}

impl AppState {
    fn server(&self) -> std::sync::MutexGuard<'_, Server> {
        self.server.lock().unwrap()
    }

    /// 서버 `current_user`처럼 Bearer 세션키를 확인한다.
    fn authorized(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
        let key = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        match key {
            Some(k) if self.server().sessions.contains(k) => Ok(()),
            _ => Err(StatusCode::UNAUTHORIZED),
        }
    }
}

fn hashes(map: &HashMap<u32, Vec<u8>>) -> HashMap<String, String> {
    map.iter().map(|(k, v)| (k.to_string(), sha(v))).collect()
}

fn me_json() -> serde_json::Value {
    json!({
        "id": "0b5f3c1e-0000-4000-8000-000000000001",
        "display_name": "Tester",
        "role": "user",
        "oauths": [{"oauth": "google"}],
        "session": {"kind": "client"},
        "tickets": {"available": 5, "max": 5, "refill_seconds": 60, "next_refill_at": null},
        "pre": {"month": "2026-10", "used_bytes": 0, "limit_bytes": 10737418240u64,
                "throttled_kbps": 500, "throttled": false},
    })
}

/// 플레이 다운로드 본문. `play_cuts`가 남았으면 절반만 보내고 끊는다.
fn play_body(server: &mut Server, data: Vec<u8>) -> axum::body::Body {
    if server.play_cuts == 0 {
        return data.into();
    }
    server.play_cuts -= 1;
    let half = bytes::Bytes::from(data[..data.len() / 2].to_vec());
    // 헤더와 앞부분이 나간 뒤에 끊기도록 잠시 기다린다.
    let stream = futures_util::stream::unfold(Some(half), |half| async move {
        let item = match half {
            Some(half) => Ok(half),
            None => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Err(std::io::Error::other("cut"))
            }
        };
        Some((item, None))
    });
    axum::body::Body::from_stream(futures_util::StreamExt::take(stream, 2))
}

fn spawn_server(rt: &tokio::runtime::Runtime, state: AppState) -> String {
    let app = Router::new()
        .route(
            "/api/version",
            get(|State(s): State<AppState>| async move {
                let api = s.server().api;
                axum::Json(json!({"api": api, "server": "test", "auth": ["google", "discord"]}))
            }),
        )
        // ---- 로그인 (웹에는 이미 로그인돼 있다고 가정) ----
        .route(
            "/auth/client/authorize",
            get(|State(s): State<AppState>, Query(q): Query<HashMap<String, String>>| async move {
                let redirect = &q["redirect_uri"];
                assert!(redirect.starts_with("http://127.0.0.1:"), "{redirect}");
                assert_eq!(q["code_challenge_method"], "S256");
                assert!(!q.contains_key("device_name"));
                let code = format!("code-{}", s.server().codes.len());
                s.server().codes.insert(code.clone(), q["code_challenge"].clone());
                Redirect::to(&format!("{redirect}?code={code}&state={}", q["state"]))
            }),
        )
        .route(
            "/api/auth/client/token",
            post(|State(s): State<AppState>, axum::Json(body): axum::Json<serde_json::Value>| async move {
                let code = body["code"].as_str().unwrap();
                let verifier = body["code_verifier"].as_str().unwrap();
                let Some(challenge) = s.server().codes.remove(code) else {
                    return (StatusCode::BAD_REQUEST, axum::Json(json!({"detail": "invalid or expired code"})))
                        .into_response();
                };
                if URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) != challenge {
                    return (StatusCode::BAD_REQUEST, axum::Json(json!({"detail": "invalid code_verifier"})))
                        .into_response();
                }
                s.server().sessions.insert(KEY.to_string());
                let user = me_json();
                axum::Json(json!({
                    "session_key": KEY,
                    "expires_at": 4102444800i64,
                    "user": {"id": user["id"], "display_name": user["display_name"], "role": "user"},
                }))
                .into_response()
            }),
        )
        .route(
            "/api/auth/client/logout",
            post(|State(s): State<AppState>, headers: HeaderMap| async move {
                if let Err(status) = s.authorized(&headers) {
                    return status.into_response();
                }
                s.server().sessions.clear();
                StatusCode::NO_CONTENT.into_response()
            }),
        )
        .route(
            "/api/me",
            get(|State(s): State<AppState>, headers: HeaderMap| async move {
                s.authorized(&headers)?;
                let mut me = me_json();
                me["tickets"]["available"] = json!(s.server().tickets);
                Ok::<_, StatusCode>(axum::Json(me))
            }),
        )
        // ---- 사전 다운로드 ----
        .route(
            "/api/pre/charthash",
            get(|State(s): State<AppState>, headers: HeaderMap| async move {
                s.authorized(&headers)?;
                Ok::<_, StatusCode>(axum::Json(hashes(&s.server().chart_chunks)))
            }),
        )
        .route(
            "/api/pre/assethash",
            get(|State(s): State<AppState>, headers: HeaderMap| async move {
                s.authorized(&headers)?;
                s.counters.pre_hash.fetch_add(1, Ordering::SeqCst);
                Ok::<_, StatusCode>(axum::Json(hashes(&s.server().pre_chunks)))
            }),
        )
        .route(
            "/api/pre/sizes",
            get(|State(s): State<AppState>, headers: HeaderMap| async move {
                s.authorized(&headers)?;
                let server = s.server();
                let sizes = |map: &HashMap<u32, Vec<u8>>| -> HashMap<String, serde_json::Value> {
                    map.iter()
                        .map(|(k, v)| (k.to_string(), json!({"sha256": sha(v), "size": v.len()})))
                        .collect()
                };
                Ok::<_, StatusCode>(axum::Json(json!({
                    "chart": sizes(&server.chart_chunks),
                    "asset": sizes(&server.pre_chunks),
                })))
            }),
        )
        .route(
            "/api/pre/tables",
            get(|State(s): State<AppState>, headers: HeaderMap| async move {
                s.authorized(&headers)?;
                Ok::<_, StatusCode>(axum::Json(s.server().tables.clone()))
            }),
        )
        .route(
            "/api/pre/asset/{id}",
            get(|State(s): State<AppState>, Path(id): Path<u32>, headers: HeaderMap| async move {
                s.authorized(&headers)?;
                s.counters.pre_chunk.fetch_add(1, Ordering::SeqCst);
                s.server().pre_chunks.get(&id).cloned().ok_or(StatusCode::NOT_FOUND)
            }),
        )
        .route(
            "/api/pre/manifest/hash",
            get(|State(s): State<AppState>, headers: HeaderMap| async move {
                s.authorized(&headers)?;
                Ok::<_, StatusCode>(axum::Json(hashes(&s.server().manifests)))
            }),
        )
        .route(
            "/api/pre/manifest/{id}",
            get(|State(s): State<AppState>, Path(id): Path<u32>, headers: HeaderMap| async move {
                s.authorized(&headers)?;
                s.counters.manifest.fetch_add(1, Ordering::SeqCst);
                Ok::<_, StatusCode>(s.server().manifests[&id].clone())
            }),
        )
        .route(
            "/api/pre/chart/{id}",
            get(|State(s): State<AppState>, Path(id): Path<u32>, headers: HeaderMap| async move {
                s.authorized(&headers)?;
                let n = s.counters.chart_chunk.fetch_add(1, Ordering::SeqCst);
                let hook = s.server().on_chart_download.take();
                if let Some(hook) = hook {
                    hook();
                }
                let mut server = s.server();
                if server.appends_on_download > 0 {
                    server.appends_on_download -= 1;
                    let chart = format!("#TITLE Added {n}\r\n").into_bytes();
                    let mut entries = zip_entries(&server.chart_chunks[&id]);
                    entries.push((format!("{}.bms", sha(&chart)), chart));
                    let refs: Vec<_> = entries.iter().map(|(n, d)| (n.as_str(), d.as_slice())).collect();
                    server.chart_chunks.insert(id, chart_chunk(&refs));
                }
                let mut body = server.chart_chunks[&id].clone();
                if server.corrupt_chart {
                    body.push(0);
                }
                Ok::<_, StatusCode>(body)
            }),
        )
        .route(
            "/api/pre/song/{id}/file",
            get(
                |State(s): State<AppState>,
                 Path(id): Path<u32>,
                 Query(q): Query<HashMap<String, String>>,
                 headers: HeaderMap| async move {
                    s.authorized(&headers)?;
                    s.counters.pre_file.fetch_add(1, Ordering::SeqCst);
                    if s.gate.hold_pre.load(Ordering::SeqCst) {
                        s.gate.release.notified().await;
                    }
                    let path = &q["path"];
                    let server = s.server();
                    if !server.pre_paths.contains(path) {
                        return Err(StatusCode::FORBIDDEN);
                    }
                    let mut zip = zip::ZipArchive::new(Cursor::new(&server.songs[&id])).unwrap();
                    let mut data = Vec::new();
                    zip.by_name(path).unwrap().read_to_end(&mut data).unwrap();
                    Ok(data)
                },
            ),
        )
        .route(
            "/api/pre/song_chunks",
            post(
                |State(s): State<AppState>, headers: HeaderMap, axum::Json(body): axum::Json<serde_json::Value>| async move {
                    s.authorized(&headers)?;
                    let server = s.server();
                    let chunks: HashMap<String, u32> = body["songs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|v| {
                            let id = v.as_u64().unwrap() as u32;
                            server.song_chunks.get(&id).map(|c| (id.to_string(), *c))
                        })
                        .collect();
                    Ok::<_, StatusCode>(axum::Json(json!({ "chunks": chunks })))
                },
            ),
        )
        // ---- 사용자 난이도표 ----
        .route(
            "/api/tables/match",
            post(
                |State(s): State<AppState>, headers: HeaderMap, axum::Json(body): axum::Json<serde_json::Value>| async move {
                    s.authorized(&headers)?;
                    let sha256: Vec<String> = body["sha256"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|v| v.as_str().unwrap().to_string())
                        .collect();
                    let mut server = s.server();
                    let manifest: Vec<SongManifest> =
                        serde_json::from_slice(&server.manifests[&0]).unwrap();
                    let mut songs = Vec::new();
                    let mut matched = Vec::new();
                    for song in &manifest {
                        let hits: Vec<_> = sha256.iter().filter(|h| song.charts.contains(h)).cloned().collect();
                        if !hits.is_empty() {
                            songs.push(json!({"id": song.song_id, "size": song.zip_size}));
                            matched.extend(hits);
                        }
                    }
                    server.matched_requests.push(sha256);
                    Ok::<_, StatusCode>(axum::Json(
                        json!({"songs": songs, "matched_md5": [], "matched_sha256": matched}),
                    ))
                },
            ),
        )
        .route(
            "/table/{name}",
            get(|State(s): State<AppState>, Path(name): Path<String>, headers: HeaderMap| async move {
                if headers.contains_key(header::AUTHORIZATION) {
                    s.server().table_auth_headers += 1;
                }
                let sha_a = sha(&fixture().chart_a);
                match name.as_str() {
                    "index.html" => (
                        [(header::CONTENT_TYPE, "text/html")],
                        r#"<meta name="bmstable" content="header.json">"#.to_string(),
                    )
                        .into_response(),
                    "header.json" => axum::Json(json!({"name": "Test Table", "symbol": "T", "data_url": "data.json"}))
                        .into_response(),
                    "data.json" => axum::Json(json!([
                        {"sha256": sha_a, "level": "1", "title": "Test"},
                        {"md5": "0".repeat(32), "level": "2", "title": "Not on server"},
                    ]))
                    .into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        // ---- 플레이 다운로드 ----
        .route(
            "/api/play/song/{id}",
            get(|State(s): State<AppState>, Path(id): Path<u32>, headers: HeaderMap| async move {
                if let Err(status) = s.authorized(&headers) {
                    return status.into_response();
                }
                let mut server = s.server();
                let song = server.songs[&id].clone();
                let etag = format!("\"{}\"", sha(&song));
                // grant 안의 이어받기는 티켓을 쓰지 않는다(If-Range가 맞을 때만).
                let start = headers
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix("bytes="))
                    .and_then(|v| v.strip_suffix('-'))
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|_| {
                        headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok())
                            == Some(etag.as_str())
                    });
                if let Some(start) = start {
                    s.counters.play_resume.fetch_add(1, Ordering::SeqCst);
                    let body = play_body(&mut server, song[start..].to_vec());
                    let range = format!("bytes {start}-{}/{}", song.len() - 1, song.len());
                    return (
                        StatusCode::PARTIAL_CONTENT,
                        [(header::ETAG, etag), (header::CONTENT_RANGE, range)],
                        body,
                    )
                        .into_response();
                }
                s.counters.play.fetch_add(1, Ordering::SeqCst);
                if server.tickets == 0 {
                    let retry_after = match server.retry_after.as_str() {
                        "" => "30".to_string(),
                        v => v.to_string(),
                    };
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, retry_after)],
                        axum::Json(json!({"detail": "no download ticket"})),
                    )
                        .into_response();
                }
                server.tickets -= 1;
                let cache = if server.cache_hit { "HIT" } else { "MISS" };
                let body = play_body(&mut server, song);
                ([(header::ETAG, etag), (header::HeaderName::from_static("x-cache-status"), cache.to_string())], body)
                    .into_response()
            }),
        )
        .with_state(state);
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let addr = listener.local_addr().unwrap();
    rt.spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

struct Fixture {
    chart_a: Vec<u8>,
    chart_b: Vec<u8>,
    files: Vec<(&'static str, Vec<u8>)>,
}

const PRE_FILES: &[&str] = &["_7a.bme", "banner.png", "preview.ogg"];

fn noise(seed: u8, n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(seed).wrapping_add(seed))
        .collect()
}

fn fixture() -> Fixture {
    let chart_a =
        b"#TITLE Test\r\n#ARTIST Someone\r\n#BANNER banner.png\r\n#WAV01 bgm01.wav\r\n".to_vec();
    let chart_b = b"#TITLE Test [ANOTHER]\r\n".to_vec();
    Fixture {
        files: vec![
            ("_7a.bme", chart_a.clone()),
            ("bgm01.wav", noise(3, 50_000)),
            ("bgm02.wav", noise(5, 40_000)),
            ("banner.png", noise(11, 5_000)),
            ("preview.ogg", noise(17, 8_000)),
            ("bga/movie.mp4", noise(13, 60_000)),
        ],
        chart_a,
        chart_b,
    }
}

fn make_zip(files: &[(&str, &[u8])], method: zip::CompressionMethod) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = SimpleFileOptions::default().compression_method(method);
    for (name, data) in files {
        w.start_file(*name, opts).unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn song_zip(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let files: Vec<(&str, &[u8])> = files.iter().map(|(n, d)| (*n, d.as_slice())).collect();
    make_zip(&files, zip::CompressionMethod::Deflated)
}

fn chart_chunk(charts: &[(&str, &[u8])]) -> Vec<u8> {
    make_zip(charts, zip::CompressionMethod::Stored)
}

/// zip의 항목 이름과 내용.
fn zip_entries(zip_bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut z = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    (0..z.len())
        .map(|i| {
            let mut f = z.by_index(i).unwrap();
            let mut data = Vec::new();
            f.read_to_end(&mut data).unwrap();
            (f.name().to_string(), data)
        })
        .collect()
}

/// 서버의 `zip_entries`와 같은 형식.
fn entries(zip_bytes: &[u8]) -> Vec<FileEntry> {
    let mut z = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
    (0..z.len())
        .map(|i| {
            let f = z.by_index_raw(i).unwrap();
            FileEntry {
                path: f.name().to_string(),
                size: f.size(),
                offset: f.header_start(),
                comp_size: f.compressed_size(),
                crc32: format!("{:08x}", f.crc32()),
                method: if f.compression() == zip::CompressionMethod::Stored {
                    0
                } else {
                    8
                },
                kind: if PRE_FILES.contains(&f.name()) {
                    FileKind::Pre
                } else {
                    FileKind::Play
                },
            }
        })
        .collect()
}

struct Env {
    rt: tokio::runtime::Runtime,
    state: AppState,
    client: Client,
    fixture: Fixture,
    url: String,
    _dir: tempfile::TempDir,
}

/// 곡 하나가 있는 서버 상태. 세션키 `KEY`는 이미 유효하다.
fn server_state() -> (AppState, Fixture) {
    let fixture = fixture();
    let zip = song_zip(&fixture.files);
    let sha_a = sha(&fixture.chart_a);
    let sha_b = sha(&fixture.chart_b);
    let manifest = vec![SongManifest {
        song_id: 1,
        folder: "Artist - Title".into(),
        zip_size: zip.len() as u64,
        zip_sha256: sha(&zip),
        // chart_b는 곡 zip에 없는, 나중에 연결된 차트
        charts: vec![sha_a.clone(), sha_b.clone()],
        files: entries(&zip),
        preview: None,
    }];

    let mut server = Server {
        api: ebms_core::API_VERSION,
        tickets: 5,
        tables: json!({"tables": [], "chunks": {}}),
        pre_paths: PRE_FILES.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    server.chart_chunks.insert(
        0,
        chart_chunk(&[
            (&format!("{sha_a}.bme"), &fixture.chart_a),
            (&format!("{sha_b}.bme"), &fixture.chart_b),
        ]),
    );
    server
        .manifests
        .insert(0, serde_json::to_vec(&manifest).unwrap());
    server.songs.insert(1, zip);
    server.sessions.insert(KEY.to_string());

    let state = AppState {
        server: Arc::new(Mutex::new(server)),
        counters: Arc::default(),
        gate: Arc::default(),
    };
    (state, fixture)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// `logged_in`이면 클라이언트가 유효한 세션키를 갖고 시작한다.
fn setup(logged_in: bool) -> Env {
    let rt = runtime();
    let (state, fixture) = server_state();
    let url = spawn_server(&rt, state.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut opts = Options::new(&url, dir.path());
    opts.session = logged_in.then(|| KEY.to_string());
    let client = Client::open(&opts).unwrap();
    Env {
        rt,
        state,
        client,
        fixture,
        url,
        _dir: dir,
    }
}

impl Env {
    fn want(&self, name: &str) -> Vec<u8> {
        self.fixture
            .files
            .iter()
            .find(|(n, _)| *n == name)
            .unwrap()
            .1
            .clone()
    }
}

/// 가상 FS 백엔드처럼 런타임 밖 스레드에서 작은 단위로 읽는다. 구동기가 읽는 것으로 본다.
fn read_all(fs: &dyn ReadOnlyFs, path: &str) -> ebms_core::Result<Vec<u8>> {
    read_all_as(fs, path, &Trusted("test"))
}

fn read_all_as(fs: &dyn ReadOnlyFs, path: &str, caller: &dyn Caller) -> ebms_core::Result<Vec<u8>> {
    let attr = fs.resolve(path).unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(attr.kind, Kind::File);
    let mut out = Vec::new();
    while (out.len() as u64) < attr.size {
        let buf = fs.read(attr.ino, out.len() as u64, 7_000, caller)?;
        assert!(!buf.is_empty());
        out.extend(buf);
    }
    Ok(out)
}

const SONG: &str = "00001 Artist - Title";

#[test]
fn browser_login_gets_session_key_and_logout_revokes_it() {
    let env = setup(false);
    env.state.server().sessions.clear();
    let api = Api::new(&env.url).unwrap();
    assert!(api.needs_login());

    let token = env.rt.block_on(async {
        let req = LoginRequest::start(&api).await.unwrap();
        // 브라우저 대신: 로그인 주소를 열면 서버가 루프백 주소로 리다이렉트한다.
        let browser = tokio::spawn({
            let url = req.url().to_string();
            async move {
                let resp = reqwest::get(url).await.unwrap();
                assert!(resp.url().as_str().starts_with("http://127.0.0.1:"));
                assert_eq!(resp.status(), 200);
                resp.text().await.unwrap()
            }
        });
        let token = req.finish(&api, Duration::from_secs(10)).await.unwrap();
        assert!(browser.await.unwrap().contains("로그인 완료"));
        token
    });
    assert_eq!(token.session_key, KEY);
    assert_eq!(token.user.display_name, "Tester");
    assert!(!api.needs_login());

    let me = env.rt.block_on(api.me()).unwrap();
    assert_eq!(me.tickets.available, 5);
    assert_eq!(me.oauths[0].oauth, "google");

    env.rt.block_on(api.logout()).unwrap();
    assert!(env.state.server().sessions.is_empty());
    assert!(api.needs_login());
}

#[test]
fn reused_code_is_rejected() {
    let env = setup(false);
    let api = Api::new(&env.url).unwrap();
    let err = env
        .rt
        .block_on(api.exchange_code("never-issued", "x".repeat(43).as_str()))
        .unwrap_err();
    assert!(
        matches!(err, Error::Auth(ref d) if d.contains("invalid")),
        "{err}"
    );
}

#[test]
fn requests_without_session_are_unauthorized() {
    let env = setup(false);
    let err = env.rt.block_on(env.client.sync()).unwrap_err();
    assert!(matches!(err, Error::Unauthorized), "{err}");
    assert!(env.client.api.needs_login());

    // 서버가 세션을 폐기한 경우도 같다.
    let env = setup(true);
    env.state.server().sessions.clear();
    let err = env.rt.block_on(env.client.sync()).unwrap_err();
    assert!(matches!(err, Error::Unauthorized), "{err}");
    assert!(env.client.api.needs_login());
}

#[test]
fn sync_is_incremental() {
    let env = setup(true);
    let first = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(first.chart_chunks_updated, vec![0]);
    assert_eq!(first.manifest_chunks_updated, vec![0]);

    let second = env.rt.block_on(env.client.sync()).unwrap();
    assert!(!second.changed());
    assert_eq!(env.state.counters.chart_chunk.load(Ordering::SeqCst), 1);
    assert_eq!(env.state.counters.manifest.load(Ordering::SeqCst), 1);

    // 서버에 청크가 추가되면 그 청크만 받는다
    let new_chart = b"#TITLE New\r\n".to_vec();
    let sha_new = sha(&new_chart);
    env.state
        .server()
        .chart_chunks
        .insert(1, chart_chunk(&[(&format!("{sha_new}.bms"), &new_chart)]));
    let third = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(third.chart_chunks_updated, vec![1]);
    assert_eq!(env.state.counters.chart_chunk.load(Ordering::SeqCst), 2);
    assert_eq!(env.client.index.charts().unwrap().len(), 3);
}

#[test]
fn sync_retries_chart_chunk_changed_during_download() {
    let env = setup(true);
    env.state.server().appends_on_download = 1;
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.chart_chunks_updated, vec![0]);
    assert!(report.chart_chunks_skipped.is_empty());
    assert_eq!(env.state.counters.chart_chunk.load(Ordering::SeqCst), 2);
    assert_eq!(env.client.index.charts().unwrap().len(), 3);
    // 받은 해시가 서버 목록과 같으니 다음엔 받지 않는다
    assert!(!env.rt.block_on(env.client.sync()).unwrap().changed());
}

#[test]
fn sync_skips_chart_chunk_that_keeps_changing() {
    let env = setup(true);
    env.state.server().appends_on_download = usize::MAX;
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.chart_chunks_skipped, vec![0]);
    assert!(report.chart_chunks_updated.is_empty());
    assert_eq!(report.manifest_chunks_updated, vec![0]);

    // 곡 추가가 끝나면 다음 동기화에서 받는다
    env.state.server().appends_on_download = 0;
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.chart_chunks_updated, vec![0]);
}

#[test]
fn sync_rejects_corrupt_chart_chunk() {
    let env = setup(true);
    env.state.server().corrupt_chart = true;
    let err = env.rt.block_on(env.client.sync()).unwrap_err();
    assert!(matches!(err, Error::Integrity(_)), "{err}");
    // 실패한 청크의 임시 파일이 남지 않는다.
    assert_eq!(
        dir_files(&env._dir.path().join("tmp")),
        Vec::<String>::new()
    );
}

/// 폴더 안 파일 이름(정렬).
fn dir_files(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn replaced_chart_chunk_never_serves_shifted_bytes() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    let chart = format!("{SONG}/_7a.bme");
    assert_eq!(read_all(&fs, &chart).unwrap(), env.fixture.chart_a);

    // 서버가 청크를 다시 만들어 기존 차트 위치가 밀렸다.
    let added = b"#TITLE Inserted first, shifts every offset\r\n".to_vec();
    let sha_a = sha(&env.fixture.chart_a);
    let sha_b = sha(&env.fixture.chart_b);
    let chunk = chart_chunk(&[
        (&format!("{}.bms", sha(&added)), &added),
        (&format!("{sha_a}.bme"), &env.fixture.chart_a),
        (&format!("{sha_b}.bme"), &env.fixture.chart_b),
    ]);
    env.state.server().chart_chunks.insert(0, chunk);
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.chart_chunks_updated, vec![0]);

    // 트리를 다시 만들기 전의 옛 트리도, 새 트리도 맞는 바이트를 읽는다.
    assert_eq!(read_all(&fs, &chart).unwrap(), env.fixture.chart_a);
    let fresh = env.client.fs(env.rt.handle().clone()).unwrap();
    assert_eq!(read_all(&fresh, &chart).unwrap(), env.fixture.chart_a);

    // 옛 판은 다음 동기화 때 지운다.
    let charts = env._dir.path().join("charts");
    assert_eq!(dir_files(&charts).len(), 2);
    env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(dir_files(&charts).len(), 1);
    assert_eq!(read_all(&fresh, &chart).unwrap(), env.fixture.chart_a);
}

#[test]
fn tree_and_chart_reads_need_no_download() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();

    let names: Vec<_> = fs
        .readdir(fs.resolve(SONG).unwrap().ino)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    let linked = format!("{}.bme", sha(&env.fixture.chart_b));
    for want in ["_7a.bme", "bgm01.wav", "banner.png", "bga", linked.as_str()] {
        assert!(names.iter().any(|n| n == want), "{want} not in {names:?}");
    }

    assert_eq!(
        read_all(&fs, &format!("{SONG}/_7a.bme")).unwrap(),
        env.fixture.chart_a
    );
    assert_eq!(
        read_all(&fs, &format!("{SONG}/{linked}")).unwrap(),
        env.fixture.chart_b
    );
    assert_eq!(
        fs.resolve(&format!("{SONG}/bgm01.wav")).unwrap().size,
        50_000
    );

    let c = &env.state.counters;
    assert_eq!(
        c.play.load(Ordering::SeqCst) + c.pre_file.load(Ordering::SeqCst),
        0
    );
}

#[test]
fn personal_chart_shows_in_song_folder_without_upload() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let src = env._dir.path().join("my_another.bme");
    std::fs::write(&src, b"#TITLE mine\n#WAV01 bgm01.wav\n").unwrap();
    ebms_core::personal::add(&env.client.paths, &env.client.index, 1, &src).unwrap();
    std::fs::remove_file(&src).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();

    assert_eq!(
        read_all(&fs, &format!("{SONG}/my_another.bme")).unwrap(),
        b"#TITLE mine\n#WAV01 bgm01.wav\n"
    );
    let c = &env.state.counters;
    assert_eq!(
        c.play.load(Ordering::SeqCst) + c.pre_file.load(Ordering::SeqCst),
        0
    );

    // 트리를 다시 만들지 않고 그 곡만 다시 읽어도 바로 보이고, 곡 파일 ino는 그대로다.
    let bgm = fs.resolve(&format!("{SONG}/bgm01.wav")).map(|a| a.ino);
    let src2 = env._dir.path().join("second.bms");
    std::fs::write(&src2, b"#TITLE second\n").unwrap();
    ebms_core::personal::add(&env.client.paths, &env.client.index, 1, &src2).unwrap();
    fs.refresh_song(1);
    assert_eq!(
        read_all(&fs, &format!("{SONG}/second.bms")).unwrap(),
        b"#TITLE second\n"
    );
    assert_eq!(fs.resolve(&format!("{SONG}/bgm01.wav")).map(|a| a.ino), bgm);

    ebms_core::personal::remove(&env.client.paths, &env.client.index, 1, "my_another.bme").unwrap();
    fs.refresh_song(1);
    assert!(fs.resolve(&format!("{SONG}/my_another.bme")).is_none());
    // 곡 찾기용 목록은 메모리에 있다.
    assert!(fs.songs().iter().any(|s| s.song_id == 1 && s.dir == SONG));
}

#[test]
fn pre_files_alone_and_play_files_as_whole_song() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    let c = &env.state.counters;

    // 배너·프리뷰: 사전 API로 그 파일만, 티켓 없이
    for name in ["banner.png", "preview.ogg"] {
        assert_eq!(
            read_all(&fs, &format!("{SONG}/{name}")).unwrap(),
            env.want(name)
        );
    }
    assert_eq!(c.pre_file.load(Ordering::SeqCst), 2);
    assert_eq!(c.play.load(Ordering::SeqCst), 0);
    assert_eq!(env.state.server().tickets, 5);

    // 키음을 처음 열면 곡 zip 전체 (대소문자가 다른 이름도 같은 파일)
    assert_eq!(
        read_all(&fs, &format!("{SONG}/BGM01.WAV")).unwrap(),
        env.want("bgm01.wav")
    );
    assert_eq!(c.play.load(Ordering::SeqCst), 1);
    assert_eq!(env.state.server().tickets, 4);

    // 나머지 플레이 파일은 캐시에서
    for name in ["bgm02.wav", "bga/movie.mp4"] {
        assert_eq!(
            read_all(&fs, &format!("{SONG}/{name}")).unwrap(),
            env.want(name)
        );
    }
    assert_eq!(c.play.load(Ordering::SeqCst), 1);
    assert_eq!(c.pre_file.load(Ordering::SeqCst), 2);

    // 디버그용 파일 읽기 기록(색)
    let log = env.client.fetcher.access_log();
    let status = |name: &str| {
        let page = log.page(0, 100, None, name);
        assert_eq!(page.total, 1, "{name}");
        page.entries[0].status
    };
    assert_eq!(status("BGM01.WAV"), AccessStatus::Triggered);
    assert_eq!(status("bgm02.wav"), AccessStatus::Downloaded);
    assert_eq!(status("banner.png"), AccessStatus::Downloaded);

    // 디버그용 출처 기록: 프록시 MISS로 받았으니 홈서버
    let recent = env.client.fetcher.recent_downloads();
    assert_eq!(recent.len(), 1);
    assert_eq!(recent[0].source, DownloadSource::HomeServer);
    assert!(recent[0].error.is_none());
}

#[test]
fn proxy_cache_hit_is_recorded_as_vm_cache() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    env.state.server().cache_hit = true;
    read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap();
    let recent = env.client.fetcher.recent_downloads();
    assert_eq!(recent[0].source, DownloadSource::VmCache);
}

#[test]
fn async_read_returns_before_download_finishes() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    env.state.gate.hold_pre.store(true, Ordering::SeqCst);

    let read = |path: &str| {
        let attr = fs.resolve(&format!("{SONG}/{path}")).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        fs.read_async(
            attr.ino,
            0,
            attr.size as u32,
            Box::new(Trusted("test")),
            Box::new(move |r| tx.send(r).unwrap()),
        );
        rx
    };

    // 사전 파일 응답이 멈춰 있어도 호출은 바로 돌아오고 결과는 아직 없다.
    let preview = read("preview.ogg");
    assert!(
        preview.recv_timeout(Duration::from_millis(300)).is_err(),
        "should still be downloading"
    );
    // 그 사이 같은 스레드에서 다른 읽기는 그대로 끝난다.
    assert_eq!(
        read("_7a.bme").recv().unwrap().unwrap(),
        env.fixture.chart_a
    );

    env.state.gate.release.notify_one();
    assert_eq!(
        preview
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap(),
        env.want("preview.ogg")
    );
    // 받은 뒤에는 캐시에서 바로 끝난다.
    assert_eq!(
        read("preview.ogg").try_recv().unwrap().unwrap(),
        env.want("preview.ogg")
    );
}

/// 백업·인덱서처럼 구동기가 아닌 프로그램.
struct Indexer;

impl Caller for Indexer {
    fn name(&self) -> String {
        "indexer".into()
    }
    fn is_player(&self) -> bool {
        false
    }
}

#[test]
fn non_player_reads_never_download_the_song() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    let c = &env.state.counters;

    // 플레이 파일 16바이트만 읽어도 거절하고 티켓을 쓰지 않는다.
    let attr = fs.resolve(&format!("{SONG}/bga/movie.mp4")).unwrap();
    let err = fs.read(attr.ino, 0, 16, &Indexer).unwrap_err();
    assert!(matches!(err, Error::NotPlayer { .. }), "{err}");
    assert_eq!(c.play.load(Ordering::SeqCst), 0);
    assert_eq!(env.state.server().tickets, 5);

    // 사전 파일과 차트는 그대로 읽힌다.
    assert_eq!(
        read_all_as(&fs, &format!("{SONG}/banner.png"), &Indexer).unwrap(),
        env.want("banner.png")
    );

    // 구동기가 받은 뒤에는 캐시에서 누구나 읽는다.
    read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap();
    assert_eq!(
        read_all_as(&fs, &format!("{SONG}/bga/movie.mp4"), &Indexer).unwrap(),
        env.want("bga/movie.mp4")
    );
    assert_eq!(c.play.load(Ordering::SeqCst), 1);
    assert_eq!(env.state.server().tickets, 4);
}

#[test]
fn no_ticket_pauses_the_song_until_retry_after() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    env.state.server().tickets = 0;

    let path = format!("{SONG}/bgm01.wav");
    let err = read_all(&fs, &path).unwrap_err();
    assert!(matches!(err, Error::NoTicket { retry_after: 30 }), "{err}");
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 1);

    // Retry-After 동안은 서버에 다시 묻지 않는다. 사전 파일은 그대로 받는다.
    env.state.server().tickets = 5;
    let err = read_all(&fs, &format!("{SONG}/bgm02.wav")).unwrap_err();
    assert!(matches!(err, Error::NoTicket { .. }), "{err}");
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 1);
    assert_eq!(
        read_all(&fs, &format!("{SONG}/banner.png")).unwrap(),
        env.want("banner.png")
    );
}

/// 서버에 없는 곡. 대기 중이면 서버에 묻기 전에 거절되는지만 본다.
fn other_song() -> ebms_core::tree::SongInfo {
    let entry = FileEntry {
        path: "other.wav".into(),
        size: 10,
        offset: 0,
        comp_size: 10,
        crc32: "00000000".into(),
        method: 0,
        kind: FileKind::Play,
    };
    ebms_core::tree::SongInfo {
        song_id: 2,
        zip_size: 100,
        zip_sha256: "0".repeat(64),
        files: vec![Arc::new(entry)],
    }
}

#[test]
fn no_ticket_pauses_every_song_of_the_server_across_restart() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    env.state.server().tickets = 0;

    let err = read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap_err();
    assert!(matches!(err, Error::NoTicket { retry_after: 30 }), "{err}");
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 1);
    let page = env
        .client
        .fetcher
        .access_log()
        .page(0, 10, Some(AccessStatus::Refused), "bgm01");
    assert_eq!(page.total, 1);
    assert!(page.entries[0].error.is_some());

    // 티켓은 계정 단위라 다른 곡도 서버에 묻지 않는다.
    let err = env
        .rt
        .block_on(
            env.client
                .fetcher
                .ensure_song(&other_song(), "test", "test.bms"),
        )
        .unwrap_err();
    assert!(matches!(err, Error::NoTicket { .. }), "{err}");
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 1);

    // 다시 시작해도 대기가 이어진다.
    let mut opts = Options::new(&env.url, env._dir.path());
    opts.session = Some(KEY.to_string());
    let client = Client::open(&opts).unwrap();
    let fs = client.fs(env.rt.handle().clone()).unwrap();
    let err = read_all(&fs, &format!("{SONG}/bgm02.wav")).unwrap_err();
    assert!(matches!(err, Error::NoTicket { .. }), "{err}");
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 1);
}

#[test]
fn huge_retry_after_is_clamped_not_a_panic() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    {
        let mut server = env.state.server();
        server.tickets = 0;
        server.retry_after = u64::MAX.to_string();
    }
    let err = read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap_err();
    assert!(
        matches!(err, Error::NoTicket { retry_after: 3600 }),
        "{err}"
    );
    let err = read_all(&fs, &format!("{SONG}/bgm02.wav")).unwrap_err();
    assert!(
        matches!(err, Error::NoTicket { retry_after } if retry_after <= 3600),
        "{err}"
    );
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 1);
}

#[test]
fn interrupted_play_download_resumes_without_another_ticket() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    env.state.server().play_cuts = 2;

    assert_eq!(
        read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap(),
        env.want("bgm01.wav")
    );
    let c = &env.state.counters;
    assert_eq!(c.play.load(Ordering::SeqCst), 1);
    assert_eq!(c.play_resume.load(Ordering::SeqCst), 2);
    assert_eq!(env.state.server().tickets, 4);
    assert_eq!(
        read_all(&fs, &format!("{SONG}/bga/movie.mp4")).unwrap(),
        env.want("bga/movie.mp4")
    );
}

#[test]
fn play_download_gives_up_after_a_few_resumes() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    env.state.server().play_cuts = 100;

    let err = read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap_err();
    assert!(matches!(err, Error::Http(_)), "{err}");
    let c = &env.state.counters;
    assert_eq!(c.play.load(Ordering::SeqCst), 1);
    assert_eq!(c.play_resume.load(Ordering::SeqCst), 3);
}

#[test]
fn changed_song_on_server_is_an_error_not_wrong_bytes() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();

    // 매니페스트가 갱신되기 전에 서버 zip만 바뀐 상황
    let mut files = env.fixture.files.clone();
    files[1].1 = vec![0u8; 50_000];
    files[3].1 = vec![0u8; 5_000];
    env.state.server().songs.insert(1, song_zip(&files));

    assert!(matches!(
        read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap_err(),
        Error::Integrity(_)
    ));
    assert!(matches!(
        read_all(&fs, &format!("{SONG}/banner.png")).unwrap_err(),
        Error::Integrity(_)
    ));
}

/// 서버에서 곡 1을 같은 경로·크기, 다른 내용의 곡으로 바꾼다(DB 초기화 후 id 재사용 흉내).
fn replace_song_on_server(env: &Env) -> Vec<(&'static str, Vec<u8>)> {
    let mut files = env.fixture.files.clone();
    for (_, data) in files.iter_mut().skip(1) {
        data.iter_mut().for_each(|b| *b = b.wrapping_add(1));
    }
    let zip = song_zip(&files);
    let mut server = env.state.server();
    let mut manifest: Vec<SongManifest> = serde_json::from_slice(&server.manifests[&0]).unwrap();
    manifest[0].zip_size = zip.len() as u64;
    manifest[0].zip_sha256 = sha(&zip);
    manifest[0].files = entries(&zip);
    server
        .manifests
        .insert(0, serde_json::to_vec(&manifest).unwrap());
    server.songs.insert(1, zip);
    files
}

#[test]
fn reused_song_id_does_not_serve_old_cached_files() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    let path = format!("{SONG}/bgm01.wav");
    assert_eq!(read_all(&fs, &path).unwrap(), env.want("bgm01.wav"));
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 1);

    let files = replace_song_on_server(&env);
    env.rt.block_on(env.client.sync()).unwrap();
    // 동기화 때 옛 곡의 캐시를 지운다.
    assert_eq!(env.client.fetcher.cache().total().unwrap(), 0);
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    assert_eq!(read_all(&fs, &path).unwrap(), files[1].1);
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 2);
}

#[test]
fn removed_song_cache_is_dropped_on_sync() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap();
    let cache = env.client.fetcher.cache();
    let cached = cache.path(1, "bgm01.wav").unwrap();
    assert!(cached.exists());

    env.state.server().manifests.clear();
    env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(cache.total().unwrap(), 0);
    assert!(!cached.exists());
}

#[test]
fn truncated_cache_file_is_downloaded_again() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    let path = format!("{SONG}/bgm01.wav");
    read_all(&fs, &path).unwrap();

    // 정전으로 잘린 파일 흉내
    let cached = env.client.fetcher.cache().path(1, "bgm01.wav").unwrap();
    std::fs::write(&cached, b"").unwrap();
    assert_eq!(read_all(&fs, &path).unwrap(), env.want("bgm01.wav"));
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 2);
}

/// 브라우저 대신 로그인 주소를 열어 루프백 리다이렉트까지 따라간다.
fn fake_browser(url: &str) {
    let url = url.to_string();
    tokio::spawn(async move {
        let resp = reqwest::get(url).await.unwrap();
        assert_eq!(resp.status(), 200);
    });
}

#[test]
fn hub_serves_one_server_under_its_folder() {
    let rt = runtime();
    let (state_a, fixture) = server_state();
    let (state_b, _) = server_state();
    state_a.server().sessions.clear();
    state_b.server().sessions.clear();
    let url_a = spawn_server(&rt, state_a.clone());
    let url_b = spawn_server(&rt, state_b.clone());
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(AppDir::new(dir.path()), false, rt.handle().clone()).unwrap();
    assert!(hub.server().is_none());
    let banner = fixture
        .files
        .iter()
        .find(|(n, _)| *n == "banner.png")
        .unwrap();

    let a = rt.block_on(async {
        let a = hub.add(&url_a, Some("Server A")).await.unwrap();
        // 서버는 하나만 둔다.
        assert!(hub.add(&url_b, None).await.is_err(), "second server");
        assert!(hub.me().await.unwrap().is_none());
        let user = hub
            .login(Duration::from_secs(10), fake_browser)
            .await
            .unwrap();
        assert_eq!(user.display_name, "Tester");
        hub.sync().await;
        a
    });
    assert!(a.sync_status().last_ok_at.is_some());
    // 키체인 대신 서버 폴더의 session 파일에 저장됨
    assert!(hub.app_dir().server_dir(&a.entry).join("session").exists());

    let drive = hub.drive();
    let names: Vec<String> = drive
        .readdir(ebms_core::tree::ROOT)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["Server A"]);
    let path = format!("Server A/{SONG}/banner.png");
    assert_eq!(read_all(drive.as_ref(), &path).unwrap(), banner.1);

    let bgm = format!("Server A/{SONG}/bgm01.wav");
    assert_eq!(read_all(drive.as_ref(), &bgm).unwrap(), fixture.files[1].1);

    // 세션이 만료돼도 받아 둔 파일은 읽힌다.
    state_a.server().sessions.clear();
    rt.block_on(a.sync()).unwrap_err();
    assert!(a.api().needs_login());
    assert_eq!(read_all(drive.as_ref(), &path).unwrap(), banner.1);
    assert_eq!(read_all(drive.as_ref(), &bgm).unwrap(), fixture.files[1].1);

    // 캐시 사용량을 보여주고 비울 수 있다.
    let usage = a.usage().unwrap();
    assert!(usage.cache_bytes > 0);
    assert_eq!(usage.cache_limit, 5 << 30);
    assert!(
        usage.total_bytes > usage.cache_bytes,
        "index and charts count too"
    );
    let freed = rt.block_on(a.clear_cache()).unwrap();
    assert_eq!(freed, usage.cache_bytes);
    assert_eq!(a.usage().unwrap().cache_bytes, 0);
    let cache_dir = hub.app_dir().server_dir(&a.entry).join("cache");
    assert_eq!(std::fs::read_dir(&cache_dir).unwrap().count(), 0);

    // 빼면 드라이브와 설정에서 사라지고, 로컬 데이터는 남는다.
    let a_entry = a.entry.clone();
    drop(a);
    let a_dir = hub.app_dir().server_dir(&a_entry);
    rt.block_on(hub.remove(false)).unwrap();
    assert!(a_dir.join("index.sqlite").exists());
    assert!(hub.server().is_none());
    assert!(drive.resolve("Server A").is_none());
    assert!(
        AppDir::new(dir.path())
            .load_config()
            .unwrap()
            .server
            .is_none()
    );

    // 다른 서버로 바꾼다. 로컬 데이터 지우기를 고르면 서버 폴더가 사라진다.
    // (Windows는 열린 파일을 못 지우므로 서버를 놓아 준다.)
    let b = rt.block_on(hub.add(&url_b, Some("Server B"))).unwrap();
    assert!(drive.resolve("Server B").is_some());
    let b_dir = hub.app_dir().server_dir(&b.entry);
    drop(b);
    rt.block_on(hub.remove(true)).unwrap();
    assert!(!b_dir.exists());
    assert!(state_b.server().sessions.is_empty());

    // 다시 넣고 열면 그 서버가 남은 로컬 데이터와 함께 열린다.
    rt.block_on(hub.add(&url_a, Some("Server A"))).unwrap();
    drop(hub);
    let hub = Hub::open(AppDir::new(dir.path()), false, rt.handle().clone()).unwrap();
    assert_eq!(hub.server().unwrap().entry.name, "Server A");
    assert!(hub.drive().resolve(&format!("Server A/{SONG}")).is_some());
}

/// 서버처럼 `{song_id}/{경로}` 이름으로 사전 파일을 무압축으로 묶는다.
fn pre_chunk(song_id: u32, files: &[(&str, &[u8])]) -> Vec<u8> {
    let named: Vec<(String, &[u8])> = files
        .iter()
        .map(|(n, d)| (format!("{song_id}/{n}"), *d))
        .collect();
    let refs: Vec<(&str, &[u8])> = named.iter().map(|(n, d)| (n.as_str(), *d)).collect();
    make_zip(&refs, zip::CompressionMethod::Stored)
}

/// 사전 청크가 있는 서버.
fn setup_with_pre_chunk() -> Env {
    let env = setup(true);
    let chunk = pre_chunk(
        1,
        &[
            ("banner.png", &env.want("banner.png")),
            ("preview.ogg", &env.want("preview.ogg")),
        ],
    );
    let mut server = env.state.server();
    server.pre_chunks.insert(0, chunk);
    drop(server);
    env
}

#[test]
fn sync_downloads_pre_chunk_so_pre_files_need_no_download() {
    let env = setup_with_pre_chunk();
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.pre_chunks_updated, vec![0]);
    let c = &env.state.counters;
    assert_eq!(c.pre_chunk.load(Ordering::SeqCst), 1);

    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    for name in ["banner.png", "preview.ogg"] {
        assert_eq!(
            read_all_as(&fs, &format!("{SONG}/{name}"), &Indexer).unwrap(),
            env.want(name)
        );
    }
    assert_eq!(c.pre_file.load(Ordering::SeqCst), 0);
    assert_eq!(c.play.load(Ordering::SeqCst), 0);
    assert_eq!(env.client.fetcher.cache().total().unwrap(), 0);

    // 바뀌지 않으면 다시 받지 않는다
    assert!(!env.rt.block_on(env.client.sync()).unwrap().changed());
    assert_eq!(c.pre_chunk.load(Ordering::SeqCst), 1);

    // 서버에서 없어진 청크는 지운다
    env.state.server().pre_chunks.clear();
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.pre_chunks_removed, vec![0]);
    assert!(env.client.index.pre_files(1).unwrap().is_empty());
}

#[test]
fn pre_file_missing_from_chunk_falls_back_to_pre_api() {
    let env = setup_with_pre_chunk();
    // 청크의 배너가 매니페스트와 다르면(서버가 다시 만드는 중 등) 청크를 믿지 않는다.
    let chunk = pre_chunk(
        1,
        &[
            ("banner.png", b"stale"),
            ("preview.ogg", &env.want("preview.ogg")),
        ],
    );
    env.state.server().pre_chunks.insert(0, chunk);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();

    assert_eq!(
        read_all(&fs, &format!("{SONG}/banner.png")).unwrap(),
        env.want("banner.png")
    );
    assert_eq!(
        read_all(&fs, &format!("{SONG}/preview.ogg")).unwrap(),
        env.want("preview.ogg")
    );
    assert_eq!(env.state.counters.pre_file.load(Ordering::SeqCst), 1);
}

#[test]
fn unsupported_api_version_is_rejected() {
    let env = setup(true);
    env.state.server().api = ebms_core::API_VERSION - 1;
    assert!(matches!(
        env.rt.block_on(env.client.sync()),
        Err(Error::ApiVersion(v)) if v == ebms_core::API_VERSION - 1
    ));
    assert_eq!(env.state.counters.pre_hash.load(Ordering::SeqCst), 0);
}

#[test]
fn selected_difficulty_tables_sync_only_tagged_pre_chunks() {
    let env = setup_with_pre_chunk();
    {
        let mut server = env.state.server();
        server
            .pre_chunks
            .insert(1, pre_chunk(40, &[("banner.png", b"other")]));
        server.tables = json!({
            "tables": [
                {"id": 1, "name": "Insane", "symbol": "★", "url": "https://t.example/", "charts": 10,
                 "matched_charts": 1, "songs": 1, "fetched_at": 1},
                {"id": 2, "name": "Normal", "symbol": "☆", "url": "https://t.example/n", "charts": 5,
                 "matched_charts": 1, "songs": 1, "fetched_at": 1},
            ],
            "chunks": {"0": [1], "1": [2]},
        });
    }
    let tables = env.rt.block_on(env.client.api.pre_tables()).unwrap();
    assert_eq!(tables.tables.len(), 2);
    assert_eq!(
        tables.chunks_for(&[1, 2]).into_iter().collect::<Vec<_>>(),
        vec![0, 1]
    );

    let index = &env.client.index;
    assert_eq!(index.pre_tables().unwrap(), None);
    index.set_pre_tables(Some(&[2])).unwrap();
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.pre_chunks_updated, vec![1]);
    assert!(index.pre_files(1).unwrap().is_empty());
    assert_eq!(index.pre_files(40).unwrap().len(), 1);

    // 표를 바꾸면 새 표의 청크를 받고 빠진 청크는 로컬에서도 뺀다.
    index.set_pre_tables(Some(&[1])).unwrap();
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.pre_chunks_updated, vec![0]);
    assert_eq!(report.pre_chunks_removed, vec![1]);
    assert_eq!(index.pre_files(1).unwrap().len(), 2);
    assert!(index.pre_files(40).unwrap().is_empty());

    // 사전 청크를 받지 않은 곡은 구동기에 보이지 않는다(구동기가 차트를 해싱하지 않게).
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    assert!(fs.tree().resolve(SONG).is_some());
    index.set_pre_tables(Some(&[2])).unwrap();
    env.rt.block_on(env.client.sync()).unwrap();
    fs.reload().unwrap();
    assert!(fs.tree().resolve(SONG).is_none());
    assert_eq!(env.state.counters.pre_file.load(Ordering::SeqCst), 0);

    // 사용자가 고른 표의 곡은 사전 청크가 없어도 보인다.
    index
        .set_user_tables(&[ebms_core::table::UserTable {
            url: "https://t.example/u".into(),
            name: "U".into(),
            symbol: "u".into(),
            charts: 1,
            matched_charts: 1,
            songs: vec![1],
            bytes: 0,
            checked_at: 0,
        }])
        .unwrap();
    fs.reload().unwrap();
    assert!(fs.tree().resolve(SONG).is_some());
    index.set_user_tables(&[]).unwrap();

    // 전곡으로 돌리면 모두 받고 모든 곡이 보인다.
    index.set_pre_tables(None).unwrap();
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.pre_chunks_updated, vec![0]);
    fs.reload().unwrap();
    assert!(fs.tree().resolve(SONG).is_some());
    assert_eq!(env.state.counters.pre_chunk.load(Ordering::SeqCst), 4);
}

#[test]
fn pending_download_counts_only_missing_chunks_for_selected_tables() {
    let env = setup_with_pre_chunk();
    let other = pre_chunk(40, &[("banner.png", b"other")]);
    let (chart, pre0, pre1) = {
        let mut server = env.state.server();
        server.pre_chunks.insert(1, other);
        server.tables = json!({
            "tables": [{"id": 1, "name": "Insane", "symbol": "★"}, {"id": 2, "name": "Normal", "symbol": "☆"}],
            "chunks": {"0": [1], "1": [2]},
        });
        let chart: usize = server.chart_chunks.values().map(Vec::len).sum();
        (
            chart as u64,
            server.pre_chunks[&0].len() as u64,
            server.pre_chunks[&1].len() as u64,
        )
    };
    let p = env.rt.block_on(env.client.pending_download()).unwrap();
    assert_eq!(p.chart_bytes, chart);
    assert_eq!(p.pre_for(None), (pre0 + pre1, 2));
    assert_eq!(p.pre_for(Some(&[2])), (pre1, 1));
    assert_eq!(p.pre_for(Some(&[3])), (0, 0));

    // 받은 청크는 빼고 센다.
    env.client.index.set_pre_tables(Some(&[1])).unwrap();
    env.rt.block_on(env.client.sync()).unwrap();
    let p = env.rt.block_on(env.client.pending_download()).unwrap();
    assert_eq!((p.chart_bytes, p.chart_chunks), (0, 0));
    assert_eq!(p.pre_for(Some(&[1])), (0, 0));
    assert_eq!(p.pre_for(None), (pre1, 1));
}

/// Qwilight. 미리듣기 때도 키음·BGA를 모두 읽는다.
struct Qwilight;

impl Caller for Qwilight {
    fn name(&self) -> String {
        "Qwilight.exe".into()
    }
    fn is_player(&self) -> bool {
        true
    }
    fn is_qwilight(&self) -> bool {
        true
    }
}

#[test]
fn qwilight_preview_does_not_download_the_song() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    let c = &env.state.counters;

    // preview 음원을 읽은 직후의 키음·BGA 읽기는 받지 않는다.
    assert_eq!(
        read_all_as(&fs, &format!("{SONG}/preview.ogg"), &Qwilight).unwrap(),
        env.want("preview.ogg")
    );
    for path in ["bgm01.wav", "bga/movie.mp4"] {
        let err = read_all_as(&fs, &format!("{SONG}/{path}"), &Qwilight).unwrap_err();
        assert!(matches!(err, Error::PreviewOnly), "{err}");
    }
    assert_eq!(c.play.load(Ordering::SeqCst), 0);
    assert_eq!(env.state.server().tickets, 5);

    // 플레이를 시작하면 Qwilight가 같은 파일을 처음부터 다시 읽는다. 그때는 받는다.
    std::thread::sleep(ebms_core::preview::REPLAY);
    read_all_as(&fs, &format!("{SONG}/bgm01.wav"), &Qwilight).unwrap();
    assert_eq!(
        read_all_as(&fs, &format!("{SONG}/bga/movie.mp4"), &Qwilight).unwrap(),
        env.want("bga/movie.mp4")
    );
    assert_eq!(c.play.load(Ordering::SeqCst), 1);
    assert_eq!(env.state.server().tickets, 4);
}

#[test]
fn other_players_ignore_qwilight_preview_rule() {
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();

    // beatoraja 등은 preview를 읽은 직후 플레이를 시작해도 곡을 받는다.
    read_all(&fs, &format!("{SONG}/preview.ogg")).unwrap();
    read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap();
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 1);
}

/// 사용자가 고른 난이도표: 표는 클라이언트가 직접(세션키 없이) 읽고, 서버에는 해시만 보낸다.
/// 곡 받기는 구동기용 티켓 1개를 남기고, 받은 곡은 "항상 보관"한다.
#[test]
fn user_table_downloads_matched_songs_and_pins_them() {
    let rt = runtime();
    let (state, fixture) = server_state();
    state.server().sessions.clear();
    let url = spawn_server(&rt, state.clone());
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(AppDir::new(dir.path()), false, rt.handle().clone()).unwrap();
    let server = rt.block_on(async {
        let server = hub.add(&url, Some("S")).await.unwrap();
        hub.login(Duration::from_secs(10), fake_browser)
            .await
            .unwrap();
        hub.sync().await;
        server
    });

    let table = rt
        .block_on(server.add_user_table(&format!("{url}/table/index.html")))
        .unwrap();
    assert_eq!(table.name, "Test Table");
    assert_eq!((table.charts, table.matched_charts), (2, 1));
    assert_eq!(table.songs, vec![1]);
    assert_eq!(
        state.server().table_auth_headers,
        0,
        "session key must not go to the table host"
    );
    assert_eq!(
        state.server().matched_requests,
        vec![vec![sha(&fixture.chart_a)]]
    );
    assert_eq!(server.user_tables().unwrap(), vec![table.clone()]);

    // 티켓이 남길 1개뿐이면 받지 않고 기다린다.
    state.server().tickets = 1;
    let waiting = {
        let server = server.clone();
        rt.spawn(async move { server.download_tables().await })
    };
    rt.block_on(async {
        for _ in 0..100 {
            if server.table_download().waiting_until.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    assert!(server.table_download().running);
    assert!(server.table_download().waiting_until.is_some());
    assert_eq!(state.counters.play.load(Ordering::SeqCst), 0);
    server.stop_table_download();
    rt.block_on(waiting).unwrap().unwrap();
    assert!(!server.table_download().running);

    // 티켓이 있으면 받는다.
    state.server().tickets = 5;
    rt.block_on(server.download_tables()).unwrap();
    let st = server.table_download();
    assert_eq!((st.total, st.done, st.failed), (1, 1, 0));
    assert_eq!(state.counters.play.load(Ordering::SeqCst), 1);
    let usage = server.usage().unwrap();
    assert!(usage.cache_bytes > 0);

    // 고정된 곡은 캐시를 비워도 남는다. 표를 빼면 고정이 풀린다.
    assert_eq!(rt.block_on(server.clear_cache()).unwrap(), 0);
    let bgm = format!("S/{SONG}/bgm01.wav");
    assert_eq!(
        read_all(hub.drive().as_ref(), &bgm).unwrap(),
        fixture.files[1].1
    );
    assert_eq!(
        state.counters.play.load(Ordering::SeqCst),
        1,
        "no second download"
    );
    // 이미 받은 곡은 다시 받지 않는다.
    rt.block_on(server.download_tables()).unwrap();
    assert_eq!(server.table_download().total, 0);

    rt.block_on(server.remove_user_table(&table.url)).unwrap();
    assert!(server.user_tables().unwrap().is_empty());
    assert_eq!(
        rt.block_on(server.clear_cache()).unwrap(),
        usage.cache_bytes
    );
}

#[test]
fn selected_difficulty_tables_sync_only_matching_chart_chunks() {
    let env = setup_with_pre_chunk();
    {
        let mut server = env.state.server();
        let other = b"#TITLE Other\r\n".as_slice();
        let user = b"#TITLE User\r\n".as_slice();
        server
            .chart_chunks
            .insert(1, chart_chunk(&[(&format!("{}.bms", sha(other)), other)]));
        server
            .chart_chunks
            .insert(2, chart_chunk(&[(&format!("{}.bms", sha(user)), user)]));
        server.song_chunks.insert(7, 2);
        server.tables = json!({
            "tables": [{"id": 1, "name": "Insane", "symbol": "★"}, {"id": 2, "name": "Normal", "symbol": "☆"}],
            "chunks": {"0": [1], "1": [2]},
            "chart_layout": "pre",
        });
    }
    let index = &env.client.index;
    let p = env.rt.block_on(env.client.pending_download()).unwrap();
    let size = |id: u32| env.state.server().chart_chunks[&id].len() as u64;
    assert!(p.charts_by_pre);
    assert_eq!(p.chart_for(None), (size(0) + size(1) + size(2), 3));
    assert_eq!(p.chart_for(Some(&[2])), (size(1), 1));

    // 고른 표의 사전 청크와 같은 번호의 차트 청크만 받는다.
    index.set_pre_tables(Some(&[2])).unwrap();
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.chart_chunks_updated, vec![1]);

    // 사용자가 직접 고른 표의 곡이 든 차트 청크도 받는다.
    index
        .set_user_tables(&[ebms_core::table::UserTable {
            url: "https://t.example/u".into(),
            songs: vec![7],
            ..Default::default()
        }])
        .unwrap();
    let p = env.rt.block_on(env.client.pending_download()).unwrap();
    assert_eq!(p.chart_for(Some(&[2])), (size(2), 1));
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.chart_chunks_updated, vec![2]);

    // 표를 바꾸면 빠진 차트 청크는 로컬에서도 뺀다.
    index.set_pre_tables(Some(&[1])).unwrap();
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.chart_chunks_updated, vec![0]);
    assert_eq!(report.chart_chunks_removed, vec![1]);

    // 차트 청크를 사전 청크 번호로 묶지 않은 서버면 표를 골라도 차트 청크는 모두 받는다.
    env.state.server().tables["chart_layout"] = json!("legacy");
    let p = env.rt.block_on(env.client.pending_download()).unwrap();
    assert!(!p.charts_by_pre);
    assert_eq!(p.chart_for(Some(&[1])), (size(1), 1));
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.chart_chunks_updated, vec![1]);
}

#[test]
fn qwilight_preview_gate_opens_on_open() {
    // 다시 읽는 preview 음원은 Windows 캐시에서 나가 읽기가 오지 않는다. 열기만 알려도 게이트가 열린다.
    let env = setup(true);
    env.rt.block_on(env.client.sync()).unwrap();
    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    let preview = fs.resolve(&format!("{SONG}/preview.ogg")).unwrap();
    fs.opened(preview.ino, &Qwilight);
    let err = read_all_as(&fs, &format!("{SONG}/bgm01.wav"), &Qwilight).unwrap_err();
    assert!(matches!(err, Error::PreviewOnly), "{err}");
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 0);

    // 거절한 뒤 잠시 끊겼다 다른 키음을 읽으면 플레이 시작으로 보고 받는다(키음이 빠지지 않게).
    std::thread::sleep(ebms_core::preview::GAP + std::time::Duration::from_millis(50));
    assert_eq!(
        read_all_as(&fs, &format!("{SONG}/bga/movie.mp4"), &Qwilight).unwrap(),
        env.want("bga/movie.mp4")
    );
    assert_eq!(env.state.counters.play.load(Ordering::SeqCst), 1);
}

#[test]
fn changing_tables_during_sync_stops_old_scope_and_next_sync_follows_new() {
    let env = setup_with_pre_chunk();
    {
        let mut server = env.state.server();
        for (id, title) in [(1, "One"), (2, "Two")] {
            let chart = format!("#TITLE {title}\r\n").into_bytes();
            server.chart_chunks.insert(
                id,
                chart_chunk(&[(&format!("{}.bms", sha(&chart)), &chart)]),
            );
        }
        server
            .pre_chunks
            .insert(1, pre_chunk(40, &[("banner.png", b"other")]));
        server.tables = json!({
            "tables": [{"id": 1, "name": "Insane", "symbol": "★"}, {"id": 2, "name": "Normal", "symbol": "☆"}],
            "chunks": {"0": [1], "1": [2]},
            "chart_layout": "pre",
        });
        // 전곡으로 받기 시작한 뒤 첫 차트 청크를 받는 중에 표 2만 고른다.
        let index = env.client.index.clone();
        server.on_chart_download = Some(Box::new(move || {
            index.set_pre_tables(Some(&[2])).unwrap();
        }));
    }
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert!(report.interrupted);
    // 옛 범위(전곡)로 나머지를 받지 않고, 사전 청크도 받지 않는다.
    assert!(report.chart_chunks_updated.len() < 3, "{report:?}");
    assert!(report.pre_chunks_updated.is_empty());

    // 다시 동기화하면 새 범위(표 2 = 청크 1)만 남는다.
    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert!(!report.interrupted);
    let index = &env.client.index;
    let keys = |kind| {
        index
            .chunk_hashes(kind)
            .unwrap()
            .into_keys()
            .collect::<Vec<_>>()
    };
    assert_eq!(keys(ebms_core::index::ChunkKind::Chart), vec![1]);
    assert_eq!(keys(ebms_core::index::ChunkKind::Pre), vec![1]);
}

// ---- DB 불러오기 ----

fn gz(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

/// 목 서버의 청크·매니페스트를 서버 `db_export.py`와 같은 모양의 DB 폴더로 쓴다.
fn write_db_folder(env: &Env, dir: &std::path::Path) {
    let server = env.state.server();
    let mut index = json!({
        "format": 1, "api": ebms_core::API_VERSION, "created_at": 1_764_000_000,
        "server": {"name": "Offline", "url": env.url},
        "chart_layout": "legacy",
        "chart": {}, "pre": {}, "manifest": {},
        "tables": [{"id": 7, "name": "Table", "symbol": "★"}],
        "chunks": {"0": [7]},
        "song_chunks": {"1": 0},
        "sources": {},
        "tickets": {"max_tickets": 10, "refill_seconds": 30, "grant_seconds": 1800},
    });
    for (kind, chunks) in [("chart", &server.chart_chunks), ("pre", &server.pre_chunks)] {
        std::fs::create_dir_all(dir.join(kind)).unwrap();
        for (id, data) in chunks {
            let name = format!("{kind}/{kind}_{id:05}.zip");
            std::fs::write(dir.join(&name), data).unwrap();
            index[kind][id.to_string()] =
                json!({"sha256": sha(data), "size": data.len(), "file": name});
        }
    }
    std::fs::create_dir_all(dir.join("manifest")).unwrap();
    for (id, body) in &server.manifests {
        let name = format!("manifest/manifest_{id:05}.json.gz");
        let data = gz(body);
        std::fs::write(dir.join(&name), &data).unwrap();
        index["manifest"][id.to_string()] =
            json!({"sha256": sha(body), "size": data.len(), "file": name});
    }
    let size = server.songs[&1].len();
    let rows = json!([[sha(&env.fixture.chart_a), "0".repeat(32), 1, size]]);
    let body = serde_json::to_vec(&rows).unwrap();
    std::fs::write(dir.join("charts.x.json.gz"), gz(&body)).unwrap();
    index["charts"] = json!({"sha256": sha(&body), "size": body.len(), "file": "charts.x.json.gz"});
    std::fs::write(
        dir.join("ebms-db.json"),
        serde_json::to_vec(&index).unwrap(),
    )
    .unwrap();
}

#[test]
fn db_folder_syncs_without_server_and_play_falls_back_to_server() {
    let env = setup_with_pre_chunk();
    let db_dir = tempfile::tempdir().unwrap();
    write_db_folder(&env, db_dir.path());
    env.client.set_db_path(Some(db_dir.path().to_path_buf()));

    let report = env.rt.block_on(env.client.sync()).unwrap();
    assert_eq!(report.chart_chunks_updated, vec![0]);
    assert_eq!(report.pre_chunks_updated, vec![0]);
    let c = &env.state.counters;
    assert_eq!(
        c.chart_chunk.load(Ordering::SeqCst),
        0,
        "chart chunk came from the DB folder"
    );
    assert_eq!(c.manifest.load(Ordering::SeqCst), 0);
    assert_eq!(c.pre_chunk.load(Ordering::SeqCst), 0);

    let fs = env.client.fs(env.rt.handle().clone()).unwrap();
    assert_eq!(
        read_all(&fs, &format!("{SONG}/_7a.bme")).unwrap(),
        env.fixture.chart_a
    );
    assert_eq!(
        read_all_as(&fs, &format!("{SONG}/banner.png"), &Indexer).unwrap(),
        env.want("banner.png")
    );

    // DB 폴더를 지워도 사본으로 난이도표 맞추기·로컬 티켓을 쓴다
    drop(db_dir);
    let copy = env.client.db_copy().expect("db copy");
    let matched = copy.match_table(&[], &[sha(&env.fixture.chart_a)]).unwrap();
    assert_eq!(matched.songs.len(), 1);
    assert_eq!(matched.songs[0].id, 1);
    assert_eq!(copy.pre_tables().unwrap().chunks_for(&[7]), [0].into());
    let tickets = env.client.fetcher.local_tickets().expect("db mode");
    assert_eq!((tickets.available, tickets.max), (10, 10));

    // pixeldrain 패키지가 없는 곡은 서버(로그인돼 있음)에서 받는다
    assert_eq!(
        read_all(&fs, &format!("{SONG}/bgm01.wav")).unwrap(),
        env.want("bgm01.wav")
    );
    assert_eq!(c.play.load(Ordering::SeqCst), 1);
    assert_eq!(env.state.server().tickets, 4);

    // 서버에서 받기로 되돌리면 로컬 티켓은 없다
    env.client.set_db_path(None);
    assert!(env.client.fetcher.local_tickets().is_none());
}
