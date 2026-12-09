//! Session persistence: atomic archive and metadata files under
//! [`archive_dir`], resuming a session, and listing archived sessions.

use std::{
    io,
    path::{Path, PathBuf},
};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use tokio::fs::File;
use tokio::{
    fs::{self, OpenOptions},
    io::AsyncWriteExt,
};
use uuid::Uuid;

use super::{Context, Message, SessionTotals, ToolCompaction};
use crate::model::Identity;

/// The bulk of an archived session: everything needed to replay it.
#[derive(Serialize, Deserialize, Clone)]
pub(super) struct PersistHistories {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    forked_from: Option<String>,
    pub(super) histories: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) token_count: Option<usize>,
    #[serde(default)]
    tool_compaction: ToolCompaction,
    /// Session-wide token totals, restored on resume so the cache statistic
    /// survives an archive round-trip. Absent in archives written before the
    /// totals were tracked; those resume with zeroed totals.
    #[serde(default)]
    pub(super) session_totals: SessionTotals,
    /// The upstream that recorded this session; absent only for archives
    /// written before identity tracking existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<Identity>,
}

/// The index of an archived session, stored in its own file so a session
/// picker never has to deserialize the conversation to learn a title or
/// whether the current profile may resume it.
///
/// The index is kept in step with the archive: neither the title nor the
/// upstream identity can be derived from the conversation alone, so losing it
/// hides the session from the picker even though the archive stays intact.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SessionMeta {
    pub id: String,
    pub last_modified: DateTime<Utc>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// The upstream that recorded this session; absent only for archives
    /// written before identity tracking existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
}

#[inline]
pub fn archive_dir() -> PathBuf {
    let path = "~/.h/archive";
    let path = shellexpand::tilde(path);
    PathBuf::from(path.to_string())
}

const ARCHIVE_EXTENSION: &str = "archive";
const META_EXTENSION: &str = "meta";

/// Metadata files are tiny, so reading a whole directory of them concurrently
/// costs little; the cap only keeps a huge archive from exhausting file handles.
const MAX_CONCURRENT_META_READS: usize = 32;

pub(super) fn archive_path_in(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.{ARCHIVE_EXTENSION}"))
}

pub(super) fn meta_path_in(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.{META_EXTENSION}"))
}

fn temporary_path(path: &Path) -> anyhow::Result<PathBuf> {
    let file_name = path
        .file_name()
        .with_context(|| format!("archive path has no file name: {}", path.display()))?;
    let temporary_name = format!(".{}.{}.tmp", file_name.to_string_lossy(), Uuid::new_v4());

    Ok(path.with_file_name(temporary_name))
}

#[cfg(unix)]
async fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path).await?.sync_all().await
}

#[cfg(not(unix))]
async fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

async fn write_atomic(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("archive path has no parent: {}", path.display()))?;
    let temporary = temporary_path(path)?;

    let result: anyhow::Result<()> = async {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .await?;

        file.write_all(content).await?;
        file.sync_all().await?;
        drop(file);

        fs::rename(&temporary, path).await?;
        sync_directory(parent).await?;

        Ok(())
    }
    .await;

    if let Err(error) = result {
        match fs::remove_file(&temporary).await {
            Ok(()) => {}
            Err(cleanup_error) if cleanup_error.kind() == io::ErrorKind::NotFound => {}
            Err(cleanup_error) => tracing::warn!(
                event = "context.archive.temporary_cleanup_failed",
                path = %temporary.display(),
                error = cleanup_error.to_string(),
            ),
        }

        return Err(error)
            .with_context(|| format!("failed to atomically write {}", path.display()));
    }

    Ok(())
}

const TITLE_CHARS: usize = 60;

fn summarize(prompt: &str) -> String {
    let collapsed = prompt.split_whitespace().collect::<Vec<_>>().join(" ");

    match collapsed.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", &collapsed[..end]),
        None => collapsed,
    }
}

impl Context {
    pub async fn ensure_archive_dir(&self) -> anyhow::Result<()> {
        Ok(fs::create_dir_all(archive_dir()).await?)
    }

    fn to_persist_histories(&self) -> PersistHistories {
        PersistHistories {
            id: self.id.clone(),
            forked_from: self.forked_from.clone(),
            histories: self.histories.clone(),
            token_count: self.token_count,
            tool_compaction: self.tool_compaction.clone(),
            session_totals: self.session_totals,
            identity: self.identity.clone(),
        }
    }

    fn to_meta(&self) -> SessionMeta {
        SessionMeta {
            id: self.id.clone(),
            forked_from: self.forked_from.clone(),
            last_modified: Utc::now(),
            title: self.title(),
            identity: self.identity.clone(),
        }
    }

    fn title(&self) -> String {
        self.histories
            .iter()
            .find_map(|message| match message {
                Message::User(prompt) => Some(summarize(&prompt.display())),
                _ => None,
            })
            .unwrap_or_default()
    }

    pub async fn archive(&self) -> anyhow::Result<()> {
        self.archive_in(&archive_dir()).await
    }

    pub(crate) async fn archive_in(&self, dir: &Path) -> anyhow::Result<()> {
        // Archiving is the one path that must not fail for want of a directory,
        // and creating it is idempotent.
        fs::create_dir_all(dir).await?;

        let (histories, metadata) = (
            serde_json::to_vec(&self.to_persist_histories())?,
            serde_json::to_vec(&self.to_meta())?,
        );
        let (histories_path, metadata_path) =
            (archive_path_in(dir, &self.id), meta_path_in(dir, &self.id));

        // Histories first: metadata must never advertise a session whose
        // conversation has not landed yet.
        write_atomic(&histories_path, &histories).await?;
        write_atomic(&metadata_path, &metadata).await?;

        tracing::info!(
            event = "context.archive.saved",
            session_id = self.id,
            message_count = self.histories.len(),
        );

        Ok(())
    }

    pub async fn resume(id: impl AsRef<str>) -> anyhow::Result<Self> {
        Self::resume_in(&archive_dir(), id.as_ref()).await
    }

    pub(crate) async fn resume_in(dir: &Path, id: &str) -> anyhow::Result<Self> {
        let path = archive_path_in(dir, id);
        let content = fs::read_to_string(&path)
            .await
            .with_context(|| format!("no archived session {id} at {}", path.display()))?;
        let deserialized = serde_json::from_str::<PersistHistories>(&content)?;

        Ok(Self {
            id: deserialized.id,
            forked_from: deserialized.forked_from,
            buf: String::new(),
            histories: deserialized.histories,
            token_count: deserialized.token_count,
            tool_compaction: deserialized.tool_compaction,
            session_totals: deserialized.session_totals,
            identity: deserialized.identity,
        })
    }
}

/// Every archived session, most recently modified first.
pub async fn list_sessions() -> anyhow::Result<Vec<SessionMeta>> {
    list_sessions_in(&archive_dir()).await
}

pub(super) async fn list_sessions_in(dir: &Path) -> anyhow::Result<Vec<SessionMeta>> {
    let mut read_dir = match fs::read_dir(dir).await {
        Ok(read_dir) => read_dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(anyhow::Error::from(e)),
    };

    let mut paths = Vec::new();

    while let Some(entry) = read_dir.next_entry().await? {
        let path = entry.path();

        if path.extension().and_then(|ext| ext.to_str()) == Some(META_EXTENSION) {
            paths.push(path);
        }
    }

    let total = paths.len();
    let mut sessions = stream::iter(paths)
        .map(read_meta)
        .buffer_unordered(MAX_CONCURRENT_META_READS)
        .filter_map(|meta| async move { meta })
        .collect::<Vec<_>>()
        .await;

    sessions.sort_by_key(|session| std::cmp::Reverse(session.last_modified));

    tracing::info!(
        event = "context.sessions.listed",
        session_count = sessions.len(),
        skipped = total - sessions.len(),
    );

    Ok(sessions)
}

/// Reads one metadata file, reporting rather than propagating failure: a single
/// unreadable entry should not hide every other session from the listing.
async fn read_meta(path: PathBuf) -> Option<SessionMeta> {
    let content = match fs::read_to_string(&path).await {
        Ok(content) => content,
        Err(e) => {
            tracing::warn!(
                event = "context.session_meta.unreadable",
                path = %path.display(),
                error = e.to_string(),
            );
            return None;
        }
    };

    match serde_json::from_str(&content) {
        Ok(meta) => Some(meta),
        Err(e) => {
            tracing::warn!(
                event = "context.session_meta.corrupt",
                path = %path.display(),
                error = e.to_string(),
            );
            None
        }
    }
}
