//! Runs the real capture core end to end against a simulated interpreter, in release mode, and
//! exits nonzero if anything differs from what's expected. The CPython adapter has its own
//! real-object tests. Only `Interpreter` below is simulated here, and it fakes what CPython would
//! hold, not what the core decides.
//!
//! ```bash
//! cargo run -p struct-capture-core --example capture_walkthrough --release --locked
//! ```
//!
//! The scenario is the `query.count` observation from `contracts/sil`: save `limit` at
//! entry, then at return emit an event, count the return, and record `total` when complete.

use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use struct_capture_core::{
    check_expiry, ActionOutcome, ActionPlan, AdmissionRefusal, CaptureFault, CleanupObligation,
    CommitRefusal, CompareOp, Condition, DictCursor, DictEntry, ElapsedClock, Evaluator,
    ExceptionField, ExceptionValue, ExpiryDeadline, ExpiryStatus, FieldId, FieldPlan, IfRead,
    InvocationTable, KeyClass, MonotonicClock, ObjectAccess, ObjectClass, ObjectRoot, Operand,
    Presence, ReadExpr, ReadId, ReadLimits, ReadPath, Root, RootLookup, RuleOutcome, RulePlan,
    SafeValue, ScalarType, StartPlan, StartSlotId, StartSlots, StateOperand, Step, StoredField,
    StringRead, SuspendAwareClock, TerminalOutcome, TrackingLimits, TriggerInputs, TriggerPlan,
    TriggerScratch, Truth, ValueIssue,
};

/// What the application holds, as CPython would classify it.
enum Node {
    None,
    Bool(bool),
    Int(i64),
    Str(String),
    Dict(Vec<(KeyClass, usize, usize)>),
    /// A class with a property: reading it through `obj.total` would run customer code.
    ObjectWithGetter,
}

#[derive(Default)]
struct Interpreter {
    nodes: Vec<Node>,
    limit_arg: Option<usize>,
    result: Option<usize>,
    /// Roots read. A stop that wins must add nothing to this.
    object_reads: usize,
    /// Attempts to do what would run customer code here. Must stay zero.
    dispatches: usize,
    /// Fails every root read, as a bug in the real adapter would.
    faulty: bool,
}

impl Interpreter {
    fn add(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn dict(&mut self, entries: Vec<(&str, usize)>) -> usize {
        let built = entries
            .into_iter()
            .map(|(key, value)| (KeyClass::ExactStr, self.add(Node::Str(key.into())), value))
            .collect();
        self.add(Node::Dict(built))
    }

    /// `query.count(limit=100)` about to return `result`.
    fn call(limit: i64, result: impl FnOnce(&mut Self) -> usize) -> Self {
        let mut interpreter = Self::default();
        interpreter.limit_arg = Some(interpreter.add(Node::Int(limit)));
        interpreter.result = Some(result(&mut interpreter));
        interpreter
    }
}

impl ObjectAccess for Interpreter {
    type Object = usize;

    fn root(&mut self, root: ObjectRoot) -> Result<RootLookup<usize>, CaptureFault> {
        if self.faulty {
            return Err(CaptureFault);
        }
        self.object_reads += 1;
        let found = match root {
            ObjectRoot::Binding(0) => self.limit_arg,
            ObjectRoot::Binding(_) => None,
            ObjectRoot::Result => self.result,
        };
        Ok(found.map_or(RootLookup::Unbound, RootLookup::Object))
    }

    fn classify(&mut self, object: usize) -> Result<ObjectClass, CaptureFault> {
        Ok(match self.nodes.get(object).ok_or(CaptureFault)? {
            Node::None => ObjectClass::None,
            Node::Bool(value) => ObjectClass::Bool(*value),
            Node::Int(value) => ObjectClass::Int(*value),
            Node::Str(_) => ObjectClass::Str,
            Node::Dict(entries) => ObjectClass::Dict { len: entries.len() },
            Node::ObjectWithGetter => ObjectClass::Other,
        })
    }

    fn string(&mut self, object: usize, max_bytes: usize) -> Result<StringRead<'_>, CaptureFault> {
        match self.nodes.get(object) {
            Some(Node::Str(text)) if text.len() > max_bytes => Ok(StringRead::TooLong(
                &text[..text.floor_char_boundary(max_bytes)],
            )),
            Some(Node::Str(text)) => Ok(StringRead::Utf8(text)),
            _ => Err(CaptureFault),
        }
    }

    fn dict_next(
        &mut self,
        dict: usize,
        cursor: &mut DictCursor,
    ) -> Result<Option<DictEntry<usize>>, CaptureFault> {
        let Some(Node::Dict(entries)) = self.nodes.get(dict) else {
            return Err(CaptureFault);
        };
        let entry = entries.get(cursor.0).copied();
        cursor.0 += 1;
        Ok(entry.map(|(key_class, key, value)| DictEntry {
            key,
            key_class,
            value,
        }))
    }

    fn key_equals(&mut self, key: usize, literal: &str) -> Result<bool, CaptureFault> {
        match self.nodes.get(key) {
            Some(Node::Str(text)) => Ok(text == literal),
            // Comparing anything else would run its `__eq__`.
            _ => {
                self.dispatches += 1;
                Err(CaptureFault)
            }
        }
    }

    fn stored_field(
        &mut self,
        _object: usize,
        _name: &str,
        _max_entries: usize,
    ) -> Result<StoredField<usize>, CaptureFault> {
        Ok(StoredField::Blocked)
    }

    fn exception(
        &mut self,
        _field: ExceptionField,
        _max_bytes: usize,
    ) -> Result<ExceptionValue<'_>, CaptureFault> {
        Ok(ExceptionValue::Unavailable)
    }
}

const TOTAL: FieldId = FieldId(0);
const COMPLETE: FieldId = FieldId(1);
const SAVED_LIMIT: FieldId = FieldId(2);
const DURATION: FieldId = FieldId(3);

/// Which of `event`, `counter` and `histogram` ran.
const EVENT: usize = 0;
const COUNTER: usize = 1;
const HISTOGRAM: usize = 2;

fn result_key(name: &str) -> ReadPath {
    ReadPath {
        root: Root::Result,
        steps: vec![Step::Key(name.into())].into(),
    }
}

fn field(read: u16, ty: ScalarType) -> FieldPlan {
    FieldPlan {
        read: ReadExpr::Path(ReadId(read)),
        ty,
    }
}

fn start_plan(limits: &ReadLimits) -> StartPlan {
    let limit = ReadPath {
        root: Root::Binding(0),
        steps: vec![].into(),
    };
    let positive_limit = Condition::Compare {
        op: CompareOp::Gt,
        left: Operand::Field(FieldId(0)),
        right: Operand::Literal(SafeValue::Int(0)),
    };
    let trigger = TriggerPlan::new(
        vec![limit],
        vec![field(0, ScalarType::Int)],
        Some(positive_limit),
        vec![],
        limits,
    )
    .expect("the start plan is within limits");
    StartPlan::new(trigger, vec![FieldId(0)]).expect("the saved field exists")
}

fn return_plan(limits: &ReadLimits) -> TriggerPlan {
    let saved = ReadPath {
        root: Root::Start(StartSlotId(0)),
        steps: vec![].into(),
    };
    let duration = ReadPath {
        root: Root::DurationS,
        steps: vec![].into(),
    };
    let event = ActionPlan {
        uses: vec![TOTAL, COMPLETE, SAVED_LIMIT, DURATION].into(),
        ..ActionPlan::default()
    };
    let counter = ActionPlan {
        nonnegative: Some(Operand::Literal(SafeValue::Int(1))),
        ..ActionPlan::default()
    };
    let histogram = ActionPlan {
        when: Some(Condition::Compare {
            op: CompareOp::Eq,
            left: Operand::Field(COMPLETE),
            right: Operand::Literal(SafeValue::Bool(true)),
        }),
        requires: vec![TOTAL].into(),
        nonnegative: Some(Operand::Field(TOTAL)),
        ..ActionPlan::default()
    };
    TriggerPlan::new(
        vec![result_key("total"), result_key("complete"), saved, duration],
        vec![
            field(0, ScalarType::Int),
            field(1, ScalarType::Bool),
            field(2, ScalarType::Int),
            field(3, ScalarType::Float),
        ],
        None,
        vec![RulePlan {
            when: None,
            actions: vec![event, counter, histogram].into(),
        }],
        limits,
    )
    .expect("the return plan is within limits")
}

/// A name, the state expected for `total`, and what `result['total']` holds.
type TotalCase = (&'static str, ValueIssue, fn(&mut Interpreter) -> usize);

/// Everything the output adapter would get from one call.
struct Emitted {
    actions: Vec<ActionOutcome>,
    total: Option<SafeValue>,
    total_state: Option<ValueIssue>,
    saved_limit: Option<SafeValue>,
    duration: Option<SafeValue>,
    faults: u32,
    object_reads: usize,
    dispatches: usize,
}

struct Observation {
    start: StartPlan,
    end: TriggerPlan,
    limits: ReadLimits,
    table: InvocationTable<Arc<str>>,
    clock: MonotonicClock,
}

impl Observation {
    fn new(tracking: TrackingLimits) -> Self {
        let limits = ReadLimits::default();
        Self {
            start: start_plan(&limits),
            end: return_plan(&limits),
            limits,
            table: InvocationTable::new(tracking),
            clock: MonotonicClock::new(),
        }
    }

    /// The paired start, in the order the crate docs give.
    fn begin(
        &self,
        interpreter: &mut Interpreter,
        owner: &Arc<str>,
    ) -> Result<struct_capture_core::InvocationId, String> {
        let reservation = self
            .table
            .reserve(Arc::clone(owner))
            .map_err(|(refusal, _)| format!("refused at reserve: {refusal:?}"))?;
        let mut scratch = TriggerScratch::default();
        let slots = {
            let mut evaluator = Evaluator::new(
                self.start.trigger(),
                interpreter,
                TriggerInputs::default(),
                &self.limits,
                &mut scratch,
            );
            let gate = evaluator.gate();
            if gate != Truth::True {
                return Err(format!("gate {gate:?}"));
            }
            evaluator.snapshot(&self.start)
        };
        reservation
            .commit(
                slots,
                owner.len(),
                self.clock.now_ns(),
                CleanupObligation::ContextRestore,
            )
            .map_err(|(refusal, _)| format!("refused at commit: {refusal:?}"))
    }

    /// The paired end: `complete` comes first, so a stop that won causes no reads.
    fn finish(
        &self,
        interpreter: &mut Interpreter,
        id: struct_capture_core::InvocationId,
    ) -> Result<Emitted, String> {
        let completed = match self.table.complete(id) {
            TerminalOutcome::Completed(completed) => completed,
            TerminalOutcome::StoppedFirst(_) => return Err("stopped first".into()),
            TerminalOutcome::Stale => return Err("stale".into()),
        };
        let elapsed = self.clock.now_ns().saturating_sub(completed.started_ns);
        let inputs = TriggerInputs {
            start: Some(&completed.slots),
            elapsed_ns: Some(elapsed),
        };
        let mut scratch = TriggerScratch::default();
        let mut evaluator =
            Evaluator::new(&self.end, interpreter, inputs, &self.limits, &mut scratch);
        let rules = evaluator.run_rules();
        let [RuleOutcome::Evaluated(actions)] = rules.as_slice() else {
            return Err(format!("unexpected rule outcome: {rules:?}"));
        };
        let actions = actions.clone();
        let total = evaluator.field(TOTAL).clone();
        let saved_limit = evaluator.field(SAVED_LIMIT).value().cloned();
        let duration = evaluator.field(DURATION).value().cloned();
        let faults = evaluator.faults();
        scratch.clear();
        Ok(Emitted {
            actions,
            total: total.value().cloned(),
            total_state: total.issue(),
            saved_limit,
            duration,
            faults,
            object_reads: interpreter.object_reads,
            dispatches: interpreter.dispatches,
        })
    }
}

struct Report {
    failures: usize,
}

impl Report {
    fn check(&mut self, name: &str, passed: bool, detail: impl std::fmt::Display) {
        println!("{} {name}: {detail}", if passed { "ok  " } else { "FAIL" });
        if !passed {
            self.failures += 1;
        }
    }
}

fn run_one(observation: &Observation, mut interpreter: Interpreter) -> Result<Emitted, String> {
    let owner: Arc<str> = Arc::from("baseline");
    let id = observation.begin(&mut interpreter, &owner)?;
    observation.finish(&mut interpreter, id)
}

/// Reads one path on its own, for cases the `query.count` plan doesn't reach.
fn read_one(
    interpreter: &mut Interpreter,
    path: ReadPath,
    ty: ScalarType,
) -> (Option<ValueIssue>, Presence) {
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(vec![path], vec![field(0, ty)], None, vec![], &limits)
        .expect("the single read is within limits");
    let mut scratch = TriggerScratch::default();
    let inputs = TriggerInputs::default();
    let mut evaluator = Evaluator::new(&plan, interpreter, inputs, &limits, &mut scratch);
    let value = evaluator.field(FieldId(0));
    (value.issue(), value.presence())
}

fn read_values(report: &mut Report) {
    println!("\n# Reads, conditions and saved values");
    let observation = Observation::new(TrackingLimits::default());

    let emitted = run_one(
        &observation,
        Interpreter::call(100, |i| {
            let total = i.add(Node::Int(42));
            let complete = i.add(Node::Bool(true));
            i.dict(vec![("total", total), ("complete", complete)])
        }),
    );
    match emitted {
        Ok(emitted) => {
            report.check(
                "complete call runs all three outputs",
                emitted.actions == [ActionOutcome::Run; 3],
                format!("{:?}", emitted.actions),
            );
            report.check(
                "total and the saved limit",
                emitted.total == Some(SafeValue::Int(42))
                    && emitted.saved_limit == Some(SafeValue::Int(100)),
                format!("total {:?}, limit {:?}", emitted.total, emitted.saved_limit),
            );
            report.check(
                "each path is read once, though a condition and two outputs use them",
                emitted.object_reads == 3,
                format!(
                    "{} roots read: limit, total, complete",
                    emitted.object_reads
                ),
            );
        }
        Err(why) => report.check("complete call", false, why),
    }

    let owner: Arc<str> = Arc::from("baseline");
    let mut interpreter = Interpreter::call(100, |i| i.dict(vec![]));
    let began = observation.begin(&mut interpreter, &owner);
    std::thread::sleep(Duration::from_millis(5));
    let emitted = began.and_then(|id| observation.finish(&mut interpreter, id));
    match emitted {
        Ok(emitted) => report.check(
            "duration measures the 5 ms the call took",
            matches!(emitted.duration, Some(SafeValue::Float(s)) if s.get() >= 0.004),
            format!("{:?}", emitted.duration),
        ),
        Err(why) => report.check("duration", false, why),
    }

    // A condition and two captures of one path, as different types, share a single read.
    let limits = ReadLimits::default();
    let shared = TriggerPlan::new(
        vec![result_key("total")],
        vec![field(0, ScalarType::Int), field(0, ScalarType::String)],
        None,
        vec![],
        &limits,
    )
    .expect("one read is within limits");
    let mut interpreter = Interpreter::call(100, |i| {
        let total = i.add(Node::Int(42));
        i.dict(vec![("total", total)])
    });
    let mut scratch = TriggerScratch::default();
    let inputs = TriggerInputs::default();
    let mut evaluator = Evaluator::new(&shared, &mut interpreter, inputs, &limits, &mut scratch);
    let present = evaluator.test(&Condition::Present(StateOperand::Path(ReadId(0))));
    let as_int = evaluator.field(FieldId(0)).value().cloned();
    let as_string = evaluator.field(FieldId(1)).issue();
    report.check(
        "a condition and two captures of one path share one read",
        present == Truth::True
            && as_int == Some(SafeValue::Int(42))
            && as_string == Some(ValueIssue::TypeMismatch)
            && interpreter.object_reads == 1,
        format!("{} roots read", interpreter.object_reads),
    );

    // The start's gate is `limit > 0`.
    let mut interpreter = Interpreter::call(0, |i| i.dict(vec![]));
    let filtered = observation.begin(&mut interpreter, &owner);
    report.check(
        "a false start gate admits nothing and returns the slot",
        matches!(&filtered, Err(why) if why == "gate False")
            && observation.table.snapshot().entries == 0,
        format!("{filtered:?}"),
    );
    let mut interpreter = Interpreter::default();
    let unavailable = observation.begin(&mut interpreter, &owner);
    report.check(
        "an unavailable start gate admits nothing and says why",
        matches!(&unavailable, Err(why) if why == "gate Unavailable(Missing)")
            && observation.table.snapshot().entries == 0,
        format!("{unavailable:?}"),
    );

    let emitted = run_one(
        &observation,
        Interpreter::call(100, |i| {
            let total = i.add(Node::Int(42));
            let complete = i.add(Node::Bool(false));
            i.dict(vec![("total", total), ("complete", complete)])
        }),
    );
    match emitted {
        Ok(emitted) => report.check(
            "a false condition filters only the histogram",
            emitted.actions
                == [
                    ActionOutcome::Run,
                    ActionOutcome::Run,
                    ActionOutcome::Filtered,
                ],
            format!("{:?}", emitted.actions),
        ),
        Err(why) => report.check("false condition", false, why),
    }

    let emitted = run_one(
        &observation,
        Interpreter::call(100, |i| {
            let total = i.add(Node::Int(-5));
            let complete = i.add(Node::Bool(true));
            i.dict(vec![("total", total), ("complete", complete)])
        }),
    );
    match emitted {
        Ok(emitted) => report.check(
            "a negative histogram measurement is refused",
            emitted.actions.get(HISTOGRAM) == Some(&ActionOutcome::InvalidMeasurement)
                && emitted.actions.get(EVENT) == Some(&ActionOutcome::Run),
            format!("{:?}", emitted.actions),
        ),
        Err(why) => report.check("negative measurement", false, why),
    }

    // A bug in the adapter, as opposed to anything about the application's data.
    let mut interpreter = Interpreter::call(100, |i| i.dict(vec![]));
    let began = observation.begin(&mut interpreter, &owner);
    interpreter.faulty = true;
    let emitted = began.and_then(|id| observation.finish(&mut interpreter, id));
    match emitted {
        Ok(emitted) => report.check(
            "an adapter fault reads as blocked and is counted apart",
            emitted.total_state == Some(ValueIssue::BlockedRead) && emitted.faults > 0,
            format!("{:?}, {} faults", emitted.total_state, emitted.faults),
        ),
        Err(why) => report.check("adapter fault", false, why),
    }

    // `result['total']` missing, which is the story in `record/event.otlp.json`.
    let emitted = run_one(
        &observation,
        Interpreter::call(100, |i| {
            let complete = i.add(Node::Bool(true));
            i.dict(vec![("complete", complete)])
        }),
    );
    match emitted {
        Ok(emitted) => report.check(
            "missing total skips only the histogram",
            emitted.actions
                == [
                    ActionOutcome::Run,
                    ActionOutcome::Run,
                    ActionOutcome::Suppressed {
                        field: TOTAL,
                        issue: ValueIssue::Missing,
                    },
                ]
                && emitted.total_state.map(ValueIssue::as_str) == Some("missing"),
            format!(
                "field_states {{\"query.total\":{:?}}}, actions {:?}",
                emitted.total_state.map(ValueIssue::as_str),
                emitted.actions
            ),
        ),
        Err(why) => report.check("missing total", false, why),
    }

    let cases: [TotalCase; 4] = [
        ("null total", ValueIssue::Null, |i| i.add(Node::None)),
        ("total as a string", ValueIssue::TypeMismatch, |i| {
            i.add(Node::Str("42".into()))
        }),
        ("total is a custom object", ValueIssue::TypeMismatch, |i| {
            i.add(Node::ObjectWithGetter)
        }),
        (
            "an oversized string where an int is declared",
            ValueIssue::TypeMismatch,
            |i| i.add(Node::Str("x".repeat(5 * 1024))),
        ),
    ];
    for (name, expected, make) in cases {
        let emitted = run_one(
            &observation,
            Interpreter::call(100, |i| {
                let total = make(i);
                let complete = i.add(Node::Bool(true));
                i.dict(vec![("total", total), ("complete", complete)])
            }),
        );
        match emitted {
            Ok(emitted) => report.check(
                name,
                emitted.total_state == Some(expected)
                    && emitted.actions.get(HISTOGRAM)
                        == Some(&ActionOutcome::Suppressed {
                            field: TOTAL,
                            issue: expected,
                        })
                    && emitted.actions.get(EVENT) == Some(&ActionOutcome::Run)
                    && emitted.actions.get(COUNTER) == Some(&ActionOutcome::Run),
                format!("{:?}", emitted.total_state),
            ),
            Err(why) => report.check(name, false, why),
        }
    }

    let total_path = |step: Step| ReadPath {
        root: Root::Result,
        steps: vec![step].into(),
    };
    let mut interpreter = Interpreter::call(100, |i| i.add(Node::ObjectWithGetter));
    let (state, presence) = read_one(
        &mut interpreter,
        total_path(Step::Stored("total".into())),
        ScalarType::Int,
    );
    report.check(
        "a stored field behind a getter is blocked without calling it",
        state == Some(ValueIssue::BlockedRead) && presence == Presence::Unknown,
        format!("{state:?}, {presence:?}"),
    );
    let mut interpreter = Interpreter::call(100, |i| {
        let text = i.add(Node::Str("x".repeat(5 * 1024)));
        i.dict(vec![("label", text)])
    });
    let (state, presence) = read_one(
        &mut interpreter,
        total_path(Step::Key("label".into())),
        ScalarType::String,
    );
    report.check(
        "a string over 4 KiB is over the limit and known present",
        state == Some(ValueIssue::LimitExceeded) && presence == Presence::Present,
        format!("{state:?}, {presence:?}"),
    );

    // `if guard == 0 then a else b`: a guard holding None leaves the field's presence unknown,
    // so `is_null` can't answer and the action it guards doesn't run. A chosen branch holding
    // None is a real null.
    let limits = ReadLimits::default();
    let is_null = Condition::IsNull(StateOperand::Field(FieldId(1)));
    let conditional = TriggerPlan::new(
        vec![result_key("guard"), result_key("a"), result_key("b")],
        vec![
            field(0, ScalarType::Int),
            FieldPlan {
                read: ReadExpr::If(Box::new(IfRead {
                    when: Condition::Compare {
                        op: CompareOp::Eq,
                        left: Operand::Field(FieldId(0)),
                        right: Operand::Literal(SafeValue::Int(0)),
                    },
                    then: ReadExpr::Path(ReadId(1)),
                    otherwise: ReadExpr::Path(ReadId(2)),
                })),
                ty: ScalarType::Int,
            },
        ],
        None,
        vec![RulePlan {
            when: None,
            actions: vec![ActionPlan {
                when: Some(is_null.clone()),
                ..ActionPlan::default()
            }]
            .into(),
        }],
        &limits,
    );
    match conditional {
        Ok(plan) => {
            let mut none_guard = Interpreter::call(100, |i| {
                let none = i.add(Node::None);
                i.dict(vec![("guard", none)])
            });
            let mut scratch = TriggerScratch::default();
            let inputs = TriggerInputs::default();
            let mut evaluator =
                Evaluator::new(&plan, &mut none_guard, inputs, &limits, &mut scratch);
            let answer = evaluator.test(&is_null);
            let outcomes = evaluator.run_rules();
            report.check(
                "is_null can't answer for a conditional field whose guard is None",
                answer == Truth::Unavailable(ValueIssue::Null)
                    && outcomes
                        == [RuleOutcome::Evaluated(vec![
                            ActionOutcome::ConditionUnavailable(ValueIssue::Null),
                        ])],
                format!("{answer:?}, {outcomes:?}"),
            );

            let mut none_branch = Interpreter::call(100, |i| {
                let (zero, none) = (i.add(Node::Int(0)), i.add(Node::None));
                i.dict(vec![("guard", zero), ("a", none)])
            });
            let mut scratch = TriggerScratch::default();
            let mut evaluator =
                Evaluator::new(&plan, &mut none_branch, inputs, &limits, &mut scratch);
            let answer = evaluator.test(&is_null);
            let outcomes = evaluator.run_rules();
            report.check(
                "is_null is true when the chosen branch holds None",
                answer == Truth::True
                    && outcomes == [RuleOutcome::Evaluated(vec![ActionOutcome::Run])],
                format!("{answer:?}, {outcomes:?}"),
            );
        }
        Err(why) => report.check("conditional plan", false, format!("{why:?}")),
    }

    // A custom mapping as the result: indexing it would run its `__getitem__`.
    let emitted = run_one(
        &observation,
        Interpreter::call(100, |i| i.add(Node::ObjectWithGetter)),
    );
    match emitted {
        Ok(emitted) => report.check(
            "custom mapping is blocked, and the condition needing it is unavailable",
            emitted.total_state == Some(ValueIssue::BlockedRead)
                && emitted.actions.get(HISTOGRAM)
                    == Some(&ActionOutcome::ConditionUnavailable(
                        ValueIssue::BlockedRead,
                    )),
            format!("{:?}", emitted.actions),
        ),
        Err(why) => report.check("custom mapping", false, why),
    }

    // A custom key can't be compared, so absence can't be proved.
    let emitted = run_one(
        &observation,
        Interpreter::call(100, |i| {
            let custom = i.add(Node::ObjectWithGetter);
            let value = i.add(Node::Int(1));
            i.add(Node::Dict(vec![(KeyClass::Custom, custom, value)]))
        }),
    );
    match emitted {
        Ok(emitted) => report.check(
            "custom key blocks absence and is never compared",
            emitted.total_state == Some(ValueIssue::BlockedRead)
                && emitted.dispatches == 0
                && emitted.faults == 0,
            format!(
                "{:?}, {} compared, {} faults",
                emitted.total_state, emitted.dispatches, emitted.faults
            ),
        ),
        Err(why) => report.check("custom key", false, why),
    }

    // A dictionary over 1,024 entries, refused before scanning, even holding the key.
    let emitted = run_one(
        &observation,
        Interpreter::call(100, |i| {
            let value = i.add(Node::Int(1));
            let names: Vec<String> = (0..=1024).map(|n| format!("k{n}")).collect();
            let mut entries: Vec<(&str, usize)> =
                names.iter().map(|name| (name.as_str(), value)).collect();
            entries.push(("total", value));
            i.dict(entries)
        }),
    );
    match emitted {
        Ok(emitted) => report.check(
            "dictionary over the limit",
            emitted.total_state == Some(ValueIssue::LimitExceeded),
            format!("{:?}", emitted.total_state),
        ),
        Err(why) => report.check("dictionary over the limit", false, why),
    }
}

fn admission(report: &mut Report) {
    println!("\n# Admission");
    let observation = Observation::new(TrackingLimits {
        max_entries: 2,
        max_bytes: 1 << 20,
    });
    let owner: Arc<str> = Arc::from("baseline");
    let mut first = Interpreter::call(1, |i| i.add(Node::Int(1)));
    let mut second = Interpreter::call(2, |i| i.add(Node::Int(1)));
    let mut third = Interpreter::call(3, |i| i.add(Node::Int(1)));
    let first_id = observation.begin(&mut first, &owner);
    let second_id = observation.begin(&mut second, &owner);
    let refused = observation.begin(&mut third, &owner);
    report.check(
        "a third start is refused at two entries, before any read",
        first_id.is_ok()
            && second_id.is_ok()
            && matches!(&refused, Err(why) if why.contains(&format!("{:?}", AdmissionRefusal::Count)))
            && third.object_reads == 0,
        format!("{:?}, application reads {}", refused, third.object_reads),
    );
    if let Ok(id) = first_id {
        let finished = observation.finish(&mut first, id);
        report.check("existing work finishes", finished.is_ok(), "");
    }
    report.check(
        "the freed slot admits new work",
        observation.begin(&mut third, &owner).is_ok(),
        "",
    );

    let small = Observation::new(TrackingLimits {
        max_entries: 2,
        max_bytes: 200,
    });
    // Metadata far over the allowance, charged at commit.
    let refused = small
        .table
        .reserve(Arc::clone(&owner))
        .map(|reservation| {
            reservation.commit(StartSlots::default(), 1 << 20, 0, CleanupObligation::None)
        })
        .map_err(|_| "reserve refused");
    report.check(
        "a commit over the byte limit is refused and frees its slot",
        matches!(refused, Ok(Err((CommitRefusal::Bytes, Some(_)))))
            && small.table.snapshot().entries == 0,
        format!("entries {}", small.table.snapshot().entries),
    );
}

fn stops(report: &mut Report) {
    println!("\n# Stop and terminal ordering");
    let observation = Observation::new(TrackingLimits {
        max_entries: 2,
        max_bytes: 1 << 20,
    });
    let overlay: Arc<str> = Arc::from("overlay_1");
    let baseline: Arc<str> = Arc::from("baseline");

    let mut stopped_call = Interpreter::call(1, |i| i.add(Node::Int(1)));
    let mut kept_call = Interpreter::call(2, |i| {
        let total = i.add(Node::Int(5));
        let complete = i.add(Node::Bool(true));
        i.dict(vec![("total", total), ("complete", complete)])
    });
    let stopped_id = observation.begin(&mut stopped_call, &overlay);
    let kept_id = observation.begin(&mut kept_call, &baseline);
    let reads_before = stopped_call.object_reads;

    let closed = observation
        .table
        .stop_where(|owner| &**owner == "overlay_1");
    let held = observation.table.snapshot();
    report.check(
        "stop closes only the overlay and keeps its slot for cleanup",
        closed.len() == 1
            && closed.iter().all(|c| c.cleanup_retained)
            && held.awaiting_cleanup == 1,
        format!(
            "closed {}, awaiting cleanup {}",
            closed.len(),
            held.awaiting_cleanup
        ),
    );

    let mut refused_call = Interpreter::call(3, |i| i.add(Node::Int(1)));
    report.check(
        "re-enabling admits nothing on top of cleanup still owed",
        observation.begin(&mut refused_call, &overlay).is_err(),
        "",
    );

    if let Ok(id) = stopped_id {
        let finished = observation.finish(&mut stopped_call, id);
        report.check(
            "the stopped call's return reads nothing and emits nothing",
            matches!(&finished, Err(why) if why == "stopped first")
                && stopped_call.object_reads == reads_before,
            format!(
                "application reads after stop: {}",
                stopped_call.object_reads - reads_before
            ),
        );
    }
    if let Ok(id) = kept_id {
        let finished = observation.finish(&mut kept_call, id);
        report.check(
            "the baseline call finishes normally",
            matches!(&finished, Ok(emitted) if emitted.total == Some(SafeValue::Int(5))),
            "",
        );
    }

    let reservation = observation.table.reserve(Arc::clone(&overlay));
    let none_closed = observation.table.stop_where(|_| true).is_empty();
    let refused =
        reservation.map(|held| held.commit(StartSlots::default(), 0, 0, CleanupObligation::None));
    report.check(
        "a stop reaches a start that has reserved but not committed",
        none_closed && matches!(refused, Ok(Err((CommitRefusal::Stopped, Some(_))))),
        "",
    );

    let snapshot = observation.table.snapshot();
    report.check(
        "every slot and byte came back",
        snapshot.entries == 0 && snapshot.bytes == 0,
        format!("entries {}, bytes {}", snapshot.entries, snapshot.bytes),
    );
}

fn expiry(report: &mut Report) {
    println!("\n# Expiry on the real suspend-aware clock");
    let clock = match SuspendAwareClock::new() {
        Ok(clock) => clock,
        Err(_) => {
            report.check(
                "clock available",
                false,
                "no suspend-aware clock on this platform",
            );
            return;
        }
    };
    const SERVER_NOW: i64 = 1_793_860_800_000_000_000;
    let window = Duration::from_millis(500).as_nanos() as i64;
    let started = clock.now_ns();
    let deadline = ExpiryDeadline::from_server_times(1, started, SERVER_NOW + window, SERVER_NOW);
    report.check(
        "open inside the window",
        check_expiry(Some(&clock), &deadline) == ExpiryStatus::Open,
        "",
    );

    std::thread::sleep(Duration::from_millis(20));
    let poll =
        ExpiryDeadline::from_server_times(1, clock.now_ns(), SERVER_NOW + window, SERVER_NOW);
    let after_poll = deadline.reconcile(poll);
    report.check(
        "polling the same generation doesn't extend it",
        after_poll.deadline_ns() == deadline.deadline_ns()
            && poll.deadline_ns() > deadline.deadline_ns(),
        format!(
            "poll mapped {} ns later",
            poll.deadline_ns() - deadline.deadline_ns()
        ),
    );

    std::thread::sleep(Duration::from_millis(500));
    report.check(
        "expired after the window",
        check_expiry(Some(&clock), &after_poll) == ExpiryStatus::Expired,
        format!("{} ms elapsed", (clock.now_ns() - started) / 1_000_000),
    );

    let extended =
        ExpiryDeadline::from_server_times(2, clock.now_ns(), SERVER_NOW + window * 100, SERVER_NOW);
    report.check(
        "only a new generation reopens it",
        check_expiry(Some(&clock), &after_poll.reconcile(extended)) == ExpiryStatus::Open,
        "",
    );
    report.check(
        "no clock means temporary capture is unavailable",
        check_expiry::<SuspendAwareClock>(None, &deadline) == ExpiryStatus::ClockUnavailable,
        "",
    );
}

/// Many threads through the whole path at once, with stops racing them. This checks the
/// accounting under contention. It isn't a performance measurement: the interpreter is simulated.
fn concurrency(report: &mut Report) {
    println!("\n# Concurrent admission, capture and stop");
    const THREADS: usize = 8;
    const CALLS: usize = 100_000;

    let observation = Arc::new(Observation::new(TrackingLimits {
        max_entries: 4,
        max_bytes: 1 << 20,
    }));
    let began = Instant::now();
    let workers: Vec<_> = (0..THREADS)
        .map(|thread| {
            let observation = Arc::clone(&observation);
            std::thread::spawn(move || {
                let owner: Arc<str> = Arc::from(format!("owner_{thread}"));
                let (mut completed, mut stopped, mut refused, mut wrong) = (0usize, 0, 0, 0);
                for call in 0..CALLS {
                    let limit = i64::try_from(call).unwrap_or(0) + 1;
                    let mut interpreter = Interpreter::call(limit, |i| {
                        let total = i.add(Node::Int(limit));
                        let complete = i.add(Node::Bool(true));
                        i.dict(vec![("total", total), ("complete", complete)])
                    });
                    let id = match observation.begin(&mut interpreter, &owner) {
                        Ok(id) => id,
                        Err(why) if why.starts_with("refused at") => {
                            refused += 1;
                            continue;
                        }
                        Err(_) => {
                            wrong += 1;
                            continue;
                        }
                    };
                    if call % 7 == 0 {
                        // Another thread's owner, so the stop races that thread's calls.
                        let next = format!("owner_{}", (thread + 1) % THREADS);
                        observation.table.stop_where(|meta| **meta == *next);
                    }
                    match observation.finish(&mut interpreter, id) {
                        Ok(emitted) => {
                            completed += 1;
                            // Each call must see its own saved value and result, never another's.
                            if emitted.saved_limit != Some(SafeValue::Int(limit))
                                || emitted.total != Some(SafeValue::Int(limit))
                            {
                                wrong += 1;
                            }
                        }
                        Err(why) if why == "stopped first" => stopped += 1,
                        Err(_) => wrong += 1,
                    }
                }
                (completed, stopped, refused, wrong)
            })
        })
        .collect();
    let (mut completed, mut stopped, mut refused, mut wrong) = (0, 0, 0, 0);
    for worker in workers {
        let Ok(counts) = worker.join() else {
            report.check("worker thread", false, "panicked");
            continue;
        };
        completed += counts.0;
        stopped += counts.1;
        refused += counts.2;
        wrong += counts.3;
    }
    let snapshot = observation.table.snapshot();
    // The table counted these on its own, so this can't pass by construction. How many calls
    // overlap depends on the machine, so stops and refusals are reported, not required.
    let admitted = usize::try_from(snapshot.admitted_total).unwrap_or(usize::MAX);
    let turned_away = snapshot.refused_count_total + snapshot.refused_stopped_total;
    let turned_away = usize::try_from(turned_away).unwrap_or(usize::MAX);
    report.check(
        "every call saw its own values and matches the table's own counts",
        wrong == 0 && completed > 0 && admitted == completed + stopped && turned_away == refused,
        format!(
            "{completed} completed, {stopped} stopped first, {refused} refused, {wrong} wrong, in {:?}",
            began.elapsed()
        ),
    );
    report.check(
        "the table drains to zero and never allocated past its limit",
        snapshot.entries == 0 && snapshot.bytes == 0 && snapshot.slots_allocated <= 4,
        format!(
            "entries {}, bytes {}, slots allocated {}",
            snapshot.entries, snapshot.bytes, snapshot.slots_allocated
        ),
    );
}

fn main() -> ExitCode {
    let mut report = Report { failures: 0 };
    read_values(&mut report);
    admission(&mut report);
    stops(&mut report);
    expiry(&mut report);
    concurrency(&mut report);
    println!("\n{} failures", report.failures);
    if report.failures == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
