//! SQLite storage: schema, migrations, the daemon's writer and the
//! read-only reader used by the CLI and TUI.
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

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params};

use crate::recorder::{Focus, Interval, Key, Op};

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
    // 2: withhold titles of private browser windows recorded before the
    // built-in privacy rule existed. Same markers as
    // `privacy::PRIVATE_TITLE_MARKERS` at the time; LIKE is case-insensitive.
    "UPDATE intervals SET title = NULL
     WHERE title LIKE '%private browsing%'
        OR title LIKE '%(incognito)%'
        OR title LIKE '%(private)%'
        OR title LIKE '%inprivate%';",
];

/// Schema version this build reads and writes.
#[allow(clippy::cast_possible_wrap)] // a handful of migrations
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// How many recently inserted rows the writer remembers: all those the
/// recorder may still change, with room to spare.
const RECENT_ROWS: usize = 2 * crate::recorder::RECENT_ROWS;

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
    #[error(
        "no database at {} yet; is hyprdwelld running? \
         (systemctl --user status hyprdwelld)",
        .0.display()
    )]
    Missing(PathBuf),
    #[error(
        "database schema version {found} is older than this hyprdwell expects \
         ({SCHEMA_VERSION}); restart hyprdwelld to upgrade it"
    )]
    TooOld { found: i64 },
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
        // Zero out deleted and overwritten content instead of leaving it in
        // free space, so withheld titles don't linger in the file.
        conn.pragma_update(None, "secure_delete", true)?;
        if migrate(&mut conn)? == Migrated::Upgraded {
            // Migrations may withhold data that predates secure_delete: rewrite
            // the file and empty the WAL so no old copies survive.
            conn.execute_batch("VACUUM")?;
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        }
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
                Op::Extend { key, end_ms } | Op::Trim { key, end_ms } => {
                    let id = row_id(&inserted, &self.rows, *key)?;
                    tx.prepare_cached("UPDATE intervals SET end_ms = ?1 WHERE id = ?2")?
                        .execute(params![end_ms, id])?;
                }
                Op::MarkIdle { key } => {
                    let id = row_id(&inserted, &self.rows, *key)?;
                    tx.prepare_cached("UPDATE intervals SET idle = 1 WHERE id = ?1")?
                        .execute(params![id])?;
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

/// The database id of the row the recorder calls `key`, looking first at rows
/// inserted in the current transaction.
fn row_id(inserted: &[(Key, i64)], recent: &VecDeque<(Key, i64)>, key: Key) -> Result<i64, Error> {
    inserted
        .iter()
        .rev()
        .chain(recent.iter().rev())
        .find(|(k, _)| *k == key)
        .map(|&(_, id)| id)
        .ok_or(Error::UnknownKey(key))
}

/// Read-only handle for the CLI and TUI. Never creates, migrates or locks the
/// database, so it can be open while the daemon records.
#[derive(Debug)]
pub struct Reader {
    conn: Connection,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self, Error> {
        if !path.exists() {
            return Err(Error::Missing(path.to_owned()));
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let found: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        match found.cmp(&SCHEMA_VERSION) {
            std::cmp::Ordering::Less => Err(Error::TooOld { found }),
            std::cmp::Ordering::Greater => Err(Error::TooNew { found }),
            std::cmp::Ordering::Equal => Ok(Self { conn }),
        }
    }

    /// Active (non-idle) intervals overlapping `[start_ms, end_ms)`, clipped
    /// to that range, oldest first. The open interval is included up to its
    /// last heartbeat.
    pub fn intervals(&self, start_ms: i64, end_ms: i64) -> Result<Vec<Interval>, Error> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT start_ms, end_ms, class, title, workspace, monitor FROM intervals
             WHERE idle = 0 AND start_ms < ?2 AND end_ms > ?1
             ORDER BY start_ms",
        )?;
        let rows = stmt.query_map(params![start_ms, end_ms], |r| {
            Ok(Interval {
                start_ms: r.get::<_, i64>(0)?.max(start_ms),
                end_ms: r.get::<_, i64>(1)?.min(end_ms),
                focus: Focus {
                    class: r.get(2)?,
                    title: r.get(3)?,
                    workspace: r.get(4)?,
                    monitor: r.get(5)?,
                },
                idle: false,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

fn insert(tx: &Transaction<'_>, interval: &Interval) -> Result<i64, Error> {
    let f = &interval.focus;
    tx.prepare_cached(
        "INSERT INTO intervals (start_ms, end_ms, class, title, workspace, monitor, idle)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute(params![
        interval.start_ms,
        interval.end_ms,
        f.class,
        f.title,
        f.workspace,
        f.monitor,
        interval.idle
    ])?;
    Ok(tx.last_insert_rowid())
}

#[derive(Debug, PartialEq, Eq)]
enum Migrated {
    /// Already up to date.
    Current,
    /// Freshly created.
    Created,
    /// An existing database was brought up to date.
    Upgraded,
}

fn migrate(conn: &mut Connection) -> Result<Migrated, Error> {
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
    Ok(match found {
        0 => Migrated::Created,
        SCHEMA_VERSION => Migrated::Current,
        _ => Migrated::Upgraded,
    })
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::hyprland::{Client, FocusedWindow, Snapshot, WindowAddress, Workspace, parse_event};
    use crate::recorder::{Config, Input, Recorder};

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
                title: Some("t".into()),
                workspace: Some("1".into()),
                monitor: Some("DP-1".into()),
            },
            idle: false,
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
    fn reader_clips_to_the_range() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hyprdwell.db");
        let mut writer = Writer::open(&path).unwrap();
        writer
            .apply(&[
                Op::Insert {
                    key: Key(0),
                    interval: interval(1_000, 5_000, "kitty"),
                },
                Op::Insert {
                    key: Key(1),
                    interval: interval(5_000, 9_000, "firefox"),
                },
                Op::Insert {
                    key: Key(2),
                    interval: interval(9_000, 12_000, "zed"),
                },
            ])
            .unwrap();
        let reader = Reader::open(&path).unwrap();
        let got: Vec<_> = reader
            .intervals(4_000, 9_000)
            .unwrap()
            .into_iter()
            .map(|i| (i.start_ms, i.end_ms, i.focus.class))
            .collect();
        // zed starts exactly at the end of the range, so it's excluded.
        assert_eq!(
            got,
            [
                (4_000, 5_000, "kitty".into()),
                (5_000, 9_000, "firefox".into())
            ]
        );
    }

    #[test]
    fn reader_works_after_the_writer_closed() {
        // A clean shutdown checkpoints and removes the WAL; read-only opens
        // must still work then.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hyprdwell.db");
        let mut writer = Writer::open(&path).unwrap();
        writer
            .apply(&[Op::Insert {
                key: Key(0),
                interval: interval(1_000, 2_000, "kitty"),
            }])
            .unwrap();
        drop(writer);
        assert!(!tmp.path().join("hyprdwell.db-wal").exists());
        assert_eq!(
            Reader::open(&path)
                .unwrap()
                .intervals(0, 10_000)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn reader_does_not_create_or_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hyprdwell.db");
        assert!(matches!(Reader::open(&path), Err(Error::Missing(_))));
        assert!(!path.exists());

        Connection::open(&path).unwrap(); // empty database, version 0
        assert!(matches!(
            Reader::open(&path),
            Err(Error::TooOld { found: 0 })
        ));
    }

    #[test]
    fn migration_2_strips_private_titles_like_the_recorder_does() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hyprdwell.db");
        let titles = [
            "tmux",
            "Portia de Rossi - IMDb — Zen Browser Private Browsing",
            "Zen Browser Private Browsing",
            "New Tab - Google Chrome (Incognito)",
            "Vivaldi (PRIVATE)",
            "Bing - [InPrivate] - Microsoft Edge",
            "Private equity - Wikipedia — Zen Browser",
        ];
        // A database as left by a version-1 daemon.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        for (i, title) in (0_i64..).zip(titles) {
            conn.execute(
                "INSERT INTO intervals (start_ms, end_ms, class, title) VALUES (?1, ?2, 'zen', ?3)",
                params![i * 10, i * 10 + 5, title],
            )
            .unwrap();
        }
        drop(conn);

        let writer = Writer::open(&path).unwrap();
        let kept: Vec<Option<String>> = writer
            .conn
            .prepare("SELECT title FROM intervals ORDER BY start_ms")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let expected: Vec<Option<String>> = titles
            .iter()
            .map(|t| (!crate::privacy::is_private_title(t)).then(|| (*t).to_owned()))
            .collect();
        assert_eq!(kept, expected);
        assert_eq!(kept.iter().filter(|t| t.is_none()).count(), 5);

        // Not just the rows: no copy may survive anywhere in the files.
        drop(writer);
        for file in ["hyprdwell.db", "hyprdwell.db-wal"] {
            let Ok(bytes) = std::fs::read(tmp.path().join(file)) else {
                continue;
            };
            let found = bytes
                .windows(7)
                .filter(|w| w.eq_ignore_ascii_case(b"private"))
                .count();
            // "Private equity" is a normal title and stays.
            assert_eq!(found, 1, "{file} still holds private titles");
        }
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
        assert_eq!(rows(&writer.conn), Vec::<Row>::new());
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
        let count = i64::try_from(RECENT_ROWS).unwrap() + 2;
        for i in 0..count {
            let start = i * 1000;
            writer
                .apply(&[Op::Insert {
                    key: Key(i.unsigned_abs()),
                    interval: interval(start, start + 500, "kitty"),
                }])
                .unwrap();
        }
        let extend = |key: i64| {
            [Op::Extend {
                key: Key(key.unsigned_abs()),
                end_ms: count * 1000,
            }]
        };
        assert!(writer.apply(&extend(count - 1)).is_ok());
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

    #[test]
    fn idle_time_is_stored_but_not_read_back() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hyprdwell.db");
        let mut writer = Writer::open(&path).unwrap();
        // What the recorder emits when idleness turns out to have started at
        // 1500, inside the first row, with a second row after it.
        writer
            .apply(&[
                Op::Insert {
                    key: Key(0),
                    interval: interval(1000, 2000, "kitty"),
                },
                Op::Insert {
                    key: Key(1),
                    interval: interval(2000, 3000, "zen"),
                },
            ])
            .unwrap();
        writer
            .apply(&[
                Op::Trim {
                    key: Key(0),
                    end_ms: 1500,
                },
                Op::MarkIdle { key: Key(1) },
                Op::Insert {
                    key: Key(2),
                    interval: Interval {
                        idle: true,
                        ..interval(1500, 2000, "kitty")
                    },
                },
            ])
            .unwrap();

        let idle: Vec<(i64, bool)> = writer
            .conn
            .prepare("SELECT start_ms, idle FROM intervals ORDER BY start_ms")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(idle, [(1000, false), (1500, true), (2000, true)]);

        let active = Reader::open(&path).unwrap().intervals(0, 10_000).unwrap();
        assert_eq!(active, [interval(1000, 1500, "kitty")]);
    }
}
