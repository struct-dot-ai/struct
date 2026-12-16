//! Every read state, and that the reader stays inside its limits.

use struct_capture_core::{
    ExceptionField, FieldValue, FiniteF64, KeyClass, Presence, ReadLimits, Root, SafeValue,
    ScalarType, TriggerInputs, ValueIssue,
};

use crate::support::*;

const ALL_TYPES: [ScalarType; 4] = [
    ScalarType::Bool,
    ScalarType::Int,
    ScalarType::Float,
    ScalarType::String,
];

fn float(value: f64) -> SafeValue {
    SafeValue::Float(FiniteF64::new(value).unwrap())
}

fn assert_issue(field: &FieldValue, issue: ValueIssue, presence: Presence) {
    assert_eq!(field.issue(), Some(issue), "{field:?}");
    assert_eq!(field.presence(), presence, "{field:?}");
    assert_eq!(field.value(), None, "{field:?}");
}

/// Reads `result['x']` where x holds the object `make` builds.
fn read_x(ty: ScalarType, make: impl Fn(&mut World) -> Obj) -> FieldValue {
    let mut world = World::new();
    let value = make(&mut world);
    world.result = Some(world.dict(&[("x", value)]));
    read_as(&mut world, result_path(&["x"]), ty)
}

#[test]
fn each_scalar_is_valid_only_as_its_exact_type() {
    type Make = fn(&mut World) -> Obj;
    let cases: [(ScalarType, SafeValue, Make); 4] = [
        (ScalarType::Bool, SafeValue::Bool(true), |w| w.boolean(true)),
        (ScalarType::Int, SafeValue::Int(42), |w| w.int(42)),
        (ScalarType::Float, float(1.5), |w| w.float(1.5)),
        (ScalarType::String, SafeValue::Str("hi".into()), |w| {
            w.string("hi")
        }),
    ];
    for (found, expected, make) in &cases {
        for declared in ALL_TYPES {
            let field = read_x(declared, make);
            if declared == *found {
                assert_eq!(field.value(), Some(expected));
                assert_eq!(field.issue(), None);
                assert_eq!(field.presence(), Presence::Present);
            } else {
                assert_issue(&field, ValueIssue::TypeMismatch, Presence::Present);
            }
        }
    }
}

#[test]
fn zero_false_and_empty_string_are_values_not_absence() {
    assert_eq!(
        read_x(ScalarType::Int, |w| w.int(0)).value(),
        Some(&SafeValue::Int(0))
    );
    assert_eq!(
        read_x(ScalarType::Bool, |w| w.boolean(false)).value(),
        Some(&SafeValue::Bool(false))
    );
    assert_eq!(
        read_x(ScalarType::String, |w| w.string("")).value(),
        Some(&SafeValue::Str("".into()))
    );
}

#[test]
fn null_is_its_own_state_for_every_declared_type() {
    for declared in ALL_TYPES {
        assert_issue(
            &read_x(declared, World::none),
            ValueIssue::Null,
            Presence::Present,
        );
    }
}

#[test]
fn missing_covers_an_absent_key_an_unbound_root_and_a_step_past_none() {
    let mut world = World::new();
    world.result = Some(world.dict(&[]));
    assert_issue(
        &read_as(&mut world, result_path(&["x"]), ScalarType::Int),
        ValueIssue::Missing,
        Presence::Absent,
    );

    let mut world = World::new();
    assert_issue(
        &read_as(&mut world, binding(3), ScalarType::Int),
        ValueIssue::Missing,
        Presence::Absent,
    );
    assert_issue(
        &read_as(&mut world, result_path(&[]), ScalarType::Int),
        ValueIssue::Missing,
        Presence::Absent,
    );

    let mut world = World::new();
    let none = world.none();
    world.result = Some(world.dict(&[("a", none)]));
    assert_issue(
        &read_as(&mut world, result_path(&["a", "b"]), ScalarType::Int),
        ValueIssue::Missing,
        Presence::Absent,
    );
}

#[test]
fn a_final_object_that_is_not_a_scalar_is_a_type_mismatch() {
    // total={estimate: 42} and total=<custom object>: found, never traversed or stringified.
    for declared in ALL_TYPES {
        assert_issue(
            &read_x(declared, |w| w.dict(&[])),
            ValueIssue::TypeMismatch,
            Presence::Present,
        );
        assert_issue(
            &read_x(declared, World::opaque),
            ValueIssue::TypeMismatch,
            Presence::Present,
        );
    }
}

#[test]
fn non_finite_floats_and_lone_surrogates_are_not_safe_values() {
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert_issue(
            &read_x(ScalarType::Float, move |w| w.float(bad)),
            ValueIssue::TypeMismatch,
            Presence::Present,
        );
    }
    // A string with no UTF-8 form, read for a string field, says so; for another type it is
    // the wrong type like any string.
    assert_issue(
        &read_x(ScalarType::String, World::lone_surrogate),
        ValueIssue::InvalidString,
        Presence::Present,
    );
    assert_issue(
        &read_x(ScalarType::Int, World::lone_surrogate),
        ValueIssue::TypeMismatch,
        Presence::Present,
    );
}

#[test]
fn a_step_past_a_scalar_proves_the_path_does_not_exist() {
    type Make = fn(&mut World) -> Obj;
    let scalars: [Make; 5] = [
        |w| w.boolean(true),
        |w| w.int(1),
        |w| w.float(1.0),
        |w| w.string("s"),
        World::big_int,
    ];
    for make in scalars {
        let mut world = World::new();
        let scalar = make(&mut world);
        world.result = Some(world.dict(&[("a", scalar)]));
        for step in [key("b"), stored("b")] {
            let read = path(Root::Result, vec![key("a"), step]);
            assert_issue(
                &read_as(&mut world, read, ScalarType::Int),
                ValueIssue::TypeMismatch,
                Presence::Absent,
            );
        }
    }
}

#[test]
fn a_stored_step_on_a_dict_never_reaches_stored_field() {
    let mut world = World::new();
    let value = world.int(1);
    world.result = Some(world.dict(&[("a", value)]));
    let read = path(Root::Result, vec![stored("a")]);
    assert_issue(
        &read_as(&mut world, read, ScalarType::Int),
        ValueIssue::TypeMismatch,
        Presence::Absent,
    );
    assert_eq!(world.calls.stored_fields, 0);
}

#[test]
fn blocked_covers_custom_mappings_getters_and_blocked_roots() {
    // Indexing a custom mapping would run its __getitem__.
    let mut world = World::new();
    world.result = Some(world.opaque());
    assert_issue(
        &read_as(&mut world, result_path(&["a"]), ScalarType::Int),
        ValueIssue::BlockedRead,
        Presence::Unknown,
    );

    // A property: the adapter sees a descriptor and refuses without calling it.
    let mut world = World::new();
    world.result = Some(world.instance(&[("total", StoredKind::Getter)]));
    let read = path(Root::Result, vec![stored("total")]);
    assert_issue(
        &read_as(&mut world, read, ScalarType::Int),
        ValueIssue::BlockedRead,
        Presence::Unknown,
    );

    // An object with an unverified layout.
    let mut world = World::new();
    world.result = Some(world.opaque());
    let read = path(Root::Result, vec![stored("total")]);
    assert_issue(
        &read_as(&mut world, read, ScalarType::Int),
        ValueIssue::BlockedRead,
        Presence::Unknown,
    );

    let mut world = World::new();
    world.blocked_bindings.insert(1);
    assert_issue(
        &read_as(&mut world, binding(1), ScalarType::Int),
        ValueIssue::BlockedRead,
        Presence::Unknown,
    );
}

#[test]
fn a_custom_key_blocks_absence_but_never_gets_compared() {
    // World panics if key_equals reaches the custom key, which is what proves __eq__ doesn't run.
    let mut world = World::new();
    let custom = world.opaque();
    let value = world.int(1);
    let dict = world.raw_dict(vec![(KeyClass::Custom, custom, value)]);
    world.result = Some(dict);
    assert_issue(
        &read_as(&mut world, result_path(&["x"]), ScalarType::Int),
        ValueIssue::BlockedRead,
        Presence::Unknown,
    );
}

#[test]
fn an_exact_key_wins_over_a_custom_key_in_either_order() {
    let mut world = World::new();
    let custom = world.opaque();
    let exact = world.string("x");
    let other = world.int(7);
    let value = world.int(42);
    for entries in [
        vec![
            (KeyClass::Custom, custom, other),
            (KeyClass::ExactStr, exact, value),
        ],
        vec![
            (KeyClass::ExactStr, exact, value),
            (KeyClass::Custom, custom, other),
        ],
    ] {
        world.result = Some(world.raw_dict(entries));
        let field = read_as(&mut world, result_path(&["x"]), ScalarType::Int);
        assert_eq!(field.value(), Some(&SafeValue::Int(42)));
    }
}

#[test]
fn builtin_non_string_keys_do_not_block_absence() {
    let mut world = World::new();
    let int_key = world.int(1);
    let value = world.int(2);
    let dict = world.raw_dict(vec![(KeyClass::CannotEqualStr, int_key, value)]);
    world.result = Some(dict);
    assert_issue(
        &read_as(&mut world, result_path(&["x"]), ScalarType::Int),
        ValueIssue::Missing,
        Presence::Absent,
    );
}

#[test]
fn a_dictionary_is_refused_before_scanning_even_when_it_holds_the_key() {
    let mut world = World::new();
    let value = world.int(1);
    let limit = ReadLimits::default().max_dict_entries;
    let mut entries = vec![("x", value)];
    let names: Vec<String> = (0..limit).map(|n| format!("k{n}")).collect();
    entries.extend(names.iter().map(|name| (name.as_str(), value)));
    world.result = Some(world.dict(&entries));
    assert_issue(
        &read_as(&mut world, result_path(&["x"]), ScalarType::Int),
        ValueIssue::LimitExceeded,
        Presence::Unknown,
    );
    assert_eq!(world.calls.dict_entries_scanned, 0);
}

#[test]
fn a_dictionary_exactly_at_the_limit_is_scanned() {
    let mut world = World::new();
    let value = world.int(1);
    let limit = ReadLimits::default().max_dict_entries;
    let names: Vec<String> = (0..limit - 1).map(|n| format!("k{n}")).collect();
    let mut entries: Vec<(&str, Obj)> = names.iter().map(|name| (name.as_str(), value)).collect();
    entries.push(("x", value));
    world.result = Some(world.dict(&entries));
    let field = read_as(&mut world, result_path(&["x"]), ScalarType::Int);
    assert_eq!(field.value(), Some(&SafeValue::Int(1)));
    assert_eq!(world.calls.dict_entries_scanned, limit);
}

#[test]
fn a_dictionary_holding_more_than_it_reports_stops_at_the_limit_as_blocked() {
    let limits = ReadLimits {
        max_dict_entries: 2,
        ..ReadLimits::default()
    };
    let mut world = World::new();
    let value = world.int(1);
    let key_a = world.string("a");
    let dict = world.lying_dict(
        vec![
            (KeyClass::ExactStr, key_a, value),
            (KeyClass::ExactStr, key_a, value),
            (KeyClass::ExactStr, key_a, value),
        ],
        1,
    );
    world.result = Some(dict);
    let (field, faults) = read_with(
        &mut world,
        result_path(&["x"]),
        ScalarType::Int,
        TriggerInputs::default(),
        &limits,
    );
    assert_issue(&field, ValueIssue::BlockedRead, Presence::Unknown);
    assert_eq!(faults, 0);
    assert_eq!(world.calls.dict_entries_scanned, 3);
}

#[test]
fn strings_are_limited_in_utf8_bytes_and_never_copied_whole_when_over() {
    let max = ReadLimits::default().max_string_bytes;

    let at_limit = "é".repeat(max / 2);
    assert_eq!(at_limit.len(), max);
    let field = read_x(ScalarType::String, |w| w.string(&at_limit));
    assert_eq!(
        field.value(),
        Some(&SafeValue::Str(at_limit.as_str().into()))
    );

    let over = "a".repeat(max + 1);
    let mut world = World::new();
    let text = world.string(&over);
    world.result = Some(world.dict(&[("x", text)]));
    assert_issue(
        &read_as(&mut world, result_path(&["x"]), ScalarType::String),
        ValueIssue::LimitExceeded,
        Presence::Present,
    );
    assert_eq!(world.calls.strings_copied, 0);
}

#[test]
fn a_string_over_the_limit_keeps_the_start_that_fits_in_whole_characters() {
    let max = ReadLimits::default().max_string_bytes;
    // One byte, then two-byte characters: the cut falls inside one, so it backs off a byte.
    let over = format!("a{}", "é".repeat(max / 2));
    assert_eq!(over.len(), max + 1);
    let field = read_x(ScalarType::String, |w| w.string(&over));
    assert_issue(&field, ValueIssue::LimitExceeded, Presence::Present);
    let start = field.long_text().unwrap();
    assert_eq!(start.len(), max - 1);
    assert!(over.starts_with(start));
    // Read as another type, it is only a type mismatch, with nothing kept.
    let field = read_x(ScalarType::Int, |w| w.string(&over));
    assert_issue(&field, ValueIssue::TypeMismatch, Presence::Present);
    assert_eq!(field.long_text(), None);
}

#[test]
fn an_over_limit_value_of_the_wrong_type_is_a_type_mismatch() {
    let over = "a".repeat(ReadLimits::default().max_string_bytes + 1);
    assert_issue(
        &read_x(ScalarType::Int, |w| w.string(&over)),
        ValueIssue::TypeMismatch,
        Presence::Present,
    );
    assert_issue(
        &read_x(ScalarType::String, World::big_int),
        ValueIssue::TypeMismatch,
        Presence::Present,
    );
}

#[test]
fn an_int_outside_64_bits_is_over_a_limit() {
    assert_issue(
        &read_x(ScalarType::Int, World::big_int),
        ValueIssue::LimitExceeded,
        Presence::Present,
    );
    assert_eq!(
        read_x(ScalarType::Int, |w| w.int(i64::MIN)).value(),
        Some(&SafeValue::Int(i64::MIN))
    );
    assert_eq!(
        read_x(ScalarType::Int, |w| w.int(i64::MAX)).value(),
        Some(&SafeValue::Int(i64::MAX))
    );
}

#[test]
fn limits_are_configurable() {
    let limits = ReadLimits {
        max_string_bytes: 2,
        ..ReadLimits::default()
    };
    let mut world = World::new();
    let text = world.string("abc");
    world.bindings.insert(0, text);
    let (field, _) = read_with(
        &mut world,
        binding(0),
        ScalarType::String,
        TriggerInputs::default(),
        &limits,
    );
    assert_issue(&field, ValueIssue::LimitExceeded, Presence::Present);
}

#[test]
fn stored_fields_follow_slots_and_instance_dictionaries_under_the_same_limits() {
    let mut world = World::new();
    let total = world.int(42);
    let instance_dict = world.dict(&[("total", total)]);
    let dict_holder = world.instance(&[("total", StoredKind::InstanceDict(instance_dict))]);
    let slot_holder = world.instance(&[("next", StoredKind::Slot(dict_holder))]);
    world.result = Some(slot_holder);
    let read = path(Root::Result, vec![stored("next"), stored("total")]);
    let field = read_as(&mut world, read, ScalarType::Int);
    assert_eq!(field.value(), Some(&SafeValue::Int(42)));

    // The layout proves the field doesn't exist.
    let mut world = World::new();
    world.result = Some(world.instance(&[]));
    let read = path(Root::Result, vec![stored("total")]);
    assert_issue(
        &read_as(&mut world, read, ScalarType::Int),
        ValueIssue::Missing,
        Presence::Absent,
    );

    // An instance dictionary over the limit is refused like any other.
    let limits = ReadLimits {
        max_dict_entries: 1,
        ..ReadLimits::default()
    };
    let mut world = World::new();
    let value = world.int(1);
    let big = world.dict(&[("a", value), ("total", value)]);
    world.result = Some(world.instance(&[("total", StoredKind::InstanceDict(big))]));
    let read = path(Root::Result, vec![stored("total")]);
    let (field, _) = read_with(
        &mut world,
        read,
        ScalarType::Int,
        TriggerInputs::default(),
        &limits,
    );
    assert_issue(&field, ValueIssue::LimitExceeded, Presence::Unknown);
    assert_eq!(world.calls.dict_entries_scanned, 0);

    // The adapter says an instance dictionary but gives something else.
    let mut world = World::new();
    let not_a_dict = world.int(1);
    world.result = Some(world.instance(&[("total", StoredKind::InstanceDict(not_a_dict))]));
    let read = path(Root::Result, vec![stored("total")]);
    assert_issue(
        &read_as(&mut world, read, ScalarType::Int),
        ValueIssue::BlockedRead,
        Presence::Unknown,
    );
}

#[test]
fn a_fault_is_counted_apart_and_reads_as_blocked() {
    let mut world = World::new();
    world.fail_every_call = true;
    let (field, faults) = read_with(
        &mut world,
        result_path(&["x"]),
        ScalarType::Int,
        TriggerInputs::default(),
        &ReadLimits::default(),
    );
    assert_issue(&field, ValueIssue::BlockedRead, Presence::Unknown);
    assert_eq!(faults, 1);
}

#[test]
fn duration_reads_exist_only_at_the_operations_end() {
    let mut world = World::new();
    let end = TriggerInputs {
        start: None,
        elapsed_ns: Some(1_500_000_000),
    };
    let limits = ReadLimits::default();
    let read = || path(Root::DurationNs, vec![]);
    let (field, _) = read_with(&mut world, read(), ScalarType::Int, end, &limits);
    assert_eq!(field.value(), Some(&SafeValue::Int(1_500_000_000)));

    let (field, _) = read_with(
        &mut world,
        path(Root::DurationS, vec![]),
        ScalarType::Float,
        end,
        &limits,
    );
    assert_eq!(field.value(), Some(&float(1.5)));

    // A stopped operation has no elapsed value, so no completed duration can be reported.
    for (root, ty) in [
        (Root::DurationNs, ScalarType::Int),
        (Root::DurationS, ScalarType::Float),
    ] {
        let (field, _) = read_with(
            &mut world,
            path(root, vec![]),
            ty,
            TriggerInputs::default(),
            &limits,
        );
        assert_issue(&field, ValueIssue::Missing, Presence::Absent);
    }

    // Too long for an i64 of nanoseconds.
    let (field, _) = read_with(
        &mut world,
        read(),
        ScalarType::Int,
        TriggerInputs {
            start: None,
            elapsed_ns: Some(u64::MAX),
        },
        &limits,
    );
    assert_issue(&field, ValueIssue::LimitExceeded, Presence::Present);
}

#[test]
fn start_slots_replay_the_saved_value_or_its_state_without_touching_the_application() {
    let limits = ReadLimits::default();
    let slots = slots_holding(7);
    let inputs = TriggerInputs {
        start: Some(&slots),
        elapsed_ns: None,
    };
    let saved = || path(Root::Start(struct_capture_core::StartSlotId(0)), vec![]);

    let mut world = World::new();
    let (field, _) = read_with(&mut world, saved(), ScalarType::Int, inputs, &limits);
    assert_eq!(field.value(), Some(&SafeValue::Int(7)));
    assert_eq!(world.roots_read(), 0);

    // The start read found nothing, and the end phase sees that same answer.
    let mut empty = World::new();
    let slots = slots_from(World::new(), binding(9), ScalarType::Int);
    let inputs = TriggerInputs {
        start: Some(&slots),
        elapsed_ns: None,
    };
    let (field, _) = read_with(&mut empty, saved(), ScalarType::Int, inputs, &limits);
    assert_issue(&field, ValueIssue::Missing, Presence::Absent);

    // A slot the invocation never saved.
    let (field, _) = read_with(
        &mut empty,
        saved(),
        ScalarType::Int,
        TriggerInputs::default(),
        &limits,
    );
    assert_issue(&field, ValueIssue::Missing, Presence::Absent);

    // A string over the limit saved at the start keeps the part kept of it at the end too.
    let over = "a".repeat(limits.max_string_bytes + 1);
    let mut world = World::new();
    let text = world.string(&over);
    world.bindings.insert(0, text);
    let slots = slots_from(world, binding(0), ScalarType::String);
    let inputs = TriggerInputs {
        start: Some(&slots),
        elapsed_ns: None,
    };
    let (field, _) = read_with(&mut empty, saved(), ScalarType::String, inputs, &limits);
    assert_issue(&field, ValueIssue::LimitExceeded, Presence::Present);
    assert_eq!(
        field.long_text().map(str::len),
        Some(limits.max_string_bytes)
    );

    // A string with no UTF-8 form saved at the start is still a string at the end: invalid for
    // a string capture, the wrong type for any other.
    let mut world = World::new();
    let text = world.lone_surrogate();
    world.bindings.insert(0, text);
    let slots = slots_from(world, binding(0), ScalarType::String);
    for (ty, issue) in [
        (ScalarType::String, ValueIssue::InvalidString),
        (ScalarType::Int, ValueIssue::TypeMismatch),
    ] {
        let inputs = TriggerInputs {
            start: Some(&slots),
            elapsed_ns: None,
        };
        let (field, _) = read_with(&mut empty, saved(), ty, inputs, &limits);
        assert_issue(&field, issue, Presence::Present);
    }
}

#[test]
fn exception_reads_come_from_runtime_metadata() {
    let root = |field| path(Root::Exception(field), vec![]);

    let mut world = World::new();
    world.exception_text.insert("type", "ValueError".to_owned());
    world.cancelled = Some(true);
    let field = read_as(&mut world, root(ExceptionField::Type), ScalarType::String);
    assert_eq!(field.value(), Some(&SafeValue::Str("ValueError".into())));
    let field = read_as(
        &mut world,
        root(ExceptionField::IsCancellation),
        ScalarType::Bool,
    );
    assert_eq!(field.value(), Some(&SafeValue::Bool(true)));

    // No exception at this point.
    let field = read_as(
        &mut world,
        root(ExceptionField::Message),
        ScalarType::String,
    );
    assert_issue(&field, ValueIssue::Missing, Presence::Absent);

    // Over the string limit, whether the adapter noticed or not.
    let over = "x".repeat(ReadLimits::default().max_string_bytes + 1);
    world.exception_text.insert("stacktrace", over);
    let field = read_as(
        &mut world,
        root(ExceptionField::Stacktrace),
        ScalarType::String,
    );
    assert_issue(&field, ValueIssue::LimitExceeded, Presence::Present);

    // A custom __str__ means the message can't be read safely.
    let mut world = World::new();
    world.exception_blocked = true;
    let field = read_as(
        &mut world,
        root(ExceptionField::Message),
        ScalarType::String,
    );
    assert_issue(&field, ValueIssue::BlockedRead, Presence::Unknown);
}

#[test]
fn state_names_match_the_field_states_contract() {
    assert_eq!(ValueIssue::Missing.as_str(), "missing");
    assert_eq!(ValueIssue::Null.as_str(), "null");
    assert_eq!(ValueIssue::TypeMismatch.as_str(), "type_mismatch");
    assert_eq!(ValueIssue::BlockedRead.as_str(), "blocked_read");
    assert_eq!(ValueIssue::LimitExceeded.as_str(), "limit_exceeded");
}

#[test]
fn text_over_the_limit_is_refused_even_when_the_adapter_hands_it_over() {
    let over = "a".repeat(ReadLimits::default().max_string_bytes + 1);
    let mut world = World::new();
    world.ignores_limits = true;
    let text = world.string(&over);
    world.bindings.insert(0, text);
    assert_issue(
        &read_as(&mut world, binding(0), ScalarType::String),
        ValueIssue::LimitExceeded,
        Presence::Present,
    );

    world.exception_text.insert("message", over);
    assert_issue(
        &read_as(
            &mut world,
            path(Root::Exception(ExceptionField::Message), vec![]),
            ScalarType::String,
        ),
        ValueIssue::LimitExceeded,
        Presence::Present,
    );
}

#[test]
fn a_class_dictionary_over_the_limit_is_reported_as_a_limit() {
    let mut world = World::new();
    world.result = Some(world.instance(&[("total", StoredKind::ClassDictOverLimit)]));
    let read = path(Root::Result, vec![stored("total")]);
    assert_issue(
        &read_as(&mut world, read, ScalarType::Int),
        ValueIssue::LimitExceeded,
        Presence::Unknown,
    );
}
