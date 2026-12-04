use std::path::PathBuf;
use std::sync::Arc;

use tracing::warn;

use crate::api::Api;
use crate::cache::Cache;
use crate::dbfile::DbFolder;
use crate::fetch::Fetcher;
use crate::fs::EbmsFs;
use crate::index::Index;
use crate::paths::Paths;
use crate::sync::{Source, SyncReport, sync_all, sync_db};
use crate::{Error, Result};

#[derive(Clone)]
pub struct Options {
    pub server: String,
    pub data_dir: PathBuf,
    /// 캐시 한도 (바이트)
    pub cache_limit: u64,
    /// 이 서버의 세션키
    pub session: Option<String>,
    /// DB 불러오기 모드면 DB 폴더. 동기화를 서버 대신 이 폴더로 한다([`crate::dbfile`]).
    pub db_path: Option<PathBuf>,
}

/// 세션키는 가린다.
impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("server", &self.server)
            .field("data_dir", &self.data_dir)
            .field("cache_limit", &self.cache_limit)
            .field("db_path", &self.db_path)
            .field(
                "session",
                &self.session.as_ref().map(|_| crate::api::REDACTED),
            )
            .finish()
    }
}

impl Options {
    pub fn new(server: impl Into<String>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            server: server.into(),
            data_dir: data_dir.into(),
            cache_limit: crate::config::DEFAULT_CACHE_LIMIT_GB << 30,
            session: None,
            db_path: None,
        }
    }
}

/// 코어 구성요소를 묶는다.
pub struct Client {
    pub api: Arc<Api>,
    pub paths: Paths,
    pub index: Arc<Index>,
    pub fetcher: Arc<Fetcher>,
    /// DB 불러오기 모드의 DB 폴더. None이면 서버에서 받는다.
    db_path: std::sync::RwLock<Option<PathBuf>>,
}

impl Client {
    pub fn open(opts: &Options) -> Result<Self> {
        let paths = Paths::new(&opts.data_dir);
        paths.create_dirs()?;
        let api = Arc::new(Api::new(&opts.server)?);
        api.set_session(opts.session.clone());
        let index = Arc::new(Index::open(&paths.index())?);
        // 아직 트리가 없으니 옛 청크 판과 이전 실행의 임시 파일을 정리해도 된다.
        // 정리는 실패해도 계속한다.
        if let Err(e) = crate::sync::tidy_chunks(&paths, &index) {
            warn!(%e, "chunk cleanup failed");
        }
        paths.clean_tmp();
        let cache = Arc::new(Cache::new(
            paths.cache(),
            paths.tmp(),
            index.clone(),
            opts.cache_limit,
        ));
        if let Err(e) = cache.remove_orphans() {
            warn!(%e, "cache cleanup failed");
        }
        let fetcher = Arc::new(Fetcher::new(api.clone(), cache, paths.clone()));
        let client = Self {
            api,
            paths,
            index,
            fetcher,
            db_path: std::sync::RwLock::new(None),
        };
        client.set_db_path(opts.db_path.clone());
        Ok(client)
    }

    /// DB 불러오기 모드의 DB 폴더.
    pub fn db_path(&self) -> Option<PathBuf> {
        self.db_path
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// DB 불러오기 모드를 켜거나(폴더) 끈다(None, 서버에서 받기). 플레이 다운로드는 마지막으로 반영한 DB 사본의
    /// pixeldrain 링크·티켓 규칙을 쓴다.
    pub fn set_db_path(&self, path: Option<PathBuf>) {
        let play = path
            .as_ref()
            .and_then(|_| DbFolder::open_copy(&self.paths))
            .map(|db| crate::fetch::DbPlay::from(&db));
        self.fetcher
            .set_db_play(path.is_some().then(|| play.unwrap_or_default()));
        *self.db_path.write().unwrap_or_else(|e| e.into_inner()) = path;
    }

    /// 마지막으로 반영한 DB 사본(DB 불러오기 모드에서 동기화한 적이 있으면).
    pub fn db_copy(&self) -> Option<DbFolder> {
        DbFolder::open_copy(&self.paths)
    }

    /// 동기화한 뒤 서버에서 바뀌거나 사라진 곡의 캐시를 지운다.
    /// 먼저 지난 동기화가 남긴 옛 청크 판과 버려진 임시 파일을 지운다. 지난 동기화 뒤
    /// 트리를 다시 만들었어야 한다([`crate::hub`]가 그렇게 한다).
    pub async fn sync(&self) -> Result<SyncReport> {
        let paths = self.paths.clone();
        let index = self.index.clone();
        let tidied = tokio::task::spawn_blocking(move || {
            paths.clean_tmp();
            crate::sync::tidy_chunks(&paths, &index)
        })
        .await
        .map_err(|e| Error::Other(e.to_string()))
        .and_then(|r| r);
        if let Err(e) = tidied {
            warn!(%e, "chunk cleanup failed");
        }
        let report = match self.db_path() {
            Some(path) => {
                let db = {
                    let path = path.clone();
                    Arc::new(
                        tokio::task::spawn_blocking(move || DbFolder::open(&path))
                            .await
                            .map_err(|e| Error::Other(e.to_string()))??,
                    )
                };
                let report = sync_db(&db, &self.paths, &self.index).await?;
                // 받는 도중 모드가 바뀌었으면 옛 DB의 링크를 다시 넣지 않는다.
                if self.db_path().as_ref() == Some(&path) {
                    self.fetcher
                        .set_db_play(Some(crate::fetch::DbPlay::from(db.as_ref())));
                }
                report
            }
            None => sync_all(&self.api, &self.paths, &self.index).await?,
        };
        let cache = self.fetcher.cache().clone();
        tokio::task::spawn_blocking(move || cache.drop_stale_songs())
            .await
            .map_err(|e| Error::Other(e.to_string()))??;
        Ok(report)
    }

    /// 지금 동기화하면 받을 청크 용량.
    pub async fn pending_download(&self) -> Result<crate::sync::PendingDownload> {
        match self.db_path() {
            Some(path) => {
                let db = Arc::new(DbFolder::open(&path)?);
                crate::sync::pending_download(Source::Db(&db), &self.paths, &self.index).await
            }
            None => {
                crate::sync::pending_download(Source::Api(&self.api), &self.paths, &self.index)
                    .await
            }
        }
    }

    /// 가상 FS. `rt`는 다운로드를 돌릴 tokio 런타임.
    pub fn fs(&self, rt: tokio::runtime::Handle) -> Result<EbmsFs> {
        EbmsFs::new(
            self.index.clone(),
            self.fetcher.clone(),
            self.paths.clone(),
            rt,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_session_key() {
        let mut opts = Options::new("http://127.0.0.1:8000", "/tmp/x");
        opts.session = Some("secret-key".into());
        let api = Api::new(&opts.server).unwrap();
        api.set_session(opts.session.clone());
        for text in [format!("{opts:?}"), format!("{api:?}")] {
            assert!(!text.contains("secret-key"), "{text}");
            assert!(text.contains("<redacted>"), "{text}");
        }
    }
}
