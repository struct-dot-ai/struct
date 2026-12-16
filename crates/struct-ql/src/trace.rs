use crate::errors::ParseError;
use crate::parse::{guard, Unparsed, MAX_TRACE_OPERATORS};
use crate::pyfmt::str_repr;

/// `parse.TraceNode`: a traces query's name, or an operator (`->`, `=>`, `&&`, `||` or `NOT`) over its
/// operands (one for a leading `NOT`, two otherwise).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceNode {
    Ref(String),
    Op {
        op: &'static str,
        args: Vec<TraceNode>,
    },
}

/// `parse.trace_refs`: the traces-query names a trace operator refers to, in order.
pub fn trace_refs(node: &TraceNode) -> Vec<String> {
    match node {
        TraceNode::Ref(name) => vec![name.clone()],
        TraceNode::Op { args, .. } => args.iter().flat_map(trace_refs).collect(),
    }
}

const WHAT: &str = "trace operator";
const NAME: &str = "expected a traces query name";
const COMBINE: &str = "combine traces queries with =>, ->, &&, || or NOT (in capitals)";
// Weakest first. Infix NOT binds more tightly than every symbol.
const SYMBOLS: [&str; 4] = ["->", "=>", "&&", "||"];

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

// The limit applies even to malformed input, including text past a bad character.
fn check_count(text: &str) -> Result<(), Unparsed> {
    let mut definite: usize = SYMBOLS.iter().map(|op| text.matches(op).count()).sum();
    // A non-ASCII neighbor makes a word boundary uncertain. Only refuse
    // if that uncertainty changes the limit decision.
    let mut ambiguous = 0;
    for (i, _) in text.match_indices("NOT") {
        let neighbors = [
            i.checked_sub(1).and_then(|j| text.as_bytes().get(j)),
            text.as_bytes().get(i + 3),
        ];
        if neighbors.into_iter().flatten().copied().any(is_word_byte) {
            continue;
        }
        if neighbors.iter().flatten().any(|b| !b.is_ascii()) {
            ambiguous += 1;
        } else {
            definite += 1;
        }
    }
    if definite > MAX_TRACE_OPERATORS {
        return Err(ParseError::new(
            WHAT,
            text,
            0,
            format!("at most {MAX_TRACE_OPERATORS} operators"),
        )
        .into());
    }
    if definite + ambiguous > MAX_TRACE_OPERATORS {
        return Err(Unparsed::Failed(
            "a trace operator whose count of operators turns on whether a NOT beside a non-ASCII letter counts".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Kind<'a> {
    Open,
    Close,
    Name(&'a str),
    Op(&'static str),
}

struct Token<'a> {
    pos: usize,
    // Both delimiters have the depth of their enclosing expression.
    depth: usize,
    kind: Kind<'a>,
}

fn scan(rest: &str) -> Option<(Kind<'_>, &str)> {
    if let Some(after) = rest.strip_prefix('(') {
        return Some((Kind::Open, after));
    }
    if let Some(after) = rest.strip_prefix(')') {
        return Some((Kind::Close, after));
    }
    if rest.as_bytes().first()?.is_ascii_alphabetic() {
        let len = rest.bytes().take_while(|&b| is_word_byte(b)).count();
        let (name, after) = rest.split_at_checked(len)?;
        let kind = match name {
            "NOT" => Kind::Op("NOT"),
            _ => Kind::Name(name),
        };
        return Some((kind, after));
    }
    SYMBOLS
        .into_iter()
        .find_map(|op| rest.strip_prefix(op).map(|after| (Kind::Op(op), after)))
}

fn tokenize(text: &str) -> Result<Vec<Token<'_>>, Unparsed> {
    let mut tokens = Vec::new();
    let mut depth = 0usize;
    let mut need_name = true;
    let mut error = None;
    let mut rest = text;
    loop {
        rest = rest.trim_start_matches([' ', '\t', '\n', '\r']);
        let Some(ch) = rest.chars().next() else { break };
        // Everything before the first unsupported character is ASCII.
        let pos = text.len() - rest.len();
        let Some((kind, after)) = scan(rest) else {
            if error.is_some() {
                return Err(Unparsed::Failed(
                    "a trace operator with a syntax error and, after it, a character the language doesn't have".into(),
                ));
            }
            let shown = str_repr(&ch.to_string());
            let hint =
                format!("unexpected character {shown}; remove it, or quote the text it belongs to");
            return Err(ParseError::new(WHAT, text, pos, hint).into());
        };
        rest = after;
        // Keep scanning after the first structural error solely to detect
        // the mixed syntax/character failure above.
        if error.is_some() {
            continue;
        }
        // Adjacent operands at top level are diagnosed during tree construction.
        // Inside a group the second operand is already a syntax error.
        let invalid = match kind {
            Kind::Open | Kind::Name(_) => depth != 0 && !need_name,
            Kind::Close => depth == 0 || need_name,
            Kind::Op(op) => need_name && op != "NOT",
        };
        if invalid {
            error = Some(pos);
            continue;
        }
        if matches!(kind, Kind::Close) {
            depth -= 1;
        }
        tokens.push(Token { pos, depth, kind });
        if matches!(kind, Kind::Open) {
            depth += 1;
        }
        need_name = matches!(kind, Kind::Open | Kind::Op(_));
    }
    if need_name || depth != 0 {
        error.get_or_insert(text.len());
    }
    if let Some(pos) = error {
        return Err(ParseError::new(WHAT, text, pos, NAME).into());
    }
    Ok(tokens)
}

// Parentheses do not add stack frames. Each recursive call consumes
// an operator, so the number of nested calls is bounded by check_count.
fn expression(text: &str, mut tokens: &[Token<'_>]) -> Result<TraceNode, ParseError> {
    while let [first, inner @ .., last] = tokens {
        if !matches!((first.kind, last.kind), (Kind::Open, Kind::Close))
            || inner.iter().any(|t| t.depth == first.depth)
        {
            break;
        }
        tokens = inner;
    }
    let Some((first, tail)) = tokens.split_first() else {
        return Err(ParseError::new(WHAT, text, text.len(), NAME));
    };
    match first.kind {
        Kind::Name(name) if tail.is_empty() => return Ok(TraceNode::Ref(name.to_owned())),
        Kind::Op("NOT") => {
            return Ok(TraceNode::Op {
                op: "NOT",
                args: vec![expression(text, tail)?],
            })
        }
        _ => {}
    }

    // Split at the weakest operator, choosing the last on ties for left
    // associativity. Only interior tokens can be infix: splitting
    // "A NOT NOT B" leaves "A NOT", which cannot split again.
    let mut best = None;
    for (i, token) in tokens.iter().enumerate() {
        if i == 0 || i + 1 == tokens.len() || token.depth != first.depth {
            continue;
        }
        if let Kind::Op(op) = token.kind {
            let rank = SYMBOLS
                .iter()
                .position(|&s| s == op)
                .unwrap_or(SYMBOLS.len());
            if best.is_none_or(|(prev, _, _)| rank <= prev) {
                best = Some((rank, i, op));
            }
        }
    }
    let Some((_, i, op)) = best else {
        return Err(ParseError::new(WHAT, text, first.pos, COMBINE));
    };
    let (left, rest) = tokens.split_at(i);
    let right = rest.get(1..).unwrap_or_default();
    Ok(TraceNode::Op {
        op,
        args: vec![expression(text, left)?, expression(text, right)?],
    })
}

/// Parse a trace expression. A prefix NOT applies to the entire expression
/// at its level, including any binary operators inside that operand.
pub fn parse_trace_operator(text: &str) -> Result<TraceNode, Unparsed> {
    guard(text, WHAT)?;
    check_count(text)?;
    let tokens = tokenize(text)?;
    Ok(expression(text, &tokens)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::{MAX_DEPTH, MAX_TEXT};

    fn name(s: &str) -> TraceNode {
        TraceNode::Ref(s.to_owned())
    }

    fn binary(op: &'static str, lhs: TraceNode, rhs: TraceNode) -> TraceNode {
        TraceNode::Op {
            op,
            args: vec![lhs, rhs],
        }
    }

    fn not(arg: TraceNode) -> TraceNode {
        TraceNode::Op {
            op: "NOT",
            args: vec![arg],
        }
    }

    fn syntax(text: &str, pos: usize, hint: &str) {
        assert_eq!(
            parse_trace_operator(text),
            Err(Unparsed::Syntax(ParseError::new(
                "trace operator",
                text,
                pos,
                hint
            ))),
            "{text:?}"
        );
    }

    #[test]
    fn names_and_references_preserve_case_order_and_duplicates() {
        for s in [
            "N", "NOT1", "X_NOT", "NOT_", "NOTNOT", "and", "OR", "not", "aZ0_1",
        ] {
            assert_eq!(
                parse_trace_operator(&format!(" \t(({s}))\r\n")),
                Ok(name(s))
            );
        }
        let parsed = parse_trace_operator("NOT(a1->Z_2)\t&&\r\n(a1||not)");
        assert_eq!(
            parsed.as_ref().map(trace_refs),
            Ok(vec![
                "a1".to_owned(),
                "Z_2".to_owned(),
                "a1".to_owned(),
                "not".to_owned()
            ])
        );
    }

    #[test]
    fn precedence_and_left_associativity_for_every_pair() {
        let ops = ["->", "=>", "&&", "||", "NOT"];
        for (i, lhs) in ops.into_iter().enumerate() {
            for (j, rhs) in ops.into_iter().enumerate() {
                let text = format!("A {lhs} B {rhs} C");
                let want = if i < j {
                    binary(lhs, name("A"), binary(rhs, name("B"), name("C")))
                } else {
                    binary(rhs, binary(lhs, name("A"), name("B")), name("C"))
                };
                assert_eq!(parse_trace_operator(&text), Ok(want), "{text}");
            }
        }
    }

    #[test]
    fn grouping_and_prefix_scope() {
        let (a, b, c) = (name("A"), name("B"), name("C"));
        assert_eq!(
            parse_trace_operator("((A->B))||(C)"),
            Ok(binary("||", binary("->", a.clone(), b.clone()), c.clone()))
        );
        assert_eq!(
            parse_trace_operator("NOT NOT A->B"),
            Ok(not(not(binary("->", a.clone(), b.clone()))))
        );
        assert_eq!(
            parse_trace_operator("(NOT A)->B"),
            Ok(binary("->", not(a.clone()), b.clone()))
        );
        assert_eq!(
            parse_trace_operator("A->NOT B&&C"),
            Ok(binary(
                "->",
                a.clone(),
                not(binary("&&", b.clone(), c.clone()))
            ))
        );
        assert_eq!(
            parse_trace_operator("A->NOT B->C"),
            Ok(binary("->", binary("->", a.clone(), not(b.clone())), c))
        );
        assert_eq!(
            parse_trace_operator("A NOT (NOT B)"),
            Ok(binary("NOT", a, not(b)))
        );
    }

    #[test]
    fn structural_errors_use_first_bad_token_or_end_including_whitespace() {
        for (text, pos) in [
            ("", 0),
            (" \r\n", 3),
            ("()", 1),
            (")(", 0),
            ("(A", 2),
            (" A ) ", 3),
            ("\t=> B", 1),
            ("A ->  ", 6),
            ("NOT ", 4),
            ("A NOT", 5),
            ("A && || B", 5),
            ("A -> (B C)", 8),
            ("(A(B))", 2),
            ("(A -> )", 6),
            ("A B ->", 6),
            ("A NOT NOT NOT B  ", 17),
        ] {
            syntax(text, pos, "expected a traces query name");
        }
    }

    #[test]
    fn combination_errors_point_at_the_start_of_the_bad_operand() {
        for (text, pos) in [
            (" A B", 1),
            ("(A)(B)", 0),
            ("A AND B", 0),
            ("not A", 0),
            ("A -> B C", 5),
            ("NOT A B", 4),
            ("A NOT NOT B", 0),
            ("(A NOT B NOT NOT C)", 7),
            ("A -> NOT B NOT NOT C", 9),
            ("A B NOT NOT NOT C", 0),
        ] {
            syntax(
                text,
                pos,
                "combine traces queries with =>, ->, &&, || or NOT (in capitals)",
            );
        }
    }

    #[test]
    fn bad_characters_use_python_quoting_and_override_combination_errors() {
        for (text, pos, shown) in [
            ("1A", 0, "'1'"),
            ("_x", 0, "'_'"),
            ("$x", 0, "'$'"),
            ("A.b", 1, "'.'"),
            ("A B é", 4, "'é'"),
            ("A -> 🐾", 5, "'🐾'"),
            ("A & B", 2, "'&'"),
            ("a\u{c}b", 1, "'\\x0c'"),
            ("\u{a0}", 0, "'\\xa0'"),
            ("'A'", 0, "\"'\""),
            ("A->@)", 3, "'@'"),
            ("(A $", 3, "'$'"),
        ] {
            syntax(
                text,
                pos,
                &format!(
                    "unexpected character {shown}; remove it, or quote the text it belongs to"
                ),
            );
        }
    }

    #[test]
    fn structural_error_before_an_unknown_character_is_a_failure() {
        let reason = "a trace operator with a syntax error and, after it, a character the language doesn't have";
        for text in ["-> A $", "(A B)@", "A)!", "A && && ?", "()é"] {
            assert_eq!(
                parse_trace_operator(text),
                Err(Unparsed::Failed(reason.into()))
            );
        }
    }

    #[test]
    fn count_precedes_lexing_and_only_counts_whole_not_tokens() {
        let chain = "NOT_A->".repeat(MAX_TRACE_OPERATORS);
        assert_eq!(
            parse_trace_operator(&format!("{chain}xNOT"))
                .as_ref()
                .map(trace_refs)
                .map(|r| r.len()),
            Ok(11)
        );
        for text in [
            format!("{chain}NOT A"),
            format!("@{chain}=>"),
            "&&".repeat(11),
            "NOT ".repeat(11),
        ] {
            syntax(&text, 0, "at most 10 operators");
        }
        let reason = "a trace operator whose count of operators turns on whether a NOT beside a non-ASCII letter counts";
        assert_eq!(
            parse_trace_operator(&format!("{chain}NOTé")),
            Err(Unparsed::Failed(reason.into()))
        );
        syntax(&format!("{chain}NOTé->"), 0, "at most 10 operators");
        syntax(
            "NOTé",
            3,
            "unexpected character 'é'; remove it, or quote the text it belongs to",
        );
    }

    #[test]
    fn nesting_and_length_guards_run_first() {
        let wrapped = format!(
            "{}{}Q{}",
            "(".repeat(MAX_DEPTH),
            "NOT ".repeat(MAX_TRACE_OPERATORS),
            ")".repeat(MAX_DEPTH)
        );
        let want = (0..MAX_TRACE_OPERATORS).fold(name("Q"), |node, _| not(node));
        assert_eq!(parse_trace_operator(&wrapped), Ok(want));
        let deep = format!("🙂{}{}", "(".repeat(MAX_DEPTH + 1), "->".repeat(11));
        syntax(
            &deep,
            65,
            "at most 64 nested parentheses; simplify the expression",
        );
        let long = "A".repeat(MAX_TEXT);
        assert_eq!(parse_trace_operator(&long), Ok(name(&long)));
        syntax(&"A ".repeat(MAX_TEXT / 2), 0, COMBINE);
        let oversized = "💡".repeat(1_000_000);
        assert_eq!(
            parse_trace_operator(&oversized),
            Err(Unparsed::Syntax(ParseError::new(
                "trace operator",
                &"💡".repeat(80),
                0,
                "at most 10,000 characters; split the condition into simpler queries"
            )))
        );
    }
}
