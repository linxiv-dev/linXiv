//! The runner for derived statements.

use std::convert::Infallible;

use rusqlite::types::{FromSql, ToSql, Value};
use rusqlite::{params_from_iter, Connection, OptionalExtension, Params, Row};
use sea_query::Values;
use serde::Serialize;

use crate::error::Result;
use crate::storage::db::list_to_sql;

/// A statement with SQL fixed at compile time, as junc-opt's derives write it.
pub trait DbStatement {
    const SQL: &'static str;
    type Row;
    fn params(&self) -> Vec<Box<dyn ToSql + '_>>;

    /// What a list is bound as.
    fn list<T: Serialize>(list: &[T]) -> String {
        list_to_sql(list)
    }

    /// Every row.
    fn rows(&self, conn: &Connection) -> Result<Vec<Self::Row>>
    where
        for<'r> Self::Row: TryFrom<&'r Row<'r>, Error = rusqlite::Error>,
    {
        fetch::<Self>(conn, params_from_iter(self.params()))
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
        let row = stmt.query_row(params_from_iter(self.params()), |r| r.try_into());
        row.optional()
    }

    /// Every row's first column.
    fn scalars<T: FromSql>(&self, conn: &Connection) -> Result<Vec<T>> {
        let mut stmt = conn.prepare_cached(Self::SQL)?;
        let rows = stmt.query_map(params_from_iter(self.params()), |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The first row's first column, or `None` without a row.
    fn scalar<T: FromSql>(&self, conn: &Connection) -> Result<Option<T>> {
        let mut stmt = conn.prepare_cached(Self::SQL)?;
        let row = stmt.query_row(params_from_iter(self.params()), |r| r.get(0));
        Ok(row.optional()?)
    }

    /// Runs it; the number of rows changed. Not for a statement that returns rows.
    fn execute(&self, conn: &Connection) -> Result<usize>
    where
        Self: DbStatement<Row = Infallible>,
    {
        let mut stmt = conn.prepare_cached(Self::SQL)?;
        Ok(stmt.execute(params_from_iter(self.params()))?)
    }

    /// [`Self::execute`]: whether it changed a row.
    fn changed(&self, conn: &Connection) -> Result<bool>
    where
        Self: DbStatement<Row = Infallible>,
    {
        Ok(self.execute(conn)? > 0)
    }
}

/// Every row of `S` with these parameters.
pub fn fetch<S: DbStatement + ?Sized>(conn: &Connection, params: impl Params) -> Result<Vec<S::Row>>
where
    for<'r> S::Row: TryFrom<&'r Row<'r>, Error = rusqlite::Error>,
{
    let mut stmt = conn.prepare_cached(S::SQL)?;
    let rows = stmt.query_map(params, |r| r.try_into())?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// A statement whose text varies per call, as junc-opt's `#[dynamic]` writes it.
pub trait DbCommand {
    type Row;
    fn statement(&self) -> (String, Values);

    /// Every row.
    fn rows(&self, conn: &Connection) -> Result<Vec<Self::Row>>
    where
        for<'r> Self::Row: TryFrom<&'r Row<'r>, Error = rusqlite::Error>,
    {
        let (sql, values) = self.statement();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(bound(values)?), |r| r.try_into())?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// sea-query's values as rusqlite's.
fn bound(values: Values) -> rusqlite::Result<Vec<Value>> {
    let each = values.into_iter().map(|value| match value {
        sea_query::Value::BigInt(n) => Ok(n.into()),
        sea_query::Value::String(s) => Ok(s.into()),
        other => Err(rusqlite::Error::ToSqlConversionFailure(
            format!("can't bind {other:?}").into(),
        )),
    });
    each.collect()
}
