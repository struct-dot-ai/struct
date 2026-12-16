//! Which actions run. One action's unusable value never affects another's.

use struct_capture_core::{
    ActionOutcome, ActionPlan, CompareOp, Condition, Evaluator, FieldId, Operand, ReadLimits,
    RuleOutcome, RulePlan, SafeValue, ScalarType, StateOperand, TriggerInputs, TriggerPlan,
    TriggerScratch, Truth, ValueIssue,
};

use crate::support::*;

const LIMIT: FieldId = FieldId(0);
const TOTAL: FieldId = FieldId(1);
const COMPLETE: FieldId = FieldId(2);

/// A `query.count` return rule: an event, a constant counter, and a histogram of `total`
/// recorded only when the result is complete.
fn query_count_plan() -> TriggerPlan {
    let event = ActionPlan {
        uses: vec![LIMIT, TOTAL, COMPLETE].into(),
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
    plan(
        vec![
            binding(0),
            result_path(&["total"]),
            result_path(&["complete"]),
        ],
        vec![
            field_of(0, ScalarType::Int),
            field_of(1, ScalarType::Int),
            field_of(2, ScalarType::Bool),
        ],
        vec![RulePlan {
            when: None,
            actions: vec![event, counter, histogram].into(),
        }],
    )
}

fn run(plan: &TriggerPlan, world: &mut World) -> Vec<RuleOutcome> {
    let limits = ReadLimits::default();
    let mut scratch = TriggerScratch::default();
    Evaluator::new(plan, world, TriggerInputs::default(), &limits, &mut scratch).run_rules()
}

#[test]
fn a_missing_total_skips_only_the_measurement_that_depends_on_it() {
    let mut world = World::new();
    let limit = world.int(100);
    let complete = world.boolean(true);
    world.bindings.insert(0, limit);
    world.result = Some(world.dict(&[("complete", complete)]));
    assert_eq!(
        run(&query_count_plan(), &mut world),
        [RuleOutcome::Evaluated(vec![
            ActionOutcome::Run,
            ActionOutcome::Run,
            ActionOutcome::Suppressed {
                field: TOTAL,
                issue: ValueIssue::Missing,
            },
        ])]
    );
}

#[test]
fn every_issue_suppresses_a_required_field_and_never_substitutes_zero() {
    type Make = fn(&mut World) -> Obj;
    let cases: [(ValueIssue, Make); 4] = [
        (ValueIssue::Null, World::none),
        (ValueIssue::TypeMismatch, |w| w.string("42")),
        (ValueIssue::LimitExceeded, World::big_int),
        (ValueIssue::TypeMismatch, |w| w.dict(&[])),
    ];
    for (issue, make) in cases {
        let mut world = World::new();
        let total = make(&mut world);
        let complete = world.boolean(true);
        world.result = Some(world.dict(&[("total", total), ("complete", complete)]));
        let outcomes = run(&query_count_plan(), &mut world);
        assert_eq!(
            outcomes,
            [RuleOutcome::Evaluated(vec![
                ActionOutcome::Run,
                ActionOutcome::Run,
                ActionOutcome::Suppressed {
                    field: TOTAL,
                    issue
                },
            ])]
        );
    }
}

#[test]
fn a_false_condition_filters_and_an_unavailable_one_is_reported_separately() {
    let mut world = World::new();
    let total = world.int(42);
    let complete = world.boolean(false);
    world.result = Some(world.dict(&[("total", total), ("complete", complete)]));
    assert_eq!(
        run(&query_count_plan(), &mut world),
        [RuleOutcome::Evaluated(vec![
            ActionOutcome::Run,
            ActionOutcome::Run,
            ActionOutcome::Filtered,
        ])]
    );

    let mut world = World::new();
    let total = world.int(42);
    world.result = Some(world.dict(&[("total", total)]));
    assert_eq!(
        run(&query_count_plan(), &mut world),
        [RuleOutcome::Evaluated(vec![
            ActionOutcome::Run,
            ActionOutcome::Run,
            ActionOutcome::ConditionUnavailable(ValueIssue::Missing),
        ])]
    );
}

#[test]
fn a_filtered_or_suppressed_action_stops_reading_values_it_no_longer_needs() {
    let needs_two = ActionPlan {
        requires: vec![FieldId(0), FieldId(1)].into(),
        uses: vec![FieldId(2)].into(),
        ..ActionPlan::default()
    };
    let trigger = plan(
        vec![binding(0), binding(1), binding(2)],
        vec![
            field_of(0, ScalarType::Int),
            field_of(1, ScalarType::Int),
            field_of(2, ScalarType::Int),
        ],
        vec![RulePlan {
            when: None,
            actions: vec![needs_two].into(),
        }],
    );
    let mut world = World::new();
    assert_eq!(
        run(&trigger, &mut world),
        [RuleOutcome::Evaluated(vec![ActionOutcome::Suppressed {
            field: FieldId(0),
            issue: ValueIssue::Missing,
        }])]
    );
    assert_eq!(world.roots_read(), 1);
}

#[test]
fn a_negative_measurement_is_invalid_for_counters_and_histograms() {
    for (value, invalid) in [(-1, true), (0, false), (1, false)] {
        let trigger = plan(
            vec![binding(0)],
            vec![field_of(0, ScalarType::Int)],
            vec![RulePlan {
                when: None,
                actions: vec![ActionPlan {
                    requires: vec![FieldId(0)].into(),
                    nonnegative: Some(Operand::Field(FieldId(0))),
                    ..ActionPlan::default()
                }]
                .into(),
            }],
        );
        let mut world = World::new();
        let obj = world.int(value);
        world.bindings.insert(0, obj);
        let expected = if invalid {
            ActionOutcome::InvalidMeasurement
        } else {
            ActionOutcome::Run
        };
        assert_eq!(
            run(&trigger, &mut world),
            [RuleOutcome::Evaluated(vec![expected])]
        );
    }

    let float_rule = plan(
        vec![binding(0)],
        vec![field_of(0, ScalarType::Float)],
        vec![RulePlan {
            when: None,
            actions: vec![ActionPlan {
                nonnegative: Some(Operand::Field(FieldId(0))),
                ..ActionPlan::default()
            }]
            .into(),
        }],
    );
    let mut world = World::new();
    let obj = world.float(-0.5);
    world.bindings.insert(0, obj);
    assert_eq!(
        run(&float_rule, &mut world),
        [RuleOutcome::Evaluated(vec![
            ActionOutcome::InvalidMeasurement
        ])]
    );

    // No usable value at all is invalid too, even when no `requires` said so.
    let mut world = World::new();
    assert_eq!(
        run(&float_rule, &mut world),
        [RuleOutcome::Evaluated(vec![
            ActionOutcome::InvalidMeasurement
        ])]
    );
}

#[test]
fn rules_are_independent_of_each_other() {
    let is_complete = |expected| {
        Some(Condition::Compare {
            op: CompareOp::Eq,
            left: Operand::Field(FieldId(0)),
            right: Operand::Literal(SafeValue::Bool(expected)),
        })
    };
    let trigger = plan(
        vec![result_path(&["complete"])],
        vec![field_of(0, ScalarType::Bool)],
        vec![
            RulePlan {
                when: is_complete(true),
                actions: vec![ActionPlan::default()].into(),
            },
            RulePlan {
                when: is_complete(false),
                actions: vec![ActionPlan::default()].into(),
            },
        ],
    );
    let mut world = World::new();
    let complete = world.boolean(false);
    world.result = Some(world.dict(&[("complete", complete)]));
    assert_eq!(
        run(&trigger, &mut world),
        [
            RuleOutcome::Filtered,
            RuleOutcome::Evaluated(vec![ActionOutcome::Run]),
        ]
    );
    assert_eq!(world.roots_read(), 1, "both rules share one read");

    let mut world = World::new();
    world.result = Some(world.dict(&[]));
    assert_eq!(
        run(&trigger, &mut world),
        [
            RuleOutcome::ConditionUnavailable(ValueIssue::Missing),
            RuleOutcome::ConditionUnavailable(ValueIssue::Missing),
        ]
    );
}

#[test]
fn a_gate_is_true_when_absent_and_otherwise_decides_the_whole_trigger() {
    let limits = ReadLimits::default();
    let trigger = TriggerPlan::new(
        vec![binding(0)],
        vec![],
        Some(Condition::Present(StateOperand::Path(
            struct_capture_core::ReadId(0),
        ))),
        vec![],
        &limits,
    )
    .unwrap();
    let mut scratch = TriggerScratch::default();
    let mut world = World::new();
    let gate = Evaluator::new(
        &trigger,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    )
    .gate();
    assert_eq!(gate, Truth::False);

    let no_gate = plan(vec![], vec![], vec![]);
    let mut world = World::new();
    let gate = Evaluator::new(
        &no_gate,
        &mut world,
        TriggerInputs::default(),
        &limits,
        &mut scratch,
    )
    .gate();
    assert_eq!(gate, Truth::True);
}
