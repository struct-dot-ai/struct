//! Compiled reads, conditions and actions. A later stage builds these from normalized SIL;
//! this crate parses nothing. Every constructor validates, so the evaluator can trust
//! indexes, depth and limits, and a plan with a cycle or an out-of-range field can't exist.
//!
//! The types are recursive, so a plan far deeper than any legal one would overflow the stack
//! when dropped. Whatever builds plans must bound nesting before constructing them.

#![forbid(unsafe_code)]

use crate::access::ExceptionField;
use crate::limits::ReadLimits;
use crate::value::{SafeValue, ScalarType};

/// Index of a distinct path in a trigger's read table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadId(pub u16);

/// Index of a captured field in a trigger's field table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FieldId(pub u16);

/// Index of a saved value in an invocation's [`crate::StartSlots`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StartSlotId(pub u16);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Root {
    /// `args['name']` or `locals['name']`, resolved to a slot at bind time.
    Binding(u32),
    /// `result`
    Result,
    /// `start['alias']`
    Start(StartSlotId),
    /// `duration_ns`
    DurationNs,
    /// `duration_s`
    DurationS,
    /// `exception.type`, `.is_cancellation`, `.message` or `.stacktrace`
    Exception(ExceptionField),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Step {
    Key(Box<str>),
    Stored(Box<str>),
    Index(u32),
}

/// A normalized raw path. Two reads of one path in a trigger share one [`ReadId`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadPath {
    pub root: Root,
    pub steps: Box<[Step]>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CompareOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Operand {
    Field(FieldId),
    Literal(SafeValue),
}

/// What `present` and `is_null` inspect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StateOperand {
    Field(FieldId),
    Path(ReadId),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    Compare {
        op: CompareOp,
        left: Operand,
        right: Operand,
    },
    And(Box<[Condition]>),
    Or(Box<[Condition]>),
    Not(Box<Condition>),
    Present(StateOperand),
    IsNull(StateOperand),
}

#[derive(Clone, Debug, PartialEq)]
pub struct IfRead {
    pub when: Condition,
    pub then: ReadExpr,
    pub otherwise: ReadExpr,
}

/// What a capture reads: a path, a literal, or a choice where only the chosen branch runs.
#[derive(Clone, Debug, PartialEq)]
pub enum ReadExpr {
    Path(ReadId),
    Literal(SafeValue),
    If(Box<IfRead>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FieldPlan {
    pub read: ReadExpr,
    pub ty: ScalarType,
}

/// One output that a rule may run, in signal-neutral terms. Telemetry shapes belong to the
/// SDK's output adapters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActionPlan {
    /// Gates only this action, as `when` does on a metric.
    pub when: Option<Condition>,
    /// Fields that must hold a value, or the action is suppressed: an event's `requires`,
    /// or a metric's value and every metric attribute.
    pub requires: Box<[FieldId]>,
    /// Fields the action uses when they are valid, such as an event's optional attributes.
    pub uses: Box<[FieldId]>,
    /// A measurement that must not be negative, for counters and histograms.
    pub nonnegative: Option<Operand>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RulePlan {
    pub when: Option<Condition>,
    pub actions: Box<[ActionPlan]>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanError {
    TooManyInputs,
    TooManyConditionOps,
    PathTooLong,
    InvalidIndex,
    /// A `start`, `duration_*` or `exception.*` root has no steps after it.
    StepsOnFixedRoot,
    DuplicateRead,
    TooManyFields,
    TooManyRules,
    TooManyActions,
    KeyTooLong,
    UnknownRead,
    UnknownField,
    UnknownStartSlot,
    /// A literal must match its capture's declared type exactly.
    LiteralType,
    LiteralTooLong,
    /// `and` and `or` take at least two operands.
    EmptyBooleanOperands,
    FieldCycle,
    TooDeep,
}

/// All the reads and rules that run at one execution point of an observation.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerPlan {
    reads: Box<[ReadPath]>,
    fields: Box<[FieldPlan]>,
    gate: Option<Condition>,
    rules: Box<[RulePlan]>,
    condition_ops: usize,
}

impl TriggerPlan {
    pub fn new(
        reads: Vec<ReadPath>,
        fields: Vec<FieldPlan>,
        gate: Option<Condition>,
        rules: Vec<RulePlan>,
        limits: &ReadLimits,
    ) -> Result<Self, PlanError> {
        let addressable = usize::from(u16::MAX);
        if reads.len() > addressable || input_count(&reads) > limits.max_inputs {
            return Err(PlanError::TooManyInputs);
        }
        if fields.len() > limits.max_fields.min(addressable) {
            return Err(PlanError::TooManyFields);
        }
        if rules.len() > limits.max_rules {
            return Err(PlanError::TooManyRules);
        }
        let actions = rules.iter().fold(0usize, |total, rule| {
            total.saturating_add(rule.actions.len())
        });
        if actions > limits.max_actions {
            return Err(PlanError::TooManyActions);
        }
        check_reads(&reads, limits)?;

        let mut walk = Walk::new(&reads, &fields, limits);
        for id in 0..fields.len() {
            walk.field_height(id, 1)?;
        }
        if let Some(gate) = &gate {
            walk.condition_dependencies(gate, 1, 0)?;
        }
        for rule in &rules {
            if let Some(when) = &rule.when {
                walk.condition_dependencies(when, 1, 0)?;
            }
            for action in rule.actions.iter() {
                walk.action(action)?;
            }
        }

        let condition_ops = count_ops(&fields, gate.as_ref(), &rules);
        if condition_ops > limits.max_condition_ops {
            return Err(PlanError::TooManyConditionOps);
        }
        Ok(Self {
            reads: reads.into_boxed_slice(),
            fields: fields.into_boxed_slice(),
            gate,
            rules: rules.into_boxed_slice(),
            condition_ops,
        })
    }

    /// Owned Rust plan storage, excluding allocator overhead and interpreter-owned code.
    pub fn storage_bytes(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(self.heap_bytes())
    }

    /// Owned heap storage when the enclosing allocation already includes this plan inline.
    pub fn heap_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of_val(self.reads.as_ref())
            .saturating_add(std::mem::size_of_val(self.fields.as_ref()))
            .saturating_add(std::mem::size_of_val(self.rules.as_ref()));
        for read in &self.reads {
            bytes = bytes.saturating_add(std::mem::size_of_val(read.steps.as_ref()));
            for step in &read.steps {
                if let Step::Key(name) | Step::Stored(name) = step {
                    bytes = bytes.saturating_add(name.len());
                }
            }
        }
        for field in &self.fields {
            bytes = bytes.saturating_add(expr_bytes(&field.read));
        }
        if let Some(gate) = &self.gate {
            bytes = bytes.saturating_add(condition_bytes(gate));
        }
        for rule in &self.rules {
            if let Some(when) = &rule.when {
                bytes = bytes.saturating_add(condition_bytes(when));
            }
            bytes = bytes.saturating_add(std::mem::size_of_val(rule.actions.as_ref()));
            for action in &rule.actions {
                bytes = bytes
                    .saturating_add(std::mem::size_of_val(action.uses.as_ref()))
                    .saturating_add(std::mem::size_of_val(action.requires.as_ref()));
                if let Some(when) = &action.when {
                    bytes = bytes.saturating_add(condition_bytes(when));
                }
                if let Some(value) = &action.nonnegative {
                    bytes = bytes.saturating_add(operand_bytes(value));
                }
            }
        }
        bytes
    }

    pub fn reads(&self) -> &[ReadPath] {
        &self.reads
    }

    pub fn fields(&self) -> &[FieldPlan] {
        &self.fields
    }

    pub fn gate(&self) -> Option<&Condition> {
        self.gate.as_ref()
    }

    pub fn rules(&self) -> &[RulePlan] {
        &self.rules
    }

    /// Worst-path operations, counted once per condition and field.
    pub fn condition_ops(&self) -> usize {
        self.condition_ops
    }
}

/// The start point of a paired observation and the fields saved for its end.
#[derive(Clone, Debug, PartialEq)]
pub struct StartPlan {
    trigger: TriggerPlan,
    slots: Box<[FieldId]>,
}

impl StartPlan {
    pub fn new(trigger: TriggerPlan, slots: Vec<FieldId>) -> Result<Self, PlanError> {
        // Each saved value names a field, and a field saved twice would only waste charged bytes.
        if slots.len() > trigger.fields.len() {
            return Err(PlanError::TooManyFields);
        }
        if slots
            .iter()
            .any(|slot| usize::from(slot.0) >= trigger.fields.len())
        {
            return Err(PlanError::UnknownField);
        }
        Ok(Self {
            trigger,
            slots: slots.into_boxed_slice(),
        })
    }

    pub fn trigger(&self) -> &TriggerPlan {
        &self.trigger
    }

    /// Fields saved into [`crate::StartSlots`], in slot order.
    pub fn slots(&self) -> &[FieldId] {
        &self.slots
    }
}

/// One selected definition, compiled. Its limits apply across all of its execution points:
/// a path read at entry and again at return counts twice, because each is a separate read.
///
/// Condition operations count the worst legal path, so `exits` are the triggers of which only
/// one can run, such as return and unwind. `triggers` can all run in one invocation.
#[derive(Clone, Debug, PartialEq)]
pub struct ObservationPlan {
    start: Option<StartPlan>,
    triggers: Box<[TriggerPlan]>,
    exits: Box<[TriggerPlan]>,
}

impl ObservationPlan {
    /// Constituent triggers must use the same limits passed here and to the evaluator.
    /// This checks cross-trigger limits without rechecking each trigger's local limits.
    pub fn new(
        start: Option<StartPlan>,
        triggers: Vec<TriggerPlan>,
        exits: Vec<TriggerPlan>,
        limits: &ReadLimits,
    ) -> Result<Self, PlanError> {
        let start_trigger = start.as_ref().map(StartPlan::trigger);
        let always = || start_trigger.into_iter().chain(triggers.iter());
        let all = || always().chain(exits.iter());

        let inputs = all().fold(0usize, |total, plan| {
            total.saturating_add(input_count(&plan.reads))
        });
        if inputs > limits.max_inputs {
            return Err(PlanError::TooManyInputs);
        }
        // A point with no rules still costs a trigger, so it counts as one. The start's own rule
        // isn't one of the definition's `on` rules, which is what this limit bounds.
        let rules = triggers
            .iter()
            .chain(exits.iter())
            .fold(0usize, |total, plan| {
                total.saturating_add(plan.rules.len().max(1))
            });
        if rules > limits.max_rules {
            return Err(PlanError::TooManyRules);
        }

        let longest_exit = exits
            .iter()
            .map(|plan| plan.condition_ops)
            .max()
            .unwrap_or(0);
        let ops = always().fold(longest_exit, |total, plan| {
            total.saturating_add(plan.condition_ops)
        });
        if ops > limits.max_condition_ops {
            return Err(PlanError::TooManyConditionOps);
        }

        let saved = start.as_ref().map_or(0, |plan| plan.slots.len());
        for plan in all() {
            for read in plan.reads.iter() {
                if let Root::Start(slot) = read.root {
                    if usize::from(slot.0) >= saved {
                        return Err(PlanError::UnknownStartSlot);
                    }
                }
            }
        }
        Ok(Self {
            start,
            triggers: triggers.into_boxed_slice(),
            exits: exits.into_boxed_slice(),
        })
    }

    pub fn start(&self) -> Option<&StartPlan> {
        self.start.as_ref()
    }

    pub fn triggers(&self) -> &[TriggerPlan] {
        &self.triggers
    }

    pub fn exits(&self) -> &[TriggerPlan] {
        &self.exits
    }
}

fn operand_bytes(value: &Operand) -> usize {
    match value {
        Operand::Literal(value) => value.heap_bytes(),
        Operand::Field(_) => 0,
    }
}
fn condition_bytes(value: &Condition) -> usize {
    match value {
        Condition::Compare { left, right, .. } => {
            operand_bytes(left).saturating_add(operand_bytes(right))
        }
        Condition::And(items) | Condition::Or(items) => items
            .iter()
            .fold(std::mem::size_of_val(items.as_ref()), |bytes, item| {
                bytes.saturating_add(condition_bytes(item))
            }),
        Condition::Not(item) => {
            std::mem::size_of::<Condition>().saturating_add(condition_bytes(item))
        }
        Condition::Present(_) | Condition::IsNull(_) => 0,
    }
}
fn expr_bytes(value: &ReadExpr) -> usize {
    match value {
        ReadExpr::Path(_) => 0,
        ReadExpr::Literal(value) => value.heap_bytes(),
        ReadExpr::If(choice) => std::mem::size_of::<IfRead>()
            .saturating_add(condition_bytes(&choice.when))
            .saturating_add(expr_bytes(&choice.then))
            .saturating_add(expr_bytes(&choice.otherwise)),
    }
}

/// Saved values and SDK clocks are not reads of the running code (R45).
fn input_count(reads: &[ReadPath]) -> usize {
    reads
        .iter()
        .filter(|read| {
            !matches!(
                read.root,
                Root::Start(_) | Root::DurationNs | Root::DurationS
            )
        })
        .count()
}

fn check_reads(reads: &[ReadPath], limits: &ReadLimits) -> Result<(), PlanError> {
    for (index, read) in reads.iter().enumerate() {
        if read.steps.len() > limits.max_path_steps {
            return Err(PlanError::PathTooLong);
        }
        for step in &read.steps {
            match step {
                Step::Key(name) | Step::Stored(name) if name.len() > limits.max_string_bytes => {
                    return Err(PlanError::KeyTooLong);
                }
                Step::Index(index) if *index > i32::MAX as u32 => {
                    return Err(PlanError::InvalidIndex)
                }
                _ => {}
            }
        }
        let fixed = matches!(
            read.root,
            Root::Start(_) | Root::DurationNs | Root::DurationS | Root::Exception(_)
        );
        if fixed && !read.steps.is_empty() {
            return Err(PlanError::StepsOnFixedRoot);
        }
        if reads.iter().take(index).any(|earlier| earlier == read) {
            return Err(PlanError::DuplicateRead);
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Visit {
    Todo,
    InProgress,
    Done(usize),
}

/// Bounds syntax nesting and field dependency chains separately. Following a field starts a
/// fresh syntax walk but consumes a dependency level. Validation recursion is bounded by the
/// product of those limits; cached dependency heights also check reused fields at deeper roots.
struct Walk<'p> {
    reads: &'p [ReadPath],
    fields: &'p [FieldPlan],
    limits: &'p ReadLimits,
    visits: Vec<Visit>,
}

impl<'p> Walk<'p> {
    fn new(reads: &'p [ReadPath], fields: &'p [FieldPlan], limits: &'p ReadLimits) -> Self {
        Self {
            reads,
            fields,
            limits,
            visits: vec![Visit::Todo; fields.len()],
        }
    }

    fn enter(&self, depth: usize) -> Result<usize, PlanError> {
        if depth > self.limits.max_expression_depth {
            return Err(PlanError::TooDeep);
        }
        Ok(depth.saturating_add(1))
    }

    fn read(&self, id: ReadId) -> Result<(), PlanError> {
        if usize::from(id.0) >= self.reads.len() {
            return Err(PlanError::UnknownRead);
        }
        Ok(())
    }

    fn literal(&self, value: &SafeValue) -> Result<(), PlanError> {
        if value.heap_bytes() > self.limits.max_string_bytes {
            return Err(PlanError::LiteralTooLong);
        }
        Ok(())
    }

    fn field_height(&mut self, id: usize, depth: usize) -> Result<usize, PlanError> {
        if depth > self.limits.max_field_dependency_depth {
            return Err(PlanError::TooDeep);
        }
        let fields = self.fields;
        let field = fields.get(id).ok_or(PlanError::UnknownField)?;
        match self.visits.get(id).copied().unwrap_or(Visit::Todo) {
            Visit::InProgress => Err(PlanError::FieldCycle),
            Visit::Done(height) => {
                // A field of height 1 at depth d reaches only depth d.
                let deepest = depth.saturating_add(height).saturating_sub(1);
                if deepest > self.limits.max_field_dependency_depth {
                    return Err(PlanError::TooDeep);
                }
                Ok(height)
            }
            Visit::Todo => {
                self.mark(id, Visit::InProgress);
                let height = self.expr_dependencies(&field.read, field.ty, 1, depth)?;
                let height = height.saturating_add(1);
                self.mark(id, Visit::Done(height));
                Ok(height)
            }
        }
    }

    fn mark(&mut self, id: usize, visit: Visit) {
        if let Some(slot) = self.visits.get_mut(id) {
            *slot = visit;
        }
    }

    fn expr_dependencies(
        &mut self,
        expr: &ReadExpr,
        ty: ScalarType,
        depth: usize,
        field_depth: usize,
    ) -> Result<usize, PlanError> {
        match expr {
            ReadExpr::Path(id) => {
                self.read(*id)?;
                Ok(0)
            }
            ReadExpr::Literal(value) => {
                self.literal(value)?;
                if value.scalar_type() != ty {
                    return Err(PlanError::LiteralType);
                }
                Ok(0)
            }
            ReadExpr::If(choice) => {
                let next = self.enter(depth)?;
                let when = self.condition_dependencies(&choice.when, next, field_depth)?;
                let then = self.expr_dependencies(&choice.then, ty, next, field_depth)?;
                let otherwise = self.expr_dependencies(&choice.otherwise, ty, next, field_depth)?;
                Ok(when.max(then).max(otherwise))
            }
        }
    }

    fn condition_dependencies(
        &mut self,
        condition: &Condition,
        depth: usize,
        field_depth: usize,
    ) -> Result<usize, PlanError> {
        let next = self.enter(depth)?;
        let inner = match condition {
            Condition::Compare { left, right, .. } => self
                .operand_dependencies(left, field_depth)?
                .max(self.operand_dependencies(right, field_depth)?),
            Condition::And(items) | Condition::Or(items) => {
                if items.len() < 2 {
                    return Err(PlanError::EmptyBooleanOperands);
                }
                let mut tallest = 0;
                for item in items.iter() {
                    tallest = tallest.max(self.condition_dependencies(item, next, field_depth)?);
                }
                tallest
            }
            Condition::Not(item) => self.condition_dependencies(item, next, field_depth)?,
            Condition::Present(state) | Condition::IsNull(state) => match state {
                StateOperand::Field(id) => {
                    self.field_height(usize::from(id.0), field_depth.saturating_add(1))?
                }
                StateOperand::Path(id) => {
                    self.read(*id)?;
                    0
                }
            },
        };
        Ok(inner)
    }

    fn operand_dependencies(
        &mut self,
        operand: &Operand,
        field_depth: usize,
    ) -> Result<usize, PlanError> {
        match operand {
            Operand::Field(id) => {
                self.field_height(usize::from(id.0), field_depth.saturating_add(1))
            }
            Operand::Literal(value) => {
                self.literal(value)?;
                Ok(0)
            }
        }
    }

    fn action(&mut self, action: &ActionPlan) -> Result<(), PlanError> {
        if let Some(when) = &action.when {
            self.condition_dependencies(when, 1, 0)?;
        }
        if action.requires.len() > self.limits.max_fields
            || action.uses.len() > self.limits.max_fields
        {
            return Err(PlanError::TooManyFields);
        }
        for id in action.requires.iter().chain(action.uses.iter()) {
            self.field_height(usize::from(id.0), 1)?;
        }
        if let Some(value) = &action.nonnegative {
            self.operand_dependencies(value, 0)?;
        }
        Ok(())
    }
}

/// The agreed counting: each comparison, Boolean operator, presence or null test and branch
/// selection counts once. A conditional read counts its longer branch. Fields are cached, so
/// a field counts once however many conditions use it. Literal reads and paths cost nothing.
fn count_ops(fields: &[FieldPlan], gate: Option<&Condition>, rules: &[RulePlan]) -> usize {
    let from_fields = fields.iter().fold(0usize, |total, field| {
        total.saturating_add(expr_ops(&field.read))
    });
    let from_gate = gate.map_or(0, condition_ops);
    rules
        .iter()
        .fold(from_fields.saturating_add(from_gate), |total, rule| {
            let when = rule.when.as_ref().map_or(0, condition_ops);
            rule.actions
                .iter()
                .fold(total.saturating_add(when), |total, action| {
                    total.saturating_add(action.when.as_ref().map_or(0, condition_ops))
                })
        })
}

fn expr_ops(expr: &ReadExpr) -> usize {
    match expr {
        ReadExpr::Path(_) | ReadExpr::Literal(_) => 0,
        ReadExpr::If(choice) => {
            let longer = expr_ops(&choice.then).max(expr_ops(&choice.otherwise));
            condition_ops(&choice.when)
                .saturating_add(longer)
                .saturating_add(1)
        }
    }
}

fn condition_ops(condition: &Condition) -> usize {
    match condition {
        Condition::Compare { .. } | Condition::Present(_) | Condition::IsNull(_) => 1,
        Condition::And(items) | Condition::Or(items) => items.iter().fold(1usize, |total, item| {
            total.saturating_add(condition_ops(item))
        }),
        Condition::Not(item) => condition_ops(item).saturating_add(1),
    }
}
