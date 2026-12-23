//! The last migrations of this fork that upstream does not have (yet).
//!
//! `user_version` counts upstream's files alone. Stamping one of ours would
//! make a later upstream file with the same number look applied. So ours
//! run after the chain, each in one transaction that puts the stamp back
//! (`run_ours` in [`crate::db::migrate`]),
//! and `xarif_schema` records them by name without the number: a move to a
//! newer upstream renumbers the file, never the record.
//!
//! Once upstream ships one of them itself, that move decides by hand
//! whether its file must be skipped here: this fails on the existing table
//! rather than guess.

use rusqlite::Connection;

use super::MIGRATIONS;
use crate::db::migrate::Migration;
use crate::db::sql;

/// How many of the last files of [`MIGRATIONS`] are ours.
const COUNT: usize = 2;

/// Upstream's files.
pub(crate) const fn upstream() -> &'static [Migration<'static>] {
    MIGRATIONS.split_at(MIGRATIONS.len() - COUNT).0
}

fn ours() -> &'static [Migration<'static>] {
    MIGRATIONS.split_at(MIGRATIONS.len() - COUNT).1
}

/// The name it is recorded by: `per_track_libraries` of `0240_per_track_libraries.sql`.
pub(crate) fn key(migration: &Migration<'static>) -> &'static str {
    migration
        .name
        .trim_end_matches(".sql")
        .trim_start_matches(|c: char| c.is_ascii_digit() || c == '_')
}

/// Our files the database has not had, in order.
pub(crate) fn missing(
    connection: &Connection,
) -> rusqlite::Result<Vec<&'static Migration<'static>>> {
    let recorded: bool = connection.query_row(sql::FORK_RECORDED.text(), [], |row| row.get(0))?;
    let mut missing = Vec::new();
    for migration in ours() {
        let had = recorded
            && connection.query_row(sql::FORK_HAD.text(), [key(migration)], |row| row.get(0))?;
        if !had {
            missing.push(migration);
        }
    }
    Ok(missing)
}

/// Whether a database that holds data still lacks one of our files, so the
/// pre-upgrade backup comes first.
pub fn pending(connection: &Connection) -> rusqlite::Result<bool> {
    Ok(!missing(connection)?.is_empty())
}
