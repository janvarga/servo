/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::Path;

use vedro_sql::{Connection, Error, Provider, Result, Value, ValueRef, backend};

use crate::ffi;

/// Opens databases with OpenHarmony's RDB.
pub struct RdbProvider;

impl Provider for RdbProvider {
    fn open(&self, path: &Path) -> Result<Connection> {
        let dir = path
            .parent()
            .and_then(Path::to_str)
            .ok_or_else(|| Error::new("Invalid database directory"))?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| Error::new("Invalid database name"))?;
        let store = ffi::Store::open(dir, name)?;
        Ok(Connection::new(Box::new(RdbConnection(store))))
    }

    fn open_in_memory(&self) -> Result<Connection> {
        Err(Error::new("RDB doesn't support in-memory databases"))
    }
}

struct RdbConnection(ffi::Store);

impl backend::Connection for RdbConnection {
    fn execute(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<usize> {
        if statement_kind(sql) == StatementKind::Insert {
            // Counting the inserted rows needs a transaction; see `execute`.
            let transaction = self.0.transaction()?;
            let changes = execute(&transaction, sql, params)?;
            transaction.commit()?;
            return Ok(changes);
        }
        changed_rows(sql, self.0.execute(sql, params)?)
    }

    fn transaction(&mut self) -> Result<Box<dyn backend::Transaction + '_>> {
        Ok(Box::new(RdbTransaction(self.0.transaction()?)))
    }
}

struct RdbTransaction<'a>(ffi::Transaction<'a>);

impl backend::Transaction for RdbTransaction<'_> {
    fn execute(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<usize> {
        execute(&self.0, sql, params)
    }

    fn prepare(&self, sql: &str) -> Result<Box<dyn backend::Statement + '_>> {
        Ok(Box::new(RdbStatement {
            transaction: &self.0,
            sql: sql.to_owned(),
        }))
    }

    fn commit(self: Box<Self>) -> Result<()> {
        self.0.commit()
    }
}

/// A statement bound to its transaction. RDB prepares the SQL when the query runs.
struct RdbStatement<'a, 'b> {
    transaction: &'a ffi::Transaction<'b>,
    sql: String,
}

impl backend::Statement for RdbStatement<'_, '_> {
    fn query(&mut self, params: &[ValueRef<'_>]) -> Result<Box<dyn backend::Rows + '_>> {
        let cursor = self.transaction.query(&self.sql, params)?;
        Ok(Box::new(RdbRows {
            cursor,
            values: Vec::new(),
        }))
    }
}

/// RDB returns owned values; keep the current row alive so `get` can borrow its text.
struct RdbRows<'a> {
    cursor: ffi::Cursor<'a>,
    values: Vec<Value>,
}

impl backend::Rows for RdbRows<'_> {
    fn advance(&mut self) -> Result<bool> {
        if !self.cursor.next_row()? {
            self.values.clear();
            return Ok(false);
        }

        // The SQL layer returns borrowed text, so retain every column until the next advance.
        let count = self.cursor.column_count()?;
        let mut values = Vec::new();
        values.try_reserve_exact(count).map_err(Error::new)?;
        for index in 0..count {
            values.push(self.cursor.value(index)?);
        }
        self.values = values;
        Ok(true)
    }

    fn get(&self, index: usize) -> Result<ValueRef<'_>> {
        self.values
            .get(index)
            .map(Value::as_ref)
            .ok_or_else(|| Error::new(format!("RDB column {index} is out of range")))
    }
}

/// How RDB treats a statement, which it decides from the statement's first three letters.
#[derive(Debug, PartialEq)]
enum StatementKind {
    /// `INSERT`: RDB returns the last inserted row id, not the number of changed rows.
    Insert,
    /// `UPDATE`, `DELETE` and `REPLACE`: RDB returns the number of changed rows.
    Update,
    Other,
}

fn statement_kind(sql: &str) -> StatementKind {
    let start = sql.trim_start_matches(|c: char| c.is_ascii_whitespace() || c.is_ascii_control());
    match start.get(..3).map(str::to_ascii_uppercase).as_deref() {
        Some("INS") => StatementKind::Insert,
        Some("UPD" | "DEL" | "REP") => StatementKind::Update,
        _ => StatementKind::Other,
    }
}

/// Executes a statement in a transaction and returns the number of changed rows.
fn execute(
    transaction: &ffi::Transaction<'_>,
    sql: &str,
    params: &[ValueRef<'_>],
) -> Result<usize> {
    let result = transaction.execute(sql, params)?;
    if statement_kind(sql) != StatementKind::Insert {
        return changed_rows(sql, result);
    }
    // RDB's result for an insert is a row id, so ask SQLite how many rows the statement changed.
    // The transaction has a connection of its own, so this is the statement that just ran.
    let mut cursor = transaction.query("SELECT changes()", &[])?;
    if !cursor.next_row()? {
        return Err(Error::new("SELECT changes() returned no rows"));
    }
    match cursor.value(0)? {
        Value::Integer(changes) => usize::try_from(changes).map_err(Error::new),
        other => Err(Error::new(format!("SELECT changes() returned {other:?}"))),
    }
}

/// Returns the number of changed rows from RDB's result for a statement that isn't an insert.
fn changed_rows(sql: &str, result: Option<i64>) -> Result<usize> {
    match (statement_kind(sql), result) {
        (StatementKind::Update, Some(changes)) => usize::try_from(changes).map_err(Error::new),
        _ => Ok(0),
    }
}
