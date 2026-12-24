//! A plan that breaks a limit or a reference can't be built.

use struct_capture_core::{
    ActionPlan, CompareOp, Condition, ExceptionField, FieldId, FieldPlan, FiniteF64, IfRead,
    ObservationPlan, Operand, PlanError, ReadExpr, ReadId, ReadLimits, ReadPath, Root, RulePlan,
    SafeValue, ScalarType, StartPlan, StartSlotId, StateOperand, Step, TriggerPlan,
};

use crate::support::*;

fn build(reads: Vec<ReadPath>, fields: Vec<FieldPlan>) -> Result<TriggerPlan, PlanError> {
    TriggerPlan::new(reads, fields, None, vec![], &ReadLimits::default())
}

fn gated(reads: Vec<ReadPath>, gate: Condition) -> Result<TriggerPlan, PlanError> {
    TriggerPlan::new(reads, vec![], Some(gate), vec![], &ReadLimits::default())
}

fn literal(value: SafeValue, ty: ScalarType) -> FieldPlan {
    FieldPlan {
        read: ReadExpr::Literal(value),
        ty,
    }
}

fn truthy() -> Condition {
    Condition::Compare {
        op: CompareOp::Eq,
        left: Operand::Literal(SafeValue::Int(1)),
        right: Operand::Literal(SafeValue::Int(1)),
    }
}

#[test]
fn a_path_may_have_four_steps_after_its_root_and_no_more() {
    let keys = ["a", "b", "c", "d", "e"];
    assert!(build(vec![result_path(&keys[..4])], vec![]).is_ok());
    assert_eq!(
        build(vec![result_path(&keys)], vec![]),
        Err(PlanError::PathTooLong)
    );

    // Under args, the binding is the root and doesn't count as a step.
    let steps = |n: usize| keys[..n].iter().map(|name| key(name)).collect::<Vec<_>>();
    assert!(build(vec![path(Root::Binding(0), steps(4))], vec![]).is_ok());
    assert_eq!(
        build(vec![path(Root::Binding(0), steps(5))], vec![]),
        Err(PlanError::PathTooLong)
    );
}

#[test]
fn positions_count_as_steps_and_are_distinct_from_string_keys() {
    let positions = |n| path(Root::Result, vec![Step::Index(i32::MAX as u32); n]);
    assert!(build(vec![positions(4)], vec![]).is_ok());
    assert_eq!(
        build(vec![positions(5)], vec![]),
        Err(PlanError::PathTooLong)
    );
    let indexed = |index| path(Root::Result, vec![Step::Index(index)]);
    assert!(build(vec![indexed(0), result_path(&["0"])], vec![]).is_ok());
    assert_eq!(
        build(vec![indexed(i32::MAX as u32 + 1)], vec![]),
        Err(PlanError::InvalidIndex)
    );
}

#[test]
fn fixed_roots_take_no_steps() {
    for root in [
        Root::Start(StartSlotId(0)),
        Root::DurationNs,
        Root::DurationS,
        Root::Exception(ExceptionField::Message),
    ] {
        assert!(build(vec![path(root, vec![])], vec![]).is_ok());
        assert_eq!(
            build(vec![path(root, vec![key("a")])], vec![]),
            Err(PlanError::StepsOnFixedRoot)
        );
    }
}

#[test]
fn a_repeated_path_must_share_one_read() {
    assert_eq!(
        build(vec![result_path(&["a"]), result_path(&["a"])], vec![]),
        Err(PlanError::DuplicateRead)
    );
    // The same name by a different step kind is a different path.
    let by_key = path(Root::Result, vec![key("a")]);
    let by_field = path(Root::Result, vec![stored("a")]);
    assert!(build(vec![by_key, by_field], vec![]).is_ok());
}

#[test]
fn eight_inputs_are_allowed_across_the_whole_observation_and_nine_are_not() {
    let limits = ReadLimits::default();
    let reads = |range: std::ops::Range<u32>| -> Vec<ReadPath> { range.map(binding).collect() };
    let trigger = |range| TriggerPlan::new(reads(range), vec![], None, vec![], &limits).unwrap();

    // One point can't hold nine at all.
    assert_eq!(
        TriggerPlan::new(reads(0..9), vec![], None, vec![], &limits),
        Err(PlanError::TooManyInputs)
    );

    let start = StartPlan::new(trigger(0..3), vec![]).unwrap();
    assert!(
        ObservationPlan::new(Some(start.clone()), vec![trigger(3..8)], vec![], &limits).is_ok()
    );
    // A path read at entry and again at return counts twice.
    assert_eq!(
        ObservationPlan::new(Some(start), vec![trigger(0..6)], vec![], &limits),
        Err(PlanError::TooManyInputs)
    );
}

#[test]
fn saved_values_and_durations_do_not_consume_live_input_budget() {
    let limits = ReadLimits::default();
    let start = StartPlan::new(
        build(vec![binding(0)], vec![field_of(0, ScalarType::Int)]).unwrap(),
        vec![FieldId(0)],
    )
    .unwrap();
    let mut reads: Vec<_> = (1..8).map(binding).collect();
    reads.extend([
        path(Root::Start(StartSlotId(0)), vec![]),
        path(Root::DurationNs, vec![]),
        path(Root::DurationS, vec![]),
    ]);
    let end = build(reads.clone(), vec![]).unwrap();
    assert!(ObservationPlan::new(Some(start.clone()), vec![], vec![end], &limits).is_ok());
    reads.push(binding(8));
    let end = build(reads, vec![]).unwrap();
    assert_eq!(
        ObservationPlan::new(Some(start), vec![], vec![end], &limits),
        Err(PlanError::TooManyInputs)
    );
}

#[test]
fn condition_operations_follow_the_agreed_counting() {
    // complete == true AND total >= 40 costs 3.
    let three = Condition::And(vec![truthy(), truthy()].into());
    let plan = gated(vec![], three).unwrap();
    assert_eq!(plan.condition_ops(), 3);

    // A conditional read costs its branch selection, its condition and its longer branch.
    let inner = ReadExpr::If(Box::new(IfRead {
        when: truthy(),
        then: ReadExpr::Literal(SafeValue::Int(1)),
        otherwise: ReadExpr::Literal(SafeValue::Int(2)),
    }));
    let outer = ReadExpr::If(Box::new(IfRead {
        when: truthy(),
        then: inner,
        otherwise: ReadExpr::Literal(SafeValue::Int(3)),
    }));
    let plan = build(
        vec![],
        vec![FieldPlan {
            read: outer,
            ty: ScalarType::Int,
        }],
    )
    .unwrap();
    assert_eq!(plan.condition_ops(), 4);
}

#[test]
fn thirty_two_condition_operations_are_allowed_and_thirty_three_are_not() {
    let limits = ReadLimits::default();
    let flat = |comparisons: usize| {
        let items: Vec<Condition> = (0..comparisons).map(|_| truthy()).collect();
        Condition::And(items.into())
    };
    assert_eq!(gated(vec![], flat(31)).unwrap().condition_ops(), 32);
    assert_eq!(gated(vec![], flat(32)), Err(PlanError::TooManyConditionOps));

    // The limit also spans the observation's execution points.
    let half = gated(vec![], flat(16)).unwrap();
    assert_eq!(half.condition_ops(), 17);
    let start = StartPlan::new(half.clone(), vec![]).unwrap();
    assert_eq!(
        ObservationPlan::new(Some(start), vec![half], vec![], &limits),
        Err(PlanError::TooManyConditionOps)
    );
}

#[test]
fn rule_and_action_conditions_count_too() {
    let many = |n: usize| {
        let items: Vec<Condition> = (0..n).map(|_| truthy()).collect();
        Condition::Or(items.into())
    };
    let plan = TriggerPlan::new(
        vec![],
        vec![],
        None,
        vec![RulePlan {
            when: Some(many(16)),
            actions: vec![ActionPlan {
                when: Some(many(16)),
                ..ActionPlan::default()
            }]
            .into(),
        }],
        &ReadLimits::default(),
    );
    assert_eq!(plan, Err(PlanError::TooManyConditionOps));
}

#[test]
fn every_reference_must_resolve() {
    assert_eq!(
        build(
            vec![],
            vec![FieldPlan {
                read: ReadExpr::Path(ReadId(0)),
                ty: ScalarType::Int,
            }]
        ),
        Err(PlanError::UnknownRead)
    );
    assert_eq!(
        gated(vec![], Condition::Present(StateOperand::Path(ReadId(0)))),
        Err(PlanError::UnknownRead)
    );
    assert_eq!(
        gated(vec![], Condition::IsNull(StateOperand::Field(FieldId(0)))),
        Err(PlanError::UnknownField)
    );
    assert_eq!(
        gated(
            vec![],
            Condition::Compare {
                op: CompareOp::Eq,
                left: Operand::Field(FieldId(4)),
                right: Operand::Literal(SafeValue::Int(1)),
            }
        ),
        Err(PlanError::UnknownField)
    );
    assert_eq!(
        TriggerPlan::new(
            vec![],
            vec![],
            None,
            vec![RulePlan {
                when: None,
                actions: vec![ActionPlan {
                    uses: vec![FieldId(0)].into(),
                    ..ActionPlan::default()
                }]
                .into(),
            }],
            &ReadLimits::default(),
        ),
        Err(PlanError::UnknownField)
    );
    let trigger = build(vec![binding(0)], vec![field_of(0, ScalarType::Int)]).unwrap();
    assert_eq!(
        StartPlan::new(trigger.clone(), vec![FieldId(1)]),
        Err(PlanError::UnknownField)
    );

    // An end-phase start['x'] with no matching saved value.
    let limits = ReadLimits::default();
    let end = build(vec![path(Root::Start(StartSlotId(0)), vec![])], vec![]).unwrap();
    assert_eq!(
        ObservationPlan::new(None, vec![end.clone()], vec![], &limits),
        Err(PlanError::UnknownStartSlot)
    );
    let saved = StartPlan::new(
        build(vec![binding(0)], vec![field_of(0, ScalarType::Int)]).unwrap(),
        vec![FieldId(0)],
    )
    .unwrap();
    assert!(ObservationPlan::new(Some(saved), vec![end], vec![], &limits).is_ok());
}

#[test]
fn a_literal_must_match_its_declared_type_exactly() {
    let float = SafeValue::Float(FiniteF64::new(1.0).unwrap());
    for (value, ty) in [
        (float.clone(), ScalarType::Int),
        (SafeValue::Int(1), ScalarType::Float),
        (SafeValue::Bool(true), ScalarType::Int),
        (SafeValue::Str("1".into()), ScalarType::Int),
    ] {
        assert_eq!(
            build(vec![], vec![literal(value, ty)]),
            Err(PlanError::LiteralType)
        );
    }
    assert!(build(vec![], vec![literal(float, ScalarType::Float)]).is_ok());

    // Both branches of a conditional read are checked.
    let unused_branch = ReadExpr::If(Box::new(IfRead {
        when: truthy(),
        then: ReadExpr::Literal(SafeValue::Int(1)),
        otherwise: ReadExpr::Literal(SafeValue::Bool(true)),
    }));
    assert_eq!(
        build(
            vec![],
            vec![FieldPlan {
                read: unused_branch,
                ty: ScalarType::Int,
            }]
        ),
        Err(PlanError::LiteralType)
    );
}

#[test]
fn a_literal_string_stays_within_the_string_limit() {
    let at_limit = "a".repeat(ReadLimits::default().max_string_bytes);
    assert!(build(
        vec![],
        vec![literal(
            SafeValue::Str(at_limit.as_str().into()),
            ScalarType::String
        )]
    )
    .is_ok());
    let over = format!("{at_limit}a");
    assert_eq!(
        build(
            vec![],
            vec![literal(
                SafeValue::Str(over.as_str().into()),
                ScalarType::String
            )]
        ),
        Err(PlanError::LiteralTooLong)
    );
    assert_eq!(
        gated(
            vec![],
            Condition::Compare {
                op: CompareOp::Eq,
                left: Operand::Literal(SafeValue::Str(over.into())),
                right: Operand::Literal(SafeValue::Int(1)),
            }
        ),
        Err(PlanError::LiteralTooLong)
    );
}

#[test]
fn field_cycles_are_refused() {
    let depends_on = |id: u16| FieldPlan {
        read: ReadExpr::If(Box::new(IfRead {
            when: Condition::Present(StateOperand::Field(FieldId(id))),
            then: ReadExpr::Literal(SafeValue::Int(1)),
            otherwise: ReadExpr::Literal(SafeValue::Int(2)),
        })),
        ty: ScalarType::Int,
    };
    assert_eq!(
        build(vec![], vec![depends_on(0)]),
        Err(PlanError::FieldCycle)
    );
    assert_eq!(
        build(vec![], vec![depends_on(1), depends_on(0)]),
        Err(PlanError::FieldCycle)
    );
    assert!(build(
        vec![],
        vec![depends_on(1), literal(SafeValue::Int(1), ScalarType::Int)]
    )
    .is_ok());
}

#[test]
fn nesting_past_the_depth_limit_is_refused_before_it_can_recurse_far() {
    fn nested(depth: usize) -> Condition {
        (0..depth).fold(truthy(), |inner, _| Condition::Not(Box::new(inner)))
    }
    let limits = ReadLimits {
        max_condition_ops: 10_000,
        ..ReadLimits::default()
    };
    let gated = |gate| TriggerPlan::new(vec![], vec![], Some(gate), vec![], &limits);
    assert!(gated(nested(limits.max_expression_depth - 1)).is_ok());
    assert_eq!(
        gated(nested(limits.max_expression_depth)),
        Err(PlanError::TooDeep)
    );
    assert_eq!(gated(nested(2_000)), Err(PlanError::TooDeep));
}

#[test]
fn nesting_through_fields_has_a_separate_dependency_limit() {
    let limits = ReadLimits {
        max_condition_ops: 10_000,
        max_fields: 1_000,
        ..ReadLimits::default()
    };
    let chain = |length: u16| -> Vec<FieldPlan> {
        (0..length)
            .map(|id| {
                if id + 1 == length {
                    literal(SafeValue::Int(1), ScalarType::Int)
                } else {
                    FieldPlan {
                        read: ReadExpr::If(Box::new(IfRead {
                            when: Condition::Present(StateOperand::Field(FieldId(id + 1))),
                            then: ReadExpr::Literal(SafeValue::Int(1)),
                            otherwise: ReadExpr::Literal(SafeValue::Int(2)),
                        })),
                        ty: ScalarType::Int,
                    }
                }
            })
            .collect()
    };
    let build = |fields| TriggerPlan::new(vec![], fields, None, vec![], &limits);
    assert!(build(chain(16)).is_ok());
    assert_eq!(build(chain(17)), Err(PlanError::TooDeep));
    assert_eq!(build(chain(200)), Err(PlanError::TooDeep));
}

#[test]
fn and_and_or_need_at_least_two_operands() {
    for condition in [
        Condition::And(vec![].into()),
        Condition::Or(vec![truthy()].into()),
    ] {
        assert_eq!(
            gated(vec![], condition),
            Err(PlanError::EmptyBooleanOperands)
        );
    }
}

#[test]
fn only_the_longest_exit_counts_because_only_one_can_run() {
    let limits = ReadLimits::default();
    let flat = |comparisons: usize| {
        let items: Vec<Condition> = (0..comparisons).map(|_| truthy()).collect();
        gated(vec![], Condition::And(items.into())).unwrap()
    };
    // Return and unwind at 20 operations each: only one of them runs.
    let exits = || vec![flat(19), flat(19)];
    assert!(ObservationPlan::new(None, vec![], exits(), &limits).is_ok());
    assert_eq!(
        ObservationPlan::new(None, exits(), vec![], &limits),
        Err(PlanError::TooManyConditionOps)
    );

    // The start always runs, so it adds to the longest exit.
    let start = StartPlan::new(flat(19), vec![]).unwrap();
    assert_eq!(
        ObservationPlan::new(Some(start), vec![], exits(), &limits),
        Err(PlanError::TooManyConditionOps)
    );

    // Reads still count at every execution point, including exits.
    let reads = |range: std::ops::Range<u32>| {
        TriggerPlan::new(range.map(binding).collect(), vec![], None, vec![], &limits).unwrap()
    };
    assert_eq!(
        ObservationPlan::new(None, vec![], vec![reads(0..5), reads(0..4)], &limits),
        Err(PlanError::TooManyInputs)
    );
}

#[test]
fn fields_rules_and_actions_have_finite_limits() {
    let limits = ReadLimits {
        max_fields: 2,
        max_rules: 2,
        max_actions: 2,
        ..ReadLimits::default()
    };
    let field = || field_of(0, ScalarType::Int);
    let fields = |count: usize| (0..count).map(|_| field()).collect::<Vec<_>>();
    let with_fields =
        |count| TriggerPlan::new(vec![binding(0)], fields(count), None, vec![], &limits);
    assert!(with_fields(2).is_ok());
    assert_eq!(with_fields(3), Err(PlanError::TooManyFields));

    let action = ActionPlan::default;
    let rule = |actions: usize| RulePlan {
        when: None,
        actions: (0..actions).map(|_| action()).collect(),
    };
    let with_rules = |rules| TriggerPlan::new(vec![], vec![], None, rules, &limits);
    assert!(with_rules(vec![rule(1), rule(1)]).is_ok());
    assert_eq!(
        with_rules(vec![rule(0), rule(0), rule(0)]),
        Err(PlanError::TooManyRules)
    );
    // Actions count across a trigger's rules.
    assert_eq!(
        with_rules(vec![rule(2), rule(1)]),
        Err(PlanError::TooManyActions)
    );

    // An action can't list a field more often than the trigger may hold fields.
    let repeated = ActionPlan {
        uses: vec![FieldId(0); 3].into(),
        ..ActionPlan::default()
    };
    assert_eq!(
        TriggerPlan::new(
            vec![binding(0)],
            fields(1),
            None,
            vec![RulePlan {
                when: None,
                actions: vec![repeated].into(),
            }],
            &limits,
        ),
        Err(PlanError::TooManyFields)
    );

    // A start plan can't save more values than the trigger has fields.
    let trigger = with_fields(1).unwrap();
    assert_eq!(
        StartPlan::new(trigger, vec![FieldId(0), FieldId(0)]),
        Err(PlanError::TooManyFields)
    );
}

#[test]
fn a_literal_key_stays_within_the_string_limit() {
    let max = ReadLimits::default().max_string_bytes;
    let at_limit = "k".repeat(max);
    let over = "k".repeat(max + 1);
    assert!(build(vec![path(Root::Result, vec![key(&at_limit)])], vec![]).is_ok());
    for step in [key(&over), stored(&over)] {
        assert_eq!(
            build(vec![path(Root::Result, vec![step])], vec![]),
            Err(PlanError::KeyTooLong)
        );
    }
}

/// Fields linked so each depends on the next (`forward`) or the previous (`!forward`). Field
/// order changes which one validation visits first, and it must not change the answer.
fn linked_fields(length: u16, forward: bool) -> Vec<FieldPlan> {
    (0..length)
        .map(|id| {
            let next = if forward {
                (id + 1 < length).then(|| id + 1)
            } else {
                id.checked_sub(1)
            };
            match next {
                None => literal(SafeValue::Int(1), ScalarType::Int),
                Some(next) => FieldPlan {
                    read: ReadExpr::If(Box::new(IfRead {
                        when: Condition::Present(StateOperand::Field(FieldId(next))),
                        then: ReadExpr::Literal(SafeValue::Int(1)),
                        otherwise: ReadExpr::Literal(SafeValue::Int(2)),
                    })),
                    ty: ScalarType::Int,
                },
            }
        })
        .collect()
}

#[test]
fn the_depth_limit_does_not_depend_on_field_order() {
    // Cached field heights must retain the independent dependency bound in either order.
    for max_field_dependency_depth in 1..=24 {
        let limits = ReadLimits {
            max_condition_ops: 10_000,
            max_fields: 1_000,
            max_field_dependency_depth,
            ..ReadLimits::default()
        };
        let check = |fields| TriggerPlan::new(vec![], fields, None, vec![], &limits);
        for length in 1..=12 {
            let forward = check(linked_fields(length, true));
            let reversed = check(linked_fields(length, false));
            // Each field is one dependency level, independent of its expression syntax.
            let fits = usize::from(length) <= max_field_dependency_depth;
            assert_eq!(
                forward.is_ok(),
                fits,
                "forward {length} at {max_field_dependency_depth}"
            );
            assert_eq!(
                reversed.is_ok(),
                fits,
                "reversed {length} at {max_field_dependency_depth}"
            );
        }
    }
    // Past the limit, a reversed chain must not reach evaluation either.
    let limits = ReadLimits {
        max_condition_ops: 10_000,
        max_fields: 1_000,
        ..ReadLimits::default()
    };
    assert_eq!(
        TriggerPlan::new(vec![], linked_fields(500, false), None, vec![], &limits),
        Err(PlanError::TooDeep)
    );
}

#[test]
fn rules_are_limited_across_the_whole_definition() {
    let limits = ReadLimits {
        max_rules: 2,
        ..ReadLimits::default()
    };
    let one_rule =
        || TriggerPlan::new(vec![], vec![], None, vec![RulePlan::default()], &limits).unwrap();
    let no_rules = || TriggerPlan::new(vec![], vec![], None, vec![], &limits).unwrap();

    assert!(ObservationPlan::new(None, vec![one_rule()], vec![one_rule()], &limits).is_ok());
    assert_eq!(
        ObservationPlan::new(
            None,
            vec![one_rule()],
            vec![one_rule(), one_rule()],
            &limits
        ),
        Err(PlanError::TooManyRules)
    );
    // A point with no rules still costs a trigger, so exits can't grow without bound.
    assert_eq!(
        ObservationPlan::new(
            None,
            vec![],
            vec![no_rules(), no_rules(), no_rules()],
            &limits
        ),
        Err(PlanError::TooManyRules)
    );
    // The start's rule is separate from the definition's `on` rules.
    let start = StartPlan::new(one_rule(), vec![]).unwrap();
    assert!(
        ObservationPlan::new(Some(start), vec![one_rule(), one_rule()], vec![], &limits).is_ok()
    );
}

#[test]
fn field_references_do_not_consume_expression_depth() {
    let limits = ReadLimits::default();
    for depth in [15, 16, 17] {
        let leaf = Condition::Compare {
            op: CompareOp::Eq,
            left: Operand::Field(FieldId(0)),
            right: Operand::Literal(SafeValue::Int(1)),
        };
        let gate = (1..depth).fold(leaf, |inner, _| Condition::Not(Box::new(inner)));
        let plan = TriggerPlan::new(
            vec![binding(0)],
            vec![field_of(0, ScalarType::Int)],
            Some(gate),
            vec![],
            &limits,
        );
        assert_eq!(plan.is_ok(), depth <= 16);
        if depth > 16 {
            assert_eq!(plan, Err(PlanError::TooDeep));
        }
    }
}
