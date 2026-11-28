//! The managed-store marker (P2PARAMS; root DKERNELFIRST, SOCAUDIT Q8):
//! whether a store's upgrades belong to its host. A store is managed when
//! the machine-local config beside it, `<git common dir>/mdkg/config.local.json`
//! (the settings engine's local layer, which every worktree of the
//! repository reads), sets `coordination.store.managed` to `true`. Then a
//! standalone process ([`Upgrade::Standalone`]: the CLI, MCP and serve
//! without `--allow-store-upgrade`) refuses to upgrade it, wherever its
//! binary is installed; only an explicit [`Upgrade::Allow`] (the host's
//! activation, or `--allow-store-upgrade`) does. An unmarked store is
//! upgraded by any standalone process. No policy reads where a binary is.
//!
//! The marker is the store's machine's, not the graph's: it sits beside
//! the store, outside git, so it marks this machine's store and no other
//! clone's. It is read through the one settings reader
//! ([`mdkg_format::settings::Input::read`]), bounded, never following a
//! link, and only for a policy it decides.
//!
//! [`Upgrade::Standalone`]: crate::Upgrade::Standalone
//! [`Upgrade::Allow`]: crate::Upgrade::Allow

use std::path::Path;

use mdkg_format::settings::{Input, Layer};
use serde_json::Value;

use crate::store::StoreError;

/// The marker's key, as `config show` names it.
pub const MANAGED_KEY: &str = "coordination.store.managed";

/// The machine-local config's file name, in the folder that holds the
/// store.
pub const LOCAL_CONFIG: &str = "config.local.json";

/// Whether the machine-local config beside the store at `store` marks it
/// managed: `false` when there is no such file, or it sets no marker;
/// [`StoreError::ManagedMarker`] when the file can't be read as config or
/// the marker isn't `true` or `false`. The store is the file SQLite
/// writes: a path through a link is read beside both the link and the
/// file it resolves to, and a marker beside either marks it.
pub fn store_managed(store: &Path) -> Result<bool, StoreError> {
    let named = folder_of(store);
    // The file's own folder, or for a store not made yet, its folder's.
    let resolved = std::fs::canonicalize(store)
        .map(|real| folder_of(&real))
        .or_else(|_| std::fs::canonicalize(&named))
        .ok();
    let mut managed = marked(&named)?;
    if let Some(real) = resolved.filter(|real| *real != named) {
        managed |= marked(&real)?;
    }
    Ok(managed)
}

/// The folder holding `file`: `.` for a bare file name.
fn folder_of(file: &Path) -> std::path::PathBuf {
    file.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf()
}

/// The marker in `dir`'s machine-local config: `false` when there is none.
fn marked(dir: &Path) -> Result<bool, StoreError> {
    let read = Input::read(Layer::Local, &dir.join(LOCAL_CONFIG))
        .map_err(|e| StoreError::ManagedMarker(e.to_string()))?;
    match read {
        None => Ok(false),
        Some(input) => managed_in(&input.value).map_err(StoreError::ManagedMarker),
    }
}

/// The marker in a config `value`: `false` when it sets none.
pub fn managed_in(value: &Value) -> Result<bool, String> {
    match value.pointer("/coordination/store/managed") {
        None => Ok(false),
        Some(Value::Bool(managed)) => Ok(*managed),
        Some(_) => Err(format!("{MANAGED_KEY} must be true or false")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SCHEMA_VERSION, Store, Upgrade};
    use rusqlite::Connection;
    use std::path::PathBuf;

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("mdkg-managed-{}", mdkg_format::Uuid7::now()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn store(&self) -> PathBuf {
            self.0.join("coord.sqlite")
        }

        fn mark(&self, text: &str) {
            std::fs::write(self.0.join(LOCAL_CONFIG), text).unwrap();
        }

        /// A store one schema behind this build's, which opening upgrades.
        fn older_store(&self) {
            drop(Store::open_with(&self.store(), 1_000, Upgrade::Allow).unwrap());
            let conn = Connection::open(self.store()).unwrap();
            conn.execute("UPDATE meta SET value = '6' WHERE key = 'schema'", [])
                .unwrap();
        }

        fn schema(&self) -> String {
            Connection::open(self.store())
                .unwrap()
                .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
                    r.get(0)
                })
                .unwrap()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// No file, no marker, or `false`: unmanaged. `true`: managed. Any
    /// other value, or a file that isn't config, is refused with
    /// [`StoreError::ManagedMarker`], naming the key and no value.
    #[test]
    fn the_marker_is_a_boolean_beside_the_store() {
        let dir = Dir::new();
        assert!(!store_managed(&dir.store()).unwrap());
        for (text, managed) in [
            ("{}", false),
            (r#"{"coordination": {"store": {}}}"#, false),
            (r#"{"coordination": {"store": {"managed": false}}}"#, false),
            (r#"{"coordination": {"store": {"managed": true}}}"#, true),
        ] {
            dir.mark(text);
            assert_eq!(store_managed(&dir.store()).unwrap(), managed, "{text}");
        }
        for text in [
            r#"{"coordination": {"store": {"managed": "yes"}}}"#,
            r#"{"coordination": {"store": {"managed": 1}}}"#,
            "not json",
        ] {
            dir.mark(text);
            let e = store_managed(&dir.store()).unwrap_err();
            assert!(matches!(e, StoreError::ManagedMarker(_)), "{text}: {e:?}");
            assert!(e.to_string().contains(MANAGED_KEY), "{e}");
            assert!(!e.to_string().contains("yes"), "no value echoed: {e}");
        }
    }

    /// The default, with no marker: a standalone process upgrades an
    /// older store, as an installed build did before P2PARAMS.
    #[test]
    fn a_standalone_process_upgrades_an_unmarked_store() {
        let dir = Dir::new();
        dir.older_store();
        dir.mark(r#"{"coordination": {"store": {"managed": false}}}"#);
        drop(Store::open_with(&dir.store(), 1_000, Upgrade::Standalone).unwrap());
        assert_eq!(dir.schema(), SCHEMA_VERSION);
    }

    /// Marked managed, the store refuses a standalone process's upgrade
    /// unchanged, with its own error; an explicit allow (the host's
    /// activation, `--allow-store-upgrade`) still upgrades it; the host's
    /// switch holds it as before.
    #[test]
    fn a_managed_store_refuses_all_but_an_explicit_allow() {
        let dir = Dir::new();
        dir.older_store();
        dir.mark(r#"{"coordination": {"store": {"managed": true}}}"#);
        let before = std::fs::read(dir.store()).unwrap();
        let e = Store::open_with(&dir.store(), 1_000, Upgrade::Standalone).unwrap_err();
        assert!(
            matches!(&e, StoreError::UpgradeManaged { from, .. } if from.starts_with('6')),
            "{e:?}"
        );
        assert!(e.to_string().contains(MANAGED_KEY), "{e}");
        assert_eq!(std::fs::read(dir.store()).unwrap(), before, "unchanged");
        for refusing in [Upgrade::Refuse, Upgrade::Held] {
            assert!(Store::open_with(&dir.store(), 1_000, refusing).is_err());
        }
        drop(Store::open_with(&dir.store(), 1_000, Upgrade::Allow).unwrap());
        assert_eq!(dir.schema(), SCHEMA_VERSION);
    }

    /// Review 1 F1: a store opened through a link is the file SQLite
    /// writes, so a marker beside that file refuses the upgrade even when
    /// the link's own folder has none, and changes nothing.
    #[test]
    fn a_link_to_a_managed_store_is_managed() {
        let dir = Dir::new();
        dir.older_store();
        dir.mark(r#"{"coordination": {"store": {"managed": true}}}"#);
        let elsewhere = Dir::new();
        let link = elsewhere.0.join("coord.sqlite");
        std::os::unix::fs::symlink(dir.store(), &link).unwrap();
        assert!(store_managed(&link).unwrap());
        let before = std::fs::read(dir.store()).unwrap();
        let e = Store::open_with(&link, 1_000, Upgrade::Standalone).unwrap_err();
        assert!(matches!(e, StoreError::UpgradeManaged { .. }), "{e:?}");
        assert_eq!(std::fs::read(dir.store()).unwrap(), before, "unchanged");
        assert!(dir.schema().starts_with('6'));
    }

    /// A marker that can't be read refuses a standalone process's open
    /// with [`StoreError::ManagedMarker`], so a typo never leaves a
    /// managed store open to upgrades; a policy the marker doesn't decide
    /// never reads it.
    #[test]
    fn an_unreadable_marker_refuses_only_the_policy_it_decides() {
        let dir = Dir::new();
        dir.older_store();
        dir.mark(r#"{"coordination": {"store": {"managed": "true"}}}"#);
        let e = Store::open_with(&dir.store(), 1_000, Upgrade::Standalone).unwrap_err();
        assert!(matches!(e, StoreError::ManagedMarker(_)), "{e:?}");
        assert!(matches!(
            Store::open_with(&dir.store(), 1_000, Upgrade::Refuse).unwrap_err(),
            StoreError::UpgradeRefused { .. }
        ));
        drop(Store::open_with(&dir.store(), 1_000, Upgrade::Allow).unwrap());
        assert_eq!(dir.schema(), SCHEMA_VERSION);
    }

    /// Review 1 F5: a bad marker is refused before a new store is made,
    /// so the refused open leaves no store behind.
    #[test]
    fn a_bad_marker_refuses_before_a_new_store_is_made() {
        let dir = Dir::new();
        dir.mark(r#"{"coordination": {"store": {"managed": 1}}}"#);
        let e = Store::open_with(&dir.store(), 1_000, Upgrade::Standalone).unwrap_err();
        assert!(matches!(e, StoreError::ManagedMarker(_)), "{e:?}");
        assert!(!dir.store().exists(), "no store made");
    }
}
