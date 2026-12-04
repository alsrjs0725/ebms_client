//! DB 불러오기: 서버가 내보낸 DB 폴더(서버 `db_export.py`)로 동기화한다.
//!
//! ```text
//! <DB 폴더>/ebms-db.json                     목차 (청크 해시·크기·파일, 난이도표 태그, 곡→청크, pixeldrain 링크, 티켓 규칙)
//! <DB 폴더>/chart/chart_00001.<sha16>.zip     차트 청크 (서버 /api/pre/chart/{id}와 같은 바이트)
//! <DB 폴더>/pre/pre_00001.<sha16>.zip         사전 청크
//! <DB 폴더>/manifest/manifest_00001.<sha16>.json.gz  매니페스트 청크 (해시는 푼 JSON의 sha256)
//! <DB 폴더>/charts.<sha16>.json.gz           [[차트 sha256, md5, 곡 id, 곡 zip 크기], ...]
//! ```
//!
//! 청크는 서버에서 받을 때와 같은 바이트라 [`crate::sync`]가 그대로 쓴다. 동기화가 끝나면 목차와 차트 목록을
//! 서버 데이터 폴더의 `db/`에 복사해 둔다([`Paths::db_copy`]). DB 폴더를 지워도 곡의 pixeldrain 링크,
//! 티켓 규칙([`LocalTickets`]), 난이도표 맞추기를 계속 쓴다.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::{
    ChunkSize, ChunkSizes, DifficultyTable, MatchedSong, PixeldrainPackage, PreTables, TableMatch,
};
use crate::manifest::SongManifest;
use crate::paths::Paths;
use crate::{Error, Result};

pub const INDEX_NAME: &str = "ebms-db.json";
/// 읽을 수 있는 목차 형식
pub const FORMAT: u32 = 1;
/// 사본의 차트 목록 이름
const CHARTS_COPY: &str = "charts.json.gz";
/// 매니페스트 한 청크의 최대 크기(풀었을 때, 서버 API와 같음)
const MAX_MANIFEST: u64 = 512 << 20;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DbServer {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DbFile {
    pub sha256: String,
    pub size: u64,
    pub file: String,
}

/// 서버 없이 받을 때 쓰는 전역 티켓 규칙(서버 `quota.py`와 같은 뜻).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketRules {
    pub max_tickets: u32,
    pub refill_seconds: u64,
    pub grant_seconds: u64,
}

impl Default for TicketRules {
    fn default() -> Self {
        Self {
            max_tickets: 10,
            refill_seconds: 30,
            grant_seconds: 1800,
        }
    }
}

/// `ebms-db.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DbIndex {
    pub format: u32,
    pub api: u32,
    pub created_at: i64,
    pub server: DbServer,
    #[serde(default)]
    pub chart_layout: Option<String>,
    pub chart: BTreeMap<String, DbFile>,
    pub pre: BTreeMap<String, DbFile>,
    pub manifest: BTreeMap<String, DbFile>,
    pub charts: DbFile,
    #[serde(default)]
    pub tables: Vec<DifficultyTable>,
    #[serde(default)]
    pub chunks: BTreeMap<String, Vec<u32>>,
    #[serde(default)]
    pub song_chunks: BTreeMap<String, u32>,
    #[serde(default)]
    pub sources: BTreeMap<String, Vec<PixeldrainSource>>,
    #[serde(default)]
    pub tickets: TicketRules,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PixeldrainSource {
    pub name: String,
    pub size: u64,
    pub url: String,
}

/// 설정 창에 보여줄 DB 정보.
#[derive(Clone, Debug, Serialize)]
pub struct DbInfo {
    pub path: String,
    pub created_at: i64,
    pub server_name: String,
    pub server_url: String,
    pub bytes: u64,
}

fn keyed<T: Clone>(map: &BTreeMap<String, T>, what: &str) -> Result<BTreeMap<u32, T>> {
    map.iter()
        .map(|(k, v)| {
            k.parse()
                .map(|k| (k, v.clone()))
                .map_err(|_| Error::Other(format!("bad {what} id {k:?} in {INDEX_NAME}")))
        })
        .collect()
}

/// DB 폴더(또는 서버 데이터 폴더의 사본).
#[derive(Clone, Debug)]
pub struct DbFolder {
    root: PathBuf,
    pub index: DbIndex,
}

impl DbFolder {
    /// 폴더의 목차를 읽는다. `ebms-db.json` 파일 자체를 골라도 된다.
    pub fn open(path: &Path) -> Result<Self> {
        let root = if path.is_file() {
            path.parent().unwrap_or(Path::new(".")).to_path_buf()
        } else {
            path.to_path_buf()
        };
        let text = std::fs::read(root.join(INDEX_NAME)).map_err(|e| {
            Error::Config(format!(
                "{} is not an EBMS DB folder ({INDEX_NAME}: {e})",
                root.display()
            ))
        })?;
        let index: DbIndex = serde_json::from_slice(&text)?;
        if index.format != FORMAT {
            return Err(Error::Config(format!(
                "unsupported EBMS DB format {} (this client reads {FORMAT}). update the client",
                index.format
            )));
        }
        if index.api != crate::API_VERSION {
            return Err(Error::ApiVersion(index.api));
        }
        Ok(Self { root, index })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn info(&self) -> DbInfo {
        let i = &self.index;
        let bytes = i.charts.size
            + [&i.chart, &i.pre, &i.manifest]
                .iter()
                .flat_map(|m| m.values())
                .map(|f| f.size)
                .sum::<u64>();
        DbInfo {
            path: self.root.display().to_string(),
            created_at: i.created_at,
            server_name: i.server.name.clone(),
            server_url: i.server.url.clone(),
            bytes,
        }
    }

    fn hashes(map: &BTreeMap<String, DbFile>, what: &str) -> Result<BTreeMap<u32, String>> {
        Ok(keyed(map, what)?
            .into_iter()
            .map(|(k, v)| (k, v.sha256))
            .collect())
    }

    pub fn chart_hash(&self) -> Result<BTreeMap<u32, String>> {
        Self::hashes(&self.index.chart, "chart chunk")
    }

    pub fn pre_hash(&self) -> Result<BTreeMap<u32, String>> {
        Self::hashes(&self.index.pre, "pre chunk")
    }

    pub fn manifest_hash(&self) -> Result<BTreeMap<u32, String>> {
        Self::hashes(&self.index.manifest, "manifest chunk")
    }

    pub fn chunk_sizes(&self) -> Result<ChunkSizes> {
        let sizes = |map: &BTreeMap<String, DbFile>, what| -> Result<_> {
            Ok(keyed(map, what)?
                .into_iter()
                .map(|(k, v)| {
                    (
                        k,
                        ChunkSize {
                            sha256: v.sha256,
                            size: v.size,
                        },
                    )
                })
                .collect())
        };
        Ok(ChunkSizes {
            chart: sizes(&self.index.chart, "chart chunk")?,
            asset: sizes(&self.index.pre, "pre chunk")?,
        })
    }

    pub fn pre_tables(&self) -> Result<PreTables> {
        Ok(PreTables {
            tables: self.index.tables.clone(),
            chunks: keyed(&self.index.chunks, "pre chunk")?,
            charts_by_pre: self.index.chart_layout.as_deref() == Some("pre"),
        })
    }

    pub fn song_chunks(&self, songs: &[u32]) -> Result<BTreeMap<u32, u32>> {
        let all = keyed(&self.index.song_chunks, "song")?;
        Ok(songs
            .iter()
            .filter_map(|id| all.get(id).map(|c| (*id, *c)))
            .collect())
    }

    /// 곡을 받을 수 있는 pixeldrain 패키지(겹치는 차트가 많은 순).
    pub fn sources(&self) -> HashMap<u32, Vec<PixeldrainPackage>> {
        self.index
            .sources
            .iter()
            .filter_map(|(k, v)| {
                let id = k.parse().ok()?;
                let pkgs = v
                    .iter()
                    .map(|s| PixeldrainPackage {
                        name: s.name.clone(),
                        size: s.size,
                        url: s.url.clone(),
                    })
                    .collect();
                Some((id, pkgs))
            })
            .collect()
    }

    fn file(&self, entry: &DbFile) -> Result<PathBuf> {
        // 목차는 남이 만든 파일일 수 있다. 폴더 밖을 가리키지 않게 한다.
        let rel = Path::new(&entry.file);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(Error::Integrity(format!(
                "bad file path in {INDEX_NAME}: {}",
                entry.file
            )));
        }
        Ok(self.root.join(rel))
    }

    fn entry<'a>(map: &'a BTreeMap<String, DbFile>, id: u32, what: &str) -> Result<&'a DbFile> {
        map.get(&id.to_string())
            .ok_or_else(|| Error::Other(format!("{what} {id} not in {INDEX_NAME}")))
    }

    /// 매니페스트 청크를 읽어 푼 JSON의 sha256과 함께 돌려준다.
    pub fn manifest(&self, chunk_id: u32) -> Result<(String, Vec<SongManifest>)> {
        let entry = Self::entry(&self.index.manifest, chunk_id, "manifest chunk")?;
        let body = gunzip(&std::fs::read(self.file(entry)?)?)?;
        Ok((crate::sha256_hex(&body), serde_json::from_slice(&body)?))
    }

    /// 차트·사전 청크를 `dest`에 복사하고 sha256을 돌려준다.
    pub fn copy_chunk(&self, pre: bool, chunk_id: u32, dest: &Path) -> Result<String> {
        let (map, what) = if pre {
            (&self.index.pre, "pre chunk")
        } else {
            (&self.index.chart, "chart chunk")
        };
        let src = self.file(Self::entry(map, chunk_id, what)?)?;
        copy_hashed(&src, dest)
    }

    /// 사용자가 고른 난이도표의 해시에 맞는 곡(서버 `POST /api/tables/match`와 같은 결과).
    pub fn match_table(&self, md5: &[String], sha256: &[String]) -> Result<TableMatch> {
        let rows = self.chart_rows()?;
        let md5: HashSet<String> = md5.iter().map(|h| h.to_ascii_lowercase()).collect();
        let sha: HashSet<String> = sha256.iter().map(|h| h.to_ascii_lowercase()).collect();
        let mut songs = BTreeMap::new();
        let (mut matched_md5, mut matched_sha256) = (Vec::new(), Vec::new());
        for row in rows {
            let by_sha = sha.contains(&row.0);
            let by_md5 = md5.contains(&row.1);
            if by_sha {
                matched_sha256.push(row.0.clone());
            }
            if by_md5 {
                matched_md5.push(row.1.clone());
            }
            if by_sha || by_md5 {
                songs.insert(row.2, row.3);
            }
        }
        matched_md5.sort();
        matched_md5.dedup();
        matched_sha256.sort();
        matched_sha256.dedup();
        Ok(TableMatch {
            songs: songs
                .into_iter()
                .map(|(id, size)| MatchedSong { id, size })
                .collect(),
            matched_md5,
            matched_sha256,
        })
    }

    fn charts_path(&self) -> Result<PathBuf> {
        let copy = self.root.join(CHARTS_COPY);
        if copy.is_file() {
            return Ok(copy);
        }
        self.file(&self.index.charts)
    }

    fn chart_rows(&self) -> Result<Vec<(String, String, u32, u64)>> {
        let body = gunzip(&std::fs::read(self.charts_path()?)?)?;
        Ok(serde_json::from_slice(&body)?)
    }

    /// 목차와 차트 목록을 서버 데이터 폴더의 `db/`에 복사한다(동기화를 마친 뒤).
    pub fn save_copy(&self, paths: &Paths) -> Result<()> {
        let dir = paths.db_copy();
        std::fs::create_dir_all(&dir)?;
        let charts = self.charts_path()?;
        let tmp = dir.join(format!("{CHARTS_COPY}.tmp"));
        let got = copy_hashed_gz(&charts, &tmp)?;
        if got != self.index.charts.sha256 {
            let _ = std::fs::remove_file(&tmp);
            return Err(Error::Integrity(format!(
                "{}: expected {}, got {got}",
                charts.display(),
                self.index.charts.sha256
            )));
        }
        std::fs::rename(&tmp, dir.join(CHARTS_COPY))?;
        let tmp = dir.join(format!("{INDEX_NAME}.tmp"));
        std::fs::write(&tmp, serde_json::to_vec(&self.index)?)?;
        std::fs::rename(&tmp, dir.join(INDEX_NAME))?;
        Ok(())
    }

    /// 서버 데이터 폴더의 사본. 아직 DB로 동기화한 적이 없으면 None.
    pub fn open_copy(paths: &Paths) -> Option<Self> {
        let dir = paths.db_copy();
        if !dir.join(INDEX_NAME).is_file() {
            return None;
        }
        Self::open(&dir)
            .inspect_err(|e| tracing::warn!(%e, "local DB copy unreadable"))
            .ok()
    }
}

fn gunzip(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data)
        .take(MAX_MANIFEST + 1)
        .read_to_end(&mut out)?;
    if out.len() as u64 > MAX_MANIFEST {
        return Err(Error::Integrity("gzip body too large".into()));
    }
    Ok(out)
}

fn copy_hashed(src: &Path, dest: &Path) -> Result<String> {
    let mut input = std::fs::File::open(src)?;
    let mut output = std::fs::File::create(dest)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        std::io::Write::write_all(&mut output, &buf[..n])?;
    }
    output.sync_all()?;
    Ok(hex::encode(hasher.finalize()))
}

/// gzip 파일을 그대로 복사하고, 푼 내용의 sha256을 돌려준다.
fn copy_hashed_gz(src: &Path, dest: &Path) -> Result<String> {
    let data = std::fs::read(src)?;
    let body = gunzip(&data)?;
    std::fs::write(dest, &data)?;
    Ok(crate::sha256_hex(&body))
}

// ---- 로컬 티켓 ----

/// 서버 없이(DB 모드) pixeldrain으로 받을 때 쓰는 티켓. 곡 탐색 중 오인식으로 곡을 너무 많이 받지 않게 한다.
/// 서버와 같이 `min(최대, 저장값 + 경과초 / 리필초)`이고, 받은 곡은 `grant_seconds` 동안 다시 쓰지 않는다.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LocalTickets {
    /// 마지막으로 셈한 때의 티켓 수(소수 포함)
    tokens: f64,
    /// 그 시각(unix 초). 0이면 처음(가득 찬 상태)
    at: i64,
    /// 곡 id → 티켓을 쓴 시각
    #[serde(default)]
    granted: BTreeMap<u32, i64>,
}

/// 설정 창에 보여줄 로컬 티켓.
#[derive(Clone, Debug, Serialize)]
pub struct LocalTicketStatus {
    pub available: u32,
    pub max: u32,
    pub refill_seconds: u64,
    pub next_refill_in: Option<u64>,
}

impl LocalTickets {
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) {
        if let Err(e) = serde_json::to_vec(self)
            .map_err(Error::from)
            .and_then(|b| std::fs::write(path, b).map_err(Error::from))
        {
            tracing::warn!(%e, "could not save local tickets");
        }
    }

    fn tokens(&self, rules: &TicketRules, now: i64) -> f64 {
        let max = rules.max_tickets as f64;
        if self.at == 0 {
            return max;
        }
        let elapsed = (now - self.at).max(0) as f64;
        (self.tokens + elapsed / rules.refill_seconds.max(1) as f64).min(max)
    }

    pub fn status(&self, rules: &TicketRules, now: i64) -> LocalTicketStatus {
        let tokens = self.tokens(rules, now);
        let available = tokens.floor() as u32;
        let next_refill_in =
            (available < rules.max_tickets).then(|| secs_until_next(tokens, rules));
        LocalTicketStatus {
            available,
            max: rules.max_tickets,
            refill_seconds: rules.refill_seconds,
            next_refill_in,
        }
    }

    /// 곡 하나에 티켓을 쓴다. 같은 곡을 grant 안에 다시 받으면 쓰지 않는다. 없으면 기다릴 초를 담은 `NoTicket`.
    pub fn charge(&mut self, rules: &TicketRules, song_id: u32, now: i64) -> Result<bool> {
        self.granted
            .retain(|_, at| now - *at < rules.grant_seconds as i64);
        if self.granted.contains_key(&song_id) {
            return Ok(false);
        }
        let tokens = self.tokens(rules, now);
        if tokens < 1.0 {
            let wait = secs_until_next(tokens, rules);
            return Err(Error::NoTicket {
                retry_after: wait.max(1),
            });
        }
        self.tokens = tokens - 1.0;
        self.at = now;
        self.granted.insert(song_id, now);
        Ok(true)
    }
}

/// 다음 티켓이 찰 때까지(초). 소수 오차로 1초 늘지 않게 조금 깎는다.
fn secs_until_next(tokens: f64, rules: &TicketRules) -> u64 {
    ((1.0 - tokens.fract()) * rules.refill_seconds.max(1) as f64 - 1e-6)
        .ceil()
        .max(1.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_tickets_refill_and_grant() {
        let rules = TicketRules {
            max_tickets: 2,
            refill_seconds: 30,
            grant_seconds: 100,
        };
        let mut t = LocalTickets::default();
        assert_eq!(t.status(&rules, 1000).available, 2);
        assert!(t.charge(&rules, 1, 1000).unwrap());
        // 같은 곡은 grant 안에서 다시 쓰지 않음
        assert!(!t.charge(&rules, 1, 1001).unwrap());
        assert!(t.charge(&rules, 2, 1000).unwrap());
        match t.charge(&rules, 3, 1010) {
            Err(Error::NoTicket { retry_after }) => assert_eq!(retry_after, 20),
            other => panic!("{other:?}"),
        }
        assert!(t.charge(&rules, 3, 1030).unwrap());
        // grant가 지나면 다시 씀
        assert_eq!(t.status(&rules, 1200).available, 2);
        assert!(t.charge(&rules, 1, 1200).unwrap());
    }

    #[test]
    fn rejects_paths_outside_folder() {
        let dir = tempfile::tempdir().unwrap();
        let db = DbFolder {
            root: dir.path().to_path_buf(),
            index: serde_json::from_value(serde_json::json!({
                "format": 1, "api": crate::API_VERSION, "created_at": 0,
                "server": {"name": "x", "url": "https://x"},
                "chart": {"1": {"sha256": "a", "size": 1, "file": "../evil.zip"}},
                "pre": {}, "manifest": {},
                "charts": {"sha256": "a", "size": 1, "file": "charts.json.gz"},
            }))
            .unwrap(),
        };
        let dest = dir.path().join("out");
        assert!(matches!(
            db.copy_chunk(false, 1, &dest),
            Err(Error::Integrity(_))
        ));
    }
}
