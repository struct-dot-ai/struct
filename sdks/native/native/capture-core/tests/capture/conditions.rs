//! Condition semantics, checked exhaustively against a small reference model.

use struct_capture_core::{
    ActionOutcome, ActionPlan, CompareOp, Condition, Evaluator, FieldId, FieldPlan, FiniteF64,
    IfRead, Operand, ReadExpr, ReadId, ReadLimits, ReadPath, Root, RuleOutcome, RulePlan,
    SafeValue, ScalarType, StartPlan, StartSlotId, StateOperand, TriggerInputs, TriggerPlan,
    TriggerScratch, Truth, ValueIssue,
};

use crate::support::*;

fn present(read: u16) -> Condition {
    Condition::Present(StateOperand::Path(ReadId(read)))
}

/// Builds a world where binding `n` answers `present` with the n-th requested truth.
fn world_for(leaves: &[Truth]) -> World {
    let mut world = World::new();
    for (slot, leaf) in leaves.iter().enumerate() {
        let slot = u32::try_from(slot).unwrap();
        match leaf {
            Truth::True => {
                let value = world.int(1);
                world.bindings.insert(slot, value);
            }
            Truth::False => {}
            Truth::Unavailable(_) => {
                world.blocked_bindings.insert(slot);
            }
        }
    }
    world
}

fn eval_leaves(condition: &Condition, leaves: &[Truth]) -> (Truth, World) {
    let reads: Vec<ReadPath> = (0..leaves.len())
        .map(|slot| binding(u32::try_from(slot).unwrap()))
        .collect();
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(reads, vec![], None, vec![], &limits).unwrap();
    let mut world = world_for(leaves);
    let mut scratch = TriggerScratch::default();
    let result = {
        let mut evaluator = Evaluator::new(
            &plan,
            &mut world,
            TriggerInputs::default(),
            &limits,
            &mut scratch,
        );
        evaluator.test(condition)
    };
    (result, world)
}

const TRUTHS: [Truth; 3] = [
    Truth::True,
    Truth::False,
    Truth::Unavailable(ValueIssue::BlockedRead),
];

fn every_combination(length: usize) -> Vec<Vec<Truth>> {
    (0..length).fold(vec![vec![]], |partial, _| {
        partial
            .iter()
            .flat_map(|prefix| {
                TRUTHS.iter().map(|truth| {
                    let mut next = prefix.clone();
                    next.push(*truth);
                    next
                })
            })
            .collect()
    })
}

/// Reference: stop at the first operand that isn't the "keep going" value.
fn model(keep_going: Truth, otherwise: Truth, leaves: &[Truth]) -> (Truth, usize) {
    for (index, leaf) in leaves.iter().enumerate() {
        if *leaf != keep_going {
            return (*leaf, index + 1);
        }
    }
    (otherwise, leaves.len())
}

fn assert_boolean(build: fn(Box<[Condition]>) -> Condition, keep_going: Truth, otherwise: Truth) {
    for length in 2..=5 {
        for leaves in every_combination(length) {
            let operands: Vec<Condition> = (0..length)
                .map(|n| present(u16::try_from(n).unwrap()))
                .collect();
            let (result, world) = eval_leaves(&build(operands.into_boxed_slice()), &leaves);
            let (expected, reads) = model(keep_going, otherwise, &leaves);
            assert_eq!(result, expected, "{leaves:?}");
            assert_eq!(world.roots_read(), reads, "read too much for {leaves:?}");
            for slot in 0..length {
                let slot32 = u32::try_from(slot).unwrap();
                assert_eq!(world.binding_was_read(slot32), slot < reads, "{leaves:?}");
            }
        }
    }
}

#[test]
fn and_is_left_to_right_and_stops_on_false_or_unavailable() {
    assert_boolean(Condition::And, Truth::True, Truth::True);
}

#[test]
fn or_is_left_to_right_and_stops_on_true_or_unavailable() {
    assert_boolean(Condition::Or, Truth::False, Truth::False);
}

#[test]
fn a_later_operand_cannot_rescue_an_unavailable_one() {
    let blocked = Truth::Unavailable(ValueIssue::BlockedRead);
    let (and, _) = eval_leaves(
        &Condition::And(vec![present(0), present(1)].into()),
        &[blocked, Truth::False],
    );
    assert_eq!(and, blocked);
    let (or, _) = eval_leaves(
        &Condition::Or(vec![present(0), present(1)].into()),
        &[blocked, Truth::True],
    );
    assert_eq!(or, blocked);
}

#[test]
fn not_inverts_and_preserves_unavailable() {
    for leaf in TRUTHS {
        let (result, _) = eval_leaves(&Condition::Not(Box::new(present(0))), &[leaf]);
        assert_eq!(
            result,
            match leaf {
                Truth::True => Truth::False,
                Truth::False => Truth::True,
                unavailable => unavailable,
            }
        );
    }
}

fn float(value: f64) -> SafeValue {
    SafeValue::Float(FiniteF64::new(value).unwrap())
}

fn compare(op: CompareOp, left: SafeValue, right: SafeValue) -> Truth {
    let condition = Condition::Compare {
        op,
        left: Operand::Literal(left),
        right: Operand::Literal(right),
    };
    eval_leaves(&condition, &[]).0
}

fn yes_no(value: bool) -> Truth {
    if value {
        Truth::True
    } else {
        Truth::False
    }
}

const OPS: [CompareOp; 6] = [
    CompareOp::Eq,
    CompareOp::Ne,
    CompareOp::Gt,
    CompareOp::Ge,
    CompareOp::Lt,
    CompareOp::Le,
];

fn expected_order(op: CompareOp, left: f64, right: f64) -> bool {
    match op {
        CompareOp::Eq => left == right,
        CompareOp::Ne => left != right,
        CompareOp::Gt => left > right,
        CompareOp::Ge => left >= right,
        CompareOp::Lt => left < right,
        CompareOp::Le => left <= right,
    }
}

#[test]
fn numbers_of_one_type_compare_under_every_operator() {
    let pairs = [(1.0, 2.0), (2.0, 1.0), (2.0, 2.0), (-1.0, 0.0), (0.0, -0.0)];
    for op in OPS {
        for (left, right) in pairs {
            let expected = yes_no(expected_order(op, left, right));
            assert_eq!(compare(op, float(left), float(right)), expected);
            let (int_left, int_right) = (left as i64, right as i64);
            assert_eq!(
                compare(op, SafeValue::Int(int_left), SafeValue::Int(int_right)),
                expected
            );
        }
    }
}

#[test]
fn large_ints_compare_exactly_instead_of_through_a_float() {
    let big = 9_007_199_254_740_993_i64; // 2^53 + 1, which binary64 can't hold.
    assert_eq!(
        compare(CompareOp::Gt, SafeValue::Int(big), SafeValue::Int(big - 1)),
        Truth::True
    );
}

#[test]
fn bools_and_strings_only_support_equality() {
    let cases = [
        (SafeValue::Bool(true), SafeValue::Bool(true), true),
        (SafeValue::Bool(true), SafeValue::Bool(false), false),
        (SafeValue::Str("a".into()), SafeValue::Str("a".into()), true),
        (
            SafeValue::Str("a".into()),
            SafeValue::Str("b".into()),
            false,
        ),
    ];
    for (left, right, equal) in cases {
        assert_eq!(
            compare(CompareOp::Eq, left.clone(), right.clone()),
            yes_no(equal)
        );
        assert_eq!(
            compare(CompareOp::Ne, left.clone(), right.clone()),
            yes_no(!equal)
        );
        for op in [CompareOp::Gt, CompareOp::Ge, CompareOp::Lt, CompareOp::Le] {
            assert_eq!(
                compare(op, left.clone(), right.clone()),
                Truth::Unavailable(ValueIssue::TypeMismatch)
            );
        }
    }
}

#[test]
fn unrelated_types_never_compare() {
    let values = [
        SafeValue::Bool(true),
        SafeValue::Int(1),
        float(1.0),
        SafeValue::Str("1".into()),
    ];
    for (i, left) in values.iter().enumerate() {
        for (j, right) in values.iter().enumerate() {
            if i == j
                || matches!(
                    (left, right),
                    (SafeValue::Int(_), SafeValue::Float(_))
                        | (SafeValue::Float(_), SafeValue::Int(_))
                )
            {
                continue;
            }
            for op in OPS {
                assert_eq!(
                    compare(op, left.clone(), right.clone()),
                    Truth::Unavailable(ValueIssue::TypeMismatch),
                    "{left:?} {op:?} {right:?}"
                );
            }
        }
    }
}

/// A trigger with `result['x']` read as an int field, reporting present and is_null for both
/// the raw path and the field.
fn state_tests(make: impl Fn(&mut World) -> Option<Obj>) -> [Truth; 4] {
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(
        vec![result_path(&["x"])],
        vec![field_of(0, ScalarType::Int)],
        None,
        vec![],
        &limits,
    )
    .unwrap();
    let mut world = World::new();
    let result = make(&mut world);
    world.result = result;
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(
        &plan,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    [
        evaluator.test(&Condition::Present(StateOperand::Path(ReadId(0)))),
        evaluator.test(&Condition::Present(StateOperand::Field(FieldId(0)))),
        evaluator.test(&Condition::IsNull(StateOperand::Path(ReadId(0)))),
        evaluator.test(&Condition::IsNull(StateOperand::Field(FieldId(0)))),
    ]
}

#[test]
fn present_and_is_null_follow_what_is_safely_known() {
    fn unavailable(issue: ValueIssue) -> Truth {
        Truth::Unavailable(issue)
    }
    let holding = |value: fn(&mut World) -> Obj| {
        move |world: &mut World| {
            let value = value(world);
            Some(world.dict(&[("x", value)]))
        }
    };

    // Valid, including zero: present and not null.
    let expected = [Truth::True, Truth::True, Truth::False, Truth::False];
    assert_eq!(state_tests(holding(|w| w.int(0))), expected);

    // Null: present, and null.
    let expected = [Truth::True, Truth::True, Truth::True, Truth::True];
    assert_eq!(state_tests(holding(World::none)), expected);

    // A found value of the wrong type stays known present and not null.
    let expected = [Truth::True, Truth::True, Truth::False, Truth::False];
    assert_eq!(state_tests(holding(|w| w.string("42"))), expected);

    // A found value over a limit is the same.
    assert_eq!(state_tests(holding(World::big_int)), expected);

    // Absent: not present, and is_null can't be answered.
    let missing = unavailable(ValueIssue::Missing);
    assert_eq!(
        state_tests(|world| Some(world.dict(&[]))),
        [Truth::False, Truth::False, missing, missing]
    );

    // Uninspectable: neither test can be answered.
    let blocked = unavailable(ValueIssue::BlockedRead);
    assert_eq!(
        state_tests(|world| Some(world.opaque())),
        [blocked, blocked, blocked, blocked]
    );
}

/// Reads `x` as an int, then `if x == 0 then binding 1 else binding 2`, with one action guarded
/// by `is_null` on the conditional field.
fn conditional_on_x() -> TriggerPlan {
    let conditional = FieldId(1);
    TriggerPlan::new(
        vec![binding(0), binding(1), binding(2)],
        vec![
            field_of(0, ScalarType::Int),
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
                when: Some(Condition::IsNull(StateOperand::Field(conditional))),
                ..ActionPlan::default()
            }]
            .into(),
        }],
        &ReadLimits::default(),
    )
    .unwrap()
}

/// What each state test answers for a saved copy of the conditional field, read through
/// `start['alias']` as both a path and a field.
fn saved_conditional_tests(world: &mut World) -> [Truth; 4] {
    let limits = ReadLimits::default();
    let start = StartPlan::new(conditional_on_x(), vec![FieldId(1)]).unwrap();
    let mut scratch = TriggerScratch::default();
    let slots = Evaluator::new(
        start.trigger(),
        world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    )
    .snapshot(&start);

    let saved = path(Root::Start(StartSlotId(0)), vec![]);
    let end = TriggerPlan::new(
        vec![saved],
        vec![field_of(0, ScalarType::Int)],
        None,
        vec![],
        &limits,
    )
    .unwrap();
    let inputs = TriggerInputs {
        start: Some(&slots),
        elapsed_ns: None,
    };
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(&end, world, inputs, &limits, &mut scratch);
    [
        evaluator.test(&Condition::Present(StateOperand::Path(ReadId(0)))),
        evaluator.test(&Condition::Present(StateOperand::Field(FieldId(0)))),
        evaluator.test(&Condition::IsNull(StateOperand::Path(ReadId(0)))),
        evaluator.test(&Condition::IsNull(StateOperand::Field(FieldId(0)))),
    ]
}

type BindGuard = fn(&mut World);

/// Binds `x` the way each unusable guard needs, and names the issue that guard reports.
fn guards() -> [(ValueIssue, BindGuard); 5] {
    [
        (ValueIssue::Null, |w| {
            let none = w.none();
            w.bindings.insert(0, none);
        }),
        (ValueIssue::Missing, |_| {}),
        (ValueIssue::TypeMismatch, |w| {
            let text = w.string("0");
            w.bindings.insert(0, text);
        }),
        (ValueIssue::LimitExceeded, |w| {
            let big = w.big_int();
            w.bindings.insert(0, big);
        }),
        (ValueIssue::BlockedRead, |w| {
            w.blocked_bindings.insert(0);
        }),
    ]
}

#[test]
fn a_conditional_field_with_an_unusable_guard_is_never_null() {
    let limits = ReadLimits::default();
    let plan = conditional_on_x();
    for (issue, bind_guard) in guards() {
        let unavailable = Truth::Unavailable(issue);
        let mut world = World::new();
        bind_guard(&mut world);
        let mut scratch = TriggerScratch::default();
        {
            let mut evaluator = Evaluator::new(
                &plan,
                &mut world,
                TriggerInputs::default(),
                &limits,
                &mut scratch,
            );
            let field = StateOperand::Field(FieldId(1));
            assert_eq!(evaluator.test(&Condition::IsNull(field)), unavailable);
            assert_eq!(evaluator.test(&Condition::Present(field)), unavailable);
            assert_eq!(
                evaluator.test(&Condition::Not(Box::new(Condition::IsNull(field)))),
                unavailable,
                "{issue:?}"
            );
        }
        assert!(!world.binding_was_read(1), "no branch ran for {issue:?}");
        assert!(!world.binding_was_read(2), "no branch ran for {issue:?}");

        assert_eq!(
            Evaluator::new(
                &plan,
                &mut world,
                TriggerInputs::default(),
                &limits,
                &mut TriggerScratch::default(),
            )
            .run_rules(),
            [RuleOutcome::Evaluated(vec![
                ActionOutcome::ConditionUnavailable(issue)
            ])],
            "an action guarded by is_null must not run for {issue:?}"
        );

        let mut world = World::new();
        bind_guard(&mut world);
        assert_eq!(saved_conditional_tests(&mut world), [unavailable; 4]);
    }
}

#[test]
fn a_null_guard_stays_null_when_tested_directly() {
    let limits = ReadLimits::default();
    let plan = conditional_on_x();
    let mut world = World::new();
    let none = world.none();
    world.bindings.insert(0, none);
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(
        &plan,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    let guard = StateOperand::Field(FieldId(0));
    assert_eq!(evaluator.test(&Condition::IsNull(guard)), Truth::True);
    assert_eq!(evaluator.test(&Condition::Present(guard)), Truth::True);
}

#[test]
fn a_conditional_field_whose_chosen_branch_holds_none_is_null() {
    let limits = ReadLimits::default();
    let plan = conditional_on_x();
    let chosen = |world: &mut World| {
        let (zero, none) = (world.int(0), world.none());
        world.bindings.insert(0, zero);
        world.bindings.insert(1, none);
    };

    let mut world = World::new();
    chosen(&mut world);
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(
        &plan,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    let field = StateOperand::Field(FieldId(1));
    assert_eq!(evaluator.test(&Condition::IsNull(field)), Truth::True);
    assert_eq!(evaluator.test(&Condition::Present(field)), Truth::True);
    assert_eq!(
        evaluator.run_rules(),
        [RuleOutcome::Evaluated(vec![ActionOutcome::Run])]
    );

    // A saved None replays as a real null.
    let mut world = World::new();
    chosen(&mut world);
    assert_eq!(
        saved_conditional_tests(&mut world),
        [Truth::True, Truth::True, Truth::True, Truth::True]
    );
}

#[test]
fn a_dictionary_over_the_limit_leaves_presence_unknown() {
    let limit = ReadLimits::default().max_dict_entries;
    let over = unavailable_over_limit();
    let tests = state_tests(move |world| {
        let value = world.int(1);
        let names: Vec<String> = (0..=limit).map(|n| format!("k{n}")).collect();
        let entries: Vec<(&str, Obj)> = names.iter().map(|name| (name.as_str(), value)).collect();
        Some(world.dict(&entries))
    });
    assert_eq!(tests, [over, over, over, over]);
}

fn unavailable_over_limit() -> Truth {
    Truth::Unavailable(ValueIssue::LimitExceeded)
}

/// The conditional read from the SIL specification:
/// `if present(result['count']) then result['count'] else result['total']`.
fn fallback_total(world: &mut World) -> Result<SafeValue, ValueIssue> {
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(
        vec![result_path(&["count"]), result_path(&["total"])],
        vec![FieldPlan {
            read: ReadExpr::If(Box::new(IfRead {
                when: present(0),
                then: ReadExpr::Path(ReadId(0)),
                otherwise: ReadExpr::Path(ReadId(1)),
            })),
            ty: ScalarType::Int,
        }],
        None,
        vec![],
        &limits,
    )
    .unwrap();
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(
        &plan,
        world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    let field = evaluator.field(FieldId(0));
    match field.value() {
        Some(value) => Ok(value.clone()),
        None => Err(field.issue().unwrap()),
    }
}

#[test]
fn explicit_fallback_matches_the_specification_table() {
    // count=42, total=40 → 42
    let mut world = World::new();
    let (count, total) = (world.int(42), world.int(40));
    world.result = Some(world.dict(&[("count", count), ("total", total)]));
    assert_eq!(fallback_total(&mut world), Ok(SafeValue::Int(42)));

    // count absent, total=40 → 40
    let mut world = World::new();
    let total = world.int(40);
    world.result = Some(world.dict(&[("total", total)]));
    assert_eq!(fallback_total(&mut world), Ok(SafeValue::Int(40)));

    // count=null, total=40 → null, with no fallback to total
    let mut world = World::new();
    let (count, total) = (world.none(), world.int(40));
    world.result = Some(world.dict(&[("count", count), ("total", total)]));
    assert_eq!(fallback_total(&mut world), Err(ValueIssue::Null));

    // count=0, total=40 → 0
    let mut world = World::new();
    let (count, total) = (world.int(0), world.int(40));
    world.result = Some(world.dict(&[("count", count), ("total", total)]));
    assert_eq!(fallback_total(&mut world), Ok(SafeValue::Int(0)));

    // count="42", total=40 → type_mismatch, with no coercion
    let mut world = World::new();
    let (count, total) = (world.string("42"), world.int(40));
    world.result = Some(world.dict(&[("count", count), ("total", total)]));
    assert_eq!(fallback_total(&mut world), Err(ValueIssue::TypeMismatch));
}

#[test]
fn only_the_chosen_branch_executes() {
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(
        vec![binding(0), binding(1), binding(2)],
        vec![FieldPlan {
            read: ReadExpr::If(Box::new(IfRead {
                when: present(0),
                then: ReadExpr::Path(ReadId(1)),
                otherwise: ReadExpr::Path(ReadId(2)),
            })),
            ty: ScalarType::Int,
        }],
        None,
        vec![],
        &limits,
    )
    .unwrap();

    for (guard_set, chosen, skipped) in [(true, 1, 2), (false, 2, 1)] {
        let mut world = World::new();
        let (one, two) = (world.int(1), world.int(2));
        world.bindings.insert(1, one);
        world.bindings.insert(2, two);
        if guard_set {
            world.bindings.insert(0, one);
        }
        let mut scratch = TriggerScratch::default();
        let mut evaluator = Evaluator::new(
            &plan,
            &mut world,
            TriggerInputs::default(),
            &limits,
            &mut scratch,
        );
        assert!(evaluator.field(FieldId(0)).value().is_some());
        assert!(world.binding_was_read(chosen));
        assert!(!world.binding_was_read(skipped));
    }
}

#[test]
fn a_conditional_read_with_an_unavailable_condition_reports_why_and_reads_neither_branch() {
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(
        vec![binding(0), binding(1), binding(2)],
        vec![FieldPlan {
            read: ReadExpr::If(Box::new(IfRead {
                when: present(0),
                then: ReadExpr::Path(ReadId(1)),
                otherwise: ReadExpr::Path(ReadId(2)),
            })),
            ty: ScalarType::Int,
        }],
        None,
        vec![],
        &limits,
    )
    .unwrap();
    let mut world = World::new();
    world.blocked_bindings.insert(0);
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(
        &plan,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    let field = evaluator.field(FieldId(0)).clone();
    assert_eq!(field.issue(), Some(ValueIssue::BlockedRead));
    assert_eq!(field.presence(), struct_capture_core::Presence::Unknown);
    assert_eq!(world.roots_read(), 1);
}

#[test]
fn a_comparison_stops_at_an_unusable_left_operand_and_passes_on_its_reason() {
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(
        vec![binding(0), binding(1)],
        vec![field_of(0, ScalarType::Int), field_of(1, ScalarType::Int)],
        None,
        vec![],
        &limits,
    )
    .unwrap();
    let condition = Condition::Compare {
        op: CompareOp::Eq,
        left: Operand::Field(FieldId(0)),
        right: Operand::Field(FieldId(1)),
    };
    let null = |world: &mut World| world.none();
    let mut world = World::new();
    let left = null(&mut world);
    world.bindings.insert(0, left);
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(
        &plan,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    // Null is handled by is_null, never coerced by a comparison.
    assert_eq!(
        evaluator.test(&condition),
        Truth::Unavailable(ValueIssue::Null)
    );
    assert!(!world.binding_was_read(1));
}

#[test]
fn reads_are_cached_per_trigger_so_a_condition_and_its_output_see_one_value() {
    let limits = ReadLimits::default();
    // Two fields read one path with different declared types.
    let plan = TriggerPlan::new(
        vec![result_path(&["total"])],
        vec![
            field_of(0, ScalarType::Int),
            field_of(0, ScalarType::String),
        ],
        None,
        vec![],
        &limits,
    )
    .unwrap();
    let mut world = World::new();
    let total = world.int(42);
    world.result = Some(world.dict(&[("total", total)]));
    let mut scratch = TriggerScratch::default();
    let (first, second, state) = {
        let mut evaluator = Evaluator::new(
            &plan,
            &mut world,
            TriggerInputs::default(),
            &limits,
            &mut scratch,
        );
        let first = evaluator.field(FieldId(0)).clone();
        let second = evaluator.field(FieldId(1)).clone();
        let state = evaluator.test(&Condition::Present(StateOperand::Path(ReadId(0))));
        (first, second, state)
    };
    assert_eq!(first.value(), Some(&SafeValue::Int(42)));
    assert_eq!(second.issue(), Some(ValueIssue::TypeMismatch));
    assert_eq!(state, Truth::True);
    assert_eq!(world.roots_read(), 1, "one trigger reads one path once");

    // The application mutates, then the next trigger reads afresh.
    let changed = world.int(43);
    world.result = Some(world.dict(&[("total", changed)]));
    let mut evaluator = Evaluator::new(
        &plan,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    assert_eq!(
        evaluator.field(FieldId(0)).value(),
        Some(&SafeValue::Int(43))
    );
    assert_eq!(world.roots_read(), 2);
}

#[test]
fn a_read_nothing_needs_is_never_performed() {
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(
        vec![binding(0)],
        vec![field_of(0, ScalarType::Int)],
        None,
        vec![],
        &limits,
    )
    .unwrap();
    let mut world = World::new();
    let mut scratch = TriggerScratch::default();
    let _ = Evaluator::new(
        &plan,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    assert_eq!(world.roots_read(), 0);
}

#[test]
fn clearing_the_scratch_releases_every_captured_value() {
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(
        vec![binding(0)],
        vec![field_of(0, ScalarType::String)],
        None,
        vec![],
        &limits,
    )
    .unwrap();
    let mut world = World::new();
    let text = world.string("secret");
    world.bindings.insert(0, text);
    let mut scratch = TriggerScratch::default();
    Evaluator::new(
        &plan,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    )
    .field(FieldId(0));
    assert!(!scratch.is_empty());
    scratch.clear();
    assert!(scratch.is_empty());
}

#[test]
fn mixed_numeric_comparisons_are_exact_at_integer_and_float_boundaries() {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let cases = [
        (1, 1.0, Equal),
        (0, -0.0, Equal),
        (0, 0.5, Less),
        (0, -0.5, Greater),
        (-1, -1.5, Greater),
        (1, 1.5, Less),
        (0, f64::from_bits(1), Less),
        (0, -f64::from_bits(1), Greater),
        (9_007_199_254_740_993, 9_007_199_254_740_992.0, Greater),
        (-9_007_199_254_740_993, -9_007_199_254_740_992.0, Less),
        (i64::MIN, -9_223_372_036_854_775_808.0, Equal),
        (i64::MIN + 1, -9_223_372_036_854_775_808.0, Greater),
        (i64::MAX, 9_223_372_036_854_775_808.0, Less),
        (i64::MAX, 9_223_372_036_854_774_784.0, Greater),
        (i64::MIN, f64::MIN, Greater),
        (i64::MAX, f64::MAX, Less),
    ];
    for (integer, number, ordering) in cases {
        for (left, right, order) in [
            (SafeValue::Int(integer), float(number), ordering),
            (float(number), SafeValue::Int(integer), ordering.reverse()),
        ] {
            for op in OPS {
                let expected = match op {
                    CompareOp::Eq => order == Equal,
                    CompareOp::Ne => order != Equal,
                    CompareOp::Gt => order == Greater,
                    CompareOp::Ge => order != Less,
                    CompareOp::Lt => order == Less,
                    CompareOp::Le => order != Greater,
                };
                assert_eq!(
                    compare(op, left.clone(), right.clone()),
                    yes_no(expected),
                    "{left:?} {op:?} {right:?}"
                );
            }
        }
    }
}

/// Compares binding 0 (a long string) with `right`, both read as strings, under every operator.
fn compare_long(world: &mut World, right: Operand, op: CompareOp) -> Truth {
    let limits = ReadLimits::default();
    let plan = TriggerPlan::new(
        vec![binding(0), binding(1)],
        vec![
            field_of(0, ScalarType::String),
            field_of(1, ScalarType::String),
        ],
        None,
        vec![],
        &limits,
    )
    .unwrap();
    let mut scratch = TriggerScratch::default();
    let mut evaluator = Evaluator::new(
        &plan,
        world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    );
    evaluator.test(&Condition::Compare {
        op,
        left: Operand::Field(FieldId(0)),
        right,
    })
}

#[test]
fn a_string_over_the_read_limit_differs_from_any_usable_string() {
    let max = ReadLimits::default().max_string_bytes;
    let long = "a".repeat(max + 1);
    let fits = "a".repeat(max);
    let mut world = World::new();
    let text = world.string(&long);
    world.bindings.insert(0, text);
    let short = world.string(&fits);
    world.bindings.insert(1, short);
    // Against a literal, or a field within the limit: the long one is longer, so they differ.
    for right in [
        Operand::Literal(SafeValue::Str(fits.as_str().into())),
        Operand::Field(FieldId(1)),
    ] {
        assert_eq!(
            compare_long(&mut world, right.clone(), CompareOp::Eq),
            Truth::False
        );
        assert_eq!(
            compare_long(&mut world, right.clone(), CompareOp::Ne),
            Truth::True
        );
        for op in [CompareOp::Gt, CompareOp::Ge, CompareOp::Lt, CompareOp::Le] {
            assert_eq!(
                compare_long(&mut world, right.clone(), op),
                unavailable_over_limit()
            );
        }
    }
    // A multi-byte start backs off inside a character (4,095 bytes kept), and a string of 4,096
    // is still certainly shorter than the long one: decided.
    let wide = format!("a{}", "é".repeat(max / 2));
    let text = world.string(&wide);
    world.bindings.insert(0, text);
    let at_limit = Operand::Literal(SafeValue::Str("b".repeat(max).into()));
    assert_eq!(
        compare_long(&mut world, at_limit.clone(), CompareOp::Eq),
        Truth::False
    );
    assert_eq!(
        compare_long(&mut world, at_limit, CompareOp::Ne),
        Truth::True
    );
    let text = world.string(&long);
    world.bindings.insert(0, text);
    // The usable string on the left and the long one on the right: decided the same way.
    {
        let limits = ReadLimits::default();
        let plan = TriggerPlan::new(
            vec![binding(0)],
            vec![field_of(0, ScalarType::String)],
            None,
            vec![],
            &limits,
        )
        .unwrap();
        let mut scratch = TriggerScratch::default();
        let mut evaluator = Evaluator::new(
            &plan,
            &mut world,
            TriggerInputs::default(),
            &limits,
            &mut scratch,
        );
        for (op, expected) in [(CompareOp::Eq, Truth::False), (CompareOp::Ne, Truth::True)] {
            let condition = Condition::Compare {
                op,
                left: Operand::Literal(SafeValue::Str(fits.as_str().into())),
                right: Operand::Field(FieldId(0)),
            };
            assert_eq!(evaluator.test(&condition), expected);
        }
    }
    // Both over the limit: they could be equal, so it stays unavailable.
    let other = world.string(&long);
    world.bindings.insert(1, other);
    for op in [CompareOp::Eq, CompareOp::Ne] {
        assert_eq!(
            compare_long(&mut world, Operand::Field(FieldId(1)), op),
            unavailable_over_limit()
        );
    }
    // Against a value that isn't a string: decided as before.
    assert_eq!(
        compare_long(
            &mut world,
            Operand::Literal(SafeValue::Int(1)),
            CompareOp::Eq
        ),
        unavailable_over_limit()
    );
}
