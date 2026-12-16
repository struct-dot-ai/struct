//! A small object model standing in for CPython, with call counts.

use std::collections::{HashMap, HashSet};

use struct_capture_core::{
    CaptureFault, DictCursor, DictEntry, Evaluator, ExceptionField, ExceptionValue, FieldId,
    FieldPlan, FieldValue, KeyClass, ObjectAccess, ObjectClass, ObjectRoot, ReadExpr, ReadId,
    ReadLimits, ReadPath, Root, RootLookup, RulePlan, ScalarType, StartSlots, Step, StoredField,
    StringRead, TriggerInputs, TriggerPlan, TriggerScratch,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Obj(usize);

#[derive(Clone, Debug)]
enum Node {
    None,
    Bool(bool),
    Int(i64),
    BigInt,
    Float(f64),
    Str(String),
    LoneSurrogate,
    Dict {
        entries: Vec<(KeyClass, Obj, Obj)>,
        reported_len: usize,
    },
    /// A class instance whose layout the adapter verified.
    Instance(Vec<(String, StoredKind)>),
    /// A subclass, enum, custom mapping or list: nothing the core may look inside.
    Opaque,
}

#[derive(Clone, Copy, Debug)]
pub enum StoredKind {
    Slot(Obj),
    InstanceDict(Obj),
    Getter,
    /// Proving the answer would take a class dictionary over the limit.
    ClassDictOverLimit,
}

#[derive(Default)]
pub struct World {
    nodes: Vec<NodeSlot>,
    pub bindings: HashMap<u32, Obj>,
    pub blocked_bindings: HashSet<u32>,
    pub result: Option<Obj>,
    pub exception_text: HashMap<&'static str, String>,
    pub exception_blocked: bool,
    pub cancelled: Option<bool>,
    pub fail_every_call: bool,
    /// Hands back text over the limit, as a buggy adapter would.
    pub ignores_limits: bool,
    pub calls: Calls,
}

struct NodeSlot(Node);

#[derive(Debug, Default)]
pub struct Calls {
    pub roots: Vec<ObjectRoot>,
    pub dict_entries_scanned: usize,
    pub strings_copied: usize,
    pub stored_fields: usize,
    pub exceptions: usize,
}

impl World {
    pub fn new() -> Self {
        Self::default()
    }

    fn add(&mut self, node: Node) -> Obj {
        self.nodes.push(NodeSlot(node));
        Obj(self.nodes.len() - 1)
    }

    fn node(&self, obj: Obj) -> &Node {
        &self.nodes[obj.0].0
    }

    pub fn none(&mut self) -> Obj {
        self.add(Node::None)
    }

    pub fn boolean(&mut self, value: bool) -> Obj {
        self.add(Node::Bool(value))
    }

    pub fn int(&mut self, value: i64) -> Obj {
        self.add(Node::Int(value))
    }

    pub fn big_int(&mut self) -> Obj {
        self.add(Node::BigInt)
    }

    pub fn float(&mut self, value: f64) -> Obj {
        self.add(Node::Float(value))
    }

    pub fn string(&mut self, value: &str) -> Obj {
        self.add(Node::Str(value.to_owned()))
    }

    pub fn lone_surrogate(&mut self) -> Obj {
        self.add(Node::LoneSurrogate)
    }

    pub fn opaque(&mut self) -> Obj {
        self.add(Node::Opaque)
    }

    pub fn dict(&mut self, entries: &[(&str, Obj)]) -> Obj {
        let mut built = Vec::new();
        for (key, value) in entries {
            let key = self.string(key);
            built.push((KeyClass::ExactStr, key, *value));
        }
        self.raw_dict(built)
    }

    /// A dictionary whose keys are spelled out by class.
    pub fn raw_dict(&mut self, entries: Vec<(KeyClass, Obj, Obj)>) -> Obj {
        let reported_len = entries.len();
        self.add(Node::Dict {
            entries,
            reported_len,
        })
    }

    /// A dictionary that reports fewer entries than it holds.
    pub fn lying_dict(&mut self, entries: Vec<(KeyClass, Obj, Obj)>, reported_len: usize) -> Obj {
        self.add(Node::Dict {
            entries,
            reported_len,
        })
    }

    pub fn instance(&mut self, fields: &[(&str, StoredKind)]) -> Obj {
        let fields = fields
            .iter()
            .map(|(name, kind)| ((*name).to_owned(), *kind))
            .collect();
        self.add(Node::Instance(fields))
    }

    pub fn roots_read(&self) -> usize {
        self.calls.roots.len()
    }

    pub fn binding_was_read(&self, slot: u32) -> bool {
        self.calls.roots.contains(&ObjectRoot::Binding(slot))
    }
}

impl World {
    fn fail(&self) -> Result<(), CaptureFault> {
        if self.fail_every_call {
            Err(CaptureFault)
        } else {
            Ok(())
        }
    }
}

impl ObjectAccess for World {
    type Object = Obj;

    fn root(&mut self, root: ObjectRoot) -> Result<RootLookup<Obj>, CaptureFault> {
        self.fail()?;
        self.calls.roots.push(root);
        Ok(match root {
            ObjectRoot::Binding(slot) if self.blocked_bindings.contains(&slot) => {
                RootLookup::Blocked
            }
            ObjectRoot::Binding(slot) => self
                .bindings
                .get(&slot)
                .map_or(RootLookup::Unbound, |obj| RootLookup::Object(*obj)),
            ObjectRoot::Result => self.result.map_or(RootLookup::Unbound, RootLookup::Object),
        })
    }

    fn classify(&mut self, object: Obj) -> Result<ObjectClass, CaptureFault> {
        self.fail()?;
        Ok(match self.node(object) {
            Node::None => ObjectClass::None,
            Node::Bool(value) => ObjectClass::Bool(*value),
            Node::Int(value) => ObjectClass::Int(*value),
            Node::BigInt => ObjectClass::IntOutOfRange,
            Node::Float(value) => ObjectClass::Float(*value),
            Node::Str(_) | Node::LoneSurrogate => ObjectClass::Str,
            Node::Dict { reported_len, .. } => ObjectClass::Dict { len: *reported_len },
            Node::Instance(_) | Node::Opaque => ObjectClass::Other,
        })
    }

    fn string(&mut self, object: Obj, max_bytes: usize) -> Result<StringRead<'_>, CaptureFault> {
        self.fail()?;
        let ignores_limits = self.ignores_limits;
        match self.node(object) {
            Node::LoneSurrogate => Ok(StringRead::NotUtf8),
            Node::Str(_)
                if !ignores_limits
                    && matches!(self.node(object), Node::Str(text) if text.len() > max_bytes) =>
            {
                match self.node(object) {
                    Node::Str(text) => Ok(StringRead::TooLong(
                        &text[..text.floor_char_boundary(max_bytes)],
                    )),
                    _ => unreachable!(),
                }
            }
            Node::Str(_) => {
                self.calls.strings_copied += 1;
                match self.node(object) {
                    Node::Str(text) => Ok(StringRead::Utf8(text)),
                    _ => unreachable!(),
                }
            }
            other => panic!("string() called on {other:?}"),
        }
    }

    fn dict_next(
        &mut self,
        dict: Obj,
        cursor: &mut DictCursor,
    ) -> Result<Option<DictEntry<Obj>>, CaptureFault> {
        self.fail()?;
        let Node::Dict { entries, .. } = self.node(dict) else {
            panic!("dict_next() called on a non-dict");
        };
        let entry = entries.get(cursor.0).copied();
        cursor.0 += 1;
        if entry.is_some() {
            self.calls.dict_entries_scanned += 1;
        }
        Ok(entry.map(|(key_class, key, value)| DictEntry {
            key,
            key_class,
            value,
        }))
    }

    fn key_equals(&mut self, key: Obj, literal: &str) -> Result<bool, CaptureFault> {
        self.fail()?;
        match self.node(key) {
            Node::Str(text) => Ok(text == literal),
            other => panic!("key_equals() would run __eq__ on {other:?}"),
        }
    }

    fn stored_field(
        &mut self,
        object: Obj,
        name: &str,
        _max_entries: usize,
    ) -> Result<StoredField<Obj>, CaptureFault> {
        self.fail()?;
        self.calls.stored_fields += 1;
        match self.node(object) {
            Node::Opaque => Ok(StoredField::Blocked),
            Node::Instance(fields) => Ok(
                match fields
                    .iter()
                    .find(|(field, _)| field == name)
                    .map(|(_, kind)| *kind)
                {
                    Some(StoredKind::Slot(value)) => StoredField::Value(value),
                    Some(StoredKind::InstanceDict(dict)) => StoredField::InstanceDict(dict),
                    Some(StoredKind::Getter) => StoredField::Blocked,
                    Some(StoredKind::ClassDictOverLimit) => StoredField::OverLimit,
                    None => StoredField::Absent,
                },
            ),
            other => panic!("stored_field() called on {other:?}"),
        }
    }

    fn exception(
        &mut self,
        field: ExceptionField,
        max_bytes: usize,
    ) -> Result<ExceptionValue<'_>, CaptureFault> {
        self.fail()?;
        self.calls.exceptions += 1;
        if self.exception_blocked {
            return Ok(ExceptionValue::Blocked);
        }
        let name = match field {
            ExceptionField::IsCancellation => {
                return Ok(self
                    .cancelled
                    .map_or(ExceptionValue::Unavailable, ExceptionValue::Bool))
            }
            ExceptionField::Type => "type",
            ExceptionField::Message => "message",
            ExceptionField::Stacktrace => "stacktrace",
        };
        Ok(match self.exception_text.get(name) {
            None => ExceptionValue::Unavailable,
            Some(text) if text.len() > max_bytes && !self.ignores_limits => {
                ExceptionValue::TextTooLong
            }
            Some(text) => ExceptionValue::Text(text),
        })
    }
}

pub fn key(name: &str) -> Step {
    Step::Key(name.into())
}

pub fn stored(name: &str) -> Step {
    Step::Stored(name.into())
}

pub fn path(root: Root, steps: Vec<Step>) -> ReadPath {
    ReadPath {
        root,
        steps: steps.into_boxed_slice(),
    }
}

/// `result['a']['b']...`
pub fn result_path(keys: &[&str]) -> ReadPath {
    path(Root::Result, keys.iter().map(|name| key(name)).collect())
}

pub fn binding(slot: u32) -> ReadPath {
    path(Root::Binding(slot), vec![])
}

pub fn field_of(read: u16, ty: ScalarType) -> FieldPlan {
    FieldPlan {
        read: ReadExpr::Path(ReadId(read)),
        ty,
    }
}

pub fn plan(reads: Vec<ReadPath>, fields: Vec<FieldPlan>, rules: Vec<RulePlan>) -> TriggerPlan {
    TriggerPlan::new(reads, fields, None, rules, &ReadLimits::default()).expect("valid plan")
}

/// Reads one path as one declared type, with default limits.
pub fn read_as(world: &mut World, read: ReadPath, ty: ScalarType) -> FieldValue {
    read_with(
        world,
        read,
        ty,
        TriggerInputs::default(),
        &ReadLimits::default(),
    )
    .0
}

pub fn read_with(
    world: &mut World,
    read: ReadPath,
    ty: ScalarType,
    inputs: TriggerInputs<'_>,
    limits: &ReadLimits,
) -> (FieldValue, u32) {
    let plan = TriggerPlan::new(vec![read], vec![field_of(0, ty)], None, vec![], limits)
        .expect("valid plan");
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(&plan, world, inputs, limits, &mut scratch);
    let value = evaluator.field(FieldId(0)).clone();
    (value, evaluator.faults())
}

/// Saves one int under slot 0, the way a start trigger does.
pub fn slots_holding(value: i64) -> StartSlots {
    let mut world = World::new();
    let obj = world.int(value);
    world.bindings.insert(0, obj);
    slots_from(world, binding(0), ScalarType::Int)
}

pub fn slots_holding_string(text: &str) -> StartSlots {
    let mut world = World::new();
    let obj = world.string(text);
    world.bindings.insert(0, obj);
    slots_from(world, binding(0), ScalarType::String)
}

pub fn slots_from(mut world: World, read: ReadPath, ty: ScalarType) -> StartSlots {
    let limits = ReadLimits::default();
    let trigger = TriggerPlan::new(vec![read], vec![field_of(0, ty)], None, vec![], &limits)
        .expect("valid plan");
    let start = struct_capture_core::StartPlan::new(trigger, vec![FieldId(0)]).expect("valid plan");
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(
        start.trigger(),
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    evaluator.snapshot(&start)
}
