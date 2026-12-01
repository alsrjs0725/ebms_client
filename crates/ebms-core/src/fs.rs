//! OS 가상 FS 백엔드(WinFsp)가 호출하는 읽기 전용 파일시스템.
//!
//! 백엔드 스레드에서 호출한다. 다운로드가 필요한 읽기는 [`ReadOnlyFs::read_async`]로 tokio 런타임에
//! 맡기고 백엔드 스레드는 바로 돌아간다. 다운로드가 끝나면 런타임 쪽에서 완료 콜백을 부른다.
//! 동기 [`ReadOnlyFs::read`]는 테스트용이며, 호출 스레드가 tokio 런타임 스레드여서는 안 된다.

use std::io::{Read, Seek, SeekFrom};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use tokio::runtime::Handle;

use crate::access_log::AccessStatus;
use crate::fetch::Fetcher;
use crate::index::Index;
use crate::manifest::{FileEntry, FileKind};
use crate::paths::Paths;
use crate::preview::PreviewGate;
use crate::tree::{Ino, ROOT, SongInfo, Source, Stat, Tree};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attr {
    pub ino: Ino,
    pub kind: Kind,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub ino: Ino,
    pub name: String,
    pub kind: Kind,
}

/// 읽기를 요청한 프로그램. 곡 전체 다운로드(티켓 1개)가 필요할 때만 묻는다.
pub trait Caller: Send + Sync {
    /// 로그에 남길 이름 (예: `java[1234]`)
    fn name(&self) -> String;
    /// BMS 구동기인지. 구동기만 곡 전체 다운로드를 일으킬 수 있다.
    /// 백업·인덱서·썸네일러가 플레이 파일을 몇 바이트 읽는 것만으로 티켓을 쓰지 않도록.
    fn is_player(&self) -> bool;
    /// Qwilight인지. Qwilight는 미리듣기 때도 키음·BGA를 모두 읽으므로 그 읽기는 받지 않는다([`crate::preview`]).
    fn is_qwilight(&self) -> bool {
        false
    }
}

/// 테스트처럼 직접 요청한 읽기. 구동기로 취급한다.
pub struct Trusted(pub &'static str);

impl Caller for Trusted {
    fn name(&self) -> String {
        self.0.to_string()
    }

    fn is_player(&self) -> bool {
        true
    }
}

/// [`ReadOnlyFs::read_async`]의 완료 콜백. 정확히 한 번 불린다.
pub type ReadDone = Box<dyn FnOnce(Result<Vec<u8>>) + Send>;

/// OS 가상 FS 백엔드가 호출하는 읽기 전용 파일시스템. 서버의 곡 트리([`EbmsFs`])와
/// 그것을 서버 이름 폴더 아래에 둔 드라이브([`crate::drive::Drive`])가 구현한다.
pub trait ReadOnlyFs: Send + Sync {
    fn getattr(&self, ino: Ino) -> Option<Attr>;
    fn lookup(&self, parent: Ino, name: &str) -> Option<Attr>;
    fn parent(&self, ino: Ino) -> Option<Ino>;
    /// `offset`번째 항목부터 `add`에 넘긴다. `add`가 true를 돌려주면 멈춘다. 폴더가 아니면 false.
    fn readdir_from(&self, ino: Ino, offset: usize, add: &mut dyn FnMut(DirEntry) -> bool) -> bool;
    /// `offset`부터 최대 `size` 바이트를 읽는다. 필요하면 다운로드를 기다린다.
    /// 곡 전체 다운로드는 `caller`가 구동기일 때만 한다.
    fn read(&self, ino: Ino, offset: u64, size: u32, caller: &dyn Caller) -> Result<Vec<u8>>;

    /// 파일을 열었다. 읽기와 달리 OS 캐시를 거치지 않고 열 때마다 온다(Qwilight 미리듣기, [`crate::preview`]).
    fn opened(&self, _ino: Ino, _caller: &dyn Caller) {}

    /// 폴더·파일에 보여줄 수정 시각. None이면 백엔드가 정한 고정 시각을 쓴다.
    /// 구동기는 등록한 폴더의 시각이 늦어졌을 때만 곡을 다시 찾으므로, 곡 목록이 바뀔 때만 바뀌어야 한다.
    fn modified(&self, _ino: Ino) -> Option<std::time::SystemTime> {
        None
    }

    /// [`read`](Self::read)와 같지만 다운로드를 기다리지 않는다. 결과는 `done`으로 넘긴다.
    /// 캐시에 있으면 호출 스레드에서 바로, 다운로드가 필요하면 끝난 뒤 런타임 스레드에서 `done`을 부른다.
    /// FS 콜백 스레드가 네트워크를 기다려 드라이브 전체가 멈추지 않도록 백엔드는 이것을 쓴다.
    fn read_async(
        &self,
        ino: Ino,
        offset: u64,
        size: u32,
        caller: Box<dyn Caller>,
        done: ReadDone,
    ) {
        done(self.read(ino, offset, size, &*caller));
    }

    /// 폴더 항목 전체.
    fn readdir(&self, ino: Ino) -> Option<Vec<DirEntry>> {
        let mut out = Vec::new();
        self.readdir_from(ino, 0, &mut |e| {
            out.push(e);
            false
        })
        .then_some(out)
    }

    /// `/`(또는 `\`)로 구분한 경로로 찾는다. 빈 문자열은 루트.
    fn resolve(&self, path: &str) -> Option<Attr> {
        let mut attr = self.getattr(ROOT)?;
        for part in path.split(['/', '\\']).filter(|p| !p.is_empty()) {
            attr = self.lookup(attr.ino, part)?;
        }
        Some(attr)
    }
}

/// 서버의 곡 하나(가상 드라이브에 안 보이는 곡 포함). 개인 채보를 연결할 곡 찾기에 쓴다.
#[derive(Clone, Debug)]
pub struct SongName {
    pub song_id: u32,
    /// 곡 폴더 이름(`00123 Artist - Title`)
    pub dir: String,
    /// 검색용 소문자 `dir`
    pub(crate) lower: String,
}

fn song_names(folders: &[(u32, String)]) -> Vec<SongName> {
    folders
        .iter()
        .map(|(song_id, folder)| {
            let dir = crate::tree::song_dir_name(*song_id, folder);
            SongName {
                song_id: *song_id,
                lower: dir.to_lowercase(),
                dir,
            }
        })
        .collect()
}

pub struct EbmsFs {
    tree: RwLock<Arc<Tree>>,
    /// 전체 곡 목록. 트리를 다시 만들 때(동기화 뒤) 같이 다시 읽어 메모리에 둔다.
    songs: RwLock<Arc<Vec<SongName>>>,
    index: Arc<Index>,
    fetcher: Arc<Fetcher>,
    paths: Paths,
    rt: Handle,
    preview: PreviewGate,
}

impl EbmsFs {
    pub fn new(index: Arc<Index>, fetcher: Arc<Fetcher>, paths: Paths, rt: Handle) -> Result<Self> {
        let folders = index.song_folders()?;
        let songs = song_names(&folders);
        let tree = Tree::open_with(index.clone(), folders)?;
        Ok(Self {
            tree: RwLock::new(Arc::new(tree)),
            songs: RwLock::new(Arc::new(songs)),
            index,
            fetcher,
            paths,
            rt,
            preview: PreviewGate::default(),
        })
    }

    /// 동기화 후 트리를 다시 만든다. 같은 경로는 같은 ino를 유지한다.
    /// 인덱스를 읽으므로 런타임 밖(`spawn_blocking`)에서 부른다.
    pub fn reload(&self) -> Result<()> {
        let folders = self.index.song_folders()?;
        let songs = song_names(&folders);
        let tree = Tree::open_with(self.index.clone(), folders)?;
        *self.tree.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(tree);
        *self.songs.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(songs);
        Ok(())
    }

    /// 곡 하나의 파일만 바뀌었을 때(개인 채보). 트리 전체를 다시 만들지 않는다.
    pub fn refresh_song(&self, song_id: u32) {
        self.tree().forget(song_id);
    }

    /// 메모리에 둔 전체 곡 목록. 인덱스를 읽지 않는다.
    pub fn songs(&self) -> Arc<Vec<SongName>> {
        self.songs.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn tree(&self) -> Arc<Tree> {
        self.tree.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl ReadOnlyFs for EbmsFs {
    fn getattr(&self, ino: Ino) -> Option<Attr> {
        self.tree().get(ino).map(attr)
    }

    fn lookup(&self, parent: Ino, name: &str) -> Option<Attr> {
        let tree = self.tree();
        let ino = tree.lookup(parent, name)?;
        tree.get(ino).map(attr)
    }

    fn parent(&self, ino: Ino) -> Option<Ino> {
        self.tree().parent(ino)
    }

    fn readdir_from(&self, ino: Ino, offset: usize, add: &mut dyn FnMut(DirEntry) -> bool) -> bool {
        self.tree()
            .read_dir(ino, offset, |child, name, is_dir| {
                add(DirEntry {
                    ino: child,
                    name: name.to_string(),
                    kind: if is_dir { Kind::Dir } else { Kind::File },
                })
            })
            .is_some()
    }

    /// 루트는 가장 최근에 받은 차트 청크의 시각. 동기화로 곡 목록이 바뀔 때만 늦어지고 다시 켜도 그대로다.
    /// 폴더 자체의 시각은 옛 청크를 다음 실행 때 지우면서 한 번 더 바뀌므로 쓰지 않는다.
    fn modified(&self, ino: Ino) -> Option<std::time::SystemTime> {
        if ino != ROOT {
            return None;
        }
        std::fs::read_dir(self.paths.charts())
            .ok()?
            .filter_map(|e| e.ok()?.metadata().ok()?.modified().ok())
            .max()
    }

    fn opened(&self, ino: Ino, caller: &dyn Caller) {
        let tree = self.tree();
        // 실행 파일 확인(프로세스 열기)은 preview 음원일 때만 한다.
        if tree.is_preview_audio(ino)
            && let Some((song, _, _)) = tree.file(ino)
            && caller.is_qwilight()
        {
            self.preview.opened(song.song_id, Instant::now());
        }
    }

    fn read(&self, ino: Ino, offset: u64, size: u32, caller: &dyn Caller) -> Result<Vec<u8>> {
        let result = match self.plan(ino, offset, size, caller) {
            Ok(Plan::Done(data)) => Ok((data, AccessStatus::Local)),
            Ok(Plan::Cached(data)) => Ok((data, AccessStatus::Cached)),
            Ok(Plan::Fetch { song, entry, len }) => {
                let fetcher = self.fetcher.clone();
                self.rt
                    .block_on(async move { fetcher.ensure_status(&song, &entry, caller).await })
                    .and_then(|(path, status)| read_at(&path, offset, len).map(|d| (d, status)))
            }
            Err(e) => Err(e),
        };
        let target = self.target(ino);
        note(&self.fetcher, target.as_ref(), &caller.name(), &result);
        result.map(|(data, _)| data)
    }

    fn read_async(
        &self,
        ino: Ino,
        offset: u64,
        size: u32,
        caller: Box<dyn Caller>,
        done: ReadDone,
    ) {
        let target = self.target(ino);
        let (song, entry, len) = match self.plan(ino, offset, size, &*caller) {
            Ok(Plan::Fetch { song, entry, len }) => (song, entry, len),
            Ok(Plan::Done(data)) => {
                let result = Ok((data, AccessStatus::Local));
                note(&self.fetcher, target.as_ref(), &caller.name(), &result);
                return done(result.map(|(d, _)| d));
            }
            Ok(Plan::Cached(data)) => {
                let result = Ok((data, AccessStatus::Cached));
                note(&self.fetcher, target.as_ref(), &caller.name(), &result);
                return done(result.map(|(d, _)| d));
            }
            Err(e) => {
                let result = Err(e);
                note(&self.fetcher, target.as_ref(), &caller.name(), &result);
                return done(result.map(|(d, _): (Vec<u8>, AccessStatus)| d));
            }
        };
        let fetcher = self.fetcher.clone();
        self.rt.spawn(async move {
            let result = match fetcher.ensure_status(&song, &entry, &*caller).await {
                Ok((path, status)) => {
                    tokio::task::spawn_blocking(move || read_at(&path, offset, len))
                        .await
                        .unwrap_or_else(|e| Err(Error::Other(e.to_string())))
                        .map(|d| (d, status))
                }
                Err(e) => Err(e),
            };
            note(&fetcher, target.as_ref(), &caller.name(), &result);
            done(result.map(|(d, _)| d));
        });
    }
}

/// 읽기 하나를 디버그 기록에 남긴다. `target`은 (가상 드라이브 경로, 곡 번호).
fn note(
    fetcher: &Fetcher,
    target: Option<&(String, u32)>,
    program: &str,
    result: &Result<(Vec<u8>, AccessStatus)>,
) {
    let Some((path, song_id)) = target else {
        return;
    };
    let log = fetcher.access_log();
    match result {
        Ok((_, status)) => log.record(path, *song_id, program, *status, None),
        Err(e) => log.record(
            path,
            *song_id,
            program,
            AccessStatus::Refused,
            Some(e.to_string()),
        ),
    }
}

/// 읽기를 바로 끝낼 수 있는지, 다운로드가 필요한지.
enum Plan {
    Done(Vec<u8>),
    /// 캐시에 있던 에셋
    Cached(Vec<u8>),
    Fetch {
        song: Arc<SongInfo>,
        entry: Arc<FileEntry>,
        len: u64,
    },
}

impl EbmsFs {
    /// 디버그 기록용 (경로, 곡 번호)
    fn target(&self, ino: Ino) -> Option<(String, u32)> {
        let tree = self.tree();
        let (song, _, _) = tree.file(ino)?;
        Some((tree.path(ino)?, song.song_id))
    }

    /// 차트, 사전 청크, 개인 채보, 캐시에 있는 에셋은 바로 읽는다. 받아야 하면 [`Plan::Fetch`].
    /// Qwilight 미리듣기 로드가 읽는 플레이 파일은 받지 않고 [`Error::PreviewOnly`].
    /// 게이트는 preview 음원을 열 때([`ReadOnlyFs::opened`]) 열고, 처음부터 읽을 때도 연다(open을 알리지 않는 백엔드).
    fn plan(&self, ino: Ino, offset: u64, size: u32, caller: &dyn Caller) -> Result<Plan> {
        let tree = self.tree();
        let Some((song, file_size, source)) = tree.file(ino) else {
            return Err(Error::Other(format!("not a file: {ino}")));
        };
        if offset == 0 && tree.is_preview_audio(ino) && caller.is_qwilight() {
            self.preview.opened(song.song_id, Instant::now());
        }
        if offset >= file_size {
            return Ok(Plan::Done(Vec::new()));
        }
        let len = (size as u64).min(file_size - offset);
        match source {
            Source::Chart {
                chunk_id,
                chunk_sha256,
                data_offset,
            } => read_at(
                &self.paths.chart_chunk(chunk_id, &chunk_sha256),
                data_offset + offset,
                len,
            )
            .map(Plan::Done),
            Source::Pre {
                chunk_id,
                chunk_sha256,
                data_offset,
            } => read_at(
                &self.paths.pre_chunk(chunk_id, &chunk_sha256),
                data_offset + offset,
                len,
            )
            .map(Plan::Done),
            Source::Personal { sha256, ext } => {
                read_at(&self.paths.personal_chart(&sha256, &ext), offset, len).map(Plan::Done)
            }
            Source::Asset { entry, .. } => {
                match self
                    .fetcher
                    .cache()
                    .get(song.song_id, &entry.path, entry.size)?
                {
                    Some(path) => {
                        if entry.kind == FileKind::Play && self.preview.previewing(song.song_id) {
                            self.preview.touch(song.song_id, Instant::now());
                        }
                        read_at(&path, offset, len).map(Plan::Cached)
                    }
                    None if entry.kind == FileKind::Play
                        && self.preview.previewing(song.song_id)
                        && caller.is_qwilight()
                        && self.preview.refuse(
                            song.song_id,
                            &entry.path,
                            offset,
                            Instant::now(),
                        ) =>
                    {
                        Err(Error::PreviewOnly)
                    }
                    None => Ok(Plan::Fetch { song, entry, len }),
                }
            }
        }
    }
}

fn attr(s: Stat) -> Attr {
    Attr {
        ino: s.ino,
        kind: if s.is_dir { Kind::Dir } else { Kind::File },
        size: s.size,
    }
}

fn read_at(path: &std::path::Path, offset: u64, len: u64) -> Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(len as usize);
    f.take(len).read_to_end(&mut buf)?;
    Ok(buf)
}
