//! Values a module keeps when it is made again.
//!
//! A module declares such a value as a field of type [`Saved<T>`]. The
//! `#[modular_agent]` macro reports the field to core, which reads the value
//! from the [`SavedStore`] before the module's `start()` and writes it back
//! after each call into the module that changed it. The module itself never
//! names where the value goes.
//!
//! # Address
//!
//! A value is stored under a [`SavedAddress`]: the name of the module's patch,
//! its node id, its instance and the field's name. All four come from where
//! the module is, never from the flow it is processing, so a shared module has
//! one value per patch and a copy made for an instance has its own.
//!
//! Two kinds of module have no address, and their `Saved` fields behave like
//! ordinary ones: the modules of a patch without a name, which nothing
//! identifies after a restart, and the copies of a scoped instance, whose key
//! the next run hands to another instance.
//!
//! # Reading and writing
//!
//! - The value is read on every start. A field the store has nothing for gets
//!   the value it was constructed with, so clearing the store takes effect the
//!   next time the module starts. A value that cannot be read fails the start
//!   with [`Error::SavedUnreadable`]; it is never replaced by the initial one.
//! - A field is written after `start()`, `process()`, `patch_started()`,
//!   `stop()` or `configs_changed()` returns, if [`Saved::set`] was called
//!   since it was last written. A `process()` dropped on cancellation is not
//!   followed by a write; the `stop()` after it is.
//! - What is stored is a copy of the field, not a transaction: a value set
//!   before `process()` failed or was dropped is written all the same.
//!
//! # Stores
//!
//! [`InMemorySavedStore`] is what a [`ModularAgent`] starts with: values last
//! until their patch is removed, which covers stopping and starting the patch
//! and the instances made again after it. [`DirSavedStore`] writes files, so
//! values also outlast the process; hosts that open a workspace pass one with
//! [`ModularAgent::set_saved_store`].

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value as JsonValue;

use crate::error::{Error, Result};
use crate::instance::{InstanceId, InstanceLifetime};
use crate::modular_agent::ModularAgent;

/// A field of a module whose value core saves and gives back to the module
/// when it is made again. See the [module docs](self).
///
/// ```ignore
/// #[modular_agent(title = "Counter", category = "Example", inputs = ["in"], outputs = ["count"])]
/// struct CounterModule {
///     data: ModuleData,
///     count: Saved<i64>,
/// }
///
/// // in new(): the value the field has when nothing is saved for it
/// count: Saved::new(0),
///
/// // in process()
/// let n = self.count.get() + 1;
/// self.count.set(n);
/// ```
#[derive(Debug)]
pub struct Saved<T> {
    value: T,
    initial: T,
    dirty: bool,
}

impl<T: Clone> Saved<T> {
    /// A field that holds `initial` until a saved value is read for it.
    pub fn new(initial: T) -> Self {
        Self {
            value: initial.clone(),
            initial,
            dirty: false,
        }
    }
}

impl<T> Saved<T> {
    pub fn get(&self) -> &T {
        &self.value
    }

    /// Replaces the value. It is written to the store when the call into the
    /// module returns.
    pub fn set(&mut self, value: T) {
        self.value = value;
        self.dirty = true;
    }
}

/// What core needs of a [`Saved`] field without knowing its type. Implemented
/// for every `Saved<T>` and used through the `#[modular_agent]` macro.
#[doc(hidden)]
pub trait SavedSlot {
    fn is_dirty(&self) -> bool;

    fn to_json(&self) -> serde_json::Result<JsonValue>;

    fn mark_written(&mut self);

    /// Takes the stored value, or the initial one when there is none.
    fn restore(&mut self, stored: Option<JsonValue>) -> serde_json::Result<()>;
}

impl<T: Serialize + DeserializeOwned + Clone> SavedSlot for Saved<T> {
    fn is_dirty(&self) -> bool {
        self.dirty
    }

    fn to_json(&self) -> serde_json::Result<JsonValue> {
        serde_json::to_value(&self.value)
    }

    fn mark_written(&mut self) {
        self.dirty = false;
    }

    fn restore(&mut self, stored: Option<JsonValue>) -> serde_json::Result<()> {
        self.value = match stored {
            Some(json) => serde_json::from_value(json)?,
            None => self.initial.clone(),
        };
        self.dirty = false;
        Ok(())
    }
}

/// The instance part of a [`SavedAddress`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SavedInstance {
    /// The modules of the patch itself.
    Primary,

    /// The copies made for the persistent instance with this key.
    Key(String),
}

impl fmt::Display for SavedInstance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Primary => write!(f, "primary instance"),
            Self::Key(key) => write!(f, "instance \"{key}\""),
        }
    }
}

/// Where one saved value is kept.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SavedAddress {
    /// Name of the patch.
    pub patch: String,

    /// Node id of the module.
    pub node: String,

    pub instance: SavedInstance,

    /// Name of the `Saved` field in the module's struct.
    pub field: String,
}

impl fmt::Display for SavedAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "patch \"{}\", node {}, {}, field \"{}\"",
            self.patch, self.node, self.instance, self.field
        )
    }
}

/// Keeps saved values by [`SavedAddress`].
///
/// The calls are synchronous: a value is written from wherever a module was
/// just called, `configs_changed()` included. A `Saved` value is replaced
/// whole on every write, so it is meant to be small.
pub trait SavedStore: Send + Sync {
    /// The value at `address`, or `None` when nothing is stored there.
    fn read(&self, address: &SavedAddress) -> Result<Option<JsonValue>>;

    fn write(&self, address: &SavedAddress, value: &JsonValue) -> Result<()>;

    /// Removes the values of `patch`: all of them, or only those of `node`,
    /// of `instance`, or of both. Removing what is not there succeeds.
    fn clear(
        &self,
        patch: &str,
        node: Option<&str>,
        instance: Option<&SavedInstance>,
    ) -> Result<()>;

    /// Moves the values of the patch named `from` to the name `to`. Values
    /// already under `to` are left over from an earlier patch of that name
    /// and are dropped. Does nothing when `from` has no values.
    fn rename_patch(&self, from: &str, to: &str) -> Result<()>;

    /// Called when the patch named `patch` has been removed from the
    /// [`ModularAgent`]. A store that outlasts the process keeps the values.
    fn patch_closed(&self, _patch: &str) {}
}

/// [`SavedStore`] that holds the values in memory. They last until their
/// patch is removed, or the store is dropped.
#[derive(Debug, Default)]
pub struct InMemorySavedStore {
    values: Mutex<BTreeMap<SavedAddress, JsonValue>>,
}

impl InMemorySavedStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SavedStore for InMemorySavedStore {
    fn read(&self, address: &SavedAddress) -> Result<Option<JsonValue>> {
        Ok(self.values.lock().get(address).cloned())
    }

    fn write(&self, address: &SavedAddress, value: &JsonValue) -> Result<()> {
        self.values.lock().insert(address.clone(), value.clone());
        Ok(())
    }

    fn clear(
        &self,
        patch: &str,
        node: Option<&str>,
        instance: Option<&SavedInstance>,
    ) -> Result<()> {
        self.values.lock().retain(|address, _| {
            address.patch != patch
                || node.is_some_and(|node| address.node != node)
                || instance.is_some_and(|instance| address.instance != *instance)
        });
        Ok(())
    }

    fn rename_patch(&self, from: &str, to: &str) -> Result<()> {
        if from == to {
            return Ok(());
        }
        let mut values = self.values.lock();
        if !values.keys().any(|address| address.patch == from) {
            return Ok(());
        }
        let moved: Vec<_> = std::mem::take(&mut *values)
            .into_iter()
            .filter(|(address, _)| address.patch != to)
            .map(|(mut address, value)| {
                if address.patch == from {
                    address.patch = to.to_string();
                }
                (address, value)
            })
            .collect();
        values.extend(moved);
        Ok(())
    }

    fn patch_closed(&self, patch: &str) {
        self.values
            .lock()
            .retain(|address, _| address.patch != patch);
    }
}

/// [`SavedStore`] that keeps each value in a file of its own:
///
/// ```text
/// <dir>/<patch>/<node>/primary/<field>.json
/// <dir>/<patch>/<node>/key/<key>/<field>.json
/// ```
///
/// `<patch>` is the patch name with `/` written as `%2F`, so a patch in a
/// folder gets one directory like any other. The other parts are
/// percent-encoded down to lowercase letters, digits, `.`, `_` and `-`:
/// instance keys come from outside the patch, and two that differ only in
/// case must not meet in one directory on a file system that ignores case.
///
/// A value is written to a temporary file that then replaces the old one, so
/// a file is never left half written. The store keeps no lock and no index:
/// processes that run different patches, or different instances of one
/// patch, write different files. Two processes running the same instance of
/// the same patch are not supported; the value written last stays.
#[derive(Debug, Clone)]
pub struct DirSavedStore {
    dir: PathBuf,
}

impl DirSavedStore {
    /// A store rooted at `dir`, which is created on the first write.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn patch_dir(&self, patch: &str) -> PathBuf {
        self.dir.join(patch.replace('%', "%25").replace('/', "%2F"))
    }

    fn value_path(&self, address: &SavedAddress) -> PathBuf {
        self.patch_dir(&address.patch)
            .join(encode_component(&address.node))
            .join(instance_dir(&address.instance))
            .join(format!("{}.json", encode_component(&address.field)))
    }
}

fn instance_dir(instance: &SavedInstance) -> PathBuf {
    match instance {
        SavedInstance::Primary => PathBuf::from("primary"),
        SavedInstance::Key(key) => Path::new("key").join(encode_component(key)),
    }
}

/// One path component for `text`, distinct for distinct texts even where
/// file names ignore case.
fn encode_component(text: &str) -> String {
    if text.is_empty() {
        // No other text encodes to a lone `%`.
        return "%".to_string();
    }
    let mut encoded = String::with_capacity(text.len());
    for (i, byte) in text.bytes().enumerate() {
        let plain = byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || matches!(byte, b'_' | b'-')
            // Not in front: "." and ".." are directories.
            || (byte == b'.' && i > 0);
        if plain {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn io_error(what: &str, path: &Path, e: std::io::Error) -> Error {
    Error::IoError(format!("Failed to {what} {}: {e}", path.display()))
}

fn remove_dir(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(io_error("remove", path, e)),
        _ => Ok(()),
    }
}

impl SavedStore for DirSavedStore {
    fn read(&self, address: &SavedAddress) -> Result<Option<JsonValue>> {
        let path = self.value_path(address);
        let content = match std::fs::read(&path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error("read", &path, e)),
        };
        serde_json::from_slice(&content)
            .map(Some)
            .map_err(|e| Error::SavedUnreadable {
                address: address.to_string(),
                message: format!("{} is not JSON: {e}", path.display()),
            })
    }

    fn write(&self, address: &SavedAddress, value: &JsonValue) -> Result<()> {
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

        let path = self.value_path(address);
        let content =
            serde_json::to_vec(value).map_err(|e| Error::SerializationError(e.to_string()))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error("create", parent, e))?;
        }
        // Named after the process as well: another process may be writing a
        // value of its own next to this one.
        let temp = path.with_extension(format!(
            "json.{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&temp, content).map_err(|e| io_error("write", &temp, e))?;
        std::fs::rename(&temp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            io_error("write", &path, e)
        })
    }

    fn clear(
        &self,
        patch: &str,
        node: Option<&str>,
        instance: Option<&SavedInstance>,
    ) -> Result<()> {
        let patch_dir = self.patch_dir(patch);
        let node_dirs = match (node, instance) {
            (None, None) => return remove_dir(&patch_dir),
            (Some(node), _) => vec![patch_dir.join(encode_component(node))],
            (None, Some(_)) => match std::fs::read_dir(&patch_dir) {
                Ok(entries) => entries
                    .map(|entry| entry.map(|entry| entry.path()))
                    .collect::<std::io::Result<_>>()
                    .map_err(|e| io_error("read", &patch_dir, e))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(io_error("read", &patch_dir, e)),
            },
        };
        for node_dir in node_dirs {
            match instance {
                Some(instance) => remove_dir(&node_dir.join(instance_dir(instance)))?,
                None => remove_dir(&node_dir)?,
            }
        }
        Ok(())
    }

    fn rename_patch(&self, from: &str, to: &str) -> Result<()> {
        if from == to {
            return Ok(());
        }
        let from_dir = self.patch_dir(from);
        if !from_dir.is_dir() {
            return Ok(());
        }
        let to_dir = self.patch_dir(to);
        remove_dir(&to_dir)?;
        std::fs::rename(&from_dir, &to_dir).map_err(|e| io_error("rename", &from_dir, e))
    }
}

impl ModularAgent {
    /// Replaces the store saved values are kept in. Call it before patches
    /// are loaded: values already written stay in the old store.
    pub fn set_saved_store(&self, store: Arc<dyn SavedStore>) {
        *self.saved_store.write() = store;
    }

    /// Removes saved values of the patch named `patch_name`, loaded or not:
    /// all of them, or only those of the node `node_id`, of `instance`, or
    /// of both.
    ///
    /// A module that is running keeps the value it has and writes it again
    /// the next time it changes. The store is read on start, so stop the
    /// patch first for the removal to take effect.
    pub fn clear_saved(
        &self,
        patch_name: &str,
        node_id: Option<&str>,
        instance: Option<&SavedInstance>,
    ) -> Result<()> {
        self.saved_store.read().clear(patch_name, node_id, instance)
    }

    /// Moves the saved values of a patch that is not loaded from the name
    /// `from` to `to`, for a host that renames the patch's file itself.
    /// [`rename_patch`](Self::rename_patch) does it for a loaded patch.
    pub fn rename_saved(&self, from: &str, to: &str) -> Result<()> {
        self.saved_store.write().rename_patch(from, to)
    }

    /// The address of the values of one module, without the field. `None`
    /// for a module whose values are not saved.
    fn saved_address(
        &self,
        patch_id: &str,
        node_id: &str,
        instance: Option<&InstanceId>,
    ) -> Option<SavedAddress> {
        let instance = match instance {
            None => SavedInstance::Primary,
            Some(id) if id.lifetime == InstanceLifetime::Persistent => {
                SavedInstance::Key(id.value.clone())
            }
            Some(_) => return None,
        };
        if node_id.is_empty() {
            return None;
        }
        // Not through the patch: this runs inside the module's start(),
        // which Patch::start calls with the patch locked.
        let patch = self
            .patch_names
            .lock()
            .iter()
            .find(|(_, id)| id.as_str() == patch_id)
            .map(|(name, _)| name.clone())?;
        Some(SavedAddress {
            patch,
            node: node_id.to_string(),
            instance,
            field: String::new(),
        })
    }

    /// Reads the saved values of a module into `fields`. A field that was
    /// set and not written yet keeps its value.
    pub(crate) fn load_saved(
        &self,
        patch_id: &str,
        node_id: &str,
        instance: Option<&InstanceId>,
        fields: Vec<(&'static str, &mut dyn SavedSlot)>,
    ) -> Result<()> {
        // Held from the name lookup to the last read, so that a rename
        // cannot move the values in between.
        let store = self.saved_store.read();
        let Some(mut address) = self.saved_address(patch_id, node_id, instance) else {
            return Ok(());
        };
        for (name, slot) in fields {
            if slot.is_dirty() {
                continue;
            }
            address.field = name.to_string();
            let stored = store.read(&address)?;
            slot.restore(stored).map_err(|e| Error::SavedUnreadable {
                address: address.to_string(),
                message: e.to_string(),
            })?;
        }
        Ok(())
    }

    /// Writes the fields of a module that were set since they were last
    /// written. One that fails stays set and is written the next time.
    pub(crate) fn flush_saved(
        &self,
        patch_id: &str,
        node_id: &str,
        instance: Option<&InstanceId>,
        fields: Vec<(&'static str, &mut dyn SavedSlot)>,
    ) -> Result<()> {
        let store = self.saved_store.read();
        let Some(mut address) = self.saved_address(patch_id, node_id, instance) else {
            return Ok(());
        };
        for (name, slot) in fields {
            if !slot.is_dirty() {
                continue;
            }
            address.field = name.to_string();
            let value = slot
                .to_json()
                .map_err(|e| Error::SerializationError(format!("{address}: {e}")))?;
            store.write(&address, &value)?;
            slot.mark_written();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(patch: &str, node: &str, instance: SavedInstance, field: &str) -> SavedAddress {
        SavedAddress {
            patch: patch.to_string(),
            node: node.to_string(),
            instance,
            field: field.to_string(),
        }
    }

    fn key(key: &str) -> SavedInstance {
        SavedInstance::Key(key.to_string())
    }

    fn stores() -> Vec<(Box<dyn SavedStore>, Option<tempfile::TempDir>)> {
        let dir = tempfile::tempdir().unwrap();
        vec![
            (Box::new(InMemorySavedStore::new()), None),
            (Box::new(DirSavedStore::new(dir.path())), Some(dir)),
        ]
    }

    #[test]
    fn write_then_read_returns_the_value() {
        for (store, _dir) in stores() {
            let a = address("Folder/Patch", "n1", SavedInstance::Primary, "count");
            assert_eq!(store.read(&a).unwrap(), None);
            store.write(&a, &serde_json::json!(1)).unwrap();
            store.write(&a, &serde_json::json!({"n": 2})).unwrap();
            assert_eq!(store.read(&a).unwrap(), Some(serde_json::json!({"n": 2})));
        }
    }

    #[test]
    fn addresses_do_not_share_values() {
        for (store, _dir) in stores() {
            let addresses = [
                address("p", "n1", SavedInstance::Primary, "a"),
                address("p", "n1", SavedInstance::Primary, "b"),
                address("p", "n1", key("primary"), "a"),
                address("p", "n1", key("K"), "a"),
                address("p", "n1", key("k"), "a"),
                address("p", "n1", key(""), "a"),
                address("p", "n1", key(".."), "a"),
                address("p", "n2", SavedInstance::Primary, "a"),
                address("p/n1", "primary", SavedInstance::Primary, "a"),
                address("q", "n1", SavedInstance::Primary, "a"),
            ];
            for (i, a) in addresses.iter().enumerate() {
                store.write(a, &serde_json::json!(i)).unwrap();
            }
            for (i, a) in addresses.iter().enumerate() {
                assert_eq!(store.read(a).unwrap(), Some(serde_json::json!(i)), "{a}");
            }
        }
    }

    #[test]
    fn clear_removes_by_patch_node_and_instance() {
        let all = || {
            [
                address("p", "n1", SavedInstance::Primary, "a"),
                address("p", "n1", key("k"), "a"),
                address("p", "n2", SavedInstance::Primary, "a"),
                address("p", "n2", key("k"), "a"),
                address("q", "n1", SavedInstance::Primary, "a"),
            ]
        };
        let k = key("k");
        // (node, instance) -> which of `all` are left
        let cases: [(Option<&str>, Option<&SavedInstance>, [bool; 5]); 4] = [
            (None, None, [false, false, false, false, true]),
            (Some("n1"), None, [false, false, true, true, true]),
            (None, Some(&k), [true, false, true, false, true]),
            (Some("n1"), Some(&k), [true, false, true, true, true]),
        ];
        for (node, instance, left) in cases {
            for (store, _dir) in stores() {
                for a in all() {
                    store.write(&a, &serde_json::json!(0)).unwrap();
                }
                store.clear("p", node, instance).unwrap();
                for (a, left) in all().iter().zip(left) {
                    assert_eq!(
                        store.read(a).unwrap().is_some(),
                        left,
                        "{a} after {node:?} {instance:?}"
                    );
                }
                // Nothing left to remove is not an error.
                store.clear("p", node, instance).unwrap();
                store.clear("missing", node, instance).unwrap();
            }
        }
    }

    #[test]
    fn rename_patch_moves_values_and_drops_stale_ones() {
        for (store, _dir) in stores() {
            let old = address("a/old", "n1", key("k"), "f");
            let new = address("new", "n1", key("k"), "f");
            let stale = address("new", "n9", SavedInstance::Primary, "f");
            let other = address("other", "n1", SavedInstance::Primary, "f");
            store.write(&old, &serde_json::json!(1)).unwrap();
            store.write(&stale, &serde_json::json!(2)).unwrap();
            store.write(&other, &serde_json::json!(3)).unwrap();

            store.rename_patch("a/old", "new").unwrap();
            assert_eq!(store.read(&old).unwrap(), None);
            assert_eq!(store.read(&new).unwrap(), Some(serde_json::json!(1)));
            assert_eq!(store.read(&stale).unwrap(), None);
            assert_eq!(store.read(&other).unwrap(), Some(serde_json::json!(3)));

            // A patch without values leaves the target alone.
            store.rename_patch("missing", "new").unwrap();
            store.rename_patch("new", "new").unwrap();
            assert_eq!(store.read(&new).unwrap(), Some(serde_json::json!(1)));
        }
    }

    #[test]
    fn only_the_memory_store_drops_a_closed_patch() {
        for (store, dir) in stores() {
            let a = address("p", "n1", SavedInstance::Primary, "f");
            store.write(&a, &serde_json::json!(1)).unwrap();
            store.patch_closed("p");
            assert_eq!(store.read(&a).unwrap().is_some(), dir.is_some());
        }
    }

    #[test]
    fn dir_store_leaves_no_temporary_file_and_reports_a_broken_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = DirSavedStore::new(dir.path());
        let a = address("Folder/My Patch", "n1", key("Thread 1"), "count");
        store.write(&a, &serde_json::json!(1)).unwrap();
        store.write(&a, &serde_json::json!(2)).unwrap();

        let value_dir = dir.path().join("Folder%2FMy Patch/n1/key/%54hread%201");
        let files: Vec<_> = std::fs::read_dir(&value_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(files, ["count.json"]);

        std::fs::write(value_dir.join("count.json"), "{").unwrap();
        let Err(Error::SavedUnreadable { address, .. }) = store.read(&a) else {
            panic!("a broken file must not read as a value");
        };
        assert_eq!(address, a.to_string());
    }

    #[test]
    fn saved_restores_the_initial_value_and_tracks_changes() {
        let mut saved = Saved::new(vec![1]);
        assert!(!saved.is_dirty());
        saved.set(vec![2]);
        assert!(saved.is_dirty());
        assert_eq!(saved.to_json().unwrap(), serde_json::json!([2]));
        saved.mark_written();
        assert!(!saved.is_dirty());

        saved.restore(Some(serde_json::json!([3, 4]))).unwrap();
        assert_eq!(saved.get(), &[3, 4]);
        saved.restore(None).unwrap();
        assert_eq!(saved.get(), &[1]);

        assert!(saved.restore(Some(serde_json::json!("text"))).is_err());
        assert_eq!(saved.get(), &[1]);
    }
}
