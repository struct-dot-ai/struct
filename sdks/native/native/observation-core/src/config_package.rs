//! Verify a `struct-config/1` payload and stage the state it produces, with no runtime calls.
//!
//! The Python SDK's `config.apply_package` calls `parse_config_package` (in `struct-sdk-native`,
//! the CPython binding over this module) and builds `ReceivedConfig` from what it returns.
//! Everything the old Python staging did happens here, in the same order and with the same
//! rejection codes, so a package is accepted or refused exactly as before: the size and hash
//! check, inflating a chunk at a time, strict JSON per record, and staging. Node's WebAssembly core
//! runs the same parser over the same packages.
//!
//! Two things stay in Python, because only Python can do them exactly: reading an overlay's
//! `expiresAt` with `datetime.fromisoformat`, and the deadline arithmetic on it. Each overlay that
//! reaches that step is handed back in order, and Python checks those times before it raises any
//! rejection found here, which is the order the old code would have met them in.
//!
//! A binding keeps what it already held as its own objects through [`Held`]: the CPython binding
//! keeps Python references (read with the GIL held, a reference per record, no copy) and builds the
//! new dictionaries at the end. A binding with nothing of its own to keep uses [`Owned`].
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use flate2::{Decompress, FlushDecompress, Status};
use sha2::{Digest, Sha256};

use crate::ordered::OrderedMap;
use crate::strict_json::{self, Doc, Node, Text};

/// Input and output are both bounded per step. Output, so a payload that inflates past its declared
/// size stops within one chunk; input, so zlib never copies a large unread rest on every call.
pub const INFLATE_CHUNK: usize = 64 * 1024;
const DEFINITION_FORMAT: &[u8] = b"sil-definition/1";

/// Why a package was refused. `capacity` picks the health reason Python reports it under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rejection {
    pub code: &'static str,
    pub capacity: bool,
}

const fn invalid(code: &'static str) -> Rejection {
    Rejection {
        code,
        capacity: false,
    }
}

const fn over_capacity(code: &'static str) -> Rejection {
    Rejection {
        code,
        capacity: true,
    }
}

const INVALID_RECORD: Rejection = invalid("invalid_record");

type Outcome<T> = Result<T, Rejection>;

/// `ConfigLimits`, as Python ints. Compared in i128 so no Python value can overflow a comparison.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub record_bytes: i64,
    pub observations: i64,
    pub offers: i64,
    pub overlays: i64,
    pub decoded_bytes: i64,
}

fn over(count: usize, limit: i64) -> bool {
    i128::try_from(count).unwrap_or(i128::MAX) > i128::from(limit)
}

/// What the descriptor says about the payload.
#[derive(Debug, Clone)]
pub struct Declared {
    pub compressed_bytes: i64,
    pub decoded_bytes: i64,
    pub sha256: String,
    pub changes: bool,
}

/// The objects a binding already holds for the state before a package, kept as they are so a held
/// record goes back to it as the same object. Nothing here reads or drops them except by moving
/// them: [`Staging`] parks every value it replaces until the binding releases it.
pub trait Held: 'static {
    /// A record's ID as the binding holds it (CPython: its `str`).
    type Key: Send + 'static;
    /// A held record's bytes (CPython: its `bytes`, read without the GIL).
    type Bytes: std::ops::Deref<Target = [u8]> + Send + 'static;
    /// A held overlay (CPython: its `Overlay`).
    type Overlay: Send + 'static;
    /// A held observation's set of definition IDs (CPython: its `frozenset`).
    type Used: Send + 'static;
}

/// A binding that keeps nothing of its own: held records are plain bytes.
pub struct Owned;

impl Held for Owned {
    type Key = ();
    type Bytes = Box<[u8]>;
    type Overlay = ();
    type Used = ();
}

/// A record's bytes: one this client already held, or one from this package.
pub enum Bytes<H: Held = Owned> {
    Held(H::Bytes),
    New(Box<[u8]>),
}

impl<H: Held> Bytes<H> {
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Bytes::Held(bytes) => bytes,
            Bytes::New(bytes) => bytes,
        }
    }
}

/// A key this client already held keeps its object.
pub struct Entry<V, K> {
    pub key: Option<K>,
    pub value: V,
}

pub enum Used<H: Held = Owned> {
    Held(H::Used, Vec<Text>),
    New(Vec<Text>),
}

impl<H: Held> Used<H> {
    fn ids(&self) -> &[Text] {
        match self {
            Used::Held(_, ids) | Used::New(ids) => ids,
        }
    }
}

pub enum OverlayEntry<H: Held = Owned> {
    Held {
        overlay: H::Overlay,
        record_bytes: i64,
    },
    New {
        revision: i64,
        expires_at: Text,
        generation: i64,
        record_bytes: usize,
    },
}

impl<H: Held> OverlayEntry<H> {
    fn record_bytes(&self) -> i128 {
        match self {
            OverlayEntry::Held { record_bytes, .. } => i128::from(*record_bytes),
            OverlayEntry::New { record_bytes, .. } => {
                i128::try_from(*record_bytes).unwrap_or(i128::MAX)
            }
        }
    }
}

/// What this client held before the package.
pub struct Known<H: Held = Owned> {
    /// Every definition held, whatever the scope's incarnation: IDs are immutable within a scope.
    pub definitions: HashMap<Text, Bytes<H>>,
    /// Observations and overlay generations, only when the scope's incarnation is unchanged.
    pub observations: HashMap<Text, Bytes<H>>,
    pub overlay_generations: HashMap<Text, i64>,
}

impl<H: Held> Default for Known<H> {
    fn default() -> Self {
        Self {
            definitions: HashMap::new(),
            observations: HashMap::new(),
            overlay_generations: HashMap::new(),
        }
    }
}

/// The state being built. With the CPython binding it owns Python references, so it is created
/// and dropped with the GIL held; the detached part only borrows it.
pub struct Staging<H: Held = Owned> {
    pub known: Known<H>,
    pub definitions: OrderedMap<Text, Entry<Bytes<H>, H::Key>>,
    pub observations: OrderedMap<Text, Entry<Bytes<H>, H::Key>>,
    pub used: OrderedMap<Text, Entry<Used<H>, H::Key>>,
    pub overlays: OrderedMap<Text, Entry<OverlayEntry<H>, H::Key>>,
    pub seen: HashSet<(u8, Text)>,
    pub touched: HashSet<Text>,
    pub overlays_used: HashSet<Text>,
    definitions_added: usize,
    /// `expiresAt` of each overlay record that reached the time check, in order.
    pub overlay_times: Vec<Text>,
    /// How many held records had to be parsed for a comparison. Identical bytes need none.
    pub known_parses: usize,
    /// Replaced or removed values, which may hold the binding's objects (Python references): kept
    /// until the binding releases them (CPython: once the GIL is back, so nothing Python owns is
    /// released while it is detached).
    pub retired: Vec<Box<dyn std::any::Any + Send>>,
}

impl<H: Held> Default for Staging<H> {
    fn default() -> Self {
        Self {
            known: Known::default(),
            definitions: OrderedMap::default(),
            observations: OrderedMap::default(),
            used: OrderedMap::default(),
            overlays: OrderedMap::default(),
            seen: HashSet::new(),
            touched: HashSet::new(),
            overlays_used: HashSet::new(),
            definitions_added: 0,
            overlay_times: Vec::new(),
            known_parses: 0,
            retired: Vec::new(),
        }
    }
}

impl<H: Held> Staging<H> {
    /// Room for the held state `(definitions, observations, overlays, used)` in every table it is
    /// read into, so reading it with the GIL held never grows one.
    pub fn reserve_held(
        &mut self,
        sizes: (usize, usize, usize, usize),
        carry: bool,
        same_epoch: bool,
    ) {
        let (definitions, observations, overlays, used) = sizes;
        self.known.definitions.reserve(definitions);
        if same_epoch {
            self.known.observations.reserve(observations);
            self.known.overlay_generations.reserve(overlays);
        }
        if carry {
            self.definitions.reserve(definitions);
            self.observations.reserve(observations);
            self.overlays.reserve(overlays);
            self.used.reserve(used);
        }
    }

    fn first_sight(&mut self, kind: u8, id: &[u8]) -> Outcome<()> {
        if self.seen.insert((kind, Box::from(id))) {
            Ok(())
        } else {
            Err(invalid("duplicate_record"))
        }
    }

    fn add(&mut self, line: &[u8], declared: &Declared, limits: &Limits) -> Outcome<()> {
        let doc = strict_json::parse(line).ok_or(INVALID_RECORD)?;
        let record = doc.root();
        if !doc.is_object(record) {
            return Err(INVALID_RECORD);
        }
        match string_at(&doc, doc.get(record, b"kind")) {
            Some(b"definition") => self.add_definition(&doc, record, line, limits),
            Some(b"observation") => self.add_observation(&doc, record, line, limits),
            Some(b"overlay") => self.add_overlay(&doc, record, line, limits),
            Some(b"removal") => self.remove(&doc, record, declared),
            _ => Err(invalid("unknown_record")),
        }
    }

    fn add_definition(
        &mut self,
        doc: &Doc,
        record: usize,
        line: &[u8],
        limits: &Limits,
    ) -> Outcome<()> {
        let artifact = object(doc, doc.get(record, b"artifact"))?;
        if string_at(doc, doc.get(artifact, b"artifact_format")) != Some(DEFINITION_FORMAT) {
            return Err(invalid("unsupported_format"));
        }
        let id = text(doc, artifact, b"definition_id")?;
        self.first_sight(b'd', id)?;
        if let Some(known) = self.known.definitions.get(id) {
            // Identical bytes are the usual case on a full update, and need no parsing to confirm.
            if known.as_slice() != line {
                self.known_parses = self.known_parses.saturating_add(1);
                let held = strict_json::parse(known.as_slice());
                let same = held.as_ref().is_some_and(|held| {
                    held.get(held.root(), b"artifact")
                        .is_some_and(|old| strict_json::same((held, old), (doc, artifact)))
                });
                if !same {
                    return Err(invalid("immutable_id_mutated"));
                }
            }
        }
        // Each one must end up in use, or `finish` refuses it as an orphan, so no valid package adds
        // more than can be offered. This counts additions only: a replacement may arrive before the
        // removal of what it replaces.
        self.definitions_added = self.definitions_added.saturating_add(1);
        let most = i128::from(limits.observations).saturating_mul(i128::from(limits.offers));
        if i128::try_from(self.definitions_added).unwrap_or(i128::MAX) > most {
            return Err(over_capacity("too_many_definitions"));
        }
        set(
            &mut self.definitions,
            &mut self.retired,
            Box::from(id),
            Bytes::New(Box::from(line)),
        );
        Ok(())
    }

    fn add_observation(
        &mut self,
        doc: &Doc,
        record: usize,
        line: &[u8],
        limits: &Limits,
    ) -> Outcome<()> {
        let id = text(doc, record, b"observationId")?;
        self.first_sight(b'o', id)?;
        let incarnation = text(doc, record, b"incarnation")?;
        let stop_serial = count(doc, record, b"stopSerial")?;
        count(doc, record, b"baselineRevision")?;
        if !matches!(
            node_at(doc, doc.get(record, b"enabled")),
            Some(Node::Bool(_))
        ) {
            return Err(INVALID_RECORD);
        }
        let memberships = doc
            .get(record, b"memberships")
            .and_then(|items| doc.array(items))
            .ok_or(INVALID_RECORD)?;
        if over(memberships.len(), limits.offers) {
            return Err(over_capacity("too_many_offers"));
        }
        let mut members: Vec<(&[u8], Member<'_>)> = Vec::with_capacity(memberships.len());
        for item in memberships {
            let membership = object(doc, Some(*item))?;
            let token = text(doc, membership, b"token")?;
            if members.iter().any(|(other, _)| *other == token) {
                return Err(invalid("duplicate_record"));
            }
            count(doc, membership, b"retirementGeneration")?;
            let owner = object(doc, doc.get(membership, b"owner"))?;
            let overlay = match string_at(doc, doc.get(owner, b"kind")) {
                Some(b"baseline") => None,
                Some(b"overlay") => Some(text(doc, owner, b"overlayId")?),
                _ => return Err(INVALID_RECORD),
            };
            let definition = text(doc, membership, b"definitionId")?;
            members.push((
                token,
                Member {
                    definition,
                    overlay,
                },
            ));
        }
        self.check_against_known(id, line, incarnation, stop_serial, &members)?;
        self.touched.insert(Box::from(id));
        if over(self.touched.len(), limits.observations) {
            return Err(over_capacity("too_many_observations"));
        }
        set(
            &mut self.observations,
            &mut self.retired,
            Box::from(id),
            Bytes::New(Box::from(line)),
        );
        let mut definitions: Vec<Text> = Vec::with_capacity(members.len());
        for (_, member) in &members {
            if !definitions
                .iter()
                .any(|known| known.as_ref() == member.definition)
            {
                definitions.push(Box::from(member.definition));
            }
            if let Some(overlay) = member.overlay {
                self.overlays_used.insert(Box::from(overlay));
            }
        }
        set(
            &mut self.used,
            &mut self.retired,
            Box::from(id),
            Used::New(definitions),
        );
        Ok(())
    }

    fn check_against_known(
        &mut self,
        id: &[u8],
        line: &[u8],
        incarnation: &[u8],
        stop_serial: i64,
        members: &[(&[u8], Member<'_>)],
    ) -> Outcome<()> {
        let Some(raw) = self.known.observations.get(id) else {
            return Ok(());
        };
        if raw.as_slice() == line {
            return Ok(());
        }
        self.known_parses = self.known_parses.saturating_add(1);
        // A held record passed this parser when it arrived, so it parses; if it somehow didn't,
        // there is nothing it could prove against the new one.
        let Some(known) = strict_json::parse(raw.as_slice()) else {
            return Ok(());
        };
        let root = known.root();
        if string_at(&known, known.get(root, b"incarnation")) != Some(incarnation) {
            return Ok(());
        }
        if let Some(Node::Int(old)) = node_at(&known, known.get(root, b"stopSerial")) {
            if stop_serial < *old {
                return Err(invalid("stale_response"));
            }
        }
        for membership in known
            .get(root, b"memberships")
            .and_then(|m| known.array(m))
            .unwrap_or(&[])
        {
            let Some(token) = string_at(&known, known.get(*membership, b"token")) else {
                continue;
            };
            let Some((_, member)) = members.iter().find(|(other, _)| *other == token) else {
                continue;
            };
            let owner = known.get(*membership, b"owner");
            let kind = owner.and_then(|owner| string_at(&known, known.get(owner, b"kind")));
            // `owner.get("overlayId")`: absent and null both read as None, as Python compares them.
            let overlay = match owner.and_then(|owner| known.get(owner, b"overlayId")) {
                None => Some(None),
                Some(value) => match known.node(value) {
                    Some(Node::Null) => Some(None),
                    Some(Node::Str(text)) => Some(Some(text.as_ref())),
                    _ => None,
                },
            };
            let new_kind: &[u8] = if member.overlay.is_some() {
                b"overlay"
            } else {
                b"baseline"
            };
            let unchanged = string_at(&known, known.get(*membership, b"definitionId"))
                == Some(member.definition)
                && kind == Some(new_kind)
                && overlay == Some(member.overlay);
            if !unchanged {
                return Err(invalid("immutable_id_mutated"));
            }
        }
        Ok(())
    }

    fn add_overlay(
        &mut self,
        doc: &Doc,
        record: usize,
        line: &[u8],
        limits: &Limits,
    ) -> Outcome<()> {
        let id = text(doc, record, b"overlayId")?;
        self.first_sight(b'v', id)?;
        let generation = count(doc, record, b"expiryGeneration")?;
        // `_time` refuses anything but a string; Python reads the string itself, in order.
        let Some(expires_at) = string_at(doc, doc.get(record, b"expiresAt")) else {
            return Err(INVALID_RECORD);
        };
        self.overlay_times.push(Box::from(expires_at));
        if let Some(known) = self.known.overlay_generations.get(id) {
            if generation < *known {
                return Err(invalid("stale_response"));
            }
        }
        let revision = count(doc, record, b"revision")?;
        set(
            &mut self.overlays,
            &mut self.retired,
            Box::from(id),
            OverlayEntry::New {
                revision,
                expires_at: Box::from(expires_at),
                generation,
                record_bytes: line.len(),
            },
        );
        if over(self.overlays.len(), limits.overlays) {
            return Err(over_capacity("too_many_overlays"));
        }
        Ok(())
    }

    fn remove(&mut self, doc: &Doc, record: usize, declared: &Declared) -> Outcome<()> {
        if !declared.changes {
            return Err(INVALID_RECORD);
        }
        match string_at(doc, doc.get(record, b"recordKind")) {
            Some(b"observation") => {
                let id = text(doc, record, b"observationId")?;
                self.first_sight(b'o', id)?;
                let Some(removed) = self.observations.remove(id) else {
                    return Err(invalid("missing_reference"));
                };
                self.retired.push(Box::new(removed));
                if let Some(used) = self.used.remove(id) {
                    self.retired.push(Box::new(used));
                }
            }
            Some(b"definition") => {
                let id = text(doc, record, b"definitionId")?;
                self.first_sight(b'd', id)?;
                let Some(removed) = self.definitions.remove(id) else {
                    return Err(invalid("missing_reference"));
                };
                self.retired.push(Box::new(removed));
            }
            _ => return Err(invalid("unknown_record")),
        }
        Ok(())
    }

    fn finish(&self, limits: &Limits) -> Outcome<()> {
        if over(self.observations.len(), limits.observations) {
            return Err(over_capacity("too_many_observations"));
        }
        // A long run of change packages must not outgrow what one full snapshot may hold. Change
        // packages can't remove an overlay, so only a full package clears them.
        let sizes = |map: &OrderedMap<Text, Entry<Bytes<H>, H::Key>>| -> i128 {
            map.keys()
                .filter_map(|key| map.get(key))
                .map(|entry| i128::try_from(entry.value.as_slice().len()).unwrap_or(i128::MAX))
                .fold(0i128, i128::saturating_add)
        };
        let overlays = self
            .overlays
            .keys()
            .filter_map(|key| self.overlays.get(key))
            .map(|entry| entry.value.record_bytes())
            .fold(0i128, i128::saturating_add);
        let retained = sizes(&self.definitions)
            .saturating_add(sizes(&self.observations))
            .saturating_add(overlays);
        if retained > i128::from(limits.decoded_bytes) {
            return Err(over_capacity("too_much_retained"));
        }
        // Records can arrive in any order, so references are only checked once all have arrived.
        if !self
            .overlays_used
            .iter()
            .all(|id| self.overlays.contains_key(id))
        {
            return Err(invalid("missing_reference"));
        }
        let mut used: HashSet<&[u8]> = HashSet::new();
        for key in self.used.keys() {
            if let Some(entry) = self.used.get(key) {
                used.extend(entry.value.ids().iter().map(AsRef::as_ref));
            }
        }
        if !used.iter().all(|id| self.definitions.contains_key(*id)) {
            return Err(invalid("missing_reference"));
        }
        // A definition nothing uses would stay in memory for the life of the process.
        if used.len() != self.definitions.len() {
            return Err(invalid("orphan_definition"));
        }
        Ok(())
    }
}

struct Member<'a> {
    definition: &'a [u8],
    overlay: Option<&'a [u8]>,
}

/// Sets `key`, keeping a held key's object when it is replaced, as `dict` keeps its key.
fn set<V: Send + 'static, K>(
    map: &mut OrderedMap<Text, Entry<V, K>>,
    retired: &mut Vec<Box<dyn std::any::Any + Send>>,
    key: Text,
    value: V,
) {
    if let Some(entry) = map.get_mut(&key) {
        retired.push(Box::new(std::mem::replace(&mut entry.value, value)));
    } else {
        map.insert(key, Entry { key: None, value });
    }
}

fn node_at(doc: &Doc, index: Option<usize>) -> Option<&Node> {
    doc.node(index?)
}

fn string_at(doc: &Doc, index: Option<usize>) -> Option<&[u8]> {
    match node_at(doc, index)? {
        Node::Str(text) => Some(text),
        _ => None,
    }
}

fn object(doc: &Doc, index: Option<usize>) -> Outcome<usize> {
    index
        .filter(|index| doc.is_object(*index))
        .ok_or(INVALID_RECORD)
}

/// A non-empty string field, as Python's `_text`.
fn text<'a>(doc: &'a Doc, record: usize, key: &[u8]) -> Outcome<&'a [u8]> {
    string_at(doc, doc.get(record, key))
        .filter(|value| !value.is_empty())
        .ok_or(INVALID_RECORD)
}

/// A non-negative integer field, as Python's `_count`. A float or boolean is refused.
fn count(doc: &Doc, record: usize, key: &[u8]) -> Outcome<i64> {
    match node_at(doc, doc.get(record, key)) {
        Some(Node::Int(value)) if *value >= 0 => Ok(*value),
        _ => Err(INVALID_RECORD),
    }
}

/// Check size and hash, then inflate a chunk at a time, handing each line to `staging` as soon as
/// it is complete, so a bad record is found before a later size problem, as it was in Python.
pub fn run<H: Held>(
    staging: &mut Staging<H>,
    compressed: &[u8],
    declared: &Declared,
    limits: &Limits,
) -> Outcome<()> {
    let total = compressed.len();
    if i128::try_from(total).unwrap_or(i128::MAX) != i128::from(declared.compressed_bytes) {
        return Err(invalid("size_mismatch"));
    }
    if hex(&Sha256::digest(compressed)) != declared.sha256 {
        return Err(invalid("hash_mismatch"));
    }
    let mut inflater = Decompress::new_gzip(15);
    let mut fed = 0usize;
    let mut remaining: &[u8] = &[];
    let mut decoded = 0i128;
    let mut pending: Vec<u8> = Vec::new();
    let mut eof = false;
    let mut unused = false;
    let mut buffer = vec![0u8; INFLATE_CHUNK].into_boxed_slice();
    while !eof {
        if remaining.is_empty() {
            let end = fed.saturating_add(INFLATE_CHUNK).min(total);
            remaining = compressed.get(fed..end).unwrap_or(&[]);
            fed = end;
        }
        // Like zlib's `decompress(remaining, INFLATE_CHUNK)`: stop when the chunk is full, the input
        // is used up or the stream ends. An error drops the whole chunk.
        let mut filled = 0usize;
        loop {
            let (before_in, before_out) = (inflater.total_in(), inflater.total_out());
            let space = buffer.get_mut(filled..).unwrap_or(&mut []);
            let status = inflater
                .decompress(remaining, space, FlushDecompress::None)
                .map_err(|_| invalid("invalid_payload"))?;
            let consumed = usize::try_from(inflater.total_in().saturating_sub(before_in))
                .unwrap_or(usize::MAX);
            let produced = usize::try_from(inflater.total_out().saturating_sub(before_out))
                .unwrap_or(usize::MAX);
            filled = filled.saturating_add(produced).min(INFLATE_CHUNK);
            remaining = remaining.get(consumed..).unwrap_or(&[]);
            if status == Status::StreamEnd {
                eof = true;
                // Python's `unused_data`: input after the end of the stream.
                unused = !remaining.is_empty();
                remaining = &[];
                break;
            }
            if filled >= INFLATE_CHUNK || remaining.is_empty() || (consumed == 0 && produced == 0) {
                break;
            }
        }
        // zlib always progresses while it has input and room; if it ever didn't, this would spin.
        if filled == 0 && !remaining.is_empty() && !eof {
            return Err(invalid("invalid_payload"));
        }
        let chunk = buffer.get(..filled).unwrap_or(&[]);
        #[cfg(test)]
        tests::INFLATED.with(|total| total.set(total.get().saturating_add(chunk.len())));
        decoded = decoded.saturating_add(i128::try_from(chunk.len()).unwrap_or(i128::MAX));
        if decoded > i128::from(declared.decoded_bytes) {
            return Err(invalid("size_mismatch"));
        }
        if chunk.is_empty() && remaining.is_empty() && fed == total {
            break;
        }
        let start = pending.len();
        pending.extend_from_slice(chunk);
        let mut line_start = 0usize;
        let newlines: Vec<usize> = pending
            .get(start..)
            .unwrap_or(&[])
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'\n')
            .map(|(offset, _)| start.saturating_add(offset))
            .collect();
        for newline in newlines {
            let line = pending.get(line_start..newline).unwrap_or(&[]);
            if over(line.len(), limits.record_bytes) {
                return Err(invalid("record_too_large"));
            }
            staging.add(line, declared, limits)?;
            line_start = newline.saturating_add(1);
        }
        pending.drain(..line_start);
        if over(pending.len(), limits.record_bytes) {
            return Err(invalid("record_too_large"));
        }
    }
    if !eof || unused || fed != total {
        return Err(invalid("invalid_payload"));
    }
    if decoded != i128::from(declared.decoded_bytes) {
        return Err(invalid("size_mismatch"));
    }
    if !pending.is_empty() {
        staging.add(&pending, declared, limits)?;
    }
    staging.finish(limits)
}

fn hex(digest: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(digest.len().saturating_mul(2));
    for byte in digest {
        for nibble in [byte >> 4, byte & 0x0F] {
            out.push(char::from(
                *DIGITS.get(usize::from(nibble)).unwrap_or(&b'0'),
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The staging these tests drive: plain bytes, as a binding that keeps nothing of its own.
    type Staging = super::Staging<Owned>;
    use std::cell::Cell;
    use std::io::Write;

    thread_local! {
        /// Bytes `run` has inflated on this thread: Python's `tracemalloc` can't see Rust's heap.
        pub(super) static INFLATED: Cell<usize> = const { Cell::new(0) };
    }

    const LIMITS: Limits = Limits {
        record_bytes: 1024 * 1024,
        observations: 10_000,
        offers: 4,
        overlays: 100_000,
        decoded_bytes: 1024 * 1024 * 1024,
    };

    fn gzip(body: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
        encoder.write_all(body).unwrap();
        encoder.finish().unwrap()
    }

    fn declared(compressed: &[u8], decoded: usize, changes: bool) -> Declared {
        Declared {
            compressed_bytes: compressed.len() as i64,
            decoded_bytes: decoded as i64,
            sha256: hex(&Sha256::digest(compressed)),
            changes,
        }
    }

    fn apply(staging: &mut Staging, lines: &[String], limits: &Limits) -> Outcome<()> {
        let body: Vec<u8> = lines
            .iter()
            .flat_map(|line| format!("{line}\n").into_bytes())
            .collect();
        let compressed = gzip(&body);
        run(
            staging,
            &compressed,
            &declared(&compressed, body.len(), false),
            limits,
        )
    }

    fn observation(id: &str, definition: &str) -> String {
        format!(
            r#"{{"kind":"observation","observationId":"{id}","incarnation":"i","enabled":true,"stopSerial":0,"baselineRevision":1,"memberships":[{{"token":"t","retirementGeneration":0,"definitionId":"{definition}","owner":{{"kind":"baseline"}}}}]}}"#
        )
    }

    fn definition(id: &str) -> String {
        format!(
            r#"{{"kind":"definition","artifact":{{"artifact_format":"sil-definition/1","definition_id":"{id}"}}}}"#
        )
    }

    #[test]
    fn a_valid_package_stages_its_records_in_order() {
        let mut staging = Staging::default();
        let lines = [
            definition("d2"),
            observation("o1", "d2"),
            definition("d1"),
            observation("o2", "d1"),
        ];
        assert_eq!(apply(&mut staging, &lines, &LIMITS), Ok(()));
        let keys: Vec<&[u8]> = staging.definitions.keys().map(AsRef::as_ref).collect();
        assert_eq!(keys, [b"d2".as_slice(), b"d1"]);
        assert_eq!(staging.observations.len(), 2);
    }

    #[test]
    fn a_bad_record_is_found_before_a_size_found_at_the_end() {
        let body = b"{\"kind\":\"bogus\"}\n";
        let compressed = gzip(body);
        let mut staging = Staging::default();
        let outcome = run(
            &mut staging,
            &compressed,
            &declared(&compressed, body.len() + 1, false),
            &LIMITS,
        );
        assert_eq!(outcome, Err(invalid("unknown_record")));
    }

    fn held(lines: &[String]) -> Staging {
        let mut staging = Staging::default();
        for line in lines {
            let doc = strict_json::parse(line.as_bytes()).unwrap();
            let record = doc.root();
            let id = string_at(&doc, doc.get(record, b"observationId"))
                .or_else(|| {
                    doc.get(record, b"artifact")
                        .and_then(|a| string_at(&doc, doc.get(a, b"definition_id")))
                })
                .unwrap();
            let map = if line.contains("\"observation\"") {
                &mut staging.known.observations
            } else {
                &mut staging.known.definitions
            };
            map.insert(Box::from(id), Bytes::New(Box::from(line.as_bytes())));
        }
        staging
    }

    #[test]
    fn identical_held_records_are_not_parsed_again() {
        let lines = [definition("d1"), observation("o1", "d1")];
        let mut staging = held(&lines);
        assert_eq!(apply(&mut staging, &lines, &LIMITS), Ok(()));
        assert_eq!(staging.known_parses, 0);
        // Same content written differently has to be parsed to be compared, and is accepted.
        let respaced = [
            definition("d1").replace(':', " : "),
            observation("o1", "d1"),
        ];
        let mut staging = held(&lines);
        assert_eq!(apply(&mut staging, &respaced, &LIMITS), Ok(()));
        assert_eq!(staging.known_parses, 1);
    }

    #[test]
    fn a_held_definition_cannot_change_a_number_type() {
        let old = r#"{"kind":"definition","artifact":{"artifact_format":"sil-definition/1","definition_id":"d1","x":100}}"#;
        let new = old.replace("100", "100.0");
        let mut staging = held(&[old.to_owned()]);
        let lines = [new, observation("o1", "d1")];
        assert_eq!(
            apply(&mut staging, &lines, &LIMITS),
            Err(invalid("immutable_id_mutated"))
        );
    }

    #[test]
    fn too_many_observations_stop_the_stream() {
        let limits = Limits {
            observations: 3,
            ..LIMITS
        };
        let lines: Vec<String> = (0..10_000)
            .map(|n| observation(&format!("o{n}"), "d"))
            .collect();
        let mut staging = Staging::default();
        assert_eq!(
            apply(&mut staging, &lines, &limits),
            Err(over_capacity("too_many_observations"))
        );
        assert_eq!(staging.touched.len(), 4, "kept going past the limit");
    }

    #[test]
    fn trailing_bytes_and_second_members_are_invalid_payloads() {
        for tail in [b"x".as_slice(), &gzip(b"")] {
            let mut compressed = gzip(b"");
            compressed.extend_from_slice(tail);
            let mut staging = Staging::default();
            let outcome = run(
                &mut staging,
                &compressed,
                &declared(&compressed, 0, false),
                &LIMITS,
            );
            assert_eq!(outcome, Err(invalid("invalid_payload")));
        }
    }

    #[test]
    fn a_payload_inflating_past_its_declared_size_stops_within_a_chunk() {
        let compressed = gzip(&vec![b'\n'; 50 * 1024 * 1024]);
        let mut staging = Staging::default();
        INFLATED.with(|total| total.set(0));
        let outcome = run(
            &mut staging,
            &compressed,
            &declared(&compressed, 100, false),
            &LIMITS,
        );
        assert_eq!(outcome, Err(invalid("size_mismatch")));
        assert_eq!(
            INFLATED.with(Cell::get),
            INFLATE_CHUNK,
            "inflated past one chunk"
        );
    }
}
