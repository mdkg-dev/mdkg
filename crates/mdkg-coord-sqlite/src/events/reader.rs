//! Scoped event reads. A discarded snapshot advances no cursor and saves
//! no checkpoints. A saving reader writes only after the snapshot closes.

use std::path::Path;

use rusqlite::Connection;

use super::{Checkpoints, Page, ReadError, Reader, head_in};
use crate::{Store, StoreError};

fn read_only<T>(
    path: &Path,
    wait: bool,
    mut read: impl FnMut(&Connection) -> Result<T, ReadError>,
) -> Result<T, ReadError> {
    let query = |store: &mut Store| Ok(read(&store.conn));
    let result = if wait {
        Store::with_read_only(path, query)
    } else {
        Store::with_read_only_snapshot(path, query)
    };
    result?.ok_or(StoreError::ReadAbsent)?
}

/// The log head for callers that already have their resource snapshot.
/// For lease and status snapshots, use [`Store::coordinator_with_cursor`].
pub fn head(path: &Path) -> Result<String, StoreError> {
    Store::with_read_only_snapshot(path, |store| {
        let tx = store.conn.unchecked_transaction()?;
        let head = head_in(&tx)?.encode();
        tx.finish()?;
        Ok(head)
    })?
    .ok_or(StoreError::ReadAbsent)
}

impl Reader {
    /// None follows new records and `start` replays all history. Every other
    /// value must be an opaque cursor previously returned by this store.
    /// Uses and saves no replay state ([`Checkpoints::none`]).
    pub fn open(path: &Path, graph: &str, after: Option<&str>) -> Result<Self, ReadError> {
        Self::open_with(path, graph, after, Checkpoints::none())
    }

    /// [`Reader::open`] from the newest usable checkpoint through the cursor.
    /// With [`Checkpoints::save`] the reader saves states as it passes them.
    /// A broken checkpoint causes a full replay and a saving reader replaces it.
    pub fn open_with(
        path: &Path,
        graph: &str,
        after: Option<&str>,
        checkpoints: Checkpoints,
    ) -> Result<Self, ReadError> {
        let (mut reader, saves) = read_only(path, false, |conn| {
            Self::prepare(conn, path, graph, after, checkpoints.clone())
        })?;
        reader.save(saves);
        Ok(reader)
    }

    /// A timed wait reads existing checkpoints. Under a strict read-only
    /// switch it reports an idle WAL so the caller can wait for a writer
    /// without advancing its cursor.
    pub fn open_for_wait(path: &Path, graph: &str, after: Option<&str>) -> Result<Self, ReadError> {
        let mut reader = read_only(path, true, |conn| {
            Self::open_on(conn, path, graph, after, Checkpoints::read())
        })?;
        reader.wait = true;
        Ok(reader)
    }

    /// [`Reader::open_with`] on the caller's read-only connection.
    pub fn open_on(
        conn: &Connection,
        path: &Path,
        graph: &str,
        after: Option<&str>,
        checkpoints: Checkpoints,
    ) -> Result<Self, ReadError> {
        let (mut reader, saves) = Self::prepare(conn, path, graph, after, checkpoints)?;
        reader.save(saves);
        Ok(reader)
    }

    /// Read at most `limit` events after the current position. If a saved
    /// state fails, replay from the start once and retry the page.
    pub fn poll(&mut self, limit: usize) -> Result<Page, ReadError> {
        let (reader, page, saves) = read_only(&self.path, self.wait, |conn| {
            let mut reader = self.clone();
            let mut saves = Vec::new();
            let page = reader.read_page(conn, limit, &mut saves)?;
            Ok((reader, page, saves))
        })?;
        *self = reader;
        self.save(saves);
        Ok(page)
    }

    /// [`Reader::poll`] on the caller's read-only connection.
    pub fn poll_on(&mut self, conn: &Connection, limit: usize) -> Result<Page, ReadError> {
        let mut saves = Vec::new();
        let page = self.read_page(conn, limit, &mut saves)?;
        self.save(saves);
        Ok(page)
    }
}
