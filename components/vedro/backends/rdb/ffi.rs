/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Safe wrappers around the RDB C API. This is the only module of this crate with unsafe code.
//!
//! Each wrapper owns its RDB object and destroys it when dropped. Lifetimes make sure that a
//! transaction doesn't outlive its store, and a cursor doesn't outlive its transaction.

use std::ffi::{CString, c_char, c_int};
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ptr::{self, NonNull};

use ohos_rdb_sys::cursor::OH_Cursor;
use ohos_rdb_sys::data_value::{OH_Value_Destroy, OH_Value_GetInt, OH_Value_IsNull};
use ohos_rdb_sys::data_values::{
    OH_Values_Create, OH_Values_Destroy, OH_Values_PutInt, OH_Values_PutNull, OH_Values_PutText,
};
use ohos_rdb_sys::rdb_transaction::{
    OH_RDB_TransType, OH_Rdb_Transaction, OH_RdbTrans_Commit, OH_RdbTrans_CreateOptions,
    OH_RdbTrans_Destroy, OH_RdbTrans_DestroyOptions, OH_RdbTrans_Execute,
    OH_RdbTrans_QuerySqlWithoutRowCount, OH_RdbTrans_Rollback, OH_RdbTransOption_SetType,
};
use ohos_rdb_sys::rdb_types::{OH_ColumnType, OH_Data_Value, OH_Data_Values};
use ohos_rdb_sys::relational_store::{
    OH_Rdb_CloseStore, OH_Rdb_ConfigV2, OH_Rdb_CreateConfig, OH_Rdb_CreateOrOpen,
    OH_Rdb_CreateTransaction, OH_Rdb_DestroyConfig, OH_Rdb_ExecuteV2, OH_Rdb_SecurityLevel,
    OH_Rdb_SetDatabaseDir, OH_Rdb_SetSecurityLevel, OH_Rdb_SetStoreName, OH_Rdb_Store,
};
use ohos_rdb_sys::relational_store_error_code::OH_Rdb_ErrCode;
use vedro_sql::{Error, Result, Value, ValueRef};

// Column types from `OH_ColumnType` in OpenHarmony's `oh_cursor.h`, which the bindings don't
// define.
const TYPE_NULL: OH_ColumnType = OH_ColumnType(0);
const TYPE_INT64: OH_ColumnType = OH_ColumnType(1);
const TYPE_TEXT: OH_ColumnType = OH_ColumnType(3);

fn check(code: c_int, operation: &str) -> Result<()> {
    if code == OH_Rdb_ErrCode::RDB_OK.0 {
        Ok(())
    } else {
        Err(Error::new(format!(
            "{operation} failed with RDB error {code}"
        )))
    }
}

fn c_string(value: &str) -> Result<CString> {
    CString::new(value).map_err(Error::new)
}

/// An open RDB store.
pub(crate) struct Store(NonNull<OH_Rdb_Store>);

// SAFETY: The backend transfers ownership of a store rather than sharing it between threads;
// only one owner may use or destroy the handle at a time. This relies on RDB handles permitting
// migration between threads, which still needs verification against the platform implementation
// before the backend can be used for production storage.
unsafe impl Send for Store {}

impl Store {
    /// Opens the store `name` in the directory `dir`, creating it if needed.
    pub(crate) fn open(dir: &str, name: &str) -> Result<Store> {
        let dir = c_string(dir)?;
        let name = c_string(name)?;
        // SAFETY: The config is only used before it is destroyed here, and the strings outlive
        // it.
        unsafe {
            let config = NonNull::new(OH_Rdb_CreateConfig())
                .ok_or_else(|| Error::new("Creating an RDB config failed"))?;
            let store = open_with_config(config.as_ptr(), &dir, &name);
            OH_Rdb_DestroyConfig(config.as_ptr());
            store
        }
    }

    /// Executes a single statement outside of a transaction and returns RDB's integer result, if
    /// any. See [`take_result`] for what it means.
    pub(crate) fn execute(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<Option<i64>> {
        let sql = c_string(sql)?;
        let values = Values::new(params)?;
        let mut result: *mut OH_Data_Value = ptr::null_mut();
        // SAFETY: The store and the values are valid, and the result is destroyed by
        // `take_result`.
        unsafe {
            let code =
                OH_Rdb_ExecuteV2(self.0.as_ptr(), sql.as_ptr(), values.as_ptr(), &mut result);
            take_result(code, result)
        }
    }

    /// Starts a deferred transaction. RDB runs it on a connection of its own.
    pub(crate) fn transaction(&self) -> Result<Transaction<'_>> {
        let mut transaction: *mut OH_Rdb_Transaction = ptr::null_mut();
        // SAFETY: The store is valid, and the options are destroyed after use.
        unsafe {
            let options = NonNull::new(OH_RdbTrans_CreateOptions())
                .ok_or_else(|| Error::new("Creating RDB transaction options failed"))?;
            let type_result = check(
                OH_RdbTransOption_SetType(options.as_ptr(), OH_RDB_TransType::RDB_TRANS_DEFERRED),
                "Setting the RDB transaction type",
            );
            if let Err(error) = type_result {
                OH_RdbTrans_DestroyOptions(options.as_ptr());
                return Err(error);
            }
            let code =
                OH_Rdb_CreateTransaction(self.0.as_ptr(), options.as_ptr(), &mut transaction);
            OH_RdbTrans_DestroyOptions(options.as_ptr());
            check(code, "Starting a transaction")?;
        }
        let transaction = NonNull::new(transaction)
            .ok_or_else(|| Error::new("Starting a transaction returned no transaction"))?;
        Ok(Transaction {
            transaction,
            _store: PhantomData,
        })
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: The store is valid, and nothing uses it after it is closed here.
        unsafe {
            OH_Rdb_CloseStore(self.0.as_ptr());
        }
    }
}

/// # Safety
///
/// `config` must be a valid config.
unsafe fn open_with_config(
    config: *mut OH_Rdb_ConfigV2,
    dir: &CString,
    name: &CString,
) -> Result<Store> {
    unsafe {
        check(
            OH_Rdb_SetDatabaseDir(config, dir.as_ptr()),
            "Setting the RDB database directory",
        )?;
        check(
            OH_Rdb_SetStoreName(config, name.as_ptr()),
            "Setting the RDB store name",
        )?;
        check(
            OH_Rdb_SetSecurityLevel(config, OH_Rdb_SecurityLevel::S1.0 as c_int),
            "Setting the RDB security level",
        )?;
        let mut code = 0;
        let store = OH_Rdb_CreateOrOpen(config, &mut code);
        NonNull::new(store)
            .map(Store)
            .ok_or_else(|| Error::new(format!("Opening an RDB store failed with RDB error {code}")))
    }
}

/// A transaction on a [`Store`]. It is rolled back when dropped, unless it was committed.
pub(crate) struct Transaction<'a> {
    transaction: NonNull<OH_Rdb_Transaction>,
    _store: PhantomData<&'a Store>,
}

impl Transaction<'_> {
    /// Executes a statement and returns RDB's integer result, if any. See [`take_result`] for
    /// what it means.
    pub(crate) fn execute(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<Option<i64>> {
        let sql = c_string(sql)?;
        let values = Values::new(params)?;
        let mut result: *mut OH_Data_Value = ptr::null_mut();
        // SAFETY: The transaction and the values are valid, and the result is destroyed by
        // `take_result`.
        unsafe {
            let code = OH_RdbTrans_Execute(
                self.transaction.as_ptr(),
                sql.as_ptr(),
                values.as_ptr(),
                &mut result,
            );
            take_result(code, result)
        }
    }

    /// Runs a query and returns a cursor over its rows. RDB only runs statements that don't
    /// write.
    pub(crate) fn query(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<Cursor<'_>> {
        let sql = c_string(sql)?;
        let values = Values::new(params)?;
        // SAFETY: The transaction and the values are valid. The cursor copies what it needs, so
        // the values can be destroyed before it.
        let cursor = unsafe {
            OH_RdbTrans_QuerySqlWithoutRowCount(
                self.transaction.as_ptr(),
                sql.as_ptr(),
                values.as_ptr(),
            )
        };
        let cursor = NonNull::new(cursor).ok_or_else(|| Error::new("Querying failed"))?;
        Ok(Cursor {
            cursor,
            _transaction: PhantomData,
        })
    }

    pub(crate) fn commit(self) -> Result<()> {
        // `Drop` would roll back, so it must not run.
        let this = ManuallyDrop::new(self);
        // SAFETY: The transaction is valid, and nothing uses it after it is destroyed here.
        unsafe {
            let code = OH_RdbTrans_Commit(this.transaction.as_ptr());
            OH_RdbTrans_Destroy(this.transaction.as_ptr());
            check(code, "Committing a transaction")
        }
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        // SAFETY: The transaction is valid, and nothing uses it after it is destroyed here.
        unsafe {
            OH_RdbTrans_Rollback(self.transaction.as_ptr());
            OH_RdbTrans_Destroy(self.transaction.as_ptr());
        }
    }
}

/// Returns the integer result of executing a statement, if it has one, and destroys the result.
///
/// RDB decides what the result is from the first three letters of the statement: the last
/// inserted row id, or -1 if no row changed, for `INSERT`; the number of changed rows for
/// `UPDATE`, `DELETE` and `REPLACE`; the value for `PRAGMA`; and nothing for other statements.
///
/// # Safety
///
/// `result` must be null or a valid value that isn't used afterwards.
unsafe fn take_result(code: c_int, result: *mut OH_Data_Value) -> Result<Option<i64>> {
    let value = NonNull::new(result).map(|result| {
        // SAFETY: The result is valid, and destroyed after it is read.
        unsafe {
            let value = integer_value(result);
            OH_Value_Destroy(result.as_ptr());
            value
        }
    });
    check(code, "Executing a statement")?;
    Ok(value.flatten())
}

/// Returns the value as an integer, or `None` if it is null or not an integer.
///
/// # Safety
///
/// `value` must be a valid value.
unsafe fn integer_value(value: NonNull<OH_Data_Value>) -> Option<i64> {
    let mut is_null = false;
    let mut integer = 0;
    // SAFETY: The value is valid.
    unsafe {
        if OH_Value_IsNull(value.as_ptr(), &mut is_null) != OH_Rdb_ErrCode::RDB_OK.0 || is_null {
            return None;
        }
        if OH_Value_GetInt(value.as_ptr(), &mut integer) != OH_Rdb_ErrCode::RDB_OK.0 {
            return None;
        }
    }
    Some(integer)
}

/// Statement parameters in RDB's format.
struct Values {
    values: Option<NonNull<OH_Data_Values>>,
    // Kept alive until the values are destroyed, in case RDB doesn't copy them.
    _texts: Vec<CString>,
}

impl Values {
    fn new(params: &[ValueRef<'_>]) -> Result<Self> {
        let mut result = Values {
            values: None,
            _texts: Vec::new(),
        };
        if params.is_empty() {
            return Ok(result);
        }
        // SAFETY: Creating values has no preconditions. They are destroyed when `result` is
        // dropped.
        let values = NonNull::new(unsafe { OH_Values_Create() })
            .ok_or_else(|| Error::new("Creating RDB values failed"))?;
        result.values = Some(values);
        for param in params {
            let code = match *param {
                // SAFETY: The values are valid.
                ValueRef::Null => unsafe { OH_Values_PutNull(values.as_ptr()) },
                // SAFETY: The values are valid.
                ValueRef::Integer(value) => unsafe { OH_Values_PutInt(values.as_ptr(), value) },
                ValueRef::Text(value) => {
                    let text = c_string(value)?;
                    // SAFETY: The values are valid, and the text is kept alive as long as they
                    // are.
                    let code = unsafe { OH_Values_PutText(values.as_ptr(), text.as_ptr()) };
                    result._texts.push(text);
                    code
                },
            };
            check(code, "Binding a parameter")?;
        }
        Ok(result)
    }

    fn as_ptr(&self) -> *const OH_Data_Values {
        self.values.map_or(ptr::null(), |values| values.as_ptr())
    }
}

impl Drop for Values {
    fn drop(&mut self) {
        if let Some(values) = self.values {
            // SAFETY: The values are valid, and nothing uses them after they are destroyed here.
            unsafe {
                OH_Values_Destroy(values.as_ptr());
            }
        }
    }
}

/// The rows returned by a query.
pub(crate) struct Cursor<'a> {
    cursor: NonNull<OH_Cursor>,
    _transaction: PhantomData<&'a Transaction<'a>>,
}

fn function<T>(function: Option<T>, name: &str) -> Result<T> {
    function.ok_or_else(|| Error::new(format!("The RDB cursor has no {name} function")))
}

impl Cursor<'_> {
    /// Returns the number of columns in the result.
    pub(crate) fn column_count(&self) -> Result<usize> {
        // SAFETY: The cursor is valid.
        let get_column_count = function(
            unsafe { self.cursor.as_ref() }.getColumnCount,
            "getColumnCount",
        )?;
        let mut count = 0;
        // SAFETY: The cursor is valid, and count points to writable memory.
        let code = unsafe { get_column_count(self.cursor.as_ptr(), &mut count) };
        check(code, "Reading the number of columns")?;
        usize::try_from(count).map_err(Error::new)
    }

    /// Moves to the next row, and returns whether there was one.
    pub(crate) fn next_row(&mut self) -> Result<bool> {
        // SAFETY: The cursor is valid.
        let go_to_next_row = function(unsafe { self.cursor.as_ref() }.goToNextRow, "goToNextRow")?;
        // SAFETY: The cursor is valid.
        let code = unsafe { go_to_next_row(self.cursor.as_ptr()) };
        if code == OH_Rdb_ErrCode::RDB_E_STEP_RESULT_IS_AFTER_LAST.0 ||
            code == OH_Rdb_ErrCode::RDB_E_NO_ROW_IN_QUERY.0
        {
            return Ok(false);
        }
        check(code, "Moving to the next row")?;
        Ok(true)
    }

    /// Reads a column of the current row. Must only be called after `next_row` returned true.
    pub(crate) fn value(&self, index: usize) -> Result<Value> {
        let index = i32::try_from(index).map_err(Error::new)?;
        // SAFETY: The cursor is valid.
        let functions = unsafe { self.cursor.as_ref() };
        let cursor = self.cursor.as_ptr();

        let get_column_type = function(functions.getColumnType, "getColumnType")?;
        let mut column_type = TYPE_NULL;
        // SAFETY: The cursor is valid. RDB reports an error if it isn't on a row.
        let code = unsafe { get_column_type(cursor, index, &mut column_type) };
        check(code, "Reading a column type")?;

        match column_type {
            TYPE_NULL => Ok(Value::Null),
            TYPE_INT64 => {
                let get_int64 = function(functions.getInt64, "getInt64")?;
                let mut value = 0;
                // SAFETY: The cursor is valid.
                let code = unsafe { get_int64(cursor, index, &mut value) };
                check(code, "Reading an integer")?;
                Ok(Value::Integer(value))
            },
            TYPE_TEXT => {
                let get_size = function(functions.getSize, "getSize")?;
                let get_text = function(functions.getText, "getText")?;
                let mut size = 0;
                // SAFETY: The cursor is valid.
                let code = unsafe { get_size(cursor, index, &mut size) };
                check(code, "Reading a text size")?;
                // Leave room for a terminating NUL. Validate the size before allocating,
                // because it comes from the platform database.
                let capacity = size
                    .checked_add(1)
                    .ok_or_else(|| Error::new("RDB text size overflow"))?;
                let length = c_int::try_from(capacity).map_err(Error::new)?;
                let mut buffer = Vec::new();
                buffer.try_reserve_exact(capacity).map_err(Error::new)?;
                buffer.resize(capacity, 0);
                // SAFETY: The cursor is valid, and RDB writes at most `length` bytes into the
                // buffer.
                let code =
                    unsafe { get_text(cursor, index, buffer.as_mut_ptr() as *mut c_char, length) };
                check(code, "Reading text")?;
                let end = buffer.iter().position(|&byte| byte == 0).unwrap_or(size);
                if end < size {
                    return Err(Error::new("RDB text contains an embedded NUL"));
                }
                buffer.truncate(end);
                Ok(Value::Text(String::from_utf8(buffer).map_err(Error::new)?))
            },
            other => Err(Error::new(format!(
                "Unsupported RDB column type {}",
                other.0
            ))),
        }
    }
}

impl Drop for Cursor<'_> {
    fn drop(&mut self) {
        // SAFETY: The cursor is valid, and nothing uses it after it is destroyed here.
        unsafe {
            if let Some(destroy) = self.cursor.as_ref().destroy {
                destroy(self.cursor.as_ptr());
            }
        }
    }
}
