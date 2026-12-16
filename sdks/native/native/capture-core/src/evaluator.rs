//! Evaluates one trigger. Everything is lazy: a field is read only when a condition, a chosen
//! branch or an eligible action needs it. Everything is cached for the trigger, so a condition
//! and its output see one value. A later trigger starts over with a new scratch.

#![forbid(unsafe_code)]

use crate::access::ObjectAccess;
use crate::limits::ReadLimits;
use crate::plan::{
    ActionPlan, CompareOp, Condition, FieldId, Operand, ReadExpr, ReadId, RulePlan, StartPlan,
    StateOperand, TriggerPlan,
};
use crate::reader::{read_path, RawRead};
use crate::value::{FieldValue, Presence, SafeValue, StartSlots, ValueIssue};

/// A condition's result. Only `True` runs a guarded action. `False` is an ordinary filter;
/// `Unavailable` is a diagnostic skip and carries the input's issue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Truth {
    True,
    False,
    Unavailable(ValueIssue),
}

impl Truth {
    fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unavailable(issue) => Self::Unavailable(issue),
        }
    }
}

/// Values the trigger gets from its invocation rather than from the application.
#[derive(Clone, Copy, Debug, Default)]
pub struct TriggerInputs<'i> {
    /// The invocation's saved values, for `start['alias']`.
    pub start: Option<&'i StartSlots>,
    /// Elapsed time for `duration_*`. Present only at the operation's end.
    pub elapsed_ns: Option<u64>,
}

/// The per-trigger cache. An adapter can keep one per thread so a trigger allocates nothing
/// for it; [`Evaluator::new`] clears it first. Call [`Self::clear`] at the end of a callback,
/// because the captured values aren't charged anywhere and shouldn't outlive it.
#[derive(Debug, Default)]
pub struct TriggerScratch {
    reads: Vec<Option<RawRead>>,
    fields: Vec<Option<FieldValue>>,
}

impl TriggerScratch {
    /// Releases every cached value and keeps the allocation.
    pub fn clear(&mut self) {
        self.reads.clear();
        self.fields.clear();
    }

    /// True from [`Self::clear`] until the next [`Evaluator::new`], so nothing can be held.
    pub fn is_empty(&self) -> bool {
        self.reads.is_empty() && self.fields.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ActionOutcome {
    /// Eligible. Read its `uses` and `requires` with [`Evaluator::field`].
    Run,
    Filtered,
    ConditionUnavailable(ValueIssue),
    /// A required field has no value. Other actions are unaffected.
    Suppressed {
        field: FieldId,
        issue: ValueIssue,
    },
    /// A counter or histogram measurement that is negative.
    InvalidMeasurement,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RuleOutcome {
    Filtered,
    ConditionUnavailable(ValueIssue),
    Evaluated(Vec<ActionOutcome>),
}

pub struct Evaluator<'a, A: ObjectAccess> {
    plan: &'a TriggerPlan,
    access: &'a mut A,
    inputs: TriggerInputs<'a>,
    limits: &'a ReadLimits,
    scratch: &'a mut TriggerScratch,
    faults: u32,
}

impl<'a, A: ObjectAccess> Evaluator<'a, A> {
    pub fn new(
        plan: &'a TriggerPlan,
        access: &'a mut A,
        inputs: TriggerInputs<'a>,
        limits: &'a ReadLimits,
        scratch: &'a mut TriggerScratch,
    ) -> Self {
        scratch.reads.clear();
        scratch.reads.resize_with(plan.reads().len(), || None);
        scratch.fields.clear();
        scratch.fields.resize_with(plan.fields().len(), || None);
        Self {
            plan,
            access,
            inputs,
            limits,
            scratch,
            faults: 0,
        }
    }

    /// Adapter faults so far, counted apart from unusable values.
    pub fn faults(&self) -> u32 {
        self.faults
    }

    /// Whether this trigger may do anything at all. No gate is true.
    pub fn gate(&mut self) -> Truth {
        let plan = self.plan;
        plan.gate().map_or(Truth::True, |gate| self.test(gate))
    }

    /// Decides every rule of the trigger, in order. One rule's failure never affects another.
    pub fn run_rules(&mut self) -> Vec<RuleOutcome> {
        let plan = self.plan;
        plan.rules()
            .iter()
            .map(|rule| self.run_rule(rule))
            .collect()
    }

    fn run_rule(&mut self, rule: &RulePlan) -> RuleOutcome {
        let gate = rule
            .when
            .as_ref()
            .map_or(Truth::True, |when| self.test(when));
        match gate {
            Truth::True => {
                RuleOutcome::Evaluated(rule.actions.iter().map(|a| self.run_action(a)).collect())
            }
            Truth::False => RuleOutcome::Filtered,
            Truth::Unavailable(issue) => RuleOutcome::ConditionUnavailable(issue),
        }
    }

    fn run_action(&mut self, action: &ActionPlan) -> ActionOutcome {
        let gate = action
            .when
            .as_ref()
            .map_or(Truth::True, |when| self.test(when));
        match gate {
            Truth::True => {}
            Truth::False => return ActionOutcome::Filtered,
            Truth::Unavailable(issue) => return ActionOutcome::ConditionUnavailable(issue),
        }
        for id in action.requires.iter() {
            if let Some(issue) = self.field(*id).issue() {
                return ActionOutcome::Suppressed { field: *id, issue };
            }
        }
        if let Some(operand) = &action.nonnegative {
            if self.ready_operand(operand).is_err() {
                return ActionOutcome::InvalidMeasurement;
            }
            if matches!(self.operand_value(operand), Some(value) if is_negative(value)) {
                return ActionOutcome::InvalidMeasurement;
            }
        }
        for id in action.uses.iter() {
            self.ensure_field(*id);
        }
        ActionOutcome::Run
    }

    /// The field's value, computing it on first use. A plan can't name a field it doesn't
    /// hold, so the fallback is never expected to be reached.
    pub fn field(&mut self, id: FieldId) -> &FieldValue {
        self.ensure_field(id);
        self.cached_field(id).unwrap_or(&BLOCKED_FIELD)
    }

    /// Evaluates a condition against this trigger, reading only what it needs. The condition
    /// must belong to this trigger's plan: one from elsewhere hasn't had its references, depth
    /// or operation count checked.
    pub fn test(&mut self, condition: &Condition) -> Truth {
        match condition {
            Condition::Compare { op, left, right } => self.compare(*op, left, right),
            Condition::And(items) => {
                for item in items.iter() {
                    match self.test(item) {
                        Truth::True => {}
                        stop => return stop,
                    }
                }
                Truth::True
            }
            Condition::Or(items) => {
                for item in items.iter() {
                    match self.test(item) {
                        Truth::False => {}
                        stop => return stop,
                    }
                }
                Truth::False
            }
            Condition::Not(item) => self.test(item).not(),
            Condition::Present(state) => self.present(*state),
            Condition::IsNull(state) => self.is_null(*state),
        }
    }

    /// Copies a start plan's fields into owned slots, whatever each one's state. This evaluator
    /// must have been built with `plan.trigger()`, because slots name fields of that trigger.
    pub fn snapshot(&mut self, plan: &StartPlan) -> StartSlots {
        let values = plan
            .slots()
            .iter()
            .map(|id| self.field(*id).clone())
            .collect();
        StartSlots::new(values)
    }

    fn compare(&mut self, op: CompareOp, left: &Operand, right: &Operand) -> Truth {
        if let Some(truth) = self.unequal_by_length(op, left, right) {
            return truth;
        }
        // A needed unusable input stops the condition here, so the right side isn't read.
        if let Err(issue) = self.ready_operand(left) {
            return Truth::Unavailable(issue);
        }
        if let Err(issue) = self.ready_operand(right) {
            return Truth::Unavailable(issue);
        }
        match (self.operand_value(left), self.operand_value(right)) {
            (Some(left), Some(right)) => compare_values(op, left, right),
            _ => Truth::Unavailable(ValueIssue::BlockedRead),
        }
    }

    /// `==` or `!=` between a string over the read limit and a usable string: every usable string
    /// (a read, a saved start value, a literal) is within the limit and the long one is past it,
    /// so they differ, and the rest of the long one is never needed. `None` for anything else,
    /// decided as before. The right side is read once the left is a usable string or a long one;
    /// for a long left side that is one read `compare` would not make, needed to decide.
    fn unequal_by_length(
        &mut self,
        op: CompareOp,
        left: &Operand,
        right: &Operand,
    ) -> Option<Truth> {
        let unequal = match op {
            CompareOp::Eq => Truth::False,
            CompareOp::Ne => Truth::True,
            CompareOp::Gt | CompareOp::Ge | CompareOp::Lt | CompareOp::Le => return None,
        };
        let decided = if self.is_long_text(left) {
            self.is_text(right)
        } else {
            self.is_text(left) && self.is_long_text(right)
        };
        decided.then_some(unequal)
    }

    /// Whether the operand is a string field over the read limit.
    fn is_long_text(&mut self, operand: &Operand) -> bool {
        match operand {
            Operand::Literal(_) => false,
            Operand::Field(id) => self.field(*id).long_text().is_some(),
        }
    }

    /// Whether the operand is a usable string: a literal or a field's value.
    fn is_text(&mut self, operand: &Operand) -> bool {
        match operand {
            Operand::Literal(value) => matches!(value, SafeValue::Str(_)),
            Operand::Field(id) => matches!(self.field(*id).value(), Some(SafeValue::Str(_))),
        }
    }

    fn ready_operand(&mut self, operand: &Operand) -> Result<(), ValueIssue> {
        match operand {
            Operand::Literal(_) => Ok(()),
            Operand::Field(id) => self.field(*id).issue().map_or(Ok(()), Err),
        }
    }

    fn operand_value<'s>(&'s self, operand: &'s Operand) -> Option<&'s SafeValue> {
        match operand {
            Operand::Literal(value) => Some(value),
            Operand::Field(id) => self.cached_field(*id).and_then(FieldValue::value),
        }
    }

    /// True for a safely established value, including null. False for a safely established
    /// missing path. Unavailable when inspection couldn't finish.
    fn present(&mut self, state: StateOperand) -> Truth {
        let (presence, issue) = self.state_of(state);
        match presence {
            Presence::Present => Truth::True,
            Presence::Absent => Truth::False,
            Presence::Unknown => Truth::Unavailable(issue.unwrap_or(ValueIssue::BlockedRead)),
        }
    }

    /// True for null, false for a known non-null value, unavailable for a missing or
    /// uninspectable path. A `Null` issue alone isn't enough: a conditional field whose guard
    /// read `None` carries that issue with unknown presence, and it never held a null itself.
    fn is_null(&mut self, state: StateOperand) -> Truth {
        let (presence, issue) = self.state_of(state);
        if presence == Presence::Present && issue == Some(ValueIssue::Null) {
            return Truth::True;
        }
        match presence {
            Presence::Present => Truth::False,
            Presence::Absent => Truth::Unavailable(issue.unwrap_or(ValueIssue::Missing)),
            Presence::Unknown => Truth::Unavailable(issue.unwrap_or(ValueIssue::BlockedRead)),
        }
    }

    fn state_of(&mut self, state: StateOperand) -> (Presence, Option<ValueIssue>) {
        match state {
            StateOperand::Field(id) => {
                let field = self.field(id);
                (field.presence(), field.issue())
            }
            StateOperand::Path(id) => {
                let read = self.read(id);
                (read.presence(), read.issue())
            }
        }
    }

    fn ensure_field(&mut self, id: FieldId) {
        if self.cached_field(id).is_some() {
            return;
        }
        let plan = self.plan;
        let Some(field) = plan.fields().get(usize::from(id.0)) else {
            self.faults = self.faults.saturating_add(1);
            return;
        };
        let value = self.eval_expr(&field.read, field.ty);
        if let Some(slot) = self.scratch.fields.get_mut(usize::from(id.0)) {
            *slot = Some(value);
        }
    }

    /// A value already read for a gate or action, without forcing an otherwise unused read.
    pub fn cached_field(&self, id: FieldId) -> Option<&FieldValue> {
        self.scratch
            .fields
            .get(usize::from(id.0))
            .and_then(Option::as_ref)
    }

    fn eval_expr(&mut self, expr: &ReadExpr, ty: crate::value::ScalarType) -> FieldValue {
        match expr {
            ReadExpr::Path(id) => self.read(*id).project(ty),
            ReadExpr::Literal(value) => FieldValue::valid(value.clone()),
            ReadExpr::If(choice) => match self.test(&choice.when) {
                Truth::True => self.eval_expr(&choice.then, ty),
                Truth::False => self.eval_expr(&choice.otherwise, ty),
                Truth::Unavailable(issue) => FieldValue::unusable(issue, Presence::Unknown),
            },
        }
    }

    fn read(&mut self, id: ReadId) -> &RawRead {
        let index = usize::from(id.0);
        let cached = self
            .scratch
            .reads
            .get(index)
            .is_some_and(|slot| slot.is_some());
        if !cached {
            let plan = self.plan;
            let read = match plan.reads().get(index) {
                Some(path) => read_path(
                    path,
                    &mut *self.access,
                    &self.inputs,
                    self.limits,
                    &mut self.faults,
                ),
                None => {
                    self.faults = self.faults.saturating_add(1);
                    BLOCKED_READ
                }
            };
            if let Some(slot) = self.scratch.reads.get_mut(index) {
                *slot = Some(read);
            }
        }
        self.scratch
            .reads
            .get(index)
            .and_then(Option::as_ref)
            .unwrap_or(&BLOCKED_READ)
    }
}

const BLOCKED_READ: RawRead = RawRead::Unusable {
    issue: ValueIssue::BlockedRead,
    presence: Presence::Unknown,
};

static BLOCKED_FIELD: FieldValue = FieldValue::blocked();

fn is_negative(value: &SafeValue) -> bool {
    match value {
        SafeValue::Int(value) => *value < 0,
        SafeValue::Float(value) => value.get() < 0.0,
        SafeValue::Bool(_) | SafeValue::Str(_) => false,
    }
}

/// Integers and floats compare by exact numeric value. Ordering is numeric only; bools and
/// strings support equality. Other pairs are unavailable, never false.
fn compare_values(op: CompareOp, left: &SafeValue, right: &SafeValue) -> Truth {
    use std::cmp::Ordering;

    let ordering = match (left, right) {
        (SafeValue::Int(left), SafeValue::Int(right)) => Some(left.cmp(right)),
        (SafeValue::Float(left), SafeValue::Float(right)) => left.partial_cmp(right),
        (SafeValue::Int(left), SafeValue::Float(right)) => {
            Some(compare_int_float(*left, right.get()))
        }
        (SafeValue::Float(left), SafeValue::Int(right)) => {
            Some(compare_int_float(*right, left.get()).reverse())
        }
        (SafeValue::Bool(left), SafeValue::Bool(right)) => return equality_only(op, left == right),
        (SafeValue::Str(left), SafeValue::Str(right)) => return equality_only(op, left == right),
        _ => return Truth::Unavailable(ValueIssue::TypeMismatch),
    };
    let Some(ordering) = ordering else {
        return Truth::Unavailable(ValueIssue::TypeMismatch);
    };
    truth(match op {
        CompareOp::Eq => ordering == Ordering::Equal,
        CompareOp::Ne => ordering != Ordering::Equal,
        CompareOp::Gt => ordering == Ordering::Greater,
        CompareOp::Ge => ordering != Ordering::Less,
        CompareOp::Lt => ordering == Ordering::Less,
        CompareOp::Le => ordering != Ordering::Greater,
    })
}

/// Compare by numeric value without rounding an i64 through binary64. The float is finite.
fn compare_int_float(integer: i64, number: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if number < i64::MIN as f64 {
        return Ordering::Greater;
    }
    // i64::MAX rounds up to 2^63, the exclusive upper bound for a safe truncation.
    if number >= 9_223_372_036_854_775_808.0 {
        return Ordering::Less;
    }
    match integer.cmp(&(number as i64)) {
        Ordering::Equal if number.fract() > 0.0 => Ordering::Less,
        Ordering::Equal if number.fract() < 0.0 => Ordering::Greater,
        order => order,
    }
}

fn equality_only(op: CompareOp, equal: bool) -> Truth {
    match op {
        CompareOp::Eq => truth(equal),
        CompareOp::Ne => truth(!equal),
        CompareOp::Gt | CompareOp::Ge | CompareOp::Lt | CompareOp::Le => {
            Truth::Unavailable(ValueIssue::TypeMismatch)
        }
    }
}

fn truth(value: bool) -> Truth {
    if value {
        Truth::True
    } else {
        Truth::False
    }
}
