//! Validated, signal-neutral plans consumed by physical boundary hooks. No application objects.
#![forbid(unsafe_code)]

use std::collections::HashMap;

use struct_capture_core::{
    ActionOutcome, ActionPlan, Evaluator, ExceptionField, FieldId, FieldPlan, FieldValue,
    ObjectAccess, ObservationPlan, ReadExpr, ReadId, ReadLimits, ReadPath, Root, RuleOutcome,
    RulePlan, ScalarType, StartPlan, StartSlots, Step, TriggerInputs, TriggerPlan, TriggerScratch,
    Truth,
};

/// One prepared read of the internal seam: field name, root, steps and type.
pub type RawRead = (String, String, Vec<(String, String)>, String);
/// One trigger of the internal seam: its event and its reads.
pub type RawTrigger = (String, Vec<RawRead>);

#[derive(Clone, Copy, PartialEq)]
pub enum Event {
    Enter,
    Return,
    Unwind,
    Except,
    Before,
    After,
    Location,
}
impl Event {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "enter" => Ok(Self::Enter),
            "return" => Ok(Self::Return),
            "unwind" => Ok(Self::Unwind),
            "except" => Ok(Self::Except),
            "before" => Ok(Self::Before),
            "after" => Ok(Self::After),
            "location" => Ok(Self::Location),
            _ => Err("unsupported_capability"),
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::Return => "return",
            Self::Unwind => "unwind",
            Self::Except => "except",
            Self::Before => "before",
            Self::After => "after",
            Self::Location => "location",
        }
    }
}

#[derive(Clone)]
pub struct LocalRead {
    pub name: String,
    pub parameter: bool,
}

#[derive(Clone)]
pub struct Trigger {
    pub event: Event,
    pub names: Vec<String>,
    pub plan: TriggerPlan,
    /// Rule, then action, in the exact same order as the validated plan.
    pub action_paths: Vec<Vec<String>>,
}

/// Immutable validated read/condition/action plans, with local names still unbound. The SIL
/// lowering layer can construct this same type without changing physical-hook registration.
#[derive(Clone)]
pub struct BoundaryPlan {
    pub module: String,
    pub symbol: String,
    pub locals: Vec<LocalRead>,
    pub triggers: Vec<Trigger>,
    pub start: Option<StartPlan>,
    pub creates_span: bool,
    /// Whether any output is an event. A pair with none, or whose events all have native
    /// layouts, never needs the Python consumer: spans, span updates and metrics are always
    /// captured natively.
    pub has_events: bool,
    pub interior: Option<String>,
}

impl BoundaryPlan {
    pub fn storage_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            .saturating_add(self.interior.as_ref().map_or(0, String::capacity))
            .saturating_add(self.module.capacity())
            .saturating_add(self.symbol.capacity())
            .saturating_add(
                self.locals
                    .capacity()
                    .saturating_mul(std::mem::size_of::<LocalRead>()),
            )
            .saturating_add(
                self.triggers
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Trigger>()),
            );
        for local in &self.locals {
            bytes = bytes.saturating_add(local.name.capacity());
        }
        for trigger in &self.triggers {
            bytes = bytes
                .saturating_add(trigger.plan.heap_bytes())
                .saturating_add(
                    trigger
                        .names
                        .capacity()
                        .saturating_mul(std::mem::size_of::<String>()),
                )
                .saturating_add(
                    trigger
                        .action_paths
                        .capacity()
                        .saturating_mul(std::mem::size_of::<Vec<String>>()),
                );
            for name in &trigger.names {
                bytes = bytes.saturating_add(name.capacity());
            }
            for paths in &trigger.action_paths {
                bytes = bytes.saturating_add(
                    paths
                        .capacity()
                        .saturating_mul(std::mem::size_of::<String>()),
                );
                for path in paths {
                    bytes = bytes.saturating_add(path.capacity());
                }
            }
        }
        if let Some(start) = &self.start {
            bytes = bytes
                .saturating_add(start.trigger().heap_bytes())
                .saturating_add(std::mem::size_of_val(start.slots()));
        }
        bytes
    }

    pub fn checked(
        module: String,
        symbol: String,
        locals: Vec<LocalRead>,
        triggers: Vec<Trigger>,
    ) -> Result<Self, &'static str> {
        if triggers.is_empty() || triggers.len() > 3 {
            return Err("invalid_plan");
        }
        for (i, trigger) in triggers.iter().enumerate() {
            if triggers.iter().take(i).any(|t| t.event == trigger.event)
                || trigger.names.len() != trigger.plan.fields().len()
                || trigger.action_paths.len() != trigger.plan.rules().len()
                || trigger
                    .action_paths
                    .iter()
                    .zip(trigger.plan.rules())
                    .any(|(paths, rule)| paths.len() != rule.actions.len())
            {
                return Err("invalid_plan");
            }
        }
        let limits = ReadLimits::default();
        ObservationPlan::new(
            None,
            triggers
                .iter()
                .filter(|t| t.event == Event::Enter)
                .map(|t| t.plan.clone())
                .collect(),
            triggers
                .iter()
                .filter(|t| t.event != Event::Enter)
                .map(|t| t.plan.clone())
                .collect(),
            &limits,
        )
        .map_err(|_| "invalid_plan")?;
        let has_events = triggers
            .iter()
            .flat_map(|trigger| trigger.action_paths.iter().flatten())
            .any(|path| crate::event_layout::is_event_path(path));
        Ok(Self {
            module,
            symbol,
            locals,
            triggers,
            start: None,
            creates_span: false,
            has_events,
            interior: None,
        })
    }

    pub fn paired(
        module: String,
        symbol: String,
        locals: Vec<LocalRead>,
        triggers: Vec<Trigger>,
        saved: Vec<FieldId>,
        creates_span: bool,
    ) -> Result<Self, &'static str> {
        let first = triggers.first().ok_or("invalid_plan")?;
        let start = StartPlan::new(first.plan.clone(), saved).map_err(|_| "invalid_plan")?;
        ObservationPlan::new(
            Some(start.clone()),
            Vec::new(),
            triggers.iter().skip(1).map(|t| t.plan.clone()).collect(),
            &ReadLimits::default(),
        )
        .map_err(crate::plan_lowering::plan_error)?;
        let has_events = triggers
            .iter()
            .flat_map(|trigger| trigger.action_paths.iter().flatten())
            .any(|path| crate::event_layout::is_event_path(path));
        Ok(Self {
            module,
            symbol,
            locals,
            triggers,
            has_events,
            start: Some(start),
            creates_span,
            interior: None,
        })
    }
}

impl BoundaryPlan {
    /// The internal prepared-read seam, not an authored SIL parser: every requested field is used
    /// by a single capture action. Full SIL lowering supplies conditions and action paths
    /// separately. An error is the refusal reason.
    pub fn from_reads(
        module: String,
        symbol: String,
        raw: Vec<RawTrigger>,
    ) -> Result<Self, &'static str> {
        let limits = ReadLimits::default();
        if raw.len() > 3 {
            return Err("invalid_plan");
        }
        let mut locals = Vec::new();
        let mut local_ids: HashMap<String, u32> = HashMap::new();
        let mut triggers = Vec::new();
        for (event, fields) in raw {
            let event = Event::parse(&event)?;
            if !matches!(event, Event::Enter | Event::Return | Event::Unwind) {
                return Err("unsupported_capability");
            }
            if fields.len() > limits.max_fields {
                return Err("invalid_plan");
            }
            let mut names = Vec::new();
            let mut reads = Vec::new();
            let mut plans = Vec::new();
            for (name, root, path, ty) in fields {
                if name.len() > limits.max_string_bytes || names.contains(&name) {
                    return Err("invalid_plan");
                }
                let root = if let Some(name) = root
                    .strip_prefix("args:")
                    .or_else(|| root.strip_prefix("locals:"))
                {
                    let slot = if let Some(slot) = local_ids.get(&root) {
                        *slot
                    } else {
                        let slot = u32::try_from(locals.len()).map_err(|_| "invalid_plan")?;
                        locals.push(LocalRead {
                            name: name.to_owned(),
                            parameter: root.starts_with("args:"),
                        });
                        local_ids.insert(root, slot);
                        slot
                    };
                    Root::Binding(slot)
                } else {
                    match (root.as_str(), event) {
                        ("result", Event::Return) => Root::Result,
                        ("exception.type", Event::Unwind) => Root::Exception(ExceptionField::Type),
                        ("exception.message", Event::Unwind) => {
                            Root::Exception(ExceptionField::Message)
                        }
                        ("exception.stacktrace", Event::Unwind) => {
                            Root::Exception(ExceptionField::Stacktrace)
                        }
                        ("exception.is_cancellation", Event::Unwind) => {
                            Root::Exception(ExceptionField::IsCancellation)
                        }
                        _ => return Err("unsupported_capability"),
                    }
                };
                let steps = path
                    .into_iter()
                    .map(|(kind, name)| match kind.as_str() {
                        "key" => Ok(Step::Key(name.into_boxed_str())),
                        "field" => Ok(Step::Stored(name.into_boxed_str())),
                        _ => Err("invalid_plan"),
                    })
                    .collect::<Result<Box<[_]>, &'static str>>()?;
                let read = ReadPath { root, steps };
                let id = match reads.iter().position(|existing| existing == &read) {
                    Some(id) => id,
                    None => {
                        let id = reads.len();
                        reads.push(read);
                        id
                    }
                };
                let ty = match ty.as_str() {
                    "bool" => ScalarType::Bool,
                    "int" => ScalarType::Int,
                    "float" => ScalarType::Float,
                    "str" => ScalarType::String,
                    _ => return Err("invalid_plan"),
                };
                plans.push(FieldPlan {
                    read: ReadExpr::Path(ReadId(u16::try_from(id).map_err(|_| "invalid_plan")?)),
                    ty,
                });
                names.push(name);
            }
            let uses = (0..plans.len())
                .map(|i| u16::try_from(i).map(FieldId).map_err(|_| "invalid_plan"))
                .collect::<Result<Box<[_]>, &'static str>>()?;
            let rule = RulePlan {
                when: None,
                actions: vec![ActionPlan {
                    uses,
                    ..ActionPlan::default()
                }]
                .into_boxed_slice(),
            };
            let plan = TriggerPlan::new(reads, plans, None, vec![rule], &limits)
                .map_err(|_| "invalid_plan")?;
            triggers.push(Trigger {
                event,
                names,
                plan,
                action_paths: vec![vec!["/capture".to_owned()]],
            });
        }
        Self::checked(module, symbol, locals, triggers)
    }
}

// ------------------------------------------------------------------- one trigger's evaluation

/// One action's outcome as a capture reports it: its path, its state (`run`, `filtered`,
/// `condition_unavailable`, `invalid_measurement` or `suppressed`), the issue behind it, and for
/// `suppressed` the field that suppressed it.
pub type ActionDecision = (String, &'static str, Option<&'static str>, Option<String>);

/// One trigger's captured fields and action outcomes, however a runtime holds them: what span and
/// metric outputs read after the evaluation.
pub trait CaptureView {
    fn fields(&self) -> &[(String, FieldValue)];
    fn actions(&self) -> &[ActionDecision];
}

/// A capture view over borrowed slices.
pub struct Captured<'a> {
    pub actions: &'a [ActionDecision],
    pub fields: &'a [(String, FieldValue)],
}

impl CaptureView for Captured<'_> {
    fn fields(&self) -> &[(String, FieldValue)] {
        self.fields
    }

    fn actions(&self) -> &[ActionDecision] {
        self.actions
    }
}

impl CaptureView for TriggerOutcome {
    fn fields(&self) -> &[(String, FieldValue)] {
        &self.fields
    }

    fn actions(&self) -> &[ActionDecision] {
        &self.actions
    }
}

/// What evaluating one trigger produced: owned values only, nothing of the application's.
pub struct TriggerOutcome {
    pub gate: Truth,
    pub actions: Vec<ActionDecision>,
    /// Each field the evaluation computed, by its captured name.
    pub fields: Vec<(String, FieldValue)>,
    pub faults: u32,
    /// The start values to save, when the gate passed at a paired definition's `enter`.
    pub saved: Option<StartSlots>,
}

/// Evaluates `trigger` of `plan` over one execution point's values, through `access`: the gate,
/// then (only when it passes) the rules, and at `enter` the start snapshot. Every runtime's hook
/// calls this between its own setup and its outputs, so a CPython and a Node capture decide the
/// same way. `access` must answer without running application code.
pub fn evaluate_trigger<A: ObjectAccess>(
    plan: &BoundaryPlan,
    trigger: &Trigger,
    access: &mut A,
    inputs: TriggerInputs<'_>,
) -> TriggerOutcome {
    let mut scratch = TriggerScratch::default();
    let limits = ReadLimits::default();
    let mut evaluator = Evaluator::new(&trigger.plan, access, inputs, &limits, &mut scratch);
    let gate = evaluator.gate();
    let outcomes = if gate == Truth::True {
        evaluator.run_rules()
    } else {
        Vec::new()
    };
    let saved = if gate == Truth::True && trigger.event == Event::Enter {
        plan.start.as_ref().map(|start| evaluator.snapshot(start))
    } else {
        None
    };
    let actions = decisions(trigger, outcomes);
    let fields = trigger
        .names
        .iter()
        .enumerate()
        .filter_map(|(i, name)| {
            let id = u16::try_from(i).ok()?;
            evaluator
                .cached_field(FieldId(id))
                .map(|value| (name.clone(), value.clone()))
        })
        .collect();
    TriggerOutcome {
        gate,
        actions,
        fields,
        faults: evaluator.faults(),
        saved,
    }
}

fn decisions(trigger: &Trigger, outcomes: Vec<RuleOutcome>) -> Vec<ActionDecision> {
    let mut decisions = Vec::new();
    for (paths, outcome) in trigger.action_paths.iter().zip(outcomes) {
        match outcome {
            RuleOutcome::Filtered => {
                decisions.extend(paths.iter().map(|p| (p.clone(), "filtered", None, None)))
            }
            RuleOutcome::ConditionUnavailable(issue) => decisions.extend(paths.iter().map(|p| {
                (
                    p.clone(),
                    "condition_unavailable",
                    Some(issue.as_str()),
                    None,
                )
            })),
            RuleOutcome::Evaluated(actions) => {
                for (path, action) in paths.iter().zip(actions) {
                    let (state, issue, field) = match action {
                        ActionOutcome::Run => ("run", None, None),
                        ActionOutcome::Filtered => ("filtered", None, None),
                        ActionOutcome::ConditionUnavailable(issue) => {
                            ("condition_unavailable", Some(issue.as_str()), None)
                        }
                        ActionOutcome::InvalidMeasurement => ("invalid_measurement", None, None),
                        ActionOutcome::Suppressed { field, issue } => (
                            "suppressed",
                            Some(issue.as_str()),
                            trigger.names.get(usize::from(field.0)).cloned(),
                        ),
                    };
                    decisions.push((path.clone(), state, issue, field));
                }
            }
        }
    }
    decisions
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[test]
    fn embedded_trigger_and_start_storage_counts_each_inline_struct_once() {
        let trigger = TriggerPlan::new(
            vec![ReadPath {
                root: Root::Binding(0),
                steps: vec![Step::Key("payload".into())].into_boxed_slice(),
            }],
            vec![],
            None,
            vec![],
            &ReadLimits::default(),
        )
        .unwrap();
        let heap = std::mem::size_of::<ReadPath>() + std::mem::size_of::<Step>() + 7;
        // A standalone core plan still owns its inline struct as well as its heap.
        assert_eq!(
            trigger.storage_bytes(),
            std::mem::size_of::<TriggerPlan>() + heap
        );
        let plan = BoundaryPlan {
            module: String::new(),
            symbol: String::new(),
            locals: vec![],
            triggers: vec![Trigger {
                event: Event::Enter,
                names: vec![],
                plan: trigger.clone(),
                action_paths: vec![],
            }],
            start: Some(StartPlan::new(trigger, vec![]).unwrap()),
            creates_span: false,
            has_events: false,
            interior: None,
        };
        assert_eq!(
            plan.storage_bytes(),
            std::mem::size_of::<BoundaryPlan>()
                + plan.triggers.capacity() * std::mem::size_of::<Trigger>()
                + 2 * heap
        );
    }
}
