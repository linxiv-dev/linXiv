//! The runner for derived statements.

use rusqlite::types::{FromSql, ToSql, Value};
use rusqlite::{params_from_iter, Connection, OptionalExtension, Row};
use sea_query::Values;

use crate::error::Result;

/// A statement with SQL fixed at compile time, as junc-opt's `Select`/`Insert` derive.
pub trait DbStatement {
    const SQL: &'static str;
    type Row;
    fn params(&self) -> Vec<&dyn ToSql>;

    /// Every row.
    fn rows(&self, conn: &Connection) -> Result<Vec<Self::Row>>
    where
        for<'r> Self::Row: TryFrom<&'r Row<'r>, Error = rusqlite::Error>,
    {
        let mut stmt = conn.prepare_cached(Self::SQL)?;
        let rows = stmt.query_map(self.params().as_slice(), |r| r.try_into())?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The first row, or `None`.
    fn row(&self, conn: &Connection) -> Result<Option<Self::Row>>
    where
        for<'r> Self::Row: TryFrom<&'r Row<'r>, Error = rusqlite::Error>,
    {
        Ok(self.try_row(conn)?)
    }

    /// [`Self::row`] with SQLite's own error.
    fn try_row(&self, conn: &Connection) -> rusqlite::Result<Option<Self::Row>>
    where
        for<'r> Self::Row: TryFrom<&'r Row<'r>, Error = rusqlite::Error>,
    {
        let mut stmt = conn.prepare_cached(Self::SQL)?;
        let row = stmt.query_row(self.params().as_slice(), |r| r.try_into());
        row.optional()
    }

    /// Every row's first column.
    fn scalars<T: FromSql>(&self, conn: &Connection) -> Result<Vec<T>> {
        let mut stmt = conn.prepare_cached(Self::SQL)?;
        let rows = stmt.query_map(self.params().as_slice(), |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The first row's first column, or `None` without a row.
    fn scalar<T: FromSql>(&self, conn: &Connection) -> Result<Option<T>> {
        let mut stmt = conn.prepare_cached(Self::SQL)?;
        let row = stmt.query_row(self.params().as_slice(), |r| r.get(0));
        Ok(row.optional()?)
    }

    /// Runs it; the number of rows changed.
    fn execute(&self, conn: &Connection) -> Result<usize> {
        let mut stmt = conn.prepare_cached(Self::SQL)?;
        Ok(stmt.execute(self.params().as_slice())?)
    }
}

/// A statement whose text varies per call, as junc-opt's `#[dynamic]` derives.
pub trait DbCommand {
    type Row;
    fn statement(&self) -> (String, Values);

    /// Every row.
    fn rows(&self, conn: &Connection) -> Result<Vec<Self::Row>>
    where
        for<'r> Self::Row: TryFrom<&'r Row<'r>, Error = rusqlite::Error>,
    {
        let (sql, values) = self.statement();
        let values = values.into_iter().map(bound);
        let values = values.collect::<rusqlite::Result<Vec<Value>>>()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values), |r| r.try_into())?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// sea-query's value as rusqlite's.
fn bound(value: sea_query::Value) -> rusqlite::Result<Value> {
    match value {
        sea_query::Value::BigInt(n) => Ok(n.into()),
        sea_query::Value::String(s) => Ok(s.into()),
        other => Err(rusqlite::Error::ToSqlConversionFailure(
            format!("can't bind {other:?}").into(),
        )),
    }
}
