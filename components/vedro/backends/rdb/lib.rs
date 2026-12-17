/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An implementation of [`vedro_sql`] on top of OpenHarmony's relational database (RDB), which
//! uses the platform's own SQLite. It is only available when building for OpenHarmony.
//!
//! RDB doesn't pass everything through to SQLite, so it doesn't pass all of the vedro-sql
//! conformance checks yet, and isn't used by default. The known differences are:
//!
//! - Queries can only run statements that don't write, so `INSERT ... RETURNING` and upserts
//!   with `RETURNING` fail.
//! - Transactions run on connections of their own, where `PRAGMA foreign_keys` set on the store
//!   doesn't apply, so foreign key constraints and `ON DELETE CASCADE` may not be enforced.
//! - Only the first statement of the SQL passed to execute runs; the rest is ignored silently.
//! - Execute only accepts statements starting with `CREATE`, `ALTER`, `DROP`, `INSERT`,
//!   `UPDATE`, `DELETE`, `REPLACE` or `PRAGMA`, so `WITH` and leading comments are rejected.
//!
//! RDB's execute returns the last inserted row id for an insert, instead of the number of
//! changed rows, so this implementation asks SQLite for that number instead. Queries use the API
//! 23 uncounted cursor. Statements cannot currently be cached at the RDB layer, and result rows
//! are buffered to satisfy vedro-sql's borrowed-value API. In-memory databases and text values
//! containing embedded NULs aren't supported.
//!
//! The backend is experimental. In particular, the thread-migration safety of RDB store handles
//! must be verified before it can be used for production storage.

// Unsafe code is only allowed in `ffi`, which wraps the RDB C API.
#![deny(unsafe_code)]

#[cfg(target_env = "ohos")]
#[allow(unsafe_code)]
mod ffi;
#[cfg(target_env = "ohos")]
mod rdb;

#[cfg(target_env = "ohos")]
pub use rdb::RdbProvider;
