//! Attached databases: read-only pagers reached through the connection
//! that attached them.

use std::path::Path;

use crate::error::{Error, Result};

use super::Pager;

/// An attached database, reached through the connection that attached it.
///
/// Attached databases are opened read-only in this phase: they are never
/// written and take no part in the main database's journal or savepoints.
pub struct AttachedDatabase {
    name: String,
    pager: Pager,
}

impl AttachedDatabase {
    /// The name the database was attached under.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The attached database's pager.
    #[must_use]
    pub fn pager(&self) -> &Pager {
        &self.pager
    }

    /// The attached database's pager.
    #[must_use]
    pub fn pager_mut(&mut self) -> &mut Pager {
        &mut self.pager
    }
}

/// Maximum number of attached databases, matching SQLite's default.
pub const MAX_ATTACHED: usize = 10;

impl Pager {
    /// The databases attached to this connection, in attach order.
    #[must_use]
    pub fn attached_databases(&self) -> &[AttachedDatabase] {
        &self.attached
    }

    /// The position of an attached database in attach order.
    #[must_use]
    pub fn attached_index(&self, name: &str) -> Option<usize> {
        self.attached
            .iter()
            .position(|database| database.name.eq_ignore_ascii_case(name))
    }

    /// The attached database at `index`.
    #[must_use]
    pub fn attached_mut(&mut self, index: usize) -> Option<&mut Pager> {
        self.attached
            .get_mut(index)
            .map(AttachedDatabase::pager_mut)
    }

    /// The attached database at `index`.
    #[must_use]
    pub fn attached_ref(&self, index: usize) -> Option<&Pager> {
        self.attached.get(index).map(AttachedDatabase::pager)
    }

    /// Attaches the database file at `path` under `name`, read-only.
    ///
    /// The name is checked the way SQLite checks it: `main` and `temp` are
    /// reserved, names are case-insensitive, and at most [`MAX_ATTACHED`]
    /// databases may be attached.
    pub fn attach(&mut self, name: &str, path: impl AsRef<Path>) -> Result<()> {
        let pager = Pager::open(path)?;
        self.attach_pager(name, pager)
    }

    /// Attaches an already opened pager under `name`.
    pub fn attach_pager(&mut self, name: &str, pager: Pager) -> Result<()> {
        if name.eq_ignore_ascii_case("main")
            || name.eq_ignore_ascii_case("temp")
            || self.attached_index(name).is_some()
        {
            return Err(Error::Message(format!("database {name} is already in use")));
        }
        if self.attached.len() >= MAX_ATTACHED {
            return Err(Error::Message(
                "too many attached databases - max 10".to_owned(),
            ));
        }
        self.attached.push(AttachedDatabase {
            name: name.to_owned(),
            pager,
        });
        Ok(())
    }

    /// Detaches the named database.
    ///
    /// Refused while the attached database has uncommitted changes, matching
    /// SQLite's `database <name> is locked`.
    pub fn detach(&mut self, name: &str) -> Result<()> {
        if name.eq_ignore_ascii_case("main") {
            return Err(Error::Message("cannot detach database main".to_owned()));
        }
        let Some(index) = self.attached_index(name) else {
            return Err(Error::Message(format!("no such database: {name}")));
        };
        if self.attached[index].pager.in_transaction() {
            return Err(Error::Message(format!("database {name} is locked")));
        }
        self.attached.remove(index);
        Ok(())
    }

    /// The rows of `PRAGMA database_list`: `(seq, name, file)`.
    ///
    /// The temp database occupies sequence 1, so attached databases start at
    /// 2 even when no temp database has been materialised.
    #[must_use]
    pub fn database_list(&self) -> Vec<(i64, String, String)> {
        let absolute = |path: Option<&Path>| -> String {
            path.map_or_else(String::new, |path| {
                std::path::absolute(path).map_or_else(
                    |_| path.display().to_string(),
                    |path| path.display().to_string(),
                )
            })
        };
        let mut rows = vec![(0, "main".to_owned(), absolute(self.path.as_deref()))];
        for (index, database) in self.attached.iter().enumerate() {
            rows.push((
                (index + 2) as i64,
                database.name.clone(),
                absolute(database.pager.path()),
            ));
        }
        rows
    }
}
