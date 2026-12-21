//! SQLite storage: schema, migrations and the daemon's writer.
//!
//! One file, by default `$XDG_DATA_HOME/hyprdwell/hyprdwell.db`, in WAL mode
//! so the TUI can read while the daemon writes. The daemon is the only writer
//! and the only one that runs migrations; a lock file next to the database
//! keeps a second daemon from recording the same time twice.
//!
//! This is the one module in `core` that does I/O; the recorder stays pure
//! and only produces [`Op`]s for [`Writer::apply`].

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::recorder::{Interval, Key, Op};

/// Schema changes, applied in order; `PRAGMA user_version` counts how many
/// have run. Never edit a released migration: append a new one.
const MIGRATIONS: &[&str] = &[
    // 1: focus intervals. Times are unix ms, UTC. `title` is NULL when titles
    // are disabled or stripped by a privacy rule.
    "CREATE TABLE intervals (
         id        INTEGER PRIMARY KEY,
         start_ms  INTEGER NOT NULL,
         end_ms    INTEGER NOT NULL CHECK (end_ms >= start_ms),
         class     TEXT    NOT NULL,
         title     TEXT,
         workspace TEXT,
         monitor   TEXT,
         idle      INTEGER NOT NULL DEFAULT 0
     ) STRICT;
     CREATE INDEX intervals_start ON intervals (start_ms);",
];

/// Schema version this build reads and writes.
#[allow(clippy::cast_possible_wrap)] // a handful of migrations
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// How many recently inserted rows the writer remembers. The recorder only
/// ever extends its open row or the one it just ended (when a quick detour
/// is merged back), so a handful is plenty.
const RECENT_ROWS: usize = 8;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("can't determine the data directory (is $HOME set?)")]
    NoDataDir,
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error(
        "database schema version {found} is newer than this hyprdwell supports \
         ({SCHEMA_VERSION}); upgrade hyprdwell"
    )]
    TooNew { found: i64 },
    #[error("another hyprdwelld is already recording to this database")]
    Locked(PathBuf),
    #[error("SQLite refused WAL mode (journal mode is {0:?})")]
    NoWal(String),
    #[error("no row known for interval {0:?}")]
    UnknownKey(Key),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

/// `$XDG_DATA_HOME/hyprdwell/hyprdwell.db`, usually
/// `~/.local/share/hyprdwell/hyprdwell.db`.
pub fn default_path() -> Result<PathBuf, Error> {
    directories::ProjectDirs::from("", "", "hyprdwell")
        .map(|dirs| dirs.data_dir().join("hyprdwell.db"))
        .ok_or(Error::NoDataDir)
}

/// The daemon's handle on the database.
#[derive(Debug)]
pub struct Writer {
    conn: Connection,
    /// Database row ids of recently inserted intervals, oldest first.
    rows: VecDeque<(Key, i64)>,
    /// Held for the writer's lifetime; released by the OS even on a crash.
    _lock: File,
}

impl Writer {
    /// Opens or creates the database, enables WAL and brings the schema up
    /// to date. Fails with [`Error::Locked`] if another writer has it open.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let io_err = |path: &Path| {
            let path = path.to_owned();
            move |source| Error::Io { path, source }
        };
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(io_err(dir))?;
        }

        // flock on a separate file: SQLite uses POSIX locks on the database
        // itself, and closing any descriptor of it would drop those.
        let lock_path = PathBuf::from({
            let mut p = OsString::from(path);
            p.push(".lock");
            p
        });
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(io_err(&lock_path))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::Locked(path.to_owned())),
            Err(TryLockError::Error(e)) => return Err(io_err(&lock_path)(e)),
        }

        // Window titles are private. Create the file owner-only before SQLite
        // does; it gives the -wal and -shm files the same permissions.
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .map_err(io_err(path))?;

        let mut conn = Connection::open(path)?;
        let mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::NoWal(mode));
        }
        // In WAL mode, NORMAL can lose the last transactions on power loss but
        // never corrupts; the heartbeat already accepts losing 30 s.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(Duration::from_secs(5))?;
        migrate(&mut conn)?;
        Ok(Self {
            conn,
            rows: VecDeque::with_capacity(RECENT_ROWS),
            _lock: lock,
        })
    }

    /// Applies the operations from one recorder input in a single
    /// transaction: all of them or none.
    pub fn apply(&mut self, ops: &[Op]) -> Result<(), Error> {
        if ops.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let mut inserted = Vec::new();
        for op in ops {
            match op {
                Op::Insert { key, interval } => inserted.push((*key, insert(&tx, interval)?)),
                Op::Extend { key, end_ms } => {
                    let id = inserted
                        .iter()
                        .chain(self.rows.iter().rev())
                        .find(|(k, _)| k == key)
                        .map(|&(_, id)| id)
                        .ok_or(Error::UnknownKey(*key))?;
                    tx.prepare_cached("UPDATE intervals SET end_ms = ?1 WHERE id = ?2")?
                        .execute(params![end_ms, id])?;
                }
            }
        }
        tx.commit()?;
        for row in inserted {
            if self.rows.len() == RECENT_ROWS {
                self.rows.pop_front();
            }
            self.rows.push_back(row);
        }
        Ok(())
    }
}

fn insert(tx: &Transaction<'_>, interval: &Interval) -> Result<i64, Error> {
    let f = &interval.focus;
    tx.prepare_cached(
        "INSERT INTO intervals (start_ms, end_ms, class, title, workspace, monitor)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        interval.start_ms,
        interval.end_ms,
        f.class,
        f.title,
        f.workspace,
        f.monitor
    ])?;
    Ok(tx.last_insert_rowid())
}

fn migrate(conn: &mut Connection) -> Result<(), Error> {
    // IMMEDIATE takes the write lock up front, so two processes starting at
    // once can't both run the same migration.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let found: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if found > SCHEMA_VERSION {
        return Err(Error::TooNew { found });
    }
    for (version, sql) in (1_i64..).zip(MIGRATIONS).filter(|&(v, _)| v > found) {
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", version)?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::hyprland::{Client, FocusedWindow, Snapshot, WindowAddress, Workspace, parse_event};
    use crate::recorder::{Config, Focus, Input, Recorder};

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// start, end, class, title, workspace
    type Row = (i64, i64, String, Option<String>, Option<String>);

    fn rows(conn: &Connection) -> Vec<Row> {
        conn.prepare(
            "SELECT start_ms, end_ms, class, title, workspace FROM intervals ORDER BY start_ms",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    fn interval(start_ms: i64, end_ms: i64, class: &str) -> Interval {
        Interval {
            start_ms,
            end_ms,
            focus: Focus {
                class: class.into(),
                title: "t".into(),
                workspace: Some("1".into()),
                monitor: Some("DP-1".into()),
            },
        }
    }

    #[test]
    fn default_path_is_under_the_xdg_data_dir() {
        let path = default_path().unwrap();
        assert!(
            path.ends_with("hyprdwell/hyprdwell.db"),
            "{}",
            path.display()
        );
    }

    #[test]
    fn creates_a_private_wal_database() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("share/hyprdwell");
        let path = dir.join("hyprdwell.db");
        let writer = Writer::open(&path).unwrap();

        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&path), 0o600);
        let journal: String = writer
            .conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(journal, "wal");
        let version: i64 = writer
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn reopening_is_idempotent_and_keeps_data() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hyprdwell.db");
        let mut writer = Writer::open(&path).unwrap();
        writer
            .apply(&[Op::Insert {
                key: Key(0),
                interval: interval(1000, 2000, "kitty"),
            }])
            .unwrap();
        drop(writer);

        let writer = Writer::open(&path).unwrap();
        assert_eq!(rows(&writer.conn).len(), 1);
    }

    #[test]
    fn only_one_writer_at_a_time() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hyprdwell.db");
        let first = Writer::open(&path).unwrap();
        let err = Writer::open(&path).unwrap_err();
        assert!(matches!(err, Error::Locked(_)), "{err}");
        // Readers don't take the lock.
        Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        drop(first);
        Writer::open(&path).unwrap();
    }

    #[test]
    fn refuses_a_newer_schema() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hyprdwell.db");
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        drop(conn);

        let err = Writer::open(&path).unwrap_err();
        assert!(matches!(err, Error::TooNew { found: 99 }), "{err}");
    }

    #[test]
    fn failed_batch_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let mut writer = Writer::open(&tmp.path().join("hyprdwell.db")).unwrap();
        let err = writer
            .apply(&[
                Op::Insert {
                    key: Key(0),
                    interval: interval(1000, 2000, "kitty"),
                },
                Op::Extend {
                    key: Key(7),
                    end_ms: 3000,
                },
            ])
            .unwrap_err();
        assert!(matches!(err, Error::UnknownKey(Key(7))), "{err}");
        assert!(rows(&writer.conn).is_empty());
        // The rolled-back insert must not be remembered either.
        let err = writer
            .apply(&[Op::Extend {
                key: Key(0),
                end_ms: 3000,
            }])
            .unwrap_err();
        assert!(matches!(err, Error::UnknownKey(Key(0))), "{err}");
    }

    #[test]
    fn only_recent_rows_can_be_extended() {
        let tmp = tempfile::tempdir().unwrap();
        let mut writer = Writer::open(&tmp.path().join("hyprdwell.db")).unwrap();
        for i in 0..10_i64 {
            let start = i * 1000;
            writer
                .apply(&[Op::Insert {
                    key: Key(i.unsigned_abs()),
                    interval: interval(start, start + 500, "kitty"),
                }])
                .unwrap();
        }
        let extend = |key| {
            [Op::Extend {
                key: Key(key),
                end_ms: 9900,
            }]
        };
        assert!(writer.apply(&extend(9)).is_ok());
        assert!(matches!(
            writer.apply(&extend(0)),
            Err(Error::UnknownKey(Key(0)))
        ));
    }

    #[test]
    fn readers_see_committed_rows_while_the_writer_is_open() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hyprdwell.db");
        let mut writer = Writer::open(&path).unwrap();
        let reader =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        writer
            .apply(&[Op::Insert {
                key: Key(0),
                interval: interval(1000, 2000, "kitty"),
            }])
            .unwrap();
        assert_eq!(rows(&reader).len(), 1);
    }

    /// End to end: scripted Hyprland input → recorder → SQLite.
    #[test]
    fn stores_what_the_recorder_produces() {
        let tmp = tempfile::tempdir().unwrap();
        let mut writer = Writer::open(&tmp.path().join("hyprdwell.db")).unwrap();
        let mut rec = Recorder::new(Config::default());
        let ws = |n: i64| Workspace {
            id: n,
            name: n.to_string(),
        };
        let snapshot = Snapshot {
            window: Some(FocusedWindow {
                address: WindowAddress(0xa),
                class: "kitty".into(),
                title: "tmux".into(),
                workspace: ws(1),
                fullscreen: false,
            }),
            workspace: Some(ws(1)),
            monitor: Some("DP-4".into()),
            clients: vec![Client {
                address: WindowAddress(0xb),
                class: "firefox".into(),
                title: "Docs".into(),
                workspace: ws(2),
            }],
        };
        let mut feed = |at: i64, input: Input| writer.apply(&rec.handle(at, input)).unwrap();
        let ev = |line: &str| Input::Event(parse_event(line).unwrap());

        feed(0, Input::Snapshot(snapshot));
        feed(30_000, Input::Heartbeat);
        feed(45_000, ev("activewindow>>firefox,Docs"));
        feed(45_000, ev("activewindowv2>>b"));
        feed(45_000, ev("workspacev2>>2,2"));
        feed(75_000, Input::Heartbeat);
        feed(80_000, Input::Stop);

        assert_eq!(
            rows(&writer.conn),
            [
                (
                    0,
                    45_000,
                    "kitty".into(),
                    Some("tmux".into()),
                    Some("1".into())
                ),
                (
                    45_000,
                    80_000,
                    "firefox".into(),
                    Some("Docs".into()),
                    Some("2".into())
                ),
            ]
        );
    }
}
