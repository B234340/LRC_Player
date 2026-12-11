use lrc_player_shared::dto::LibraryDirectoryDto;
use anyhow::Context;
use rusqlite::{params, Connection, OpenFlags};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};
use std::time::Duration;

/// Bump when the DDL in `init_schema` changes. Opening a database whose
/// `PRAGMA user_version` is already at this value skips the DDL batch and the
/// `PRAGMA table_info` column checks, which makes `MetaCache::new` cheap.
///
/// Version 3: the scanner now reads ID3 tags (MP3 tracks were stored without title, artist
/// or album), so every known file is read once more (see `migrate_data`).
/// Version 4: indexes on the tracks' album / artist columns, and one `hashes` row per
/// (content, algorithm) (duplicates are removed before the unique index is created).
const SCHEMA_VERSION: i64 = 4;

/// How long `MetaCache::new` keeps retrying when the file is locked by another connection.
const OPEN_RETRIES: u32 = 80;
const OPEN_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Whether `err` (or its cause) is SQLite reporting a busy / locked database.
fn is_lock_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(f, _))
                if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        )
    })
}

/// Busy timeout used by `MetaCache::new` (scanner / writer connections).
const WRITER_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Busy timeout used for the shared, UI-facing handle (`MetaCache::shared`).
/// In WAL mode readers practically never wait, so this only bounds the rare
/// case (WAL recovery, a write from the UI racing the scanner's commit). A
/// UI thread will never stall longer than this on a lock.
pub const UI_BUSY_TIMEOUT: Duration = Duration::from_millis(200);

/// Prepared-statement cache size per connection (`prepare_cached`).
const STATEMENT_CACHE_CAPACITY: usize = 64;

/// SQLite's default host-parameter limit is 32766 on the bundled build; stay
/// far below it so a batch lookup works on any build.
const BATCH_LOOKUP_CHUNK: usize = 500;

const UPSERT_FILE_SQL: &str = "INSERT INTO files (path,norm_path,size,mtime,device,inode,stable_key,parsed_at,status)
     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
     ON CONFLICT(path) DO UPDATE SET
       norm_path=excluded.norm_path,
       size=excluded.size,
       mtime=excluded.mtime,
       device=excluded.device,
       inode=excluded.inode,
       stable_key=excluded.stable_key,
       parsed_at=excluded.parsed_at,
       status=excluded.status";

const UPSERT_TRACK_SQL: &str = "INSERT INTO tracks (content_id,title,artist,album_artist,composer,album,canonical_location_id,created_at)
     VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
     ON CONFLICT(content_id) DO UPDATE SET
       title=excluded.title,
       artist=excluded.artist,
       album_artist=excluded.album_artist,
       composer=excluded.composer,
       album=excluded.album,
       canonical_location_id=excluded.canonical_location_id,
       created_at=excluded.created_at";

const UPSERT_LOCATION_SQL: &str = "INSERT INTO locations (content_id,path,device,inode,size,mtime,last_seen,preferred,available)
     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
     ON CONFLICT(path) DO UPDATE SET
       content_id=excluded.content_id,
       device=excluded.device,
       inode=excluded.inode,
       size=excluded.size,
       mtime=excluded.mtime,
       last_seen=excluded.last_seen,
       preferred=excluded.preferred,
       available=excluded.available";

/// One row per (content, algorithm): a rescan replaces the hash instead of adding a row.
const UPSERT_HASH_SQL: &str = "INSERT INTO hashes (content_id,algo,full_hash,partial_hash,computed_at)
     VALUES (?1,?2,?3,?4,?5)
     ON CONFLICT(content_id, algo) DO UPDATE SET
       full_hash=excluded.full_hash,
       partial_hash=excluded.partial_hash,
       computed_at=excluded.computed_at";

const UPSERT_LYRICS_SQL: &str = "INSERT INTO lyrics (content_id, path, size, mtime, last_seen, available)
     VALUES (?1, ?2, ?3, ?4, ?5, 1)
     ON CONFLICT(path) DO UPDATE SET
       content_id = excluded.content_id,
       size = excluded.size,
       mtime = excluded.mtime,
       last_seen = excluded.last_seen,
       available = excluded.available";

/// Lower-cased file name of a stored path (the whole path when it has none): the sort key of
/// track lists.
fn file_name_key(path: &str) -> String {
    Path::new(path).file_name().and_then(|n| n.to_str()).unwrap_or(path).to_ascii_lowercase()
}

/// One row a scan writes, for [`MetaCache::apply_scan_batch`]. A track is a `File`, `Track`,
/// `Location` and `Hash` with the same path / content id; lyrics are one `Lyrics` row.
#[derive(Clone, Debug, PartialEq)]
pub enum ScanWrite {
    File { path: String, norm_path: String, size: i64, mtime: i64, stable_key: Option<String>, parsed_at: i64 },
    Track {
        content_id: String,
        title: Option<String>,
        artist: Option<String>,
        album_artist: Option<String>,
        composer: Option<String>,
        album: Option<String>,
        created_at: i64,
    },
    Location { content_id: String, path: String, size: i64, mtime: i64, last_seen: i64 },
    Hash { content_id: String, algo: String, partial_hash: Option<String>, computed_at: i64 },
    Lyrics { content_id: Option<String>, path: String, size: i64, mtime: i64, last_seen: i64 },
}

/// Display metadata for a track location, as returned by
/// [`MetaCache::track_metadata_many`]. Missing values are empty strings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackMetadataRow {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub composer: String,
}

pub struct MetaCache {
    conn: Connection,
    path: PathBuf,
}

impl MetaCache {
    /// Open or create a meta cache SQLite database at `path`.
    /// Use WAL mode and set pragmatic defaults suitable for this project.
    ///
    /// Opening can fail with "database is locked" while another connection sets up the same
    /// file (switching to WAL mode and creating the schema do not wait for a busy handler),
    /// so that case is retried for a while before giving up.
    pub fn new<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let mut attempt = 0;
        loop {
            match Self::open_once(path) {
                Err(err) if attempt < OPEN_RETRIES && is_lock_error(&err) => {
                    attempt += 1;
                    std::thread::sleep(OPEN_RETRY_DELAY);
                }
                result => return result,
            }
        }
    }

    fn open_once(path: &Path) -> anyhow::Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_FULL_MUTEX;

        let conn = Connection::open_with_flags(path, flags)
            .with_context(|| format!("opening sqlite db at {}", path.display()))?;

        // First of all: even the PRAGMAs below need a lock when another connection (the scan
        // worker, a scan job, the UI) opens the same file at the same moment, and without a
        // busy timeout they fail at once with "database is locked".
        conn.busy_timeout(WRITER_BUSY_TIMEOUT)
            .context("set sqlite busy timeout")?;
        // Recommended PRAGMAs for WAL and performance
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("enable WAL journal_mode")?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .context("set synchronous to NORMAL")?;
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
        // Sorts and temporary tables (`sync_after_scan`) in memory, a 16 MiB page cache and a
        // 64 MiB memory map for reads. Only performance hints: a build or platform that
        // refuses one (e.g. no mmap) works the same without it.
        for (name, value) in [("temp_store", "MEMORY"), ("cache_size", "-16384"), ("mmap_size", "67108864")] {
            let _ = conn.pragma_update(None, name, value);
        }

        let cache = MetaCache {
            conn,
            path: path.to_path_buf(),
        };
        // The DDL batch + 4x `PRAGMA table_info` used to run on every open.
        // Only run it when the schema version is behind.
        let user_version: i64 = cache
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .context("read schema user_version")?;
        if user_version < SCHEMA_VERSION {
            cache.init_schema()?;
            cache.migrate_data(user_version)?;
            cache
                .conn
                .pragma_update(None, "user_version", SCHEMA_VERSION)
                .context("set schema user_version")?;
        }
        Ok(cache)
    }

    /// One-time data fixes when an older database is opened by this version.
    fn migrate_data(&self, from_version: i64) -> anyhow::Result<()> {
        if from_version < 3 {
            // Forget the recorded size / mtime of every file: the incremental scan then
            // re-reads each one once and stores the tags earlier scans missed.
            self.conn
                .execute("UPDATE locations SET size = NULL, mtime = NULL", [])
                .context("resetting file stamps for a tag re-read")?;
        }
        Ok(())
    }

    /// Change the busy timeout of this connection. UI-thread connections should
    /// use a short timeout (see [`UI_BUSY_TIMEOUT`]) so a scanner holding the
    /// write lock can never freeze the UI for seconds.
    pub fn set_busy_timeout(&self, timeout: Duration) -> anyhow::Result<()> {
        self.conn
            .busy_timeout(timeout)
            .context("set sqlite busy timeout")?;
        Ok(())
    }

    /// `PRAGMA data_version`: changes whenever *another* connection (e.g. the
    /// scanner) commits to the database. Cheap (no table access); use it to
    /// decide whether cached library data must be reloaded. Writes made through
    /// this same connection do NOT change it.
    pub fn data_version(&self) -> anyhow::Result<i64> {
        let version = self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))
            .context("read data_version")?;
        Ok(version)
    }

    /// Return a process-wide shared handle to the default meta cache database.
    ///
    /// The connection is opened once (on first call) with a short busy timeout
    /// ([`UI_BUSY_TIMEOUT`]) and reused afterwards, so per-frame / per-row
    /// callers no longer pay for opening SQLite and running PRAGMAs. If opening
    /// fails, the error is returned and the next call retries.
    ///
    /// Recommended usage on the UI thread: keep the returned handle in the app
    /// struct, call [`SharedMetaCache::try_with`] (never blocks; returns `None`
    /// if a worker is using the connection) and keep showing the previous data
    /// when it returns `None`. Long-running work (scans, bulk writes) should
    /// open its own connection with [`MetaCache::new`] instead of holding the
    /// shared one.
    pub fn shared() -> anyhow::Result<SharedMetaCache> {
        static SHARED: OnceLock<Mutex<Option<SharedMetaCache>>> = OnceLock::new();
        let slot = SHARED.get_or_init(|| Mutex::new(None));
        let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(handle) = guard.as_ref() {
            return Ok(handle.clone());
        }
        let handle = SharedMetaCache::open(Self::default_path()?)?;
        *guard = Some(handle.clone());
        Ok(handle)
    }

    /// Initialize schema (DDL). Safe to call multiple times.
    fn init_schema(&self) -> anyhow::Result<()> {
        const DDL: &str = r#"
BEGIN TRANSACTION;
CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL UNIQUE,
    norm_path TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    device INTEGER,
    inode INTEGER,
    stable_key TEXT,
    tag_title TEXT,
    tag_artist TEXT,
    tag_album TEXT,
    parsed_at INTEGER,
    status TEXT DEFAULT 'enumerated'
);
CREATE INDEX IF NOT EXISTS idx_files_stable_key ON files(stable_key);

CREATE TABLE IF NOT EXISTS tracks (
    content_id TEXT PRIMARY KEY,
    title TEXT,
    artist TEXT,
    album_artist TEXT,
    composer TEXT,
    album TEXT,
    canonical_location_id INTEGER,
    created_at INTEGER
);

CREATE TABLE IF NOT EXISTS locations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content_id TEXT REFERENCES tracks(content_id),
    path TEXT NOT NULL UNIQUE,
    device INTEGER,
    inode INTEGER,
    size INTEGER,
    mtime INTEGER,
    last_seen INTEGER,
    preferred BOOLEAN DEFAULT 0,
    available BOOLEAN DEFAULT 1
);
CREATE INDEX IF NOT EXISTS idx_locations_content ON locations(content_id);
CREATE INDEX IF NOT EXISTS idx_locations_available_last_seen ON locations(available, last_seen);

CREATE TABLE IF NOT EXISTS hashes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content_id TEXT REFERENCES tracks(content_id),
    algo TEXT,
    full_hash TEXT,
    partial_hash TEXT,
    computed_at INTEGER
);

CREATE TABLE IF NOT EXISTS lyrics (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content_id TEXT REFERENCES tracks(content_id),
    path TEXT NOT NULL UNIQUE,
    size INTEGER,
    mtime INTEGER,
    last_seen INTEGER,
    available BOOLEAN DEFAULT 1
);
CREATE INDEX IF NOT EXISTS idx_lyrics_content ON lyrics(content_id);

-- Staging tables (same schema as main but with UNIQUE path for upsert semantics)
CREATE TABLE IF NOT EXISTS files_staging (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL UNIQUE,
    norm_path TEXT NOT NULL,
    size INTEGER NOT NULL,
    mtime INTEGER NOT NULL,
    device INTEGER,
    inode INTEGER,
    stable_key TEXT,
    tag_title TEXT,
    tag_artist TEXT,
    tag_album TEXT,
    parsed_at INTEGER,
    status TEXT DEFAULT 'enumerated'
);

CREATE TABLE IF NOT EXISTS tracks_staging (
    content_id TEXT PRIMARY KEY,
    title TEXT,
    artist TEXT,
    album_artist TEXT,
    composer TEXT,
    album TEXT,
    canonical_location_id INTEGER,
    created_at INTEGER
);

CREATE TABLE IF NOT EXISTS locations_staging (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content_id TEXT,
    path TEXT NOT NULL UNIQUE,
    device INTEGER,
    inode INTEGER,
    size INTEGER,
    mtime INTEGER,
    last_seen INTEGER,
    preferred BOOLEAN DEFAULT 0,
    available BOOLEAN DEFAULT 1
);

CREATE TABLE IF NOT EXISTS hashes_staging (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    content_id TEXT,
    algo TEXT,
    full_hash TEXT,
    partial_hash TEXT,
    computed_at INTEGER
);

COMMIT;
"#;

        self.conn
            .execute_batch(DDL)
            .context("creating meta cache schema")?;

        self.ensure_track_columns()?;

        // After the columns exist (older databases get album_artist / composer added above).
        // Duplicate hashes (scans used to append a row per rescan) go before the unique index.
        self.conn
            .execute_batch(
                "CREATE INDEX IF NOT EXISTS idx_tracks_album ON tracks(album);
                 CREATE INDEX IF NOT EXISTS idx_tracks_artist ON tracks(artist);
                 CREATE INDEX IF NOT EXISTS idx_tracks_album_artist ON tracks(album_artist);
                 DELETE FROM hashes WHERE id NOT IN
                     (SELECT MAX(id) FROM hashes GROUP BY content_id, algo);
                 CREATE UNIQUE INDEX IF NOT EXISTS idx_hashes_content_algo ON hashes(content_id, algo);",
            )
            .context("creating meta cache indexes")?;

        Ok(())
    }

    fn ensure_track_columns(&self) -> anyhow::Result<()> {
        self.ensure_column("tracks", "album_artist", "TEXT")?;
        self.ensure_column("tracks", "composer", "TEXT")?;
        self.ensure_column("tracks_staging", "album_artist", "TEXT")?;
        self.ensure_column("tracks_staging", "composer", "TEXT")?;
        Ok(())
    }

    fn ensure_column(&self, table: &str, column: &str, column_def: &str) -> anyhow::Result<()> {
        let pragma = format!("PRAGMA table_info({})", table);
        let mut stmt = self.conn.prepare(&pragma)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        for name in rows {
            if name? == column {
                return Ok(());
            }
        }

        let alter = format!("ALTER TABLE {} ADD COLUMN {} {}", table, column, column_def);
        self.conn.execute_batch(&alter)?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn default_path() -> anyhow::Result<PathBuf> {
        let exe_path = std::env::current_exe().context("unable to determine current executable path")?;
        let exe_dir = exe_path
            .parent()
            .context("current executable has no parent directory")?;
        let cache_dir = exe_dir.join("data").join("cache");
        std::fs::create_dir_all(&cache_dir)
            .with_context(|| format!("creating cache directory {}", cache_dir.display()))?;
        Ok(cache_dir.join("meta_cache.db"))
    }

    pub fn open_default() -> anyhow::Result<Self> {
        let path = Self::default_path()?;
        Self::new(path)
    }

    /// Example helper: insert or replace a `lyrics` row based on path
    pub fn upsert_lyrics_location(
        &self,
        content_id: Option<&str>,
        path: &str,
        size: i64,
        mtime: i64,
        last_seen: i64,
    ) -> anyhow::Result<()> {
        self.conn
            .prepare_cached(UPSERT_LYRICS_SQL)?
            .execute(params![content_id, path, size, mtime, last_seen])?;
        Ok(())
    }

    pub fn find_track_content_id_by_path(&self, file_path: &Path) -> anyhow::Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT content_id FROM locations WHERE path = ?1 LIMIT 1")?;
        let mut rows = stmt.query(params![file_path.to_string_lossy()])?;
        if let Some(row) = rows.next()? {
            Ok(row.get::<_, Option<String>>(0)?)
        } else {
            Ok(None)
        }
    }

    pub fn find_track_content_id_by_file_stem_and_parent(
        &self,
        file_stem: &str,
        parent_name: &str,
    ) -> anyhow::Result<Option<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT l.content_id, l.path FROM locations l JOIN tracks t ON t.content_id = l.content_id",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        for row in rows {
            let (content_id, path_str) = row?;
            let path = Path::new(&path_str);
            if path.file_stem().and_then(|s| s.to_str()) == Some(file_stem) {
                if let Some(parent) = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()) {
                    if parent == parent_name {
                        return Ok(Some(content_id));
                    }
                }
            }
        }
        Ok(None)
    }

    pub fn lyrics_for_track_path(&self, file_path: &Path) -> anyhow::Result<Vec<String>> {
        if let Some(content_id) = self.find_track_content_id_by_path(file_path)? {
            let mut stmt = self.conn.prepare_cached(
                "SELECT path FROM lyrics WHERE content_id = ?1 AND available = 1",
            )?;
            let rows = stmt.query_map(params![content_id], |row| row.get(0))?;
            let mut paths = Vec::new();
            for path in rows {
                paths.push(path?);
            }
            Ok(paths)
        } else {
            Ok(Vec::new())
        }
    }

    /// Example helper: insert or replace a `files` row based on path
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_file(
        &self,
        path: &str,
        norm_path: &str,
        size: i64,
        mtime: i64,
        device: Option<i64>,
        inode: Option<i64>,
        stable_key: Option<&str>,
    ) -> anyhow::Result<()> {
        // compute current unix timestamp in seconds without adding a chrono dependency
        let now_ts: i64 = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            Err(_) => 0,
        };

        self.conn.prepare_cached(UPSERT_FILE_SQL)?.execute(
            params![
                path,
                norm_path,
                size,
                mtime,
                device,
                inode,
                stable_key,
                now_ts,
                "enumerated"
            ],
        )?;

        Ok(())
    }

    /// Upsert into staging table. Used during scanning; changes are later checkpointed to main tables.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_file_staging(
        &self,
        path: &str,
        norm_path: &str,
        size: i64,
        mtime: i64,
        device: Option<i64>,
        inode: Option<i64>,
        stable_key: Option<&str>,
    ) -> anyhow::Result<()> {
        // compute current unix timestamp in seconds without adding a chrono dependency
        let now_ts: i64 = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            Err(_) => 0,
        };

        self.conn.execute(
            "INSERT INTO files_staging (path,norm_path,size,mtime,device,inode,stable_key,parsed_at,status)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(path) DO UPDATE SET
               norm_path=excluded.norm_path,
               size=excluded.size,
               mtime=excluded.mtime,
               device=excluded.device,
               inode=excluded.inode,
               stable_key=excluded.stable_key,
               parsed_at=excluded.parsed_at,
               status=excluded.status
            ",
            params![path, norm_path, size, mtime, device, inode, stable_key, now_ts, "enumerated"],
        )?;

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_track(
        &self,
        content_id: &str,
        title: Option<&str>,
        artist: Option<&str>,
        album_artist: Option<&str>,
        composer: Option<&str>,
        album: Option<&str>,
        canonical_location_id: Option<i64>,
        created_at: i64,
    ) -> anyhow::Result<()> {
        self.conn.prepare_cached(UPSERT_TRACK_SQL)?.execute(
            params![
                content_id,
                title,
                artist,
                album_artist,
                composer,
                album,
                canonical_location_id,
                created_at,
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_track_staging(
        &self,
        content_id: &str,
        title: Option<&str>,
        artist: Option<&str>,
        album_artist: Option<&str>,
        composer: Option<&str>,
        album: Option<&str>,
        canonical_location_id: Option<i64>,
        created_at: i64,
    ) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO tracks_staging (content_id,title,artist,album_artist,composer,album,canonical_location_id,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(content_id) DO UPDATE SET
               title=excluded.title,
               artist=excluded.artist,
               album_artist=excluded.album_artist,
               composer=excluded.composer,
               album=excluded.album,
               canonical_location_id=excluded.canonical_location_id,
               created_at=excluded.created_at
            ",
            params![
                content_id,
                title,
                artist,
                album_artist,
                composer,
                album,
                canonical_location_id,
                created_at,
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_location(
        &self,
        content_id: &str,
        path: &str,
        device: Option<i64>,
        inode: Option<i64>,
        size: i64,
        mtime: i64,
        last_seen: i64,
        preferred: bool,
        available: bool,
    ) -> anyhow::Result<()> {
        self.conn.prepare_cached(UPSERT_LOCATION_SQL)?.execute(
            params![
                content_id,
                path,
                device,
                inode,
                size,
                mtime,
                last_seen,
                preferred,
                available,
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_location_staging(
        &self,
        content_id: &str,
        path: &str,
        device: Option<i64>,
        inode: Option<i64>,
        size: i64,
        mtime: i64,
        last_seen: i64,
        preferred: bool,
        available: bool,
    ) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO locations_staging (content_id,path,device,inode,size,mtime,last_seen,preferred,available)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
             ON CONFLICT(path) DO UPDATE SET
               content_id=excluded.content_id,
               device=excluded.device,
               inode=excluded.inode,
               size=excluded.size,
               mtime=excluded.mtime,
               last_seen=excluded.last_seen,
               preferred=excluded.preferred,
               available=excluded.available
            ",
            params![
                content_id,
                path,
                device,
                inode,
                size,
                mtime,
                last_seen,
                preferred,
                available,
            ],
        )?;
        Ok(())
    }

    pub fn upsert_hash(
        &self,
        content_id: &str,
        algo: &str,
        full_hash: Option<&str>,
        partial_hash: Option<&str>,
        computed_at: i64,
    ) -> anyhow::Result<()> {
        self.conn.prepare_cached(UPSERT_HASH_SQL)?.execute(params![
            content_id,
            algo,
            full_hash,
            partial_hash,
            computed_at
        ])?;
        Ok(())
    }

    pub fn upsert_hash_staging(
        &self,
        content_id: &str,
        algo: &str,
        full_hash: Option<&str>,
        partial_hash: Option<&str>,
        computed_at: i64,
    ) -> anyhow::Result<()> {
        self.conn.execute(
            "INSERT INTO hashes_staging (content_id,algo,full_hash,partial_hash,computed_at)
             VALUES (?1,?2,?3,?4,?5)
             ",
            params![content_id, algo, full_hash, partial_hash, computed_at],
        )?;
        Ok(())
    }

    /// Checkpoint: atomically move staging tables into main tables and clear staging.
    pub fn checkpoint(&self) -> anyhow::Result<()> {
        // Use INSERT OR REPLACE for compatibility with older SQLite builds in test
        // environments. This will replace rows with the same primary key or unique key.
        let sql = r#"
    INSERT OR REPLACE INTO files (path,norm_path,size,mtime,device,inode,stable_key,tag_title,tag_artist,tag_album,parsed_at,status)
    SELECT path,norm_path,size,mtime,device,inode,stable_key,tag_title,tag_artist,tag_album,parsed_at,status FROM files_staging;
    DELETE FROM files_staging;

    INSERT OR REPLACE INTO tracks (content_id,title,artist,album_artist,composer,album,canonical_location_id,created_at)
    SELECT content_id,title,artist,album_artist,composer,album,canonical_location_id,created_at FROM tracks_staging;
    DELETE FROM tracks_staging;

    INSERT OR REPLACE INTO locations (content_id,path,device,inode,size,mtime,last_seen,preferred,available)
    SELECT content_id,path,device,inode,size,mtime,last_seen,preferred,available FROM locations_staging;
    DELETE FROM locations_staging;

    INSERT OR REPLACE INTO hashes (content_id,algo,full_hash,partial_hash,computed_at)
    SELECT content_id,algo,full_hash,partial_hash,computed_at FROM hashes_staging ORDER BY id;
    DELETE FROM hashes_staging;
    "#;

        self.in_transaction(sql)
    }

    /// Writes one batch of scan results straight into the library tables, in one write
    /// transaction with cached statements (instead of one autocommit per row plus a copy out
    /// of the staging tables). All or nothing: on an error the batch is rolled back.
    pub fn apply_scan_batch(&self, batch: &[ScanWrite]) -> anyhow::Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = batch.iter().try_for_each(|w| self.apply_scan_write(w));
        let result = result.and_then(|()| Ok(self.conn.execute_batch("COMMIT")?));
        if result.is_err() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        result
    }

    fn apply_scan_write(&self, write: &ScanWrite) -> anyhow::Result<()> {
        match write {
            ScanWrite::File { path, norm_path, size, mtime, stable_key, parsed_at } => {
                self.conn.prepare_cached(UPSERT_FILE_SQL)?.execute(params![
                    path,
                    norm_path,
                    size,
                    mtime,
                    Option::<i64>::None,
                    Option::<i64>::None,
                    stable_key,
                    parsed_at,
                    "enumerated"
                ])?;
            }
            ScanWrite::Track { content_id, title, artist, album_artist, composer, album, created_at } => {
                self.conn.prepare_cached(UPSERT_TRACK_SQL)?.execute(params![
                    content_id,
                    title,
                    artist,
                    album_artist,
                    composer,
                    album,
                    Option::<i64>::None,
                    created_at
                ])?;
            }
            ScanWrite::Location { content_id, path, size, mtime, last_seen } => {
                self.conn.prepare_cached(UPSERT_LOCATION_SQL)?.execute(params![
                    content_id,
                    path,
                    Option::<i64>::None,
                    Option::<i64>::None,
                    size,
                    mtime,
                    last_seen,
                    false,
                    true
                ])?;
            }
            ScanWrite::Hash { content_id, algo, partial_hash, computed_at } => {
                self.conn.prepare_cached(UPSERT_HASH_SQL)?.execute(params![
                    content_id,
                    algo,
                    Option::<String>::None,
                    partial_hash,
                    computed_at
                ])?;
            }
            ScanWrite::Lyrics { content_id, path, size, mtime, last_seen } => {
                self.conn.prepare_cached(UPSERT_LYRICS_SQL)?.execute(params![content_id, path, size, mtime, last_seen])?;
            }
        }
        Ok(())
    }

    /// Runs the statements in `body` as one write transaction. A failing statement (e.g. the
    /// database stays locked past the busy timeout) rolls everything back: a plain
    /// `BEGIN; ...; COMMIT;` batch stops at the error and leaves the transaction open, after
    /// which this connection reads a stale snapshot, holds the write lock and refuses every
    /// later `BEGIN`.
    fn in_transaction(&self, body: &str) -> anyhow::Result<()> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = self.conn.execute_batch(body).and_then(|()| self.conn.execute_batch("COMMIT"));
        if let Err(err) = result {
            let _ = self.conn.execute_batch("ROLLBACK");
            return Err(err.into());
        }
        Ok(())
    }
    /// Basic query: get file id by path
    pub fn get_file_id(&self, path: &str) -> anyhow::Result<Option<i64>> {
        let mut stmt = self.conn.prepare_cached("SELECT id FROM files WHERE path = ?1")?;
        let mut rows = stmt.query(params![path])?;
        if let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            Ok(Some(id))
        } else {
            Ok(None)
        }
    }

    /// Return groups of duplicate files that share the same stable key.
    pub fn duplicate_groups(&self) -> anyhow::Result<Vec<(String, Vec<String>)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT stable_key, path FROM files
             WHERE stable_key IS NOT NULL
               AND stable_key IN (
                   SELECT stable_key FROM files WHERE stable_key IS NOT NULL GROUP BY stable_key HAVING COUNT(*) > 1
               )
             ORDER BY stable_key, path",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;

        let mut groups = Vec::new();
        let mut current_key: Option<String> = None;
        let mut current_paths = Vec::new();

        for row in rows {
            let (key, path) = row?;
            if current_key.as_ref() != Some(&key) {
                if let Some(prev_key) = current_key.take() {
                    groups.push((prev_key, current_paths));
                    current_paths = Vec::new();
                }
                current_key = Some(key);
            }
            current_paths.push(path);
        }

        if let Some(prev_key) = current_key {
            groups.push((prev_key, current_paths));
        }

        Ok(groups)
    }

    /// Return aggregate library counts from the current meta cache.
    pub fn library_counts(&self) -> anyhow::Result<(usize, usize)> {
        let track_count: i64 = self.conn.query_row(
            "SELECT count(DISTINCT t.content_id)
             FROM tracks t
             JOIN locations l ON l.content_id = t.content_id
             WHERE l.available = 1",
            [],
            |r| r.get(0),
        )?;
        let album_count: i64 = self.conn.query_row(
            "SELECT count(DISTINCT t.album)
             FROM tracks t
             JOIN locations l ON l.content_id = t.content_id
             WHERE l.available = 1
               AND t.album IS NOT NULL AND t.album <> ''",
            [],
            |r| r.get(0),
        )?;
        Ok((album_count as usize, track_count as usize))
    }

    /// Return the most recently seen track locations from the library.
    pub fn recent_locations(&self, limit: usize) -> anyhow::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT path FROM locations WHERE available = 1 ORDER BY last_seen DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit as i64], |row| row.get(0))?;
        let mut paths = Vec::new();
        for path in rows {
            paths.push(path?);
        }
        Ok(paths)
    }

    /// Return a list of recently seen library directories.
    pub fn recent_directories(&self, limit: usize) -> anyhow::Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT path FROM locations WHERE available = 1 ORDER BY last_seen DESC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut dirs = Vec::new();
        let mut seen = HashSet::new();

        for path in rows {
            let path: String = path?;
            if let Some(parent) = std::path::Path::new(&path).parent() {
                if let Some(parent_str) = parent.to_str() {
                    if seen.insert(parent_str.to_string()) {
                        dirs.push(parent_str.to_string());
                        if dirs.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }

        Ok(dirs)
    }

    fn decode_album_identifier(album_id: &str) -> (&str, &str) {
        album_id.split_once('\0').unwrap_or((album_id, ""))
    }

    fn sort_location_paths(paths: &mut [String]) {
        paths.sort_by_cached_key(|p| file_name_key(p));
    }

    /// Return distinct album names in the library.
    pub fn library_albums(&self) -> anyhow::Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT t.album
             FROM tracks t
             JOIN locations l ON l.content_id = t.content_id
             WHERE l.available = 1
               AND t.album IS NOT NULL AND t.album <> ''
             ORDER BY t.album COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |row| Ok(row.get::<_, String>(0)?))?;
        let mut albums = Vec::new();
        for album in rows {
            albums.push(album?);
        }
        Ok(albums)
    }

    /// Return distinct artist names in the library.
    pub fn library_artists(&self) -> anyhow::Result<Vec<String>> {
        self.library_artists_by_kind("artist")
    }

    /// Return distinct names for the selected artist-like kind.
    /// kind: "artist" | "album_artist" | "composer"
    pub fn library_artists_by_kind(&self, kind: &str) -> anyhow::Result<Vec<String>> {
        let col = match kind {
            "artist" => "artist",
            "album_artist" => "album_artist",
            "composer" => "composer",
            _ => "artist",
        };
        let sql = format!(
            "SELECT DISTINCT t.{col} FROM tracks t JOIN locations l ON l.content_id = t.content_id WHERE l.available = 1 AND t.{col} IS NOT NULL AND t.{col} <> '' ORDER BY t.{col} COLLATE NOCASE"
        );
        let mut stmt = self.conn.prepare_cached(
            &sql,
        )?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        let mut artists = Vec::new();
        for artist in rows {
            artists.push(artist?);
        }
        Ok(artists)
    }

    /// Return track titles grouped by album.
    pub fn library_tracks_by_album(&self, album: &str) -> anyhow::Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT COALESCE(t.title, '')
             FROM tracks t
             JOIN locations l ON l.content_id = t.content_id
             WHERE l.available = 1
               AND t.album = ?1
             ORDER BY COALESCE(t.title, '') COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![album], |row| row.get::<_, String>(0))?;
        let mut titles = Vec::new();
        for title in rows {
            titles.push(title?);
        }
        Ok(titles)
    }

    /// Return playable location paths grouped by a unique album identifier.
    pub fn library_tracks_by_album_id(&self, album_id: &str) -> anyhow::Result<Vec<String>> {
        let (album, album_owner) = Self::decode_album_identifier(album_id);
        if album_owner.is_empty() {
            let mut stmt = self.conn.prepare_cached(
                "SELECT l.path
                 FROM tracks t
                 JOIN locations l ON l.content_id = t.content_id
                 WHERE l.available = 1
                   AND t.album = ?1",
            )?;
            let rows = stmt.query_map(params![album], |row| row.get::<_, String>(0))?;
            let mut paths = Vec::new();
            for path in rows {
                paths.push(path?);
            }
            Self::sort_location_paths(&mut paths);
            return Ok(paths);
        }

        let mut stmt = self.conn.prepare_cached(
            "SELECT l.path
             FROM tracks t
             JOIN locations l ON l.content_id = t.content_id
             WHERE l.available = 1
               AND t.album = ?1
               AND COALESCE(NULLIF(t.album_artist, ''), NULLIF(t.artist, ''), '') = ?2",
        )?;
        let rows = stmt.query_map(params![album, album_owner], |row| row.get::<_, String>(0))?;
        let mut paths = Vec::new();
        for path in rows {
            paths.push(path?);
        }

        Self::sort_location_paths(&mut paths);

        Ok(paths)
    }

    /// Return track titles grouped by artist.
    pub fn library_tracks_by_artist(&self, artist: &str) -> anyhow::Result<Vec<String>> {
        self.library_track_titles_by_artist(artist)
    }

    /// Return location paths grouped by selected artist-like kind, sorted by
    /// album name then file name.
    pub fn library_track_locations_by_artist_kind(
        &self,
        kind: &str,
        artist_name: &str,
    ) -> anyhow::Result<Vec<String>> {
        let col = match kind {
            "artist" => "artist",
            "album_artist" => "album_artist",
            "composer" => "composer",
            _ => "artist",
        };
        let sql = format!(
            "SELECT COALESCE(t.album, ''), l.path
             FROM tracks t
             JOIN locations l ON l.content_id = t.content_id
             WHERE l.available = 1
               AND t.{col} = ?1"
        );
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params![artist_name], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut items: Vec<(String, String)> = Vec::new();
        for row in rows {
            items.push(row?);
        }

        items.sort_by_cached_key(|(album, path)| (album.to_ascii_lowercase(), file_name_key(path)));

        Ok(items.into_iter().map(|(_, path)| path).collect())
    }

    /// Return track titles grouped by artist.
    pub fn library_track_titles_by_artist(&self, artist: &str) -> anyhow::Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT COALESCE(t.title, '')
             FROM tracks t
             JOIN locations l ON l.content_id = t.content_id
             WHERE l.available = 1
               AND t.artist = ?1
             ORDER BY COALESCE(t.title, '') COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![artist], |row| row.get(0))?;
        let mut titles = Vec::new();
        for title in rows {
            titles.push(title?);
        }
        Ok(titles)
    }

    /// Return title/artist/album by an exact location path.
    pub fn track_metadata_by_location(
        &self,
        location_path: &str,
    ) -> anyhow::Result<Option<(String, String, String)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT COALESCE(t.title, ''), COALESCE(t.artist, ''), COALESCE(t.album, '')
             FROM locations l
             JOIN tracks t ON t.content_id = l.content_id
             WHERE l.path = ?1
             LIMIT 1",
        )?;
        let mut rows = stmt.query(params![location_path])?;
        if let Some(row) = rows.next()? {
            Ok(Some((row.get(0)?, row.get(1)?, row.get(2)?)))
        } else {
            Ok(None)
        }
    }

    /// Return one representative location path for the given album.
    pub fn album_representation_path(&self, album: &str) -> anyhow::Result<Option<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT l.path
             FROM locations l
             JOIN tracks t ON t.content_id = l.content_id
             WHERE t.album = ?1
             ORDER BY l.last_seen DESC
             LIMIT 1",
        )?;
        let mut rows = stmt.query(params![album])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    /// Return candidate location paths for an album ordered by availability/recency.
    pub fn album_location_paths(&self, album: &str, limit: usize) -> anyhow::Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT l.path
             FROM locations l
             JOIN tracks t ON t.content_id = l.content_id
             WHERE t.album = ?1
             ORDER BY l.available DESC, l.preferred DESC, l.last_seen DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![album, limit as i64], |row| row.get(0))?;
        let mut paths = Vec::new();
        for path in rows {
            paths.push(path?);
        }
        Ok(paths)
    }

    /// Clear all cached library metadata and locations from the meta cache.
    pub fn clear_library(&self) -> anyhow::Result<()> {
        self.in_transaction(
            "DELETE FROM locations;
             DELETE FROM hashes;
             DELETE FROM lyrics;
             DELETE FROM files;
             DELETE FROM tracks;
             DELETE FROM locations_staging;
             DELETE FROM hashes_staging;
             DELETE FROM files_staging;
             DELETE FROM tracks_staging;",
        )?;
        Ok(())
    }
 
     /// Return a hierarchical tree of scanned library directories.
    pub fn library_directories(&self, limit: usize) -> anyhow::Result<Vec<LibraryDirectoryDto>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT path FROM locations WHERE available = 1")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut dirs = HashSet::new();

        for path in rows {
            let path: String = path?;
            let mut current = PathBuf::from(&path);
            while let Some(parent) = current.parent() {
                if parent.as_os_str().is_empty() {
                    break;
                }
                dirs.insert(parent.to_path_buf());
                current = parent.to_path_buf();
            }
        }

        let mut children: std::collections::HashMap<PathBuf, Vec<PathBuf>> = std::collections::HashMap::new();
        let mut roots = Vec::new();

        for dir in dirs.iter() {
            if let Some(parent) = dir.parent() {
                if dirs.contains(parent) {
                    children.entry(parent.to_path_buf()).or_default().push(dir.clone());
                } else {
                    roots.push(dir.clone());
                }
            }
        }

        let mut sorted_roots: Vec<_> = roots.into_iter().collect();
        sorted_roots.sort();

        fn build_tree(
            path: PathBuf,
            children: &std::collections::HashMap<PathBuf, Vec<PathBuf>>,
            limit: usize,
        ) -> LibraryDirectoryDto {
            let mut child_nodes = children
                .get(&path)
                .cloned()
                .unwrap_or_default();
            child_nodes.sort();
            let children = child_nodes
                .into_iter()
                .take(limit)
                .map(|child| build_tree(child, children, limit))
                .collect();
            LibraryDirectoryDto {
                path: path.to_string_lossy().to_string(),
                children,
            }
        }

        let mut result = Vec::new();
        for root in sorted_roots.into_iter().take(limit) {
            result.push(build_tree(root, &children, limit));
        }

        Ok(result)
    }

    /// Return playable location paths under the given directory path.
    pub fn library_tracks_by_directory(&self, directory: &str) -> anyhow::Result<Vec<String>> {
        // Everything under `directory/` is the half-open range [`directory/`, `directory0`)
        // (`0` follows `/` and `]` follows `\\`), which the unique index on `locations.path`
        // answers directly; a `LIKE` pattern scanned every location (and treated `_` / `%` in
        // folder names as wildcards).
        let mut lower = directory.to_string();
        if !lower.ends_with(MAIN_SEPARATOR) {
            lower.push(MAIN_SEPARATOR);
        }
        let mut upper = lower[..lower.len() - MAIN_SEPARATOR.len_utf8()].to_string();
        upper.push(char::from(MAIN_SEPARATOR as u8 + 1));

        let mut stmt = self.conn.prepare_cached(
            "SELECT DISTINCT l.path FROM tracks t JOIN locations l ON l.content_id = t.content_id
             WHERE l.available = 1 AND (l.path = ?1 OR (l.path >= ?2 AND l.path < ?3))",
        )?;
        let rows = stmt.query_map(params![directory, lower, upper], |row| row.get::<_, String>(0))?;
        let mut paths = Vec::new();
        for path in rows {
            paths.push(path?);
        }
        Self::sort_location_paths(&mut paths);
        Ok(paths)
    }

    /// Batch version of [`MetaCache::track_metadata_by_location`]: resolve
    /// display metadata for many location paths with one query per 500 paths
    /// (instead of one query per row). Paths that are not in the library are
    /// simply absent from the returned map.
    ///
    /// Intended use: call once when a track list changes (not per frame) and
    /// keep the map next to the list.
    pub fn track_metadata_many<S: AsRef<str>>(
        &self,
        location_paths: &[S],
    ) -> anyhow::Result<HashMap<String, TrackMetadataRow>> {
        let mut result = HashMap::with_capacity(location_paths.len());
        for chunk in location_paths.chunks(BATCH_LOOKUP_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT l.path, COALESCE(t.title, ''), COALESCE(t.artist, ''), COALESCE(t.album, ''),
                        COALESCE(t.album_artist, ''), COALESCE(t.composer, '')
                 FROM locations l
                 JOIN tracks t ON t.content_id = l.content_id
                 WHERE l.path IN ({placeholders})"
            );
            // Full chunks share one cached statement; only the final partial
            // chunk prepares a statement of a new size.
            let mut stmt = self.conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(chunk.iter().map(|p| p.as_ref())),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        TrackMetadataRow {
                            title: row.get(1)?,
                            artist: row.get(2)?,
                            album: row.get(3)?,
                            album_artist: row.get(4)?,
                            composer: row.get(5)?,
                        },
                    ))
                },
            )?;
            for row in rows {
                let (path, meta) = row?;
                // A path is UNIQUE in `locations`; keep the first row anyway.
                result.entry(path).or_insert(meta);
            }
        }
        Ok(result)
    }

    /// Expose a raw connection reference for advanced ops (use carefully)
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// A cloneable, thread-safe handle to one long-lived [`MetaCache`] connection.
///
/// `rusqlite::Connection` is `Send` but not `Sync`, so the connection lives
/// behind a mutex. Obtain the process-wide default handle with
/// [`MetaCache::shared`], or wrap a specific database with
/// [`SharedMetaCache::open`] / [`SharedMetaCache::new`].
///
/// Do not call `with`/`try_with` re-entrantly from inside the closure (the
/// mutex is not re-entrant; `with` would deadlock, `try_with` returns `None`).
#[derive(Clone)]
pub struct SharedMetaCache {
    inner: Arc<Mutex<MetaCache>>,
    path: Arc<PathBuf>,
}

impl SharedMetaCache {
    /// Wrap an already-open cache. Its busy timeout is left unchanged.
    pub fn new(cache: MetaCache) -> Self {
        let path = Arc::new(cache.path().to_path_buf());
        Self {
            inner: Arc::new(Mutex::new(cache)),
            path,
        }
    }

    /// Open (or create) the database at `path` with [`UI_BUSY_TIMEOUT`].
    pub fn open<P: AsRef<Path>>(path: P) -> anyhow::Result<Self> {
        let cache = MetaCache::new(path)?;
        cache.set_busy_timeout(UI_BUSY_TIMEOUT)?;
        Ok(Self::new(cache))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run `f` with the connection, waiting for other users of this handle.
    pub fn with<R>(&self, f: impl FnOnce(&MetaCache) -> R) -> R {
        let guard = self.lock();
        f(&guard)
    }

    /// Run `f` only if the connection is free right now; never blocks.
    /// Returns `None` when another thread is currently using the handle.
    pub fn try_with<R>(&self, f: impl FnOnce(&MetaCache) -> R) -> Option<R> {
        match self.inner.try_lock() {
            Ok(guard) => Some(f(&guard)),
            Err(TryLockError::Poisoned(poisoned)) => Some(f(&poisoned.into_inner())),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// Lock the connection for several calls in a row.
    pub fn lock(&self) -> MutexGuard<'_, MetaCache> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// True when both handles share the same underlying connection.
    pub fn ptr_eq(&self, other: &SharedMetaCache) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

impl std::fmt::Debug for SharedMetaCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedMetaCache").field("path", &self.path).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(cache: &MetaCache, n: usize) {
        let conn = cache.connection();
        conn.execute_batch("BEGIN").unwrap();
        for i in 0..n {
            let cid = format!("c{i}");
            conn.execute(
                "INSERT INTO tracks (content_id, title, artist, album, album_artist, composer) VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
                params![cid, format!("Title {i}"), format!("Artist {}", i % 7), format!("Album {}", i % 13), "AA"],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO locations (content_id, path, last_seen, available) VALUES (?1, ?2, ?3, 1)",
                params![cid, format!("/music/d{}/t{i}.flac", i % 10), i as i64],
            )
            .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
    }

    #[test]
    fn track_metadata_many_matches_single_lookups_across_chunks() {
        let cache = MetaCache::new(":memory:").unwrap();
        seed(&cache, 1_234);
        let mut paths: Vec<String> = (0..1_234).map(|i| format!("/music/d{}/t{i}.flac", i % 10)).collect();
        paths.push("/not/in/library.mp3".to_string());

        let map = cache.track_metadata_many(&paths).unwrap();
        assert_eq!(map.len(), 1_234);
        assert!(!map.contains_key("/not/in/library.mp3"));
        for path in paths.iter().take(1_234).step_by(97) {
            let (title, artist, album) = cache.track_metadata_by_location(path).unwrap().unwrap();
            let row = &map[path];
            assert_eq!((row.title.as_str(), row.artist.as_str(), row.album.as_str()), (title.as_str(), artist.as_str(), album.as_str()));
            assert_eq!(row.album_artist, "AA");
            assert_eq!(row.composer, "");
        }
        let empty: [&str; 0] = [];
        assert!(cache.track_metadata_many(&empty).unwrap().is_empty());
    }

    #[test]
    fn reopening_skips_schema_ddl_and_keeps_data() {
        let dir = std::env::temp_dir().join(format!("lrc_meta_cache_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("reopen.db");
        let _ = std::fs::remove_file(&db);
        {
            let cache = MetaCache::new(&db).unwrap();
            seed(&cache, 3);
            let v: i64 = cache.connection().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(v, SCHEMA_VERSION);
        }
        let start = std::time::Instant::now();
        let cache = MetaCache::new(&db).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(cache.library_counts().unwrap().1, 3);
        // Index from schema v2 exists.
        let idx: i64 = cache
            .connection()
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='index' AND name='idx_locations_available_last_seen'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 1);
        assert!(elapsed < Duration::from_secs(1), "reopen took {elapsed:?}");
        drop(cache);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_version_changes_only_for_other_connections() {
        let dir = std::env::temp_dir().join(format!("lrc_meta_cache_dv_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("dv.db");
        let _ = std::fs::remove_file(&db);
        let reader = MetaCache::new(&db).unwrap();
        let writer = MetaCache::new(&db).unwrap();
        let v0 = reader.data_version().unwrap();
        seed(&reader, 1); // own write
        assert_eq!(reader.data_version().unwrap(), v0);
        writer.connection().execute("UPDATE locations SET last_seen = 99", []).unwrap();
        assert_ne!(reader.data_version().unwrap(), v0);
        drop((reader, writer));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_batch_rolls_back_and_the_connection_stays_usable() {
        let dir = std::env::temp_dir().join(format!(
            "lrc_txn_{}_{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("meta.db");
        let ui = MetaCache::new(&db).unwrap();
        let scanner = MetaCache::new(&db).unwrap();
        seed(&scanner, 3);
        ui.set_busy_timeout(Duration::from_millis(20)).unwrap();

        // The scanner holds the write lock, so the UI's clear gives up after the timeout.
        scanner.connection().execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(ui.clear_library().is_err());
        scanner.connection().execute_batch("COMMIT").unwrap();

        // Nothing was left open: the UI sees the scanner's data and can clear it now.
        assert!(ui.connection().is_autocommit(), "no transaction left open");
        assert_eq!(ui.library_counts().unwrap().1, 3);
        ui.clear_library().unwrap();
        assert_eq!(scanner.library_counts().unwrap().1, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn many_connections_can_open_a_fresh_database_at_once() {
        // The scan worker, a scan job and the UI open the same new file together: the loser of
        // the schema / WAL setup must wait, not fail with "database is locked".
        for round in 0..20 {
            let dir = std::env::temp_dir().join(format!(
                "lrc_open_race_{}_{round}_{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let db = dir.join("meta.db");
            let barrier = Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let (db, barrier) = (db.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        MetaCache::new(&db).map(|_| ()).map_err(|e| format!("{e:#}"))
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap().expect("opening a fresh database failed");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn shared_handle_is_reused_and_try_with_never_blocks() {
        let a = MetaCache::shared().unwrap();
        let b = MetaCache::shared().unwrap();
        assert!(a.ptr_eq(&b));

        let mem = SharedMetaCache::new(MetaCache::new(":memory:").unwrap());
        let guard = mem.lock();
        let other = mem.clone();
        let blocked = std::thread::spawn(move || other.try_with(|_| ()).is_none())
            .join()
            .unwrap();
        assert!(blocked, "try_with must return None while locked");
        drop(guard);
        assert_eq!(mem.try_with(|c| c.library_counts().unwrap()), Some((0, 0)));
    }

    fn track_writes(path: &str, title: &str) -> Vec<ScanWrite> {
        vec![
            ScanWrite::File { path: path.into(), norm_path: path.into(), size: 10, mtime: 20, stable_key: Some("k".into()), parsed_at: 1 },
            ScanWrite::Track {
                content_id: path.into(),
                title: Some(title.into()),
                artist: Some("A".into()),
                album_artist: Some("A".into()),
                composer: None,
                album: Some("B".into()),
                created_at: 1,
            },
            ScanWrite::Location { content_id: path.into(), path: path.into(), size: 10, mtime: 20, last_seen: 1 },
            ScanWrite::Hash { content_id: path.into(), algo: "p".into(), partial_hash: Some("h".into()), computed_at: 1 },
        ]
    }

    fn count(cache: &MetaCache, sql: &str) -> i64 {
        cache.connection().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn scan_batches_upsert_and_rescans_do_not_duplicate_hashes() {
        let cache = MetaCache::new(":memory:").unwrap();
        let mut batch = track_writes("/m/a.flac", "one");
        batch.extend(track_writes("/m/b.flac", "two"));
        batch.push(ScanWrite::Lyrics { content_id: Some("/m/a.flac".into()), path: "/m/a.lrc".into(), size: 1, mtime: 2, last_seen: 3 });
        cache.apply_scan_batch(&batch).unwrap();
        // A rescan of a changed file rewrites its rows.
        cache.apply_scan_batch(&track_writes("/m/a.flac", "renamed")).unwrap();
        assert_eq!(cache.library_counts().unwrap(), (1, 2));
        assert_eq!(count(&cache, "SELECT count(*) FROM hashes"), 2);
        assert_eq!(count(&cache, "SELECT count(*) FROM files"), 2);
        assert_eq!(count(&cache, "SELECT count(*) FROM lyrics WHERE content_id = '/m/a.flac'"), 1);
        let (title, _, _) = cache.track_metadata_by_location("/m/a.flac").unwrap().unwrap();
        assert_eq!(title, "renamed");
    }

    #[test]
    fn a_failing_scan_batch_writes_nothing() {
        let cache = MetaCache::new(":memory:").unwrap();
        cache.connection().execute_batch("CREATE TRIGGER no_b BEFORE INSERT ON locations WHEN NEW.path = '/m/b.flac' BEGIN SELECT RAISE(ABORT, 'no'); END;").unwrap();
        let mut batch = track_writes("/m/a.flac", "one");
        batch.extend(track_writes("/m/b.flac", "two"));
        assert!(cache.apply_scan_batch(&batch).is_err());
        assert_eq!(count(&cache, "SELECT count(*) FROM tracks"), 0);
        // The connection is usable afterwards (no transaction left open).
        cache.apply_scan_batch(&track_writes("/m/a.flac", "one")).unwrap();
        assert_eq!(count(&cache, "SELECT count(*) FROM tracks"), 1);
    }

    #[test]
    fn opening_an_older_database_removes_duplicate_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("old.db");
        {
            let cache = MetaCache::new(&db).unwrap();
            let c = cache.connection();
            c.execute_batch(
                "DROP INDEX idx_hashes_content_algo;
                 INSERT INTO tracks (content_id) VALUES ('/a'), ('/b');
                 INSERT INTO hashes (content_id, algo, partial_hash) VALUES ('/a', 'p', 'old'), ('/a', 'p', 'new'), ('/b', 'p', 'x');
                 PRAGMA user_version = 3;",
            )
            .unwrap();
        }
        let cache = MetaCache::new(&db).unwrap();
        assert_eq!(count(&cache, "SELECT count(*) FROM hashes"), 2);
        let kept: String = cache.connection().query_row("SELECT partial_hash FROM hashes WHERE content_id = '/a'", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, "new", "the latest row survives");
        assert_eq!(count(&cache, "SELECT count(*) FROM sqlite_master WHERE name = 'idx_hashes_content_algo'"), 1);
        assert_eq!(count(&cache, "PRAGMA user_version"), SCHEMA_VERSION);
    }

    #[test]
    fn tracks_by_directory_is_a_path_prefix_match() {
        let cache = MetaCache::new(":memory:").unwrap();
        let sep = MAIN_SEPARATOR;
        let path = |p: &str| p.replace('/', &sep.to_string());
        let mut batch = Vec::new();
        for p in ["/m/a_b/2.flac", "/m/a_b/1.FLAC", "/m/a_b/sub/3.flac", "/m/axb/4.flac", "/m/a_b2/5.flac", "/m/A_B/6.flac"] {
            batch.extend(track_writes(&path(p), "t"));
        }
        cache.apply_scan_batch(&batch).unwrap();
        let got = cache.library_tracks_by_directory(&path("/m/a_b")).unwrap();
        // `_` is not a wildcard, a sibling with the same prefix is not inside, sorted by file name.
        assert_eq!(got, ["/m/a_b/1.FLAC", "/m/a_b/2.flac", "/m/a_b/sub/3.flac"].map(path));
        assert_eq!(cache.library_tracks_by_directory(&path("/m/a_b/")).unwrap().len(), 3);
    }
}
