//! Lower the real compiler's normalized tree into capture-core plans. No CPython reads or Python
//! dispatch. Run detached from the GIL; named locals bind only when the physical hooks prepare.
#![forbid(unsafe_code)]

use crate::boundary_plan::{BoundaryPlan, Event, LocalRead, Trigger};
use crate::guard;
use sil_core::{Object, Value};
use std::collections::HashMap;
use struct_capture_core::{
    ActionPlan, CompareOp, Condition, ExceptionField, FieldId, FieldPlan, FiniteF64, IfRead,
    Operand, PlanError, ReadExpr, ReadId, ReadLimits, ReadPath, Root, RulePlan, SafeValue,
    ScalarType, StartSlotId, StateOperand, Step, TriggerPlan,
};

type Result<T> = std::result::Result<T, &'static str>;

/// One configuration definition record, `{"kind": "definition", "artifact": {...}, ...}`, read
/// and lowered as `load_artifact_plan` reads its artifact: the artifact's own bytes are found in
/// place, so the SDK never parses a record in Python. Runs no Python; the caller releases the GIL
/// around a stretch of records, never once per record (see `installer.rs`). A plan, or the
/// refusal reason.
pub fn lower_record(document: &[u8]) -> std::result::Result<BoundaryPlan, &'static str> {
    lower_record_with_redaction(document, &|_| false)
}

/// Like [`lower_record`], omitting redacted metric attribute names from each metric action's
/// `requires` list so the hot path never reads masked metric labels.
pub fn lower_record_with_redaction(
    document: &[u8],
    redacted: &dyn Fn(&str) -> bool,
) -> std::result::Result<BoundaryPlan, &'static str> {
    #[derive(serde::Deserialize)]
    struct Record<'a> {
        #[serde(borrow)]
        artifact: &'a serde_json::value::RawValue,
    }
    let lowered = guard::contain(|| {
        let record: Record<'_> = serde_json::from_slice(document).map_err(|_| "invalid_plan")?;
        let compiled = sil_core::compile_artifact(record.artifact.get().as_bytes())
            .map_err(|_| "invalid_plan")?;
        lower_with_redaction(&compiled, redacted)
    });
    match lowered {
        Ok(result) => result,
        Err(_) => Err("plan_failed"),
    }
}

/// A configuration artifact the strict SIL reader already parsed.
pub fn lower_parsed(artifact: &Value) -> Result<BoundaryPlan> {
    lower_parsed_with_redaction(artifact, &|_| false)
}

/// Like [`lower_parsed`], omitting redacted metric attribute names from each metric action's
/// `requires` list.
pub fn lower_parsed_with_redaction(
    artifact: &Value,
    redacted: &dyn Fn(&str) -> bool,
) -> Result<BoundaryPlan> {
    let compiled = sil_core::compile_parsed_artifact(artifact).map_err(|_| "invalid_plan")?;
    lower_with_redaction(&compiled, redacted)
}

fn object(value: &Value) -> Result<&Object> {
    match value {
        Value::Object(v) => Ok(v),
        _ => Err("invalid_plan"),
    }
}
fn array(value: &Value) -> Result<&[Value]> {
    match value {
        Value::Array(v) => Ok(v),
        _ => Err("invalid_plan"),
    }
}
fn text(value: &Value) -> Result<&str> {
    match value {
        Value::String(v) => Ok(v),
        _ => Err("invalid_plan"),
    }
}
fn required<'a>(value: &'a Object, name: &str) -> Result<&'a Value> {
    value.get(name).ok_or("invalid_plan")
}
fn literal(value: &Value) -> Result<SafeValue> {
    match value {
        Value::Bool(v) => Ok(SafeValue::Bool(*v)),
        Value::Int(v) => Ok(SafeValue::Int(*v)),
        Value::Float(v) => FiniteF64::new(*v)
            .map(SafeValue::Float)
            .ok_or("invalid_plan"),
        Value::String(v) => Ok(SafeValue::Str(v.clone().into_boxed_str())),
        _ => Err("invalid_plan"),
    }
}
pub fn plan_error(error: PlanError) -> &'static str {
    match error {
        PlanError::TooManyInputs
        | PlanError::TooManyConditionOps
        | PlanError::PathTooLong
        | PlanError::TooManyFields
        | PlanError::TooManyRules
        | PlanError::TooManyActions
        | PlanError::KeyTooLong
        | PlanError::LiteralTooLong
        | PlanError::TooDeep => "limit_exceeded",
        _ => "invalid_plan",
    }
}

/// Lowers one compiled definition. An error is the refusal reason.
pub fn lower(compiled: &sil_core::CompiledDefinition) -> Result<BoundaryPlan> {
    lower_with_redaction(compiled, &|_| false)
}

/// Lowers one compiled definition, omitting redacted metric attribute names from each metric
/// action's `requires` list so masked labels are neither read nor required on the hot path.
pub fn lower_with_redaction(
    compiled: &sil_core::CompiledDefinition,
    redacted: &dyn Fn(&str) -> bool,
) -> Result<BoundaryPlan> {
    let definition = object(compiled.definition().ok_or("invalid_plan")?)?;
    let target = object(required(definition, "target")?)?;
    let module = text(required(target, "module")?)?.to_owned();
    let symbol = text(required(target, "symbol")?)?.to_owned();
    let mut locals = Vec::new();
    let mut local_ids = HashMap::new();
    if let Some(start) = definition.get("start") {
        let start = object(start)?;
        if event_of(start)? != Event::Enter {
            return Err("unsupported_capability");
        }
        let end = object(required(definition, "end")?)?;
        let ends = array(required(end, "events")?)?;
        if ends.len() != 2
            || !ends.iter().any(|v| text(v) == Ok("return"))
            || !ends.iter().any(|v| text(v) == Ok("unwind"))
        {
            return Err("unsupported_capability");
        }
        let on = definition.get("on").map(array).transpose()?.unwrap_or(&[]);
        for rule in on {
            if !matches!(event_of(object(rule)?)?, Event::Return | Event::Unwind) {
                return Err("unsupported_capability");
            }
        }
        let start_names: Vec<(String, ScalarType)> = object(required(start, "capture")?)?
            .iter()
            .map(|(name, capture)| {
                Ok((
                    name.to_owned(),
                    scalar_type(text(required(object(capture)?, "type")?)?)?,
                ))
            })
            .collect::<Result<_>>()?;
        let mut triggers = Vec::new();
        let empty = Object::default();
        let emit = definition
            .get("emit")
            .map(object)
            .transpose()?
            .unwrap_or(&empty);
        triggers.push(lower_trigger(
            Event::Enter,
            &[("", start, emit)],
            &[],
            &mut locals,
            &mut local_ids,
            true,
            redacted,
        )?);
        for event in [Event::Return, Event::Unwind] {
            let mut rules = Vec::new();
            for (i, rule) in on.iter().enumerate() {
                let rule = object(rule)?;
                if event_of(rule)? == event {
                    rules.push((format!("/on/{i}"), rule, object(required(rule, "emit")?)?));
                }
            }
            let rules: Vec<_> = rules
                .iter()
                .map(|(path, rule, emit)| (path.as_str(), *rule, *emit))
                .collect();
            triggers.push(lower_trigger(
                event,
                &rules,
                &start_names,
                &mut locals,
                &mut local_ids,
                true,
                redacted,
            )?);
        }
        // Save only start fields reachable from an end phase's conditions or outputs (so a
        // masked-only metric label, even through an explicit end capture like
        // `saved: { read: "start['secret']" }`, never captures or retains the start value).
        // Preserve stable field indices while compacting end-trigger reads to reachable ones.
        let mut reachable: Vec<(Vec<bool>, Vec<bool>)> = Vec::new();
        let mut saved = Vec::new();
        for trigger in triggers.iter().skip(1) {
            let (used_fields, used_reads) = reachable_trigger(&trigger.plan);
            for (idx, read) in trigger.plan.reads().iter().enumerate() {
                if used_reads.get(idx).copied().unwrap_or(false) {
                    if let Root::Start(id) = read.root {
                        let field = FieldId(id.0);
                        if !saved.contains(&field) {
                            saved.push(field);
                        }
                    }
                }
            }
            reachable.push((used_fields, used_reads));
        }
        saved.sort_unstable_by_key(|id| id.0);
        for (trigger, (used_fields, used_reads)) in triggers.iter_mut().skip(1).zip(reachable) {
            let mut reads = Vec::new();
            let mut read_map: Vec<Option<ReadId>> = vec![None; trigger.plan.reads().len()];
            for (idx, read) in trigger.plan.reads().iter().enumerate() {
                if !used_reads.get(idx).copied().unwrap_or(false) {
                    continue;
                }
                let mut cloned = read.clone();
                if let Root::Start(id) = cloned.root {
                    let index = saved
                        .iter()
                        .position(|v| v.0 == id.0)
                        .ok_or("invalid_plan")?;
                    cloned.root = Root::Start(StartSlotId(
                        u16::try_from(index).map_err(|_| "limit_exceeded")?,
                    ));
                }
                let new_id = ReadId(u16::try_from(reads.len()).map_err(|_| "limit_exceeded")?);
                reads.push(cloned);
                if let Some(slot) = read_map.get_mut(idx) {
                    *slot = Some(new_id);
                }
            }
            let fields: Vec<FieldPlan> = trigger
                .plan
                .fields()
                .iter()
                .enumerate()
                .map(|(idx, field)| {
                    let read = if used_fields.get(idx).copied().unwrap_or(false) {
                        remap_expr(&field.read, &read_map)?
                    } else {
                        ReadExpr::Literal(dummy_literal(field.ty)?)
                    };
                    Ok(FieldPlan { read, ty: field.ty })
                })
                .collect::<Result<_>>()?;
            let rules: Vec<RulePlan> = trigger
                .plan
                .rules()
                .iter()
                .map(|rule| remap_rule(rule, &read_map))
                .collect::<Result<_>>()?;
            trigger.plan = TriggerPlan::new(reads, fields, None, rules, &ReadLimits::default())
                .map_err(plan_error)?;
        }
        BoundaryPlan::paired(
            module,
            symbol,
            locals,
            triggers,
            saved,
            emit.get("span").is_some(),
        )
    } else {
        let event = event_of(definition)?;
        let emit = object(required(definition, "emit")?)?;
        let trigger = lower_trigger(
            event,
            &[("", definition, emit)],
            &[],
            &mut locals,
            &mut local_ids,
            false,
            redacted,
        )?;
        let mut plan = BoundaryPlan::checked(module, symbol, locals, vec![trigger])?;
        if !matches!(event, Event::Enter | Event::Return | Event::Unwind) {
            plan.interior = Some(required(definition, "at")?.to_json());
        }
        Ok(plan)
    }
}

fn scalar_type(ty: &str) -> Result<ScalarType> {
    match ty {
        "bool" => Ok(ScalarType::Bool),
        "int" => Ok(ScalarType::Int),
        "float" => Ok(ScalarType::Float),
        "string" => Ok(ScalarType::String),
        _ => Err("invalid_plan"),
    }
}

fn event_of(value: &Object) -> Result<Event> {
    Event::parse(text(required(object(required(value, "at")?)?, "event")?)?)
}

fn lower_trigger(
    event: Event,
    rules: &[(&str, &Object, &Object)],
    start_names: &[(String, ScalarType)],
    locals: &mut Vec<LocalRead>,
    local_ids: &mut HashMap<(bool, String), u32>,
    paired: bool,
    redacted: &dyn Fn(&str) -> bool,
) -> Result<Trigger> {
    let limits = ReadLimits::default();
    let mut lower = Lower {
        event,
        names: Vec::new(),
        extra: Vec::new(),
        field_offset: 0,
        start_names,
        paired,
        reads: Vec::new(),
        locals,
        local_ids,
        limits,
        redacted,
    };
    let mut names = Vec::new();
    let mut fields = Vec::new();
    let mut plans = Vec::new();
    let mut paths = Vec::new();
    let mut gate = None;
    for (prefix, rule, emit) in rules {
        let captures = object(required(rule, "capture")?)?;
        if fields.len().saturating_add(captures.len()) > limits.max_fields {
            return Err("limit_exceeded");
        }
        lower.field_offset = fields.len();
        lower.names = captures.iter().map(|(name, _)| name.to_owned()).collect();
        for (name, capture) in captures.iter() {
            names.push(if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/capture/{name}")
            });
            let capture = object(capture)?;
            let ty = scalar_type(text(required(capture, "type")?)?)?;
            fields.push(FieldPlan {
                read: lower.read(required(capture, "read")?, 1)?,
                ty,
            });
        }
        let when = rule
            .get("when")
            .map(|v| lower.condition(v, 1))
            .transpose()?;
        let (actions, action_paths) = lower.outputs(emit)?;
        // A point gate and the paired start gate control the whole trigger. End rules have
        // independent gates, even when they share one cached path read.
        let when = if prefix.is_empty() {
            gate = when;
            None
        } else {
            when
        };
        for (name, plan) in lower.extra.drain(..) {
            names.push(format!("{prefix}/capture/{name}"));
            fields.push(plan);
        }
        plans.push(RulePlan {
            when,
            actions: actions.into_boxed_slice(),
        });
        paths.push(
            action_paths
                .into_iter()
                .map(|p| format!("{prefix}{p}"))
                .collect(),
        );
    }
    let plan = TriggerPlan::new(lower.reads, fields, gate, plans, &limits).map_err(plan_error)?;
    Ok(Trigger {
        event,
        names,
        plan,
        action_paths: paths,
    })
}

struct Lower<'a> {
    event: Event,
    names: Vec<String>,
    field_offset: usize,
    extra: Vec<(String, FieldPlan)>,
    start_names: &'a [(String, ScalarType)],
    paired: bool,
    reads: Vec<ReadPath>,
    locals: &'a mut Vec<LocalRead>,
    local_ids: &'a mut HashMap<(bool, String), u32>,
    limits: ReadLimits,
    redacted: &'a dyn Fn(&str) -> bool,
}
impl Lower<'_> {
    fn depth(&self, depth: usize) -> Result<usize> {
        if depth > self.limits.max_expression_depth {
            Err("limit_exceeded")
        } else {
            Ok(depth.saturating_add(1))
        }
    }
    fn field(&mut self, name: &Value) -> Result<FieldId> {
        let name = text(name)?;
        let index = if let Some(index) = self.names.iter().position(|field| field == name) {
            index
        } else {
            let extra = if let Some(index) = self.extra.iter().position(|(field, _)| field == name)
            {
                index
            } else {
                let (slot, (_, ty)) = self
                    .start_names
                    .iter()
                    .enumerate()
                    .find(|(_, (field, _))| field == name)
                    .ok_or("invalid_plan")?;
                let path = ReadPath {
                    root: Root::Start(StartSlotId(
                        u16::try_from(slot).map_err(|_| "limit_exceeded")?,
                    )),
                    steps: Box::new([]),
                };
                let read = self.intern(path)?;
                let index = self.extra.len();
                self.extra.push((
                    name.to_owned(),
                    FieldPlan {
                        read: ReadExpr::Path(read),
                        ty: *ty,
                    },
                ));
                index
            };
            self.names.len().saturating_add(extra)
        };
        u16::try_from(index.saturating_add(self.field_offset))
            .map(FieldId)
            .map_err(|_| "limit_exceeded")
    }
    fn validate_field(&self, name: &Value) -> Result<()> {
        let name = text(name)?;
        if self.names.iter().any(|field| field == name)
            || self.extra.iter().any(|(field, _)| field == name)
            || self.start_names.iter().any(|(field, _)| field == name)
        {
            Ok(())
        } else {
            Err("invalid_plan")
        }
    }
    fn validate_operand(&self, value: &Value) -> Result<()> {
        if let Value::Object(map) = value {
            self.validate_field(required(map, "field")?)
        } else {
            literal(value).map(|_| ())
        }
    }
    fn operand(&mut self, value: &Value) -> Result<Operand> {
        if let Value::Object(o) = value {
            Ok(Operand::Field(self.field(required(o, "field")?)?))
        } else {
            Ok(Operand::Literal(literal(value)?))
        }
    }
    fn path(&mut self, value: &Value) -> Result<ReadId> {
        let value = object(value)?;
        let root = text(required(value, "root")?)?;
        let raw = array(required(value, "steps")?)?;
        let mut steps = Vec::new();
        if raw.len() > self.limits.max_path_steps.saturating_add(1) {
            return Err("limit_exceeded");
        }
        for pair in raw {
            let pair = array(pair)?;
            let [kind, name] = pair else {
                return Err("invalid_plan");
            };
            steps.push((text(kind)?, name));
        }
        let (root, skip) = match root {
            "args" | "locals" => {
                let Some(("key", name)) = steps.first().copied() else {
                    return Err("invalid_plan");
                };
                let parameter = root == "args";
                let name = text(name)?;
                let key = (parameter, name.to_owned());
                let id = if let Some(id) = self.local_ids.get(&key) {
                    *id
                } else {
                    let id = u32::try_from(self.locals.len()).map_err(|_| "limit_exceeded")?;
                    self.locals.push(LocalRead {
                        name: name.to_owned(),
                        parameter,
                    });
                    self.local_ids.insert(key, id);
                    id
                };
                (Root::Binding(id), 1)
            }
            "start" if self.paired && self.event != Event::Enter => {
                let Some(("key", name)) = steps.first().copied() else {
                    return Err("invalid_plan");
                };
                let name = text(name)?;
                let index = self
                    .start_names
                    .iter()
                    .position(|(v, _)| v == name)
                    .ok_or("invalid_plan")?;
                (
                    Root::Start(StartSlotId(
                        u16::try_from(index).map_err(|_| "limit_exceeded")?,
                    )),
                    1,
                )
            }
            "duration_ns" if self.paired && self.event != Event::Enter => (Root::DurationNs, 0),
            "duration_s" if self.paired && self.event != Event::Enter => (Root::DurationS, 0),
            "result" if self.event == Event::Return => (Root::Result, 0),
            "exception" if matches!(self.event, Event::Unwind | Event::Except) => {
                let Some(("stored", name)) = steps.first().copied() else {
                    return Err("invalid_plan");
                };
                let field = match text(name)? {
                    "type" => ExceptionField::Type,
                    "message" => ExceptionField::Message,
                    "stacktrace" => ExceptionField::Stacktrace,
                    "is_cancellation" => ExceptionField::IsCancellation,
                    _ => return Err("unsupported_capability"),
                };
                (Root::Exception(field), 1)
            }
            _ => return Err("unsupported_capability"),
        };
        let steps = steps
            .into_iter()
            .skip(skip)
            .map(|(kind, name)| match kind {
                "key" => Ok(Step::Key(text(name)?.into())),
                "stored" => Ok(Step::Stored(text(name)?.into())),
                "index" => match name {
                    Value::Int(index) if (0..=i64::from(i32::MAX)).contains(index) => {
                        Ok(Step::Index(*index as u32))
                    }
                    _ => Err("invalid_plan"),
                },
                _ => Err("invalid_plan"),
            })
            .collect::<Result<Box<[_]>>>()?;
        self.intern(ReadPath { root, steps })
    }
    fn intern(&mut self, path: ReadPath) -> Result<ReadId> {
        let index = if let Some(index) = self.reads.iter().position(|read| read == &path) {
            index
        } else {
            if self.reads.len() >= usize::from(u16::MAX) {
                return Err("limit_exceeded");
            }
            let index = self.reads.len();
            self.reads.push(path);
            index
        };
        u16::try_from(index)
            .map(ReadId)
            .map_err(|_| "limit_exceeded")
    }
    fn read(&mut self, value: &Value, depth: usize) -> Result<ReadExpr> {
        let next = self.depth(depth)?;
        let raw = value;
        let value = object(raw)?;
        if value.get("root").is_some() {
            return Ok(ReadExpr::Path(self.path(raw)?));
        }
        if let Some(value) = value.get("literal") {
            return Ok(ReadExpr::Literal(literal(value)?));
        }
        let when = self.condition(required(value, "if")?, next)?;
        let then = self.read(required(value, "then")?, next)?;
        let otherwise = self.read(required(value, "else")?, next)?;
        Ok(ReadExpr::If(Box::new(IfRead {
            when,
            then,
            otherwise,
        })))
    }
    fn state(&mut self, value: &Value) -> Result<StateOperand> {
        let value = object(value)?;
        if let Some(field) = value.get("field") {
            Ok(StateOperand::Field(self.field(field)?))
        } else {
            Ok(StateOperand::Path(self.path(required(value, "path")?)?))
        }
    }
    fn condition(&mut self, value: &Value, depth: usize) -> Result<Condition> {
        let next = self.depth(depth)?;
        let value = object(value)?;
        let (op, value) = value.iter().next().ok_or("invalid_plan")?;
        Ok(match op {
            "not" => Condition::Not(Box::new(self.condition(value, next)?)),
            "and" | "or" => {
                let items = array(value)?
                    .iter()
                    .map(|v| self.condition(v, next))
                    .collect::<Result<Box<[_]>>>()?;
                if op == "and" {
                    Condition::And(items)
                } else {
                    Condition::Or(items)
                }
            }
            "present" => Condition::Present(self.state(value)?),
            "is_null" => Condition::IsNull(self.state(value)?),
            _ => {
                let op = match op {
                    "eq" => CompareOp::Eq,
                    "ne" => CompareOp::Ne,
                    "gt" => CompareOp::Gt,
                    "ge" => CompareOp::Ge,
                    "lt" => CompareOp::Lt,
                    "le" => CompareOp::Le,
                    _ => return Err("invalid_plan"),
                };
                let [left, right] = array(value)? else {
                    return Err("invalid_plan");
                };
                Condition::Compare {
                    op,
                    left: self.operand(left)?,
                    right: self.operand(right)?,
                }
            }
        })
    }
    /// Only inspect actual operand positions. An attribute map with a literal key named `field`
    /// is a map, never a field reference.
    fn attributes(&mut self, output: &Object) -> Result<Vec<FieldId>> {
        let mut fields = Vec::new();
        if let Some(attributes) = output.get("attributes") {
            for (_, value) in object(attributes)?.iter() {
                if let Operand::Field(id) = self.operand(value)? {
                    fields.push(id);
                }
            }
        }
        Ok(fields)
    }
    /// Like [`Self::attributes`], omitting attributes whose emitted key matches `self.redacted`
    /// while still validating every operand without interning `Root::Start` reads for masked-only
    /// fields.
    fn metric_attributes(&mut self, output: &Object) -> Result<Vec<FieldId>> {
        let mut fields = Vec::new();
        if let Some(attributes) = output.get("attributes") {
            for (name, value) in object(attributes)?.iter() {
                if (self.redacted)(name) {
                    self.validate_operand(value)?;
                } else if let Operand::Field(id) = self.operand(value)? {
                    fields.push(id);
                }
            }
        }
        Ok(fields)
    }
    fn context_fields(&mut self, context: &Object) -> Result<Vec<FieldId>> {
        let mut fields = Vec::new();
        for name in ["trace_id", "span_id", "trace_flags", "tracestate"] {
            if let Some(value) = context.get(name) {
                if let Operand::Field(id) = self.operand(value)? {
                    fields.push(id);
                }
            }
        }
        Ok(fields)
    }
    fn outputs(&mut self, emit: &Object) -> Result<(Vec<ActionPlan>, Vec<String>)> {
        let metrics = emit
            .get("metrics")
            .map(array)
            .transpose()?
            .map_or(0, |v| v.len());
        let count = metrics
            .saturating_add(usize::from(emit.get("event").is_some()))
            .saturating_add(usize::from(emit.get("span_update").is_some()));
        if count > self.limits.max_actions {
            return Err("limit_exceeded");
        }
        let mut actions = Vec::new();
        let mut paths = Vec::new();
        if let Some(event) = emit.get("event") {
            let event = object(event)?;
            let requires = array(required(event, "requires")?)?
                .iter()
                .map(|v| self.field(v))
                .collect::<Result<Box<[_]>>>()?;
            actions.push(ActionPlan {
                requires,
                uses: unique(self.attributes(event)?),
                ..ActionPlan::default()
            });
            paths.push("/emit/event".to_owned());
        }
        if let Some(metrics) = emit.get("metrics") {
            for (i, metric) in array(metrics)?.iter().enumerate() {
                let metric = object(metric)?;
                let value = self.operand(required(metric, "value")?)?;
                let mut requires = self.metric_attributes(metric)?;
                if let Operand::Field(id) = value {
                    requires.push(id);
                }
                let nonnegative = match text(required(metric, "type")?)? {
                    "counter" | "histogram" => Some(value),
                    "gauge" | "up_down_counter" => None,
                    _ => return Err("invalid_plan"),
                };
                let when = metric
                    .get("when")
                    .map(|v| self.condition(v, 1))
                    .transpose()?;
                actions.push(ActionPlan {
                    when,
                    requires: unique(requires),
                    nonnegative,
                    ..ActionPlan::default()
                });
                paths.push(format!("/emit/metrics/{i}"));
            }
        }
        if let Some(update) = emit.get("span_update") {
            let update = object(update)?;
            if text(required(update, "target")?)? != "current" && !self.paired {
                return Err("unsupported_capability");
            }
            let mut uses = self.attributes(update)?;
            for operand in update.get("name").into_iter().chain(
                update
                    .get("status")
                    .map(object)
                    .transpose()?
                    .and_then(|s| s.get("description")),
            ) {
                if let Operand::Field(id) = self.operand(operand)? {
                    uses.push(id);
                }
            }
            for link in array(required(update, "links")?)? {
                let link = object(link)?;
                uses.extend(self.attributes(link)?);
                let context = object(required(link, "context")?)?;
                uses.extend(self.context_fields(context)?);
            }
            actions.push(ActionPlan {
                uses: unique(uses),
                ..ActionPlan::default()
            });
            paths.push("/emit/span_update".to_owned());
        }
        if let Some(span) = emit.get("span") {
            if !self.paired || self.event != Event::Enter {
                return Err("unsupported_capability");
            }
            let span = object(span)?;
            let mut uses = self.attributes(span)?;
            if let Operand::Field(id) = self.operand(required(span, "name")?)? {
                uses.push(id);
            }
            if let Some(Value::Object(parent)) = span.get("parent") {
                uses.extend(self.context_fields(object(required(parent, "context")?)?)?);
            }
            for link in array(required(span, "links")?)? {
                let link = object(link)?;
                uses.extend(self.attributes(link)?);
                uses.extend(self.context_fields(object(required(link, "context")?)?)?);
            }
            actions.push(ActionPlan {
                uses: unique(uses),
                ..ActionPlan::default()
            });
            paths.push("/emit/span".to_owned());
        }
        Ok((actions, paths))
    }
}

/// Reusing one capture in several output attributes does not consume extra field slots.
fn unique(mut fields: Vec<FieldId>) -> Box<[FieldId]> {
    fields.sort_unstable_by_key(|id| id.0);
    fields.dedup();
    fields.into_boxed_slice()
}

fn dummy_literal(ty: ScalarType) -> Result<SafeValue> {
    Ok(match ty {
        ScalarType::Bool => SafeValue::Bool(false),
        ScalarType::Int => SafeValue::Int(0),
        ScalarType::Float => SafeValue::Float(FiniteF64::new(0.0).ok_or("invalid_plan")?),
        ScalarType::String => SafeValue::Str(Box::from("")),
    })
}

fn reachable_trigger(plan: &TriggerPlan) -> (Vec<bool>, Vec<bool>) {
    let mut used_fields = vec![false; plan.fields().len()];
    let mut used_reads = vec![false; plan.reads().len()];
    for rule in plan.rules() {
        if let Some(when) = &rule.when {
            mark_condition(when, plan.fields(), &mut used_fields, &mut used_reads);
        }
        for action in rule.actions.iter() {
            if let Some(when) = &action.when {
                mark_condition(when, plan.fields(), &mut used_fields, &mut used_reads);
            }
            for &id in action.requires.iter().chain(action.uses.iter()) {
                mark_field(id, plan.fields(), &mut used_fields, &mut used_reads);
            }
            if let Some(Operand::Field(id)) = &action.nonnegative {
                mark_field(*id, plan.fields(), &mut used_fields, &mut used_reads);
            }
        }
    }
    (used_fields, used_reads)
}

fn mark_field(
    id: FieldId,
    fields: &[FieldPlan],
    used_fields: &mut [bool],
    used_reads: &mut [bool],
) {
    let idx = usize::from(id.0);
    let Some(seen) = used_fields.get_mut(idx) else {
        return;
    };
    if *seen {
        return;
    }
    *seen = true;
    if let Some(field) = fields.get(idx) {
        mark_expr(&field.read, fields, used_fields, used_reads);
    }
}

fn mark_expr(
    expr: &ReadExpr,
    fields: &[FieldPlan],
    used_fields: &mut [bool],
    used_reads: &mut [bool],
) {
    match expr {
        ReadExpr::Path(id) => {
            if let Some(slot) = used_reads.get_mut(usize::from(id.0)) {
                *slot = true;
            }
        }
        ReadExpr::Literal(_) => {}
        ReadExpr::If(branch) => {
            mark_condition(&branch.when, fields, used_fields, used_reads);
            mark_expr(&branch.then, fields, used_fields, used_reads);
            mark_expr(&branch.otherwise, fields, used_fields, used_reads);
        }
    }
}

fn mark_condition(
    condition: &Condition,
    fields: &[FieldPlan],
    used_fields: &mut [bool],
    used_reads: &mut [bool],
) {
    match condition {
        Condition::Compare { left, right, .. } => {
            if let Operand::Field(id) = left {
                mark_field(*id, fields, used_fields, used_reads);
            }
            if let Operand::Field(id) = right {
                mark_field(*id, fields, used_fields, used_reads);
            }
        }
        Condition::And(items) | Condition::Or(items) => {
            for item in items.iter() {
                mark_condition(item, fields, used_fields, used_reads);
            }
        }
        Condition::Not(item) => mark_condition(item, fields, used_fields, used_reads),
        Condition::Present(op) | Condition::IsNull(op) => match op {
            StateOperand::Field(id) => mark_field(*id, fields, used_fields, used_reads),
            StateOperand::Path(id) => {
                if let Some(slot) = used_reads.get_mut(usize::from(id.0)) {
                    *slot = true;
                }
            }
        },
    }
}

fn remap_read(id: ReadId, map: &[Option<ReadId>]) -> Result<ReadId> {
    map.get(usize::from(id.0))
        .and_then(|slot| *slot)
        .ok_or("invalid_plan")
}

fn remap_expr(expr: &ReadExpr, map: &[Option<ReadId>]) -> Result<ReadExpr> {
    Ok(match expr {
        ReadExpr::Path(id) => ReadExpr::Path(remap_read(*id, map)?),
        ReadExpr::Literal(value) => ReadExpr::Literal(value.clone()),
        ReadExpr::If(branch) => ReadExpr::If(Box::new(IfRead {
            when: remap_condition(&branch.when, map)?,
            then: remap_expr(&branch.then, map)?,
            otherwise: remap_expr(&branch.otherwise, map)?,
        })),
    })
}

fn remap_condition(condition: &Condition, map: &[Option<ReadId>]) -> Result<Condition> {
    Ok(match condition {
        Condition::Compare { op, left, right } => Condition::Compare {
            op: *op,
            left: left.clone(),
            right: right.clone(),
        },
        Condition::And(items) => Condition::And(
            items
                .iter()
                .map(|item| remap_condition(item, map))
                .collect::<Result<Vec<_>>>()?
                .into_boxed_slice(),
        ),
        Condition::Or(items) => Condition::Or(
            items
                .iter()
                .map(|item| remap_condition(item, map))
                .collect::<Result<Vec<_>>>()?
                .into_boxed_slice(),
        ),
        Condition::Not(item) => Condition::Not(Box::new(remap_condition(item, map)?)),
        Condition::Present(op) => Condition::Present(match op {
            StateOperand::Field(id) => StateOperand::Field(*id),
            StateOperand::Path(id) => StateOperand::Path(remap_read(*id, map)?),
        }),
        Condition::IsNull(op) => Condition::IsNull(match op {
            StateOperand::Field(id) => StateOperand::Field(*id),
            StateOperand::Path(id) => StateOperand::Path(remap_read(*id, map)?),
        }),
    })
}

fn remap_rule(rule: &RulePlan, map: &[Option<ReadId>]) -> Result<RulePlan> {
    let when = rule
        .when
        .as_ref()
        .map(|cond| remap_condition(cond, map))
        .transpose()?;
    let actions = rule
        .actions
        .iter()
        .map(|action| {
            Ok(ActionPlan {
                when: action
                    .when
                    .as_ref()
                    .map(|cond| remap_condition(cond, map))
                    .transpose()?,
                requires: action.requires.clone(),
                uses: action.uses.clone(),
                nonnegative: action.nonnegative.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?
        .into_boxed_slice();
    Ok(RulePlan { when, actions })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masked_only_paired_start_metric_labels_are_never_saved_or_read() {
        let source = br#"{
            "target": {"module": "app", "symbol": "run"},
            "start": {
                "at": {"event": "enter"},
                "capture": {
                    "secret": {"read": "args['payload']['secret']", "type": "string"},
                    "route": {"read": "args['payload']['route']", "type": "string"}
                }
            },
            "end": {"events": ["return", "unwind"]},
            "on": [{
                "at": {"event": "return"},
                "capture": {},
                "emit": {"metrics": [{
                    "type": "counter", "name": "paired.privacy", "unit": "1", "value": 1,
                    "attributes": {
                        "password": {"field": "secret"},
                        "route": {"field": "route"}
                    }
                }]}
            }]
        }"#;
        let compiled = sil_core::compile_definition(
            &sil_core::parse(source).unwrap(),
            sil_core::Runtime::Python,
        )
        .unwrap();

        let unmasked = lower_with_redaction(&compiled, &|_| false).unwrap();
        assert_eq!(unmasked.start.as_ref().unwrap().slots().len(), 2);

        let masked = lower_with_redaction(&compiled, &|key| key == "password").unwrap();
        let start = masked.start.as_ref().unwrap();
        // Only `route` is saved at entry; `secret` is neither saved nor read by the end trigger.
        let route_idx = masked.triggers[0]
            .names
            .iter()
            .position(|name| name == "route")
            .unwrap();
        assert_eq!(start.slots(), &[FieldId(u16::try_from(route_idx).unwrap())]);
        let ret = masked
            .triggers
            .iter()
            .find(|trigger| trigger.event == Event::Return)
            .unwrap();
        assert_eq!(
            ret.plan
                .reads()
                .iter()
                .filter(|read| matches!(read.root, Root::Start(_)))
                .count(),
            1
        );
        assert_eq!(ret.plan.rules()[0].actions[0].requires.len(), 1);

        // When all metric labels are masked, zero start values are saved or read.
        let all_masked =
            lower_with_redaction(&compiled, &|key| key == "password" || key == "route").unwrap();
        assert!(all_masked.start.as_ref().unwrap().slots().is_empty());
        let ret_all = all_masked
            .triggers
            .iter()
            .find(|trigger| trigger.event == Event::Return)
            .unwrap();
        assert!(ret_all
            .plan
            .reads()
            .iter()
            .all(|read| !matches!(read.root, Root::Start(_))));
        assert!(ret_all.plan.rules()[0].actions[0].requires.is_empty());
    }

    #[test]
    fn explicit_end_capture_alias_of_masked_start_field_is_never_saved_unless_shared() {
        let explicit = br#"{
            "target": {"module": "app", "symbol": "run"},
            "start": {
                "at": {"event": "enter"},
                "capture": {
                    "secret": {"read": "args['payload']['secret']", "type": "string"},
                    "route": {"read": "args['payload']['route']", "type": "string"}
                }
            },
            "end": {"events": ["return", "unwind"]},
            "on": [{
                "at": {"event": "return"},
                "capture": {
                    "saved_secret": {"read": "start['secret']", "type": "string"},
                    "saved_route": {"read": "start['route']", "type": "string"}
                },
                "emit": {"metrics": [{
                    "type": "counter", "name": "paired.explicit", "unit": "1", "value": 1,
                    "attributes": {
                        "password": {"field": "saved_secret"},
                        "route": {"field": "saved_route"}
                    }
                }]}
            }]
        }"#;
        let compiled = sil_core::compile_definition(
            &sil_core::parse(explicit).unwrap(),
            sil_core::Runtime::Python,
        )
        .unwrap();
        let masked = lower_with_redaction(&compiled, &|key| key == "password").unwrap();
        let route_idx = masked.triggers[0]
            .names
            .iter()
            .position(|name| name == "route")
            .unwrap();
        // `saved_secret` is unreachable after masking `password`, so `secret` is NOT saved.
        assert_eq!(
            masked.start.as_ref().unwrap().slots(),
            &[FieldId(u16::try_from(route_idx).unwrap())]
        );
        let ret = masked
            .triggers
            .iter()
            .find(|trigger| trigger.event == Event::Return)
            .unwrap();
        assert_eq!(
            ret.plan
                .reads()
                .iter()
                .filter(|read| matches!(read.root, Root::Start(_)))
                .count(),
            1
        );

        // Control: when another unmasked output shares the explicit alias, `secret` IS still saved.
        let shared = br#"{
            "target": {"module": "app", "symbol": "run"},
            "start": {
                "at": {"event": "enter"},
                "capture": {
                    "secret": {"read": "args['payload']['secret']", "type": "string"},
                    "route": {"read": "args['payload']['route']", "type": "string"}
                }
            },
            "end": {"events": ["return", "unwind"]},
            "on": [{
                "at": {"event": "return"},
                "capture": {
                    "saved_secret": {"read": "start['secret']", "type": "string"},
                    "saved_route": {"read": "start['route']", "type": "string"}
                },
                "emit": {
                    "metrics": [{
                        "type": "counter", "name": "paired.shared", "unit": "1", "value": 1,
                        "attributes": {
                            "password": {"field": "saved_secret"},
                            "alias": {"field": "saved_secret"},
                            "route": {"field": "saved_route"}
                        }
                    }]
                }
            }]
        }"#;
        let compiled_shared = sil_core::compile_definition(
            &sil_core::parse(shared).unwrap(),
            sil_core::Runtime::Python,
        )
        .unwrap();
        let masked_shared =
            lower_with_redaction(&compiled_shared, &|key| key == "password").unwrap();
        assert_eq!(masked_shared.start.as_ref().unwrap().slots().len(), 2);
    }

    #[test]
    fn read_id_compaction_remaps_conditional_captures_and_direct_path_gates_on_return_and_unwind() {
        let with_masked = br#"{
            "target": {"module": "app", "symbol": "run"},
            "start": {
                "at": {"event": "enter"},
                "capture": {
                    "secret": {"read": "args['payload']['secret']", "type": "string"},
                    "route": {"read": "args['payload']['route']", "type": "string"},
                    "tier": {"read": "args['payload']['tier']", "type": "string"}
                }
            },
            "end": {"events": ["return", "unwind"]},
            "on": [
                {
                    "at": {"event": "return"},
                    "when": {"present": {"path": "args['payload']['flag']"}},
                    "capture": {
                        "saved_secret": {"read": "start['secret']", "type": "string"},
                        "saved_route": {"read": "start['route']", "type": "string"},
                        "chosen": {
                            "read": {
                                "if": {"is_null": {"path": "args['payload']['override']"}},
                                "then": "start['tier']",
                                "else": "args['payload']['override']"
                            },
                            "type": "string"
                        }
                    },
                    "emit": {
                        "event": {
                            "name": "paired.remap.event",
                            "attributes": {"route": {"field": "saved_route"}, "chosen": {"field": "chosen"}}
                        },
                        "metrics": [{
                            "type": "counter", "name": "paired.remap.ret", "unit": "1", "value": 1,
                            "when": {"not": {"is_null": {"path": "args['payload']['opt']"}}},
                            "attributes": {
                                "password": {"field": "saved_secret"},
                                "route": {"field": "saved_route"},
                                "chosen": {"field": "chosen"}
                            }
                        }]
                    }
                },
                {
                    "at": {"event": "unwind"},
                    "when": {"present": {"path": "args['payload']['flag']"}},
                    "capture": {
                        "saved_secret": {"read": "start['secret']", "type": "string"},
                        "saved_route": {"read": "start['route']", "type": "string"}
                    },
                    "emit": {
                        "metrics": [{
                            "type": "counter", "name": "paired.remap.err", "unit": "1", "value": 1,
                            "attributes": {
                                "password": {"field": "saved_secret"},
                                "route": {"field": "saved_route"}
                            }
                        }]
                    }
                }
            ]
        }"#;
        let compiled = sil_core::compile_definition(
            &sil_core::parse(with_masked).unwrap(),
            sil_core::Runtime::Python,
        )
        .unwrap();
        let masked = lower_with_redaction(&compiled, &|key| key == "password").unwrap();
        let start = masked.start.as_ref().unwrap();
        let secret_idx = masked.triggers[0]
            .names
            .iter()
            .position(|name| name == "secret")
            .unwrap();
        // `secret` is NOT saved; only `route` and `tier` are saved (2 slots).
        assert_eq!(start.slots().len(), 2);
        assert!(!start
            .slots()
            .contains(&FieldId(u16::try_from(secret_idx).unwrap())));
        // Both return and unwind triggers have valid compacted reads referencing only those 2 slots.
        for event in [Event::Return, Event::Unwind] {
            let trigger = masked
                .triggers
                .iter()
                .find(|trigger| trigger.event == event)
                .unwrap();
            for read in trigger.plan.reads() {
                if let Root::Start(slot) = read.root {
                    assert!(usize::from(slot.0) < start.slots().len());
                }
            }
        }
    }
}
