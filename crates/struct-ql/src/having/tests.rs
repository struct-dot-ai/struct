use super::*;
use crate::parse::{having_aggregations, parse_having, Operands, MAX_DEPTH, MAX_TEXT};
use crate::parser::MAX_AST_DEPTH;

fn parsed(text: &str) -> H {
    parse_having(text).unwrap()
}

fn diagnostic(text: &str, pos: usize, hint: &str) {
    assert_eq!(
        parse_having(text),
        Err(Unparsed::Syntax(ParseError::new("having", text, pos, hint))),
        "{text}"
    );
}

#[test]
fn logical_precedence_and_grouping() {
    assert_eq!(
        parsed("not a=1 b<2 AND c>=3 OR (a=1 or b<2)"),
        H::Or(vec![
            H::And(vec![
                H::Not(Box::new(parsed("a=1"))),
                parsed("b<2"),
                parsed("c>=3"),
            ]),
            H::Or(vec![parsed("a=1"), parsed("b<2")]),
        ])
    );
    assert_eq!(parsed("not (not a=1)"), H::Not(Box::new(parsed("not a=1"))));
    diagnostic("not not a=1", 4, OPERAND);
}

#[test]
fn arithmetic_and_references() {
    fn bin(left: F, op: &str, right: F) -> F {
        F::BinOp {
            left: Box::new(left),
            op: op.into(),
            right: Box::new(right),
        }
    }
    let field = F::Ref("$A.x[*].0".into());
    assert_eq!(
        parsed("(-+$A.x[*].0 + 2*3%4/5) == --.1e+2"),
        H::HCmp {
            left: bin(
                F::Neg(Box::new(field)),
                "+",
                bin(
                    bin(bin(F::Num(2.), "*", F::Num(3.)), "%", F::Num(4.)),
                    "/",
                    F::Num(5.)
                )
            ),
            op: "=".into(),
            right: F::Neg(Box::new(F::Neg(Box::new(F::Num(10.)))))
        }
    );
    assert_eq!(parsed("a<>b"), parsed("a!=b"));
    assert_eq!(parsed("x-y-z>0"), parsed("(x-y)-z>0"));
    diagnostic(
        "a=${value}",
        3,
        "unexpected character '{'; remove it, or quote the text it belongs to",
    );
}

#[test]
fn list_signs_and_boundaries() {
    assert_eq!(
        parsed("@k nOt In [-  2, +.3, 1.e-3]"),
        H::HIn {
            left: F::Ref("@k".into()),
            values: vec![-2.0, 0.3, 0.001],
            negated: true,
        }
    );
    assert_eq!(parsed("1 in (2,3)"), parsed("1 in [2,3]"));
    diagnostic("x in []", 6, OPERAND);
    diagnostic("x in (1,)", 8, OPERAND);
    diagnostic("x in (--2)", 7, OPERAND);
    diagnostic("x in (1 2)", 8, "unexpected '2', expected ')'");
    diagnostic("x in [1)", 7, "unexpected ')', expected ']'");
    diagnostic("x in [1", 7, "unexpected the end, expected ']'");
    diagnostic("x in (1+2)", 7, "missing ')'");
    diagnostic("x in ('2')", 6, OPERAND);
}

#[test]
fn implicit_and_ambiguity() {
    for (input, first, second) in [
        ("a=b-c*d>0", "a=b", "-c*d>0"),
        ("a=b+c-d>0", "a=b+c", "-d>0"),
        ("a=b(c)>0", "a=b", "c>0"),
        ("a=b+sum(x) in (2)", "a=b+sum", "x in (2)"),
        ("a=b (x in (1))", "a=b", "x in (1)"),
        ("a=b (max_by(x,y)>1)", "a=b", "max_by(x,y)>1"),
    ] {
        assert_eq!(parsed(input), H::And(vec![parsed(first), parsed(second)]));
    }
    assert_eq!(parsed("a=b-c"), parsed("a=(b-c)"));
    diagnostic("a=b-c>", 5, "unexpected '>', expected the end");
}

#[test]
fn calls_keep_exact_source_spans() {
    let tree = parsed("countDistinct(user.id) / rate() > P99.9('é') + max_by(a-b, time)");
    let expected = [
        "count_distinct(user.id)",
        "rate()",
        "p99.9('é')",
        "max_by(a-b,time)",
    ]
    .map(|s| parse_aggregation(s).unwrap());
    assert_eq!(
        having_aggregations(&tree, Operands::LeftFirst),
        expected.iter().collect::<Vec<_>>()
    );
    for call in [
        "CoUnT ( 'x' )",
        "sum(*)",
        "max_by(x)",
        "p100(x)",
        "abs(x)",
        "sum(count())",
    ] {
        assert_eq!(
            parse_having(&format!("sum('🦀') < {call} ")),
            Err(Unparsed::Syntax(parse_aggregation(call).unwrap_err()))
        );
    }
    diagnostic("sum(in)>1", 4, OPERAND);
    diagnostic("a=f(x,)", 6, COMPARISON);
    diagnostic("a=f(x", 5, OPERAND);
    diagnostic("a=f(x,y", 7, "missing ')'");
}

#[test]
fn diagnostic_order_and_unicode_offsets() {
    diagnostic("", 0, OPERAND);
    diagnostic("a = '2'", 4, QUOTED);
    diagnostic("sum('😀') = '1'", 11, QUOTED);
    diagnostic(
        "sum('é') > 2!",
        12,
        "unexpected character '!'; remove it, or quote the text it belongs to",
    );
    diagnostic("count(x) > ", 11, OPERAND);
    diagnostic("'x' > 1)", 7, "unexpected ')', expected the end");
    diagnostic("a=(1+2", 6, "missing ')'");
    diagnostic("a=(1+2=3)", 6, "unexpected '=', expected ')'");
    diagnostic("a=1<>2", 3, "unexpected '<>', expected the end");
    diagnostic(
        "a = 1e999",
        4,
        "the number 1e999 is out of range; use a finite number",
    );
    diagnostic(
        "1 in (- 1e999)",
        6,
        "the number -1e999 is out of range; use a finite number",
    );
    let digits = "1".repeat(MAX_NUMBER);
    assert!(parse_having(&format!("a=-{digits}")).is_ok());
    diagnostic(
        &format!("a in (-{digits})"),
        6,
        "numbers have at most 64 characters; use a shorter number",
    );
}

#[test]
fn limits_and_large_flat_inputs() {
    let open = "(".repeat(MAX_DEPTH);
    let close = ")".repeat(MAX_DEPTH);
    assert_eq!(parsed(&format!("{open}a=1{close}")), parsed("a=1"));
    assert_eq!(parsed(&format!("a={open}1{close}")), parsed("a=1"));
    assert!(parse_having(&format!("({open}a=1{close})")).is_err());
    assert!(parse_having(&"a=(f(".repeat(MAX_DEPTH / 2)).is_err());
    assert!(
        matches!(parse_having(&"x".repeat(MAX_TEXT+1)), Err(Unparsed::Syntax(e)) if e.text.len()==80)
    );
    assert!(matches!(
        parse_having(&"-".repeat(5000)),
        Err(Unparsed::Failed(_))
    ));
    assert!(parse_having(&format!("a={}1", "-".repeat(MAX_AST_DEPTH - 2))).is_ok());
    assert!(
        matches!(parse_having(&format!("a={}1","-".repeat(MAX_AST_DEPTH-1))),Err(Unparsed::Syntax(e)) if e.hint.contains("steps deep"))
    );
    assert!(matches!(parsed(&"1=1 ".repeat(MAX_TEXT/4)),H::And(items) if items.len()==MAX_TEXT/4));
    assert!(
        matches!(parsed(&format!("a in [1{}]",",2".repeat(4900))),H::HIn{values,..} if values.len()==4901)
    );
}

#[test]
fn quote_escape_boundaries() {
    for quote in ['\'', '"'] {
        for ch in ['\0', '\u{10ffff}'] {
            let escaped = format!("sum({quote}a\\{ch}b{quote})>1");
            let hint = if quote == '\'' {
                "unexpected character \"'\"; remove it, or quote the text it belongs to"
            } else {
                "unexpected character '\"'; remove it, or quote the text it belongs to"
            };
            diagnostic(&escaped, 4, hint);
            let raw = format!("sum({quote}a{ch}b{quote})>1");
            let node = parsed(&raw);
            let aggs = having_aggregations(&node, Operands::LeftFirst);
            assert_eq!(
                aggs.first().and_then(|a| a.arg.as_ref()),
                Some(&format!("a{ch}b"))
            );
            assert!(parse_having(&format!("sum({quote}a\\\\{ch}b{quote})>1")).is_ok());
        }
        for ch in ['\u{1}', '\u{10fffe}'] {
            assert_eq!(
                parsed(&format!("sum({quote}a\\{ch}b{quote})>1")),
                parsed(&format!("sum({quote}a{ch}b{quote})>1"))
            );
        }
    }
}

#[test]
fn implicit_condition_lookahead_preserves_lexical_errors() {
    for (s, pos, ch) in [
        ("a=1+2=-é", 7, 'é'),
        ("a=1+2=+?", 7, '?'),
        ("a=1+2 in (1,?)", 12, '?'),
        ("sum('猫')=1+2 in [1,🦀]", 19, '🦀'),
        ("a=b(c)=+?", 8, '?'),
        ("a=1+2=(a+?", 9, '?'),
        ("a=1+2 not in (1,?", 16, '?'),
    ] {
        diagnostic(
            s,
            pos,
            &format!("unexpected character '{ch}'; remove it, or quote the text it belongs to"),
        );
    }
    // No possible implicit condition, or an earlier token ruled it out.
    diagnostic("a=1=+?", 3, "unexpected '=', expected the end");
    diagnostic("a=1+2=+*?", 5, "unexpected '=', expected the end");
    diagnostic("a=1+2 in (1,x ?", 6, "unexpected 'in', expected the end");
}

#[test]
fn incomplete_call_compares_progress_instead_of_caret_positions() {
    diagnostic("a=b(c=1+2>", 9, "unexpected '>', expected ')'");
    diagnostic("a=b(c=d(e)=", 10, "unexpected '=', expected ')'");
    diagnostic("a=b+c(a=1+2>", 11, "unexpected '>', expected ')'");
    diagnostic("a=b(c=1+2>+", 9, "unexpected '>', expected ')'");
    diagnostic("a=b(c=1+2> (3", 9, "unexpected '>', expected ')'");
    diagnostic("a=b(c=1+2>+*", 12, "missing ')'");
    diagnostic("a=b(c=1*2>", 10, "missing ')'");
}

#[test]
fn speculative_diagnostics_stay_with_their_interpretation() {
    diagnostic("a=(b(a=1+2 in [🦀]))", 4, "missing ')'");
    diagnostic("a=(b(a=1+2 in (1,?)))", 4, "missing ')'");
    diagnostic(
        "a=(1+2=-é)",
        8,
        "unexpected character 'é'; remove it, or quote the text it belongs to",
    );
    diagnostic(
        "a=(1+2 in [🦀])",
        11,
        "unexpected character '🦀'; remove it, or quote the text it belongs to",
    );
    diagnostic("a=(1*2=-é)", 6, "unexpected '=', expected ')'");
    diagnostic("a=(1+2=3)", 6, "unexpected '=', expected ')'");
    diagnostic("a=b(c=(d(", 8, "missing ')'");
    diagnostic("a=b(c=(d(x", 8, "missing ')'");
    diagnostic("a=b+c(d=e(f)()", 14, "missing ')'");
    diagnostic("a=b+c(d=1()", 11, OPERAND);
    diagnostic("a=b+c(d=e()()", 13, OPERAND);
}
