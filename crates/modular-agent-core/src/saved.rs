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
//! # Journals
//!
//! A [`SavedJournal<T>`] is a saved value that grows: the module appends
//! entries, and what was written is never changed. It has the address, the
//! reading and the writing of a `Saved` field. The field holds the entries the
//! module still reads; the ones it releases leave the field, and whether they
//! leave the store is up to the store. Rotating the journal starts it over
//! and leaves what was written where it is.
//!
//! # Stores
//!
//! [`InMemorySavedStore`] is what a [`ModularAgent`] starts with: values last
//! until their patch is removed, which covers stopping and starting the patch
//! and the instances made again after it. [`DirSavedStore`] writes files, so
//! values also outlast the process; hosts that open a workspace pass one with
//! [`ModularAgent::set_saved_store`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::Write;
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

/// What core needs of a saved field without knowing its type. Implemented
/// for every `Saved<T>` and `SavedJournal<T>`, and used through the
/// `#[modular_agent]` macro.
#[doc(hidden)]
pub trait SavedSlot {
    /// Whether the field holds something the store was not told of.
    fn is_dirty(&self) -> bool;

    /// Takes what the store has at `address`.
    fn load(&mut self, store: &dyn SavedStore, address: &SavedAddress) -> Result<()>;

    /// Tells the store at `address` what it was not told of.
    fn flush(&mut self, store: &dyn SavedStore, address: &SavedAddress) -> Result<()>;

    /// Called in place of [`flush`](Self::flush) for a module that has no
    /// address.
    fn discard_unsaved(&mut self) {}
}

fn unreadable(address: &SavedAddress, e: serde_json::Error) -> Error {
    Error::SavedUnreadable {
        address: address.to_string(),
        message: e.to_string(),
    }
}

fn unwritable(address: &SavedAddress, e: serde_json::Error) -> Error {
    Error::SerializationError(format!("{address}: {e}"))
}

impl<T: Serialize + DeserializeOwned + Clone> SavedSlot for Saved<T> {
    fn is_dirty(&self) -> bool {
        self.dirty
    }

    fn load(&mut self, store: &dyn SavedStore, address: &SavedAddress) -> Result<()> {
        // Set while the module had no address, and not written since.
        if self.dirty {
            return Ok(());
        }
        self.value = match store.read(address)? {
            Some(json) => serde_json::from_value(json).map_err(|e| unreadable(address, e))?,
            None => self.initial.clone(),
        };
        Ok(())
    }

    fn flush(&mut self, store: &dyn SavedStore, address: &SavedAddress) -> Result<()> {
        let value = serde_json::to_value(&self.value).map_err(|e| unwritable(address, e))?;
        store.write(address, &value)?;
        self.dirty = false;
        Ok(())
    }
}

/// A field of a module that core saves as it grows: a log the module adds
/// entries to and never rewrites. See the [module docs](self).
///
/// ```ignore
/// #[modular_agent(title = "Log", category = "Example", inputs = ["in"], outputs = ["lines"])]
/// struct LogModule {
///     data: ModuleData,
///     lines: SavedJournal<String>,
/// }
///
/// // in new()
/// lines: SavedJournal::new(),
///
/// // in process()
/// self.lines.append(line);
/// let all = self.lines.entries();
/// ```
#[derive(Debug)]
pub struct SavedJournal<T> {
    entries: Vec<T>,

    /// For each of `entries`, where it stands with the store.
    marks: Vec<Mark>,

    /// What the store was not told of and `entries` no longer shows: entries
    /// that left the field before they were written, and rotations. Each
    /// carries the stamp of when it happened.
    unsent: Vec<(u64, Unsent<T>)>,

    /// Numbers of the written entries released since the store was told.
    released: Vec<u64>,

    next_stamp: u64,
}

#[derive(Debug, Clone, Copy)]
enum Mark {
    /// Written, under this number.
    Stored(u64),

    /// Not written yet. The stamp orders it among what else is not.
    New(u64),
}

#[derive(Debug)]
enum Unsent<T> {
    Entry(T),
    Rotation,
}

impl<T> Default for SavedJournal<T> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            marks: Vec::new(),
            unsent: Vec::new(),
            released: Vec::new(),
            next_stamp: 0,
        }
    }
}

impl<T> SavedJournal<T> {
    /// A journal that is empty until saved entries are read for it.
    pub fn new() -> Self {
        Self::default()
    }

    /// The entries the module has not released, oldest first.
    pub fn entries(&self) -> &[T] {
        &self.entries
    }

    /// Adds an entry. It is written to the store when the call into the
    /// module returns.
    pub fn append(&mut self, entry: T) {
        let stamp = self.stamp();
        self.entries.push(entry);
        self.marks.push(Mark::New(stamp));
    }

    /// Gives up the entries `released` returns `true` for: they leave
    /// [`entries`](Self::entries) at once. A store that holds the journal in
    /// memory drops them, which is what bounds its size; one that writes
    /// files keeps them, and they are back the next time the module starts.
    pub fn release(&mut self, mut released: impl FnMut(&T) -> bool) {
        let entries = std::mem::take(&mut self.entries);
        let marks = std::mem::take(&mut self.marks);
        for (entry, mark) in entries.into_iter().zip(marks) {
            if !released(&entry) {
                self.entries.push(entry);
                self.marks.push(mark);
                continue;
            }
            match mark {
                Mark::Stored(number) => self.released.push(number),
                // Still to be written: a store that keeps released entries
                // keeps this one too.
                Mark::New(stamp) => self.unsent.push((stamp, Unsent::Entry(entry))),
            }
        }
    }

    /// Starts the journal over: [`entries`](Self::entries) is empty, and
    /// what is appended from here on is all a later start reads. What was
    /// written before stays where the store put it.
    pub fn rotate(&mut self) {
        // Their numbers belong to what the rotation leaves behind.
        self.released.clear();
        let entries = std::mem::take(&mut self.entries);
        let marks = std::mem::take(&mut self.marks);
        for (entry, mark) in entries.into_iter().zip(marks) {
            if let Mark::New(stamp) = mark {
                self.unsent.push((stamp, Unsent::Entry(entry)));
            }
        }
        let stamp = self.stamp();
        self.unsent.push((stamp, Unsent::Rotation));
    }

    fn stamp(&mut self) -> u64 {
        let stamp = self.next_stamp;
        self.next_stamp += 1;
        stamp
    }
}

impl<T: Serialize + DeserializeOwned> SavedSlot for SavedJournal<T> {
    fn is_dirty(&self) -> bool {
        !self.unsent.is_empty()
            || !self.released.is_empty()
            || self.marks.iter().any(|mark| matches!(mark, Mark::New(_)))
    }

    fn load(&mut self, store: &dyn SavedStore, address: &SavedAddress) -> Result<()> {
        // A rotation the store was not told of comes after all it has.
        let rotated = self
            .unsent
            .iter()
            .any(|(_, unsent)| matches!(unsent, Unsent::Rotation));
        let stored = if rotated {
            Vec::new()
        } else {
            store.read_journal(address)?
        };
        let mut entries = Vec::with_capacity(stored.len());
        let mut marks = Vec::with_capacity(stored.len());
        for (number, json) in stored {
            entries.push(serde_json::from_value(json).map_err(|e| unreadable(address, e))?);
            marks.push(Mark::Stored(number));
        }
        // The entries not written yet follow what the store has.
        let held = std::mem::take(&mut self.entries)
            .into_iter()
            .zip(std::mem::take(&mut self.marks));
        for (entry, mark) in held {
            if matches!(mark, Mark::New(_)) {
                entries.push(entry);
                marks.push(mark);
            }
        }
        self.entries = entries;
        self.marks = marks;
        // Whatever of them the store still has was just read back.
        self.released.clear();
        Ok(())
    }

    fn flush(&mut self, store: &dyn SavedStore, address: &SavedAddress) -> Result<()> {
        #[derive(Clone, Copy)]
        enum Step {
            Unsent(usize),
            Held(usize),
        }

        // Everything not written, in the order it happened: an entry that
        // was released may have been appended after one still held.
        self.unsent.sort_by_key(|(stamp, _)| *stamp);
        let mut steps: Vec<(u64, Step)> = self
            .unsent
            .iter()
            .enumerate()
            .map(|(i, (stamp, _))| (*stamp, Step::Unsent(i)))
            .collect();
        for (i, mark) in self.marks.iter().enumerate() {
            if let Mark::New(stamp) = mark {
                steps.push((*stamp, Step::Held(i)));
            }
        }
        steps.sort_by_key(|(stamp, _)| *stamp);

        // Numbers of entries written here that the field no longer holds.
        let mut gone = Vec::new();
        let mut sent = 0;
        let mut written = Ok(());
        for (_, step) in steps {
            let done = match step {
                Step::Held(i) => write_entry(store, address, &self.entries[i])
                    .map(|number| self.marks[i] = Mark::Stored(number)),
                Step::Unsent(i) => match &self.unsent[i].1 {
                    Unsent::Entry(entry) => {
                        write_entry(store, address, entry).map(|number| gone.push(number))
                    }
                    Unsent::Rotation => store.rotate_journal(address).map(|()| gone.clear()),
                },
            };
            if let Err(e) = done {
                written = Err(e);
                break;
            }
            if matches!(step, Step::Unsent(_)) {
                sent += 1;
            }
        }
        // What was written stays written when a later step failed.
        self.unsent.drain(..sent);
        self.released.extend(gone);
        written?;

        store.release_journal(address, &self.released)?;
        self.released.clear();
        Ok(())
    }

    fn discard_unsaved(&mut self) {
        // The entries held stay as they are, to be written once the module
        // has an address.
        self.unsent.clear();
        self.released.clear();
    }
}

fn write_entry<T: Serialize>(
    store: &dyn SavedStore,
    address: &SavedAddress,
    entry: &T,
) -> Result<u64> {
    let json = serde_json::to_value(entry).map_err(|e| unwritable(address, e))?;
    store.append_journal(address, &json)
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
/// whole on every write, so it is meant to be small; a journal is written
/// one entry at a time.
pub trait SavedStore: Send + Sync {
    /// The value at `address`, or `None` when nothing is stored there.
    fn read(&self, address: &SavedAddress) -> Result<Option<JsonValue>>;

    fn write(&self, address: &SavedAddress, value: &JsonValue) -> Result<()>;

    /// Appends `entry` to the journal at `address` and returns its number.
    /// Numbers grow in the order entries are appended, and start over when
    /// the journal is rotated.
    fn append_journal(&self, address: &SavedAddress, entry: &JsonValue) -> Result<u64>;

    /// The entries appended to the journal at `address` since it was last
    /// rotated, oldest first and each with its number, without those the
    /// store dropped when they were released.
    fn read_journal(&self, address: &SavedAddress) -> Result<Vec<(u64, JsonValue)>>;

    /// Says that the module no longer reads the entries of the journal at
    /// `address` with these numbers. A store that holds the journal in
    /// memory drops them; one that outlasts the process keeps them, and
    /// [`read_journal`](Self::read_journal) goes on returning them.
    fn release_journal(&self, address: &SavedAddress, numbers: &[u64]) -> Result<()>;

    /// Starts the journal at `address` over, so that
    /// [`read_journal`](Self::read_journal) returns only what is appended
    /// from here on. A store that outlasts the process keeps what was
    /// written before, out of the journal's way.
    fn rotate_journal(&self, address: &SavedAddress) -> Result<()>;

    /// The instances for which the node `node` of `patch` has values or
    /// journals, the primary one first.
    fn instances(&self, patch: &str, node: &str) -> Result<Vec<SavedInstance>>;

    /// Removes the values and journals of `patch`: all of them, or only
    /// those of `node`, of `instance`, or of both. Removing what is not
    /// there succeeds.
    fn clear(
        &self,
        patch: &str,
        node: Option<&str>,
        instance: Option<&SavedInstance>,
    ) -> Result<()>;

    /// Moves the values and journals of the patch named `from` to the name
    /// `to`. What is already under `to` is left over from an earlier patch
    /// of that name and is dropped. Does nothing when `from` has neither.
    fn rename_patch(&self, from: &str, to: &str) -> Result<()>;

    /// Called when the patch named `patch` has been removed from the
    /// [`ModularAgent`]. A store that outlasts the process keeps the values.
    fn patch_closed(&self, _patch: &str) {}
}

/// [`SavedStore`] that holds the values in memory. They last until their
/// patch is removed, or the store is dropped. Of a journal it holds the
/// entries that were not released, and none from before a rotation.
#[derive(Debug, Default)]
pub struct InMemorySavedStore {
    saved: Mutex<Memory>,
}

#[derive(Debug, Default)]
struct Memory {
    values: BTreeMap<SavedAddress, JsonValue>,
    journals: BTreeMap<SavedAddress, MemoryJournal>,
}

#[derive(Debug, Default)]
struct MemoryJournal {
    /// Number of the next entry: one that was released keeps its number.
    next: u64,
    entries: Vec<(u64, JsonValue)>,
}

impl Memory {
    fn addresses(&self) -> impl Iterator<Item = &SavedAddress> {
        self.values.keys().chain(self.journals.keys())
    }

    fn retain(&mut self, keep: impl Fn(&SavedAddress) -> bool) {
        self.values.retain(|address, _| keep(address));
        self.journals.retain(|address, _| keep(address));
    }
}

fn rename_patch_in<V>(map: &mut BTreeMap<SavedAddress, V>, from: &str, to: &str) {
    let moved: Vec<_> = std::mem::take(map)
        .into_iter()
        .filter(|(address, _)| address.patch != to)
        .map(|(mut address, value)| {
            if address.patch == from {
                address.patch = to.to_string();
            }
            (address, value)
        })
        .collect();
    map.extend(moved);
}

impl InMemorySavedStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SavedStore for InMemorySavedStore {
    fn read(&self, address: &SavedAddress) -> Result<Option<JsonValue>> {
        Ok(self.saved.lock().values.get(address).cloned())
    }

    fn write(&self, address: &SavedAddress, value: &JsonValue) -> Result<()> {
        self.saved
            .lock()
            .values
            .insert(address.clone(), value.clone());
        Ok(())
    }

    fn append_journal(&self, address: &SavedAddress, entry: &JsonValue) -> Result<u64> {
        let mut saved = self.saved.lock();
        let journal = saved.journals.entry(address.clone()).or_default();
        let number = journal.next;
        journal.next += 1;
        journal.entries.push((number, entry.clone()));
        Ok(number)
    }

    fn read_journal(&self, address: &SavedAddress) -> Result<Vec<(u64, JsonValue)>> {
        let saved = self.saved.lock();
        Ok(saved
            .journals
            .get(address)
            .map(|journal| journal.entries.clone())
            .unwrap_or_default())
    }

    fn release_journal(&self, address: &SavedAddress, numbers: &[u64]) -> Result<()> {
        if let Some(journal) = self.saved.lock().journals.get_mut(address) {
            journal
                .entries
                .retain(|(number, _)| !numbers.contains(number));
        }
        Ok(())
    }

    fn rotate_journal(&self, address: &SavedAddress) -> Result<()> {
        self.saved.lock().journals.remove(address);
        Ok(())
    }

    fn instances(&self, patch: &str, node: &str) -> Result<Vec<SavedInstance>> {
        let saved = self.saved.lock();
        let mut instances: Vec<_> = saved
            .addresses()
            .filter(|address| address.patch == patch && address.node == node)
            .map(|address| address.instance.clone())
            .collect();
        instances.sort();
        instances.dedup();
        Ok(instances)
    }

    fn clear(
        &self,
        patch: &str,
        node: Option<&str>,
        instance: Option<&SavedInstance>,
    ) -> Result<()> {
        self.saved.lock().retain(|address| {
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
        let mut saved = self.saved.lock();
        if !saved.addresses().any(|address| address.patch == from) {
            return Ok(());
        }
        rename_patch_in(&mut saved.values, from, to);
        rename_patch_in(&mut saved.journals, from, to);
        Ok(())
    }

    fn patch_closed(&self, patch: &str) {
        self.saved.lock().retain(|address| address.patch != patch);
    }
}

/// [`SavedStore`] that keeps each value in a file of its own, and each
/// journal in a file it appends a line per entry to:
///
/// ```text
/// <dir>/<patch>/<node>/primary/<field>.json
/// <dir>/<patch>/<node>/primary/<field>.<n>.jsonl
/// <dir>/<patch>/<node>/key/<key>/<field>.json
/// <dir>/<patch>/<node>/key/<key>/<field>.<n>.jsonl
/// ```
///
/// `<patch>` is the patch name with `/` written as `%2F`, so a patch in a
/// folder gets one directory like any other. The other parts are
/// percent-encoded down to lowercase letters, digits, `.`, `_` and `-`:
/// instance keys come from outside the patch, and two that differ only in
/// case must not meet in one directory on a file system that ignores case.
///
/// A value is written to a temporary file that then replaces the old one, so
/// a file is never left half written.
///
/// A journal file is only ever appended to: released entries stay in it, and
/// a rotation leaves it as it is and starts the file with the next `<n>`.
/// The journal is the file with the highest `<n>`, and an entry's number is
/// where its line starts in that file. A last line a crash cut off is
/// discarded when the journal is read; a whole line that is not JSON makes
/// the journal unreadable.
///
/// The store keeps no lock and no index:
/// processes that run different patches, or different instances of one
/// patch, write different files. Two processes running the same instance of
/// the same patch are not supported; the value written last stays, and their
/// journal entries end up in one file.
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

    /// The directory of the files for `address` and the fields next to it.
    fn fields_dir(&self, address: &SavedAddress) -> PathBuf {
        self.patch_dir(&address.patch)
            .join(encode_component(&address.node))
            .join(instance_dir(&address.instance))
    }

    fn value_path(&self, address: &SavedAddress) -> PathBuf {
        self.fields_dir(address)
            .join(format!("{}.json", encode_component(&address.field)))
    }

    fn journal_path(&self, address: &SavedAddress, generation: u64) -> PathBuf {
        self.fields_dir(address).join(format!(
            "{}.{generation}.jsonl",
            encode_component(&address.field)
        ))
    }

    /// The highest `<n>` the journal at `address` has a file for.
    fn journal_generation(&self, address: &SavedAddress) -> Result<Option<u64>> {
        let dir = self.fields_dir(address);
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error("read", &dir, e)),
        };
        let prefix = format!("{}.", encode_component(&address.field));
        let mut newest = None;
        for entry in entries {
            let name = entry.map_err(|e| io_error("read", &dir, e))?.file_name();
            let generation = name
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .and_then(|name| name.strip_suffix(".jsonl"))
                .and_then(|n| n.parse::<u64>().ok());
            newest = newest.max(generation);
        }
        Ok(newest)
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

/// The text [`encode_component`] made `name` from, or `None` for a name it
/// does not make.
fn decode_component(name: &str) -> Option<String> {
    if name == "%" {
        return Some(String::new());
    }
    let mut bytes = Vec::with_capacity(name.len());
    let mut rest = name.as_bytes();
    while let [first, tail @ ..] = rest {
        if *first == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(*first);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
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

    fn append_journal(&self, address: &SavedAddress, entry: &JsonValue) -> Result<u64> {
        let generation = self.journal_generation(address)?.unwrap_or(0);
        let path = self.journal_path(address, generation);
        let mut line =
            serde_json::to_vec(entry).map_err(|e| Error::SerializationError(e.to_string()))?;
        line.push(b'\n');
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error("create", parent, e))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&path)
            .map_err(|e| io_error("open", &path, e))?;
        let number = file
            .metadata()
            .map_err(|e| io_error("read", &path, e))?
            .len();
        file.write_all(&line)
            .map_err(|e| io_error("write", &path, e))?;
        Ok(number)
    }

    fn read_journal(&self, address: &SavedAddress) -> Result<Vec<(u64, JsonValue)>> {
        let Some(generation) = self.journal_generation(address)? else {
            return Ok(Vec::new());
        };
        let path = self.journal_path(address, generation);
        let content = std::fs::read(&path).map_err(|e| io_error("read", &path, e))?;
        // Every append ends with a newline, so what follows the last one is
        // an entry a crash cut off. It leaves the file as well: the next
        // entry would otherwise be appended to it.
        let complete = content
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |i| i + 1);
        if complete < content.len() {
            log::warn!("Discarding the incomplete last line of {}", path.display());
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_len(complete as u64))
                .map_err(|e| io_error("repair", &path, e))?;
        }
        let mut entries = Vec::new();
        let mut number = 0;
        for line in content[..complete].split_inclusive(|byte| *byte == b'\n') {
            let entry = serde_json::from_slice(line).map_err(|e| Error::SavedUnreadable {
                address: address.to_string(),
                message: format!(
                    "the line at byte {number} of {} is not JSON: {e}",
                    path.display()
                ),
            })?;
            entries.push((number, entry));
            number += line.len() as u64;
        }
        Ok(entries)
    }

    fn release_journal(&self, _address: &SavedAddress, _numbers: &[u64]) -> Result<()> {
        Ok(())
    }

    fn rotate_journal(&self, address: &SavedAddress) -> Result<()> {
        let Some(generation) = self.journal_generation(address)? else {
            return Ok(());
        };
        let current = self.journal_path(address, generation);
        let length = std::fs::metadata(&current)
            .map_err(|e| io_error("read", &current, e))?
            .len();
        // Nothing to leave behind: the file is the fresh start already.
        if length == 0 {
            return Ok(());
        }
        let next = self.journal_path(address, generation + 1);
        std::fs::File::create(&next)
            .map(drop)
            .map_err(|e| io_error("create", &next, e))
    }

    fn instances(&self, patch: &str, node: &str) -> Result<Vec<SavedInstance>> {
        let node_dir = self.patch_dir(patch).join(encode_component(node));
        let mut instances = Vec::new();
        if node_dir.join("primary").is_dir() {
            instances.push(SavedInstance::Primary);
        }
        let keys_dir = node_dir.join("key");
        match std::fs::read_dir(&keys_dir) {
            Ok(entries) => {
                for entry in entries {
                    let name = entry
                        .map_err(|e| io_error("read", &keys_dir, e))?
                        .file_name();
                    if let Some(key) = name.to_str().and_then(decode_component) {
                        instances.push(SavedInstance::Key(key));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error("read", &keys_dir, e)),
        }
        instances.sort();
        Ok(instances)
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

    /// Removes saved values and journals of the patch named `patch_name`,
    /// loaded or not: all of them, or only those of the node `node_id`, of
    /// `instance`, or of both.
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

    /// The instances for which the node `node_id` of the patch named
    /// `patch_name` has saved values or journals, the primary one first. The
    /// patch need not be loaded.
    pub fn saved_instances(&self, patch_name: &str, node_id: &str) -> Result<Vec<SavedInstance>> {
        self.saved_store.read().instances(patch_name, node_id)
    }

    /// The keys of the persistent instances of the frame `frame_id` of the
    /// patch `patch_id` that have saved values or journals, sorted: the keys
    /// a node now in the frame has something saved for. What a node that
    /// has left the frame or the patch left behind does not count.
    ///
    /// Fails with [`Error::FrameNotFound`] when the patch has no such frame.
    pub fn saved_instance_keys(&self, patch_id: &str, frame_id: &str) -> Result<Vec<String>> {
        let nodes = self.frame_node_ids(patch_id, frame_id)?;
        let store = self.saved_store.read();
        let Some(patch) = self.saved_patch_name(patch_id) else {
            return Ok(Vec::new());
        };
        let mut keys = BTreeSet::new();
        for node in &nodes {
            for instance in store.instances(&patch, node)? {
                if let SavedInstance::Key(key) = instance {
                    keys.insert(key);
                }
            }
        }
        Ok(keys.into_iter().collect())
    }

    /// The entries of the journal `field` that the node `node_id` of the
    /// patch `patch_id` has in `instance` (`None`: the primary one), oldest
    /// first: the ones its module released included, as far as the store
    /// keeps them, and without the ones the module has not written yet. Empty
    /// where nothing is saved.
    ///
    /// This is how a module reads a journal that another module of its patch
    /// writes, passing its own patch id and instance.
    pub fn read_saved_journal<T: DeserializeOwned>(
        &self,
        patch_id: &str,
        node_id: &str,
        instance: Option<&InstanceId>,
        field: &str,
    ) -> Result<Vec<T>> {
        let store = self.saved_store.read();
        let Some(mut address) = self.saved_address(patch_id, node_id, instance) else {
            return Ok(Vec::new());
        };
        address.field = field.to_string();
        store
            .read_journal(&address)?
            .into_iter()
            .map(|(_, json)| serde_json::from_value(json).map_err(|e| unreadable(&address, e)))
            .collect()
    }

    /// The name the values of the patch `patch_id` are saved under. `None`
    /// for a patch without a name.
    fn saved_patch_name(&self, patch_id: &str) -> Option<String> {
        // Not through the patch: this runs inside the module's start(),
        // which Patch::start calls with the patch locked.
        self.patch_names
            .lock()
            .iter()
            .find(|(_, id)| id.as_str() == patch_id)
            .map(|(name, _)| name.clone())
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
        Some(SavedAddress {
            patch: self.saved_patch_name(patch_id)?,
            node: node_id.to_string(),
            instance,
            field: String::new(),
        })
    }

    /// Reads the saved values of a module into `fields`.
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
            address.field = name.to_string();
            slot.load(&**store, &address)?;
        }
        Ok(())
    }

    /// Writes what the fields of a module hold and the store was not told
    /// of. A field that fails keeps it and is written the next time.
    pub(crate) fn flush_saved(
        &self,
        patch_id: &str,
        node_id: &str,
        instance: Option<&InstanceId>,
        fields: Vec<(&'static str, &mut dyn SavedSlot)>,
    ) -> Result<()> {
        let store = self.saved_store.read();
        let Some(mut address) = self.saved_address(patch_id, node_id, instance) else {
            for (_, slot) in fields {
                slot.discard_unsaved();
            }
            return Ok(());
        };
        for (name, slot) in fields {
            if !slot.is_dirty() {
                continue;
            }
            address.field = name.to_string();
            slot.flush(&**store, &address)?;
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
    fn saved_takes_the_stored_value_or_the_initial_one() {
        let store = InMemorySavedStore::new();
        let a = address("p", "n1", SavedInstance::Primary, "f");
        let mut saved = Saved::new(vec![1]);
        assert!(!saved.is_dirty());
        saved.set(vec![2]);
        assert!(saved.is_dirty());
        saved.flush(&store, &a).unwrap();
        assert!(!saved.is_dirty());
        assert_eq!(store.read(&a).unwrap(), Some(serde_json::json!([2])));

        store.write(&a, &serde_json::json!([3, 4])).unwrap();
        saved.load(&store, &a).unwrap();
        assert_eq!(saved.get(), &[3, 4]);
        store.clear("p", None, None).unwrap();
        saved.load(&store, &a).unwrap();
        assert_eq!(saved.get(), &[1]);

        store.write(&a, &serde_json::json!("text")).unwrap();
        assert!(matches!(
            saved.load(&store, &a),
            Err(Error::SavedUnreadable { .. })
        ));
        assert_eq!(saved.get(), &[1]);

        // Set and not written: the stored value does not replace it.
        saved.set(vec![5]);
        saved.load(&store, &a).unwrap();
        assert_eq!(saved.get(), &[5]);
    }

    fn stored_entries(store: &dyn SavedStore, a: &SavedAddress) -> Vec<JsonValue> {
        let entries = store.read_journal(a).unwrap();
        entries.into_iter().map(|(_, entry)| entry).collect()
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn journal_entries_come_back_in_order_with_growing_numbers() {
        for (store, _dir) in stores() {
            let a = address("Folder/Patch", "n1", key("K"), "log");
            assert!(store.read_journal(&a).unwrap().is_empty());
            let numbers: Vec<u64> = (0..3)
                .map(|i| {
                    store
                        .append_journal(&a, &serde_json::json!({"i": i}))
                        .unwrap()
                })
                .collect();
            assert!(numbers.is_sorted_by(|a, b| a < b));

            let read = store.read_journal(&a).unwrap();
            let read_numbers: Vec<u64> = read.iter().map(|(number, _)| *number).collect();
            assert_eq!(read_numbers, numbers);
            assert_eq!(read[2].1, serde_json::json!({"i": 2}));

            for other in [
                address("Folder/Patch", "n1", key("k"), "log"),
                address("Folder/Patch", "n1", key("K"), "other"),
            ] {
                assert!(store.read_journal(&other).unwrap().is_empty(), "{other}");
            }
        }
    }

    #[test]
    fn only_the_memory_store_drops_released_entries() {
        for (store, dir) in stores() {
            let a = address("p", "n1", SavedInstance::Primary, "log");
            let numbers: Vec<u64> = (0..3)
                .map(|i| store.append_journal(&a, &serde_json::json!(i)).unwrap())
                .collect();
            store.release_journal(&a, &numbers[..2]).unwrap();
            let left = stored_entries(&*store, &a);
            if dir.is_some() {
                assert_eq!(left, [0, 1, 2]);
            } else {
                assert_eq!(left, [2]);
            }
            // A released number is not handed out again.
            let next = store.append_journal(&a, &serde_json::json!(3)).unwrap();
            assert!(next > numbers[2]);
        }
    }

    #[test]
    fn a_rotated_journal_starts_over() {
        for (store, dir) in stores() {
            let a = address("p", "n1", SavedInstance::Primary, "log");
            store.rotate_journal(&a).unwrap();
            store.append_journal(&a, &serde_json::json!("old")).unwrap();
            store.rotate_journal(&a).unwrap();
            // Nothing was appended since: there is nothing to leave behind.
            store.rotate_journal(&a).unwrap();
            assert!(store.read_journal(&a).unwrap().is_empty());

            store.append_journal(&a, &serde_json::json!("new")).unwrap();
            assert_eq!(stored_entries(&*store, &a), ["new"]);

            if let Some(dir) = dir {
                let fields = dir.path().join("p/n1/primary");
                assert_eq!(file_names(&fields), ["log.0.jsonl", "log.1.jsonl"]);
                let old = std::fs::read_to_string(fields.join("log.0.jsonl")).unwrap();
                assert_eq!(old, "\"old\"\n");
            }
        }
    }

    #[test]
    fn dir_store_discards_a_cut_off_line_and_reports_a_broken_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = DirSavedStore::new(dir.path());
        let a = address("p", "n1", SavedInstance::Primary, "log");
        store.append_journal(&a, &serde_json::json!(1)).unwrap();
        let path = dir.path().join("p/n1/primary/log.0.jsonl");

        std::fs::write(&path, "1\n{\"cut").unwrap();
        assert_eq!(stored_entries(&store, &a), [1]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1\n");
        store.append_journal(&a, &serde_json::json!(2)).unwrap();
        assert_eq!(stored_entries(&store, &a), [1, 2]);

        std::fs::write(&path, "1\n{\n2\n").unwrap();
        let Err(Error::SavedUnreadable { address, .. }) = store.read_journal(&a) else {
            panic!("a broken line must not read as a journal");
        };
        assert_eq!(address, a.to_string());
    }

    #[test]
    fn instances_are_those_a_node_has_values_or_journals_for() {
        for (store, _dir) in stores() {
            let one = serde_json::json!(1);
            store
                .write(&address("p", "n1", SavedInstance::Primary, "f"), &one)
                .unwrap();
            store
                .append_journal(&address("p", "n1", key("Thread 1"), "log"), &one)
                .unwrap();
            store
                .append_journal(&address("p", "n1", key(""), "log"), &one)
                .unwrap();
            store
                .write(&address("p", "n2", key("other"), "f"), &one)
                .unwrap();

            assert_eq!(
                store.instances("p", "n1").unwrap(),
                [SavedInstance::Primary, key(""), key("Thread 1")]
            );
            assert!(store.instances("p", "n9").unwrap().is_empty());
            assert!(store.instances("q", "n1").unwrap().is_empty());
        }
    }

    #[test]
    fn journals_are_renamed_closed_and_cleared_with_the_values() {
        for (store, dir) in stores() {
            let old = address("old", "n1", key("k"), "log");
            let new = address("new", "n1", key("k"), "log");
            store.append_journal(&old, &serde_json::json!(1)).unwrap();
            store
                .append_journal(&new, &serde_json::json!("stale"))
                .unwrap();

            store.rename_patch("old", "new").unwrap();
            assert!(store.read_journal(&old).unwrap().is_empty());
            assert_eq!(stored_entries(&*store, &new), [1]);

            store.patch_closed("new");
            assert_eq!(store.read_journal(&new).unwrap().is_empty(), dir.is_none());

            store.append_journal(&new, &serde_json::json!(2)).unwrap();
            store.clear("new", Some("n1"), Some(&key("k"))).unwrap();
            assert!(store.read_journal(&new).unwrap().is_empty());
        }
    }

    fn journal_of(texts: &[&str]) -> SavedJournal<String> {
        let mut journal = SavedJournal::new();
        for text in texts {
            journal.append(text.to_string());
        }
        journal
    }

    #[test]
    fn journal_writes_what_was_appended_and_reads_it_back() {
        for (store, _dir) in stores() {
            let a = address("p", "n1", SavedInstance::Primary, "log");
            let mut journal = SavedJournal::<String>::new();
            assert!(!journal.is_dirty());
            journal.append("a".to_string());
            journal.append("b".to_string());
            assert!(journal.is_dirty());
            journal.flush(&*store, &a).unwrap();
            assert!(!journal.is_dirty());
            assert_eq!(stored_entries(&*store, &a), ["a", "b"]);

            let mut again = SavedJournal::<String>::new();
            again.load(&*store, &a).unwrap();
            assert_eq!(again.entries(), ["a", "b"]);
            assert!(!again.is_dirty());
        }
    }

    #[test]
    fn journal_release_leaves_the_field_at_once_and_only_the_memory_store() {
        for (store, dir) in stores() {
            let a = address("p", "n1", SavedInstance::Primary, "log");
            let mut journal = journal_of(&["a", "b", "c"]);
            journal.flush(&*store, &a).unwrap();

            // One that was written and one that was not.
            journal.append("d".to_string());
            journal.release(|text| text == "a" || text == "d");
            assert_eq!(journal.entries(), ["b", "c"]);
            journal.append("e".to_string());
            journal.flush(&*store, &a).unwrap();
            assert!(!journal.is_dirty());

            let stored = stored_entries(&*store, &a);
            if dir.is_some() {
                assert_eq!(stored, ["a", "b", "c", "d", "e"]);
            } else {
                assert_eq!(stored, ["b", "c", "e"]);
            }
        }
    }

    #[test]
    fn journal_rotation_starts_over_in_the_field_and_in_the_store() {
        for (store, dir) in stores() {
            let a = address("p", "n1", SavedInstance::Primary, "log");
            let mut journal = journal_of(&["a"]);
            journal.flush(&*store, &a).unwrap();

            journal.append("b".to_string());
            journal.rotate();
            assert!(journal.entries().is_empty());
            journal.append("c".to_string());
            journal.flush(&*store, &a).unwrap();
            assert_eq!(stored_entries(&*store, &a), ["c"]);

            let mut again = SavedJournal::<String>::new();
            again.load(&*store, &a).unwrap();
            assert_eq!(again.entries(), ["c"]);

            if let Some(dir) = dir {
                let old = dir.path().join("p/n1/primary/log.0.jsonl");
                assert_eq!(std::fs::read_to_string(old).unwrap(), "\"a\"\n\"b\"\n");
            }
        }
    }

    #[test]
    fn journal_without_an_address_keeps_its_entries_to_write_later() {
        let store = InMemorySavedStore::new();
        let a = address("p", "n1", SavedInstance::Primary, "log");
        let mut journal = journal_of(&["a", "b"]);
        journal.release(|text| text == "a");
        journal.discard_unsaved();
        assert_eq!(journal.entries(), ["b"]);

        journal.flush(&store, &a).unwrap();
        assert_eq!(stored_entries(&store, &a), ["b"]);
    }

    #[test]
    fn journal_load_puts_unwritten_entries_after_the_stored_ones() {
        let store = InMemorySavedStore::new();
        let a = address("p", "n1", SavedInstance::Primary, "log");
        store
            .append_journal(&a, &serde_json::json!("stored"))
            .unwrap();
        let mut journal = journal_of(&["new"]);
        journal.load(&store, &a).unwrap();
        assert_eq!(journal.entries(), ["stored", "new"]);
        journal.flush(&store, &a).unwrap();
        assert_eq!(stored_entries(&store, &a), ["stored", "new"]);

        store.append_journal(&a, &serde_json::json!(1)).unwrap();
        assert!(matches!(
            journal.load(&store, &a),
            Err(Error::SavedUnreadable { .. })
        ));
        assert_eq!(journal.entries(), ["stored", "new"]);
    }
}
