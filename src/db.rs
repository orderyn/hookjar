//! Opens the database file and makes sure only one server uses it.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Error, Result, anyhow, bail};
use rusqlite::{Connection, OpenFlags};

pub const SCHEMA_VERSION: i64 = 1;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The IDs of all webhooks whose newest delivery failed. Test sends don't count.
/// SQLite only uses its index if the query repeats the index's own condition.
pub const FAILED: &str = "SELECT d.event_id FROM deliveries d
     WHERE d.state = 'failed' AND d.state <> 'pending' AND d.id =
       (SELECT max(id) FROM deliveries WHERE event_id = d.event_id AND sent_to IS NULL)";

pub fn default_path() -> Result<PathBuf> {
    let dir = dirs::data_local_dir().context("can't find your user data folder, use --db")?;
    Ok(dir.join("hookjar").join("hookjar.db"))
}

/// How long a starting server waits for the lock. `server_is_running` may hold it for a
/// moment, and Windows can take a while to release that of a server that just ended.
const LOCK_PATIENCE: Duration = Duration::from_secs(2);

/// Held while a server runs. The system releases it even after `kill -9`.
#[derive(Debug)]
pub struct ServerLock {
    _file: File,
}

impl ServerLock {
    pub fn acquire(db: &Path) -> Result<Self> {
        create_parent(db)?;

        let path = lock_path(db);
        let file = private_file(&path)
            .with_context(|| format!("can't open the lock file {}", path.display()))?;
        let end = Instant::now() + LOCK_PATIENCE;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(TryLockError::WouldBlock) if Instant::now() < end => {
                    sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => bail!(
                    "another hookjar is already using {}. Stop it, or choose another file with --db",
                    db.display()
                ),
                Err(TryLockError::Error(error)) => {
                    return Err(error).with_context(|| format!("can't lock {}", path.display()));
                }
            }
        }
    }
}

/// Whether a server is using this database right now.
pub fn server_is_running(db: &Path) -> Result<bool> {
    let path = lock_path(db);
    let context = || format!("can't check the lock file {}", path.display());
    let file = match File::open(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        file => file.with_context(context)?,
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error).with_context(context),
    }
}

fn lock_path(db: &Path) -> PathBuf {
    let mut name = OsString::from(db);
    name.push(".lock");
    name.into()
}

pub fn open(path: &Path) -> Result<Connection> {
    open_file(path).with_context(|| format!("can't open the database {}", path.display()))
}

/// For the commands that only look. It never creates or changes the database, and
/// works while a server is running.
pub fn open_to_read(path: &Path) -> Result<Connection> {
    open_existing(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

/// For commands that change something. It never creates a database, and works while
/// a server is running.
pub fn open_to_change(path: &Path) -> Result<Connection> {
    let db = open_existing(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    keep_safe(&db)?;
    Ok(db)
}

fn open_existing(path: &Path, access: OpenFlags) -> Result<Connection> {
    let context = || format!("can't open the database {}", path.display());
    if !path.try_exists().with_context(context)? {
        bail!(
            "there is no database at {}. Start `hookjar listen` first, or choose another file with --db",
            path.display()
        );
    }
    let open = || {
        let db = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        if is_new(&db)? {
            bail!("it is empty");
        }
        Ok(db)
    };
    open().with_context(context)
}

/// Explains why a webhook isn't there.
pub fn not_found(db: &Connection, path: &Path, id: i64) -> Error {
    // SQLite remembers the last ID, and never uses one twice.
    let sql = "SELECT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'events' AND seq >= ?)";
    match db.query_row(sql, [id], |row| row.get(0)) {
        Ok(true) => anyhow!(
            "webhook {id} was old, so it was deleted. \
             `hookjar listen` has --keep and --keep-failed to keep them longer"
        ),
        _ => anyhow!("there is no webhook {id} in {}", path.display()),
    }
}

fn open_file(path: &Path) -> Result<Connection> {
    create_parent(path)?;
    // Create it ourselves so that only the owner can read it. SQLite gives its
    // extra files the same permissions.
    private_file(path)?;

    let mut db = Connection::open(path)?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    let is_new = is_new(&db)?;

    if is_new {
        // Only has an effect before the first table exists. Later, it would be a
        // write that stops hookjar from starting if the disk is full.
        db.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    }
    let mode: String = db.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    if mode != "wal" {
        bail!("SQLite can't use WAL mode here. The file must be on a local disk");
    }
    keep_safe(&db)?;

    if is_new {
        let tx = db.transaction()?;
        tx.execute_batch(include_str!("schema.sql"))?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        tx.commit()?;
    }
    Ok(db)
}

/// SQLite doesn't store these settings in the file.
fn keep_safe(db: &Connection) -> rusqlite::Result<()> {
    // Sync to disk on every commit. Without this, a power cut could lose
    // webhooks that were already answered with 200.
    db.pragma_update(None, "synchronous", "FULL")?;
    db.pragma_update(None, "fullfsync", true)?;
    db.pragma_update(None, "foreign_keys", true)
}

/// Fails if the file isn't ours.
fn is_new(db: &Connection) -> Result<bool> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let tables: i64 = db.query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))?;
    match (version, tables) {
        (SCHEMA_VERSION, _) => Ok(false),
        (0, 0) => Ok(true),
        (0, _) => bail!("this file belongs to another program"),
        _ => bail!("it was made by a newer version of hookjar"),
    }
}

fn create_parent(path: &Path) -> Result<()> {
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir).with_context(|| format!("can't create {}", dir.display()))?;
    }
    Ok(())
}

fn private_file(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pragma(db: &Connection, name: &str) -> i64 {
        db.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn new_file_has_the_settings_that_keep_webhooks_safe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("some/new/folder/hookjar.db");

        // The second time, the file already exists.
        for _ in 0..2 {
            let db = open(&path).unwrap();
            assert_eq!(pragma(&db, "synchronous"), 2, "FULL");
            assert_eq!(pragma(&db, "fullfsync"), 1);
            assert_eq!(pragma(&db, "foreign_keys"), 1);
            assert_eq!(pragma(&db, "auto_vacuum"), 2, "INCREMENTAL");
            assert_eq!(pragma(&db, "user_version"), SCHEMA_VERSION);
        }
    }

    #[test]
    fn opening_an_existing_file_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let first = open(&path).unwrap();
        let changes = || -> i64 { pragma(&first, "data_version") };

        let before = changes();
        let second = open(&path).unwrap();
        assert_eq!(changes(), before);
        second.execute("DELETE FROM events", []).unwrap();
        second
            .pragma_update(None, "user_version", SCHEMA_VERSION)
            .unwrap();
        assert_ne!(changes(), before, "a write is noticed");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_can_read_the_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let _lock = ServerLock::acquire(&path).unwrap();
        let _db = open(&path).unwrap();

        let mut names = Vec::new();
        for entry in fs::read_dir(dir.path()).unwrap() {
            let entry = entry.unwrap();
            let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{:?}", entry.file_name());
            names.push(entry.file_name());
        }
        assert_eq!(names.len(), 4, "database, wal, shm and lock: {names:?}");
    }

    #[test]
    fn refuses_files_it_did_not_make() {
        let dir = tempfile::tempdir().unwrap();

        let other = dir.path().join("other.db");
        Connection::open(&other)
            .unwrap()
            .execute_batch("CREATE TABLE theirs (x)")
            .unwrap();
        let error = format!("{:#}", open(&other).unwrap_err());
        assert!(error.contains("another program"), "{error}");

        let newer = dir.path().join("newer.db");
        open(&newer)
            .unwrap()
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let error = format!("{:#}", open(&newer).unwrap_err());
        assert!(error.contains("newer version"), "{error}");

        let text = dir.path().join("notes.txt");
        fs::write(&text, "this is not a database, just some text".repeat(50)).unwrap();
        assert!(open(&text).is_err());
        assert!(
            fs::read_to_string(&text)
                .unwrap()
                .starts_with("this is not")
        );
    }

    #[test]
    fn looking_never_creates_or_changes_anything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");

        let error = open_to_read(&path).unwrap_err().to_string();
        assert!(error.contains("there is no database at"), "{error}");
        assert!(!path.exists());

        fs::write(&path, "").unwrap();
        assert!(open_to_read(&path).is_err());
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);

        let _server = open(&path).unwrap();
        let db = open_to_read(&path).unwrap();
        assert!(db.execute("DELETE FROM events", []).is_err());
    }

    #[test]
    fn changing_is_safe_but_never_creates_anything() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        assert!(open_to_change(&path).is_err());
        assert!(!path.exists());

        drop(open(&path).unwrap());
        let db = open_to_change(&path).unwrap();
        assert_eq!(pragma(&db, "synchronous"), 2, "FULL");
        assert_eq!(pragma(&db, "fullfsync"), 1);
        assert_eq!(pragma(&db, "foreign_keys"), 1);
        db.execute("DELETE FROM events", []).unwrap();
    }

    #[test]
    fn a_deleted_webhook_is_not_one_that_never_existed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        let db = open(&path).unwrap();
        let reason = |id| not_found(&db, &path, id).to_string();
        assert!(reason(1).starts_with("there is no webhook 1 in "));

        db.execute_batch(
            "INSERT INTO events (received_at, method, path, headers, body) VALUES
               (0, 'POST', '/', x'', x''), (0, 'POST', '/', x'', x'');
             DELETE FROM events;",
        )
        .unwrap();
        for id in [1, 2] {
            assert!(reason(id).contains("was old, so it was deleted"));
        }
        assert!(reason(3).starts_with("there is no webhook 3 in "));
    }

    #[test]
    fn knows_whether_a_server_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");
        assert!(!server_is_running(&path).unwrap());
        assert!(!lock_path(&path).exists());

        let server = ServerLock::acquire(&path).unwrap();
        assert!(server_is_running(&path).unwrap());
        drop(server);
        assert!(!server_is_running(&path).unwrap());

        // Someone else is asking at the moment when a server starts.
        let asking = File::open(lock_path(&path)).unwrap();
        asking.lock_shared().unwrap();
        let soon = std::thread::spawn(move || {
            sleep(Duration::from_millis(300));
            drop(asking);
        });
        ServerLock::acquire(&path).unwrap();
        soon.join().unwrap();
    }

    #[test]
    fn only_one_server_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hookjar.db");

        let first = ServerLock::acquire(&path).unwrap();
        let error = ServerLock::acquire(&path).unwrap_err().to_string();
        assert!(error.contains("already using"), "{error}");

        drop(first);
        ServerLock::acquire(&path).unwrap();
    }
}
