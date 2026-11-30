//! pixeldrain(gingerrush 패키지)에서 곡 받기.
//!
//! 서버는 곡 차트와 겹치는 gingerrush 패키지(7z)의 pixeldrain 링크를 알려준다([`crate::api::SongSource`]).
//! pixeldrain 무료 다운로드는 IP마다 최근 24시간 약 6GB까지 제 속도이고 넘으면 연결당 1MiB/s로 느려진다.
//! 남은 양은 무인증 `GET /api/misc/rate_limits`가 이 PC의 IP 기준으로 알려주므로(다른 프로그램이 쓴 양 포함)
//! 곡을 받기 전에 묻고, 곡 크기보다 여유 있게 남았을 때만 쓴다.
//!
//! gingerrush 패키지와 EBMS 곡 zip은 내용이 다를 수 있다(EBMS는 폴더 단위로 정리·패치하고 원본 바이트를 보존).
//! 그래서 7z를 그대로 쓰지 않고 매니페스트에 있는 파일만 크기·CRC가 같을 때 캐시에 넣는다.
//! 플레이 파일이 하나라도 모자라면 호출한 쪽이 서버에서 곡 zip을 받는다([`crate::fetch`]).
//!
//! 세션키가 pixeldrain으로 새지 않도록 서버 API와 다른 HTTP 클라이언트를 쓴다.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tracing::warn;

use crate::cache::Cache;
use crate::manifest::FileEntry;
use crate::tree::SongInfo;
use crate::{Error, Result};

const RATE_LIMITS_URL: &str = "https://pixeldrain.net/api/misc/rate_limits";
/// 받을 링크로 인정하는 주소. 서버가 다른 곳을 알려주면 쓰지 않는다.
const ALLOWED_PREFIXES: [&str; 2] = ["https://pixeldrain.net/", "https://pixeldrain.com/"];
/// 남은 양이 패키지 크기보다 이만큼 더 있어야 쓴다. 사용량 갱신이 늦거나 다른 프로그램이 같이 받는 경우의 여유.
pub const QUOTA_MARGIN: u64 = 300 << 20;
/// 7z 파일의 첫 6바이트
const SEVEN_Z_MAGIC: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
/// 이 속도(바이트/초)보다 느리게 받을 만큼 시간이 지나면 멈추고 서버에서 받는다(감속된 1MiB/s 수준).
const MIN_RATE: u64 = 1 << 20;

/// `rate_limits` 응답에서 쓰는 값.
#[derive(Debug, Deserialize)]
struct RateLimits {
    /// 0이 아니면 이미 감속 중
    #[serde(default)]
    speed_limit: u64,
    transfer_limit: u64,
    transfer_limit_used: u64,
}

pub struct Pixeldrain {
    http: reqwest::Client,
    rate_limits_url: String,
    /// 이 PC에서 지금 받는 중인 바이트(아직 pixeldrain 사용량에 다 잡히지 않았을 수 있음)
    in_flight: AtomicU64,
}

impl Pixeldrain {
    pub fn new() -> Result<Self> {
        Self::with_rate_limits_url(RATE_LIMITS_URL)
    }

    pub fn with_rate_limits_url(url: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("ebms-client/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            http,
            rate_limits_url: url.to_string(),
            in_flight: AtomicU64::new(0),
        })
    }

    /// 제 속도로 더 받을 수 있는 바이트. 이미 감속 중이면 0.
    pub async fn remaining(&self) -> Result<u64> {
        let resp = self
            .http
            .get(&self.rate_limits_url)
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?;
        let limits: RateLimits = resp.json().await?;
        if limits.speed_limit > 0 {
            return Ok(0);
        }
        Ok(limits
            .transfer_limit
            .saturating_sub(limits.transfer_limit_used)
            .saturating_sub(self.in_flight.load(Ordering::SeqCst)))
    }

    /// 패키지를 받을 만큼 할당량이 남았는지.
    pub async fn has_quota(&self, size: u64) -> bool {
        match self.remaining().await {
            Ok(left) => left >= size.saturating_add(QUOTA_MARGIN),
            Err(e) => {
                warn!(%e, "pixeldrain rate limit check failed");
                false
            }
        }
    }

    /// 7z 패키지를 `dest`에 받는다. `size`(색인의 크기)보다 크거나 7z가 아니거나 감속 수준으로 느리면 실패.
    pub async fn download(&self, url: &str, size: u64, dest: &Path) -> Result<()> {
        if !allowed_url(url) {
            return Err(Error::Other(format!("not a pixeldrain url: {url}")));
        }
        self.in_flight.fetch_add(size, Ordering::SeqCst);
        let result = self.download_inner(url, size, dest).await;
        self.in_flight.fetch_sub(size, Ordering::SeqCst);
        result
    }

    async fn download_inner(&self, url: &str, size: u64, dest: &Path) -> Result<()> {
        let deadline = Duration::from_secs(60 + size / MIN_RATE);
        let started = Instant::now();
        let resp = self.http.get(url).send().await?;
        let resp = resp.error_for_status()?;
        if resp.content_length().is_some_and(|n| n != size) {
            return Err(Error::Integrity(format!(
                "{url}: size {:?} != {size}",
                resp.content_length()
            )));
        }
        let mut file = tokio::fs::File::create(dest).await?;
        let mut stream = resp.bytes_stream();
        let mut written = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if written < SEVEN_Z_MAGIC.len() as u64 {
                // 캡차 페이지 등 7z가 아닌 응답은 바로 멈춘다.
                let start = written as usize;
                let n = (SEVEN_Z_MAGIC.len() - start).min(chunk.len());
                if chunk[..n] != SEVEN_Z_MAGIC[start..start + n] {
                    return Err(Error::Integrity(format!("{url}: not a 7z file")));
                }
            }
            written += chunk.len() as u64;
            if written > size {
                return Err(Error::Integrity(format!("{url}: larger than {size} bytes")));
            }
            if started.elapsed() > deadline {
                return Err(Error::Other(format!("{url}: too slow (throttled?)")));
            }
            file.write_all(&chunk).await?;
        }
        if written != size {
            return Err(Error::Integrity(format!(
                "{url}: got {written} of {size} bytes"
            )));
        }
        file.flush().await?;
        Ok(())
    }
}

fn allowed_url(url: &str) -> bool {
    ALLOWED_PREFIXES.iter().any(|p| url.starts_with(p))
}

fn normalize(name: &str) -> String {
    name.replace('\\', "/")
        .trim_start_matches('/')
        .to_lowercase()
}

/// 7z 안 경로에서 곡 폴더(매니페스트 경로의 기준)가 되는 앞부분을 고른다.
/// 앞부분을 떼었을 때 매니페스트 경로와 가장 많이 맞는 것. 맞는 것이 없으면 None.
fn song_prefix<'a>(
    names: impl Iterator<Item = &'a str>,
    manifest: &HashMap<String, &FileEntry>,
) -> Option<String> {
    let mut votes: HashMap<String, usize> = HashMap::new();
    for name in names {
        let name = normalize(name);
        let mut start = 0;
        loop {
            if manifest.contains_key(&name[start..]) {
                *votes.entry(name[..start].to_string()).or_default() += 1;
            }
            match name[start..].find('/') {
                Some(i) => start += i + 1,
                None => break,
            }
        }
    }
    votes
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.len().cmp(&a.0.len())))
        .map(|(prefix, _)| prefix)
}

/// 7z 패키지에서 매니페스트의 파일 중 크기·CRC가 같은 것만 캐시에 넣는다. 넣은 파일 수.
/// 경로는 대소문자를 가리지 않고 맞춘다(패키지와 EBMS의 폴더 이름이 다를 수 있어 앞 폴더는 떼고 맞춘다).
pub fn extract_package(cache: &Cache, song: &SongInfo, path: &Path) -> Result<usize> {
    let seven = |e: sevenz_rust2::Error| Error::Other(format!("7z: {e}"));
    let file = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut reader =
        sevenz_rust2::ArchiveReader::new(file, sevenz_rust2::Password::empty()).map_err(seven)?;
    let manifest: HashMap<String, &FileEntry> = song
        .files
        .iter()
        .rev() // 대소문자만 다른 경로가 있으면 앞의 것
        .map(|e| (e.path.to_lowercase(), &**e))
        .collect();
    let prefix = song_prefix(
        reader
            .archive()
            .files
            .iter()
            .filter(|f| !f.is_directory())
            .map(|f| f.name()),
        &manifest,
    );
    let Some(prefix) = prefix else {
        return Ok(0);
    };
    let mut put = 0;
    reader
        .for_each_entries(|entry, data| {
            if entry.is_directory() {
                return Ok(true);
            }
            let name = normalize(entry.name());
            let Some(rel) = name.strip_prefix(&prefix) else {
                return Ok(true);
            };
            let Some(&want) = manifest.get(rel) else {
                return Ok(true);
            };
            if cache.contains(song.song_id, &want.path, want.size) || entry.size() != want.size {
                return Ok(true);
            }
            let mut buf = Vec::with_capacity(want.size as usize);
            data.take(want.size + 1).read_to_end(&mut buf)?;
            let crc_ok = want
                .crc32_value()
                .is_some_and(|crc| crc32fast::hash(&buf) == crc);
            if buf.len() as u64 != want.size || !crc_ok {
                return Ok(true);
            }
            if let Err(e) = cache.put(song.song_id, &song.zip_sha256, &want.path, &buf) {
                warn!(song_id = song.song_id, path = want.path, %e, "cache put failed");
                return Ok(true);
            }
            put += 1;
            Ok(true)
        })
        .map_err(seven)?;
    Ok(put)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str) -> FileEntry {
        FileEntry {
            path: path.into(),
            size: 1,
            offset: 0,
            comp_size: 1,
            crc32: String::new(),
            method: 0,
            kind: Default::default(),
        }
    }

    #[test]
    fn prefix_picks_the_folder_matching_most_files() {
        let a = entry("a.bms");
        let b = entry("snd/b.wav");
        let manifest: HashMap<String, &FileEntry> =
            [("a.bms".to_string(), &a), ("snd/b.wav".to_string(), &b)].into();
        let names = [
            "Pack/Song/A.bms",
            "Pack\\Song\\snd\\b.WAV",
            "Pack/other/a.bms",
            "readme.txt",
        ];
        assert_eq!(
            song_prefix(names.into_iter(), &manifest).as_deref(),
            Some("pack/song/")
        );
        let names = ["a.bms", "snd/b.wav"];
        assert_eq!(
            song_prefix(names.into_iter(), &manifest).as_deref(),
            Some("")
        );
        assert_eq!(song_prefix(["x.txt"].into_iter(), &manifest), None);
    }

    fn file(path: &str, data: &[u8], kind: crate::manifest::FileKind) -> std::sync::Arc<FileEntry> {
        std::sync::Arc::new(FileEntry {
            path: path.into(),
            size: data.len() as u64,
            offset: 0,
            comp_size: 0,
            crc32: format!("{:08x}", crc32fast::hash(data)),
            method: 8,
            kind,
        })
    }

    #[test]
    fn extract_package_keeps_only_matching_files() -> Result<()> {
        use crate::manifest::FileKind;
        let dir = tempfile::tempdir()?;
        let index = std::sync::Arc::new(crate::index::Index::open(&dir.path().join("index.db"))?);
        std::fs::create_dir_all(dir.path().join("tmp"))?;
        let cache = Cache::new(
            dir.path().join("cache"),
            dir.path().join("tmp"),
            index,
            1 << 30,
        );

        // gingerrush 패키지: 폴더 이름이 다르고, 키음 하나는 EBMS와 내용이 다르고, EBMS에 없는 파일이 있다.
        let src = dir.path().join("src");
        let song_dir = src.join("Some Pack").join("Song (v2)");
        std::fs::create_dir_all(song_dir.join("SND"))?;
        std::fs::write(song_dir.join("A.BMS"), b"#TITLE a")?;
        std::fs::write(song_dir.join("SND").join("kick.wav"), b"kick")?;
        std::fs::write(song_dir.join("SND").join("snare.wav"), b"other snare")?;
        std::fs::write(song_dir.join("extra.txt"), b"extra")?;
        let pkg = dir.path().join("pkg.7z");
        sevenz_rust2::compress_to_path(&src, &pkg).map_err(|e| Error::Other(e.to_string()))?;

        let song = SongInfo {
            song_id: 7,
            zip_size: 0,
            zip_sha256: "z".into(),
            files: vec![
                file("a.bms", b"#TITLE a", FileKind::Pre),
                file("snd/kick.wav", b"kick", FileKind::Play),
                file("snd/snare.wav", b"snare", FileKind::Play),
            ],
        };
        assert_eq!(extract_package(&cache, &song, &pkg)?, 2);
        assert!(cache.contains(7, "a.bms", 8));
        assert!(cache.contains(7, "snd/kick.wav", 4));
        assert!(!cache.contains(7, "snd/snare.wav", 5));
        assert!(!cache.contains(7, "snd/snare.wav", 11));
        Ok(())
    }

    #[test]
    fn only_pixeldrain_urls() {
        assert!(allowed_url("https://pixeldrain.net/api/filesystem/x/a.7z"));
        assert!(!allowed_url("https://pixeldrain.net.evil.example/a.7z"));
        assert!(!allowed_url("http://pixeldrain.net/a.7z"));
    }
}
