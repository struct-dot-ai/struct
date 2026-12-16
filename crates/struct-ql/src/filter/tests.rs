use super::{Node, Position, Unparsed, Value};
use crate::parse::{
    filter_variables, omit_filter_predicates, parse_filter, print_filter, MAX_DEPTH, MAX_TEXT,
};

#[test]
fn boolean_precedence_and_predicate_forms() {
    let text =
        "NOT ok exist OR t between -2 and 7 path not contain 'abc' AND hasAny(tags[], [true,002])";
    let tree = parse_filter(text).unwrap();
    assert_eq!(print_filter(&tree), "(NOT ok EXISTS OR (t BETWEEN -2 AND 7 AND path NOT CONTAINS 'abc' AND hasAny(tags[], [true, 2])))");
    assert_eq!(parse_filter(&print_filter(&tree)).unwrap(), tree);
}

#[test]
fn names_and_full_text() {
    let text = r#"team IN catalog('m') OR host NOT IN QUERY("my query") search('can\'t', BODY)"#;
    let tree = parse_filter(text).unwrap();
    assert_eq!(crate::parse::semijoin_targets(&tree), ["my query"]);
    assert_eq!(
        print_filter(&tree),
        r#"(team IN catalog('m') OR (host NOT IN query('my query') AND 'can\'t'))"#
    );
    assert_eq!(
        parse_filter("search(true)").unwrap(),
        Node::FullText {
            text: "True".into()
        }
    );
    assert!(matches!(
        parse_filter("count == -2e3"),
        Ok(Node::Cmp {
            value: Value::Float(-2000.0),
            ..
        })
    ));
}

#[test]
fn variable_positions_use_characters() {
    let text = "'雪🌿' a=$v or b IN $v hasAll(tags,$list) x='$skip' $path.key";
    let vars = filter_variables(text).unwrap();
    assert_eq!(
        vars.iter()
            .map(|v| (&*v.name, v.start, v.end, v.position))
            .collect::<Vec<_>>(),
        [
            ("v", 7, 9, Position::Eq),
            ("v", 18, 20, Position::In),
            ("list", 33, 38, Position::Array)
        ]
    );
    assert_eq!(
        omit_filter_predicates(text, &[7, 18, 33])
            .unwrap()
            .as_deref(),
        Some("'雪🌿' or x='$skip' $path.key")
    );
}

#[test]
fn omission_preserves_surviving_source() {
    let text = "  NOT ( a=$one  or b=$two OR c=$three )  and d=1 ";
    let vars = filter_variables(text).unwrap();
    let positions = vars.iter().map(|v| v.start).collect::<Vec<_>>();
    assert_eq!(
        omit_filter_predicates(text, &[positions[1]])
            .unwrap()
            .as_deref(),
        Some("NOT ( a=$one OR c=$three )  and d=1")
    );
    assert_eq!(
        omit_filter_predicates(text, &positions).unwrap().as_deref(),
        Some("d=1")
    );
    assert_eq!(omit_filter_predicates("x=$v", &[2, 2]).unwrap(), None);
    assert!(matches!(
        omit_filter_predicates("has(a,1) or b=2", &[4]),
        Err(Unparsed::Failed(_))
    ));
    assert!(omit_filter_predicates("x in ($v)", &[6]).is_err());
}

#[test]
fn recovery_distinguishes_unsupported_and_unparsed() {
    let positions = |text| {
        filter_variables(text)
            .unwrap()
            .into_iter()
            .map(|v| v.position)
            .collect::<Vec<_>>()
    };
    assert_eq!(positions("x=$v and"), [Position::Unparsed]);
    assert_eq!(
        positions("x=$v and y!=$v and"),
        [Position::Eq, Position::Unsupported]
    );
    assert_eq!(positions("x in [$a,$b]"), [Position::Unsupported; 2]);
    let err = parse_filter("'雪' age between 1 or 2").unwrap_err();
    assert!(
        matches!(err,Unparsed::Syntax(e) if e.pos==18 && e.hint=="BETWEEN needs `low AND high`")
    );
}

#[test]
fn bounded_nesting_and_long_fallback() {
    let group = |depth| format!("{}x=$v{}", "(".repeat(depth), ")".repeat(depth));
    assert!(parse_filter(&group(MAX_DEPTH)).is_ok());
    assert!(parse_filter(&group(MAX_DEPTH + 1)).is_err());
    assert!(parse_filter(&"x ".repeat(MAX_TEXT / 2)).is_ok());
    assert!(parse_filter(&"NOT ".repeat(MAX_TEXT / 4)).is_err());
    let large = format!("{} $last", "雪".repeat(MAX_TEXT * 50));
    assert!(parse_filter(&large).is_err());
    let vars = filter_variables(&large).unwrap();
    assert_eq!(vars[0].start, MAX_TEXT * 50 + 1);
    assert_eq!(vars[0].position, Position::Unparsed);
}

#[test]
fn omission_keeps_boolean_tokens_separate() {
    for (input, expected, canonical) in [
        ("a=1 OR(b=$v) AND c=3", "a=1 OR c=3", "a=1 OR c=3"),
        ("a=1 AND(b=$v)OR c=3", "a=1 OR c=3", "a=1 OR c=3"),
        ("a=1 AND(b=$v)oR(d=$v) AND e=4", "a=1 oR e=4", "a=1 OR e=4"),
        ("(a=1)or(b=$v) AND 'word'", "(a=1)or'word'", "a=1 OR 'word'"),
        (
            "a=1 OR(b=$v) AND c=3 d=4",
            "a=1 OR c=3 d=4",
            "a=1 OR (c=3 AND d=4)",
        ),
    ] {
        let offsets: Vec<_> = input
            .chars()
            .enumerate()
            .filter_map(|(i, c)| (c == '$').then_some(i))
            .collect();
        let output = omit_filter_predicates(input, &offsets).unwrap().unwrap();
        assert_eq!(output, expected);
        assert_eq!(
            parse_filter(&output).unwrap(),
            parse_filter(canonical).unwrap()
        );
    }
}

#[test]
fn omission_uses_implicit_and_only_when_needed_for_length() {
    for (size, join, grouped) in [
        (9990, " AND ", false),
        (9991, " ", false),
        (9989, " ", true),
    ] {
        let tail = "b".repeat(size);
        let right = if grouped {
            format!("('{tail}')")
        } else {
            format!("'{tail}'")
        };
        let input = format!("'a'x=$v{right}");
        let output = omit_filter_predicates(&input, &[5]).unwrap().unwrap();
        assert_eq!(output, format!("'a'{join}{right}"));
        assert!(output.chars().count() <= MAX_TEXT);
        assert_eq!(
            parse_filter(&output).unwrap(),
            Node::And(vec![
                Node::FullText { text: "a".into() },
                Node::FullText { text: tail },
            ])
        );
    }
}

#[test]
fn quoted_escape_rejects_unicode_endpoints() {
    for quote in ['\'', '"'] {
        for ch in ['\0', '\u{10ffff}'] {
            let text = format!("x={quote}a\\{ch}b{quote}");
            let err = parse_filter(&text).unwrap_err();
            let hint = format!(
                "unexpected character {}; remove it, or quote the text it belongs to",
                crate::pyfmt::str_repr(&quote.to_string())
            );
            assert_eq!(
                err,
                Unparsed::Syntax(crate::errors::ParseError::new("filter", &text, 2, hint))
            );
            assert!(parse_filter(&format!("x={quote}a{ch}b{quote}")).is_ok());
        }
    }
}

#[test]
fn argument_errors_follow_validation_order_after_syntax_checks() {
    let scope = "search() reads only the log body; drop the scope, or compare a field, \
                 e.g. resource.host CONTAINS 'term'";
    let overflow = "the number 1e400 is out of range; use a finite number";
    let field = "first argument must be a field";
    let long = format!("search({}, resource)", "9".repeat(65));
    for (text, pos, hint) in [
        ("search(1e400, resource)", 14, scope),
        ("search(1e400, body, resource)", 20, scope),
        (long.as_str(), 74, scope),
        ("search(1e400, body)", 7, overflow),
        ("search(1e400)", 7, overflow),
        ("has(1e400, 1)", 4, field),
        ("hasAny([1e400], [1])", 7, field),
        ("x=1e400 AND search(1e400, resource)", 2, overflow),
        ("search(1e400, resource", 22, "missing ')'"),
    ] {
        assert_eq!(
            parse_filter(text).unwrap_err(),
            Unparsed::Syntax(crate::errors::ParseError::new("filter", text, pos, hint))
        );
    }
}

#[test]
fn membership_diagnostic_names_the_leading_operator() {
    for (text, pos, hint) in [
        ("a NOT IN OR b=1", 9, "unexpected 'OR', expected not"),
        ("a NOT IN )", 9, "unexpected ')', expected not"),
        ("a NOT IN *", 9, "unexpected '*', expected not"),
        ("a IN OR b=1", 5, "unexpected 'OR', expected in"),
    ] {
        assert_eq!(
            parse_filter(text).unwrap_err(),
            Unparsed::Syntax(crate::errors::ParseError::new("filter", text, pos, hint))
        );
    }
}

#[test]
fn compact_omission_keeps_query_value_separate_from_group() {
    // The second gap forces compact rendering. Dropping the first AND
    // would silently change the membership test to IN query('body').
    let prefix = "a IN query x=$v('body') 'a'y=$v";
    let tail = "b".repeat(MAX_TEXT - prefix.len() - 2);
    let input = format!("{prefix}'{tail}'");
    let offsets: Vec<_> = filter_variables(&input)
        .unwrap()
        .iter()
        .map(|v| v.start)
        .collect();
    let output = omit_filter_predicates(&input, &offsets).unwrap().unwrap();
    assert!(output.chars().count() <= MAX_TEXT);
    assert_eq!(
        parse_filter(&output).unwrap(),
        parse_filter(&format!("a IN query AND ('body') 'a' '{tail}'")).unwrap()
    );
}
