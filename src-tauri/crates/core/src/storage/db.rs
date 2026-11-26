//! Connection + column-type converters. Plan §5.3 + D4/D5. The `*_from_sql`
//! functions are the `#[from_sql]` hooks of the `FromRow` structs.

use std::path::Path;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, Transaction};
use serde::de::value::Error as NameError;
use serde::de::{DeserializeOwned, IntoDeserializer};
use serde::Serialize;

use crate::error::Result;
use crate::models::{parse_date, Status};
use crate::storage::queries::reading_list::ReadingStatus;
use crate::storage::queries::rss::{FilterAction, FilterField};

/// Open a connection with `PRAGMA foreign_keys = ON`.
/// NON-NEGOTIABLE: the PRAGMA is per-connection, and only our bundled SQLite
/// build defaults it on — without it `ON DELETE CASCADE` silently no-ops.
/// `busy_timeout` waits for a writer in another process (app/CLI/MCP share the
/// file). WAL is best-effort (`let _`): entering it can be SQLITE_BUSY, and
/// `backup.rs::ensure_no_live_connections` relies on `open` failing ONLY for
/// unopenable files; the mode is sticky per DB file, synchronous stays FULL.
pub fn open(path: &Path) -> Result<Connection> {
    let conn = set_up(Connection::open(path)?)?;
    let _ = conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()));
    Ok(conn)
}

/// In-memory DB (tests / ephemeral) — same FK PRAGMA contract as `open`.
pub fn open_in_memory() -> Result<Connection> {
    set_up(Connection::open_in_memory()?)
}

fn set_up(conn: Connection) -> Result<Connection> {
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    // A save runs 13 statements per paper and an import adds its own; rusqlite keeps 16.
    conn.set_prepared_statement_cache_capacity(64);
    Ok(conn)
}

/// Run `f` inside a transaction, committing on `Ok`, rolling back on `Err`/drop.
/// IMMEDIATE, not DEFERRED: SQLite does not invoke the busy handler for a
/// read→write promotion (instant SQLITE_BUSY); taking the write lock up front
/// lets `busy_timeout` cover a cross-process writer.
pub fn transaction<T>(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction) -> Result<T>,
) -> Result<T> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

// ── decltype converters (explicit; no register_converter in rusqlite) ─────────

/// LIST column ⇄ Vec<String>, stored as a JSON array TEXT; also any list bound for
/// `json_each`. Serializing one cannot fail; `[]` instead of an unwrap panic.
pub fn list_to_sql<T: Serialize>(v: &[T]) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string())
}

/// NULL reads as empty.
pub fn list_from_sql<T: DeserializeOwned>(v: ValueRef<'_>) -> FromSqlResult<Vec<T>> {
    v.as_str_or_null()?
        .map_or(Ok(Vec::new()), serde_json::from_str)
        .map_err(FromSqlError::other)
}

pub fn date_from_sql(v: ValueRef<'_>) -> FromSqlResult<Option<NaiveDate>> {
    v.as_str_or_null()?
        .map(|s| {
            parse_date(s.trim())
                .map_err(|e| FromSqlError::Other(format!("bad DATE {s:?}: {e}").into()))
        })
        .transpose()
}

/// Binds as the current time, with its sub-second fraction (`%.f`, omitted at zero).
#[derive(Debug, Clone, Copy, Default)]
pub struct Now;

impl ToSql for Now {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(Utc::now().format("%Y-%m-%dT%H:%M:%S%.f").to_string().into())
    }
}

/// Binds as one fixed [`Status`], as [`Now`] binds the time.
macro_rules! status_markers {
    ($($marker:ident = $status:ident),*) => {$(
        #[derive(Debug, Clone, Copy, Default)]
        pub struct $marker;
        impl ToSql for $marker {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                name_of(&Status::$status).map(ToSqlOutput::from)
            }
        }
    )*};
}
status_markers!(
    ActiveStatus = Active,
    ArchivedStatus = Archived,
    DeletedStatus = Deleted
);

/// A TIMESTAMP, in the 'T' form or the space form `datetime('now')` emits.
pub fn timestamp_from_sql(v: ValueRef<'_>) -> FromSqlResult<Option<NaiveDateTime>> {
    v.as_str_or_null()?
        .map(|s| {
            // legacy rows end in an offset
            DateTime::<Utc>::column_result(s.trim().into())
                .map(|t| t.naive_utc())
                .map_err(|e| FromSqlError::Other(format!("bad TIMESTAMP {s:?}: {e}").into()))
        })
        .transpose()
}

/// PROJECT.COLOR; a value wider than 32 bits wraps.
pub fn color_from_sql(v: ValueRef<'_>) -> FromSqlResult<Option<i32>> {
    Ok(Option::<i64>::column_result(v)?.map(|c| c as i32))
}

pub fn count_from_sql(v: ValueRef<'_>) -> FromSqlResult<usize> {
    u32::column_result(v).map(|n| n as usize)
}

/// An enum column: the variant with that serde name.
pub fn enum_from_sql<T: DeserializeOwned>(v: ValueRef<'_>) -> FromSqlResult<T> {
    let name: serde::de::value::StrDeserializer<NameError> = v.as_str()?.into_deserializer();
    T::deserialize(name).map_err(FromSqlError::other)
}

/// An enum's serde name.
pub fn name_of<T: Serialize>(v: &T) -> rusqlite::Result<String> {
    serde_json::to_value(v)
        .and_then(serde_json::from_value)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))
}

/// Binds and reads each enum by its serde name.
macro_rules! by_name {
    ($($enum:ty),*) => {$(
        impl FromSql for $enum {
            fn column_result(v: ValueRef<'_>) -> FromSqlResult<Self> {
                enum_from_sql(v)
            }
        }
        impl ToSql for $enum {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                name_of(self).map(ToSqlOutput::from)
            }
        }
    )*};
}
by_name!(Status, ReadingStatus, FilterField, FilterAction);

impl From<Status> for sea_query::Value {
    fn from(v: Status) -> Self {
        name_of(&v).ok().into()
    }
}

/// NULL reads as the type's default.
pub fn or_default<T: FromSql + Default>(v: ValueRef<'_>) -> FromSqlResult<T> {
    Ok(Option::column_result(v)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fk_pragma_on_and_converters_roundtrip() {
        let conn = open_in_memory().unwrap();
        let fk: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1, "foreign_keys must be ON on every connection");

        assert_eq!(
            list_from_sql::<String>(
                list_to_sql::<String>(&["a".into(), "b".into()])
                    .as_str()
                    .into()
            )
            .unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        let d = NaiveDate::from_ymd_opt(2024, 3, 5).unwrap();
        assert_eq!(
            date_from_sql(d.to_string().as_str().into()).unwrap(),
            Some(d)
        );
        // read tolerates both separators
        let dt = NaiveDateTime::parse_from_str("2024-03-05 12:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        assert_eq!(
            timestamp_from_sql("2024-03-05T12:00:00".into()).unwrap(),
            Some(dt)
        );
        assert_eq!(
            timestamp_from_sql("2024-03-05 12:00:00".into()).unwrap(),
            Some(dt)
        );
    }

    #[test]
    fn file_backed_open_runs_in_wal_mode() {
        let dir = std::env::temp_dir().join(format!("linxiv-db-wal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mode: String = open(&dir.join("papers.db"))
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn timestamp_from_sql_accepts_python_isoformat_offset() {
        // Legacy row: microseconds + a UTC offset that used to be "trailing input".
        let utc = NaiveDate::from_ymd_opt(2026, 6, 4)
            .unwrap()
            .and_hms_micro_opt(3, 10, 47, 41006)
            .unwrap();
        assert_eq!(
            timestamp_from_sql("2026-06-04T03:10:47.041006+00:00".into()).unwrap(),
            Some(utc)
        );
        // A non-zero offset is normalized to naive UTC (03:10 -02:00 -> 05:10Z).
        assert_eq!(
            timestamp_from_sql("2026-06-04T03:10:47-02:00".into()).unwrap(),
            NaiveDate::from_ymd_opt(2026, 6, 4)
                .unwrap()
                .and_hms_opt(5, 10, 47)
        );
    }
}
