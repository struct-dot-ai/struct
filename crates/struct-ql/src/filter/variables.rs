//! In the binding grammar a bare variable is a distinct terminal. In
//! particular it cannot start a predicate or stand for a list element.
//! Track both variables accepted by the grammar and those at error sites.
//! Tokens skipped while resynchronizing do not get a role.
use super::{
    lex::Kind::{self, *},
    Parser, Position, Result, Unparsed, AMBIGUOUS,
};

pub(super) fn recover(p: &mut Parser<'_>, valid: bool) -> Result<()> {
    let mut vars = std::mem::take(&mut p.vars);
    p.vars = vars.clone();
    for var in &mut p.vars {
        var.position = Position::Unparsed
    }
    p.tokens.retain(|t| t.kind != Bad);
    for token in &mut p.tokens {
        if token.variable().is_some() {
            token.kind = Variable
        }
    }
    p.index = 0;
    Recovery {
        p,
        depth: 0,
        skipping: false,
        valid,
    }
    .run()?;
    // A well-formed filter requires agreement between the ordinary and
    // binding grammars. For malformed text only an explicit error on a
    // variable permits returning partial classification.
    let unsupported = p.vars.iter().any(|v| v.position == Position::Unsupported);
    for (v, r) in vars.iter_mut().zip(&p.vars) {
        if valid {
            if v.position != r.position {
                v.position = Position::Unsupported
            }
        } else {
            v.position = if unsupported {
                r.position
            } else {
                Position::Unparsed
            };
        }
    }
    p.vars = vars;
    Ok(())
}

struct Recovery<'a, 't> {
    p: &'a mut Parser<'t>,
    depth: usize,
    skipping: bool,
    valid: bool,
}
fn atom(k: Kind) -> bool {
    matches!(
        k,
        Field | Number | Bool | String | Other | Search | Function | Left
    )
}
fn start(k: Kind) -> bool {
    atom(k) || k == Not
}
fn scalar(k: Kind) -> bool {
    matches!(k, Field | Number | Bool | String)
}

impl Recovery<'_, '_> {
    fn kind(&self) -> Kind {
        self.p.current().kind
    }

    fn next(&self) -> Kind {
        self.p.peek(1).kind
    }

    fn shift(&mut self) {
        self.skipping = false;
        self.p.bump();
    }

    fn eat(&mut self, k: Kind) -> bool {
        if self.kind() == k {
            self.shift();
            true
        } else {
            false
        }
    }

    fn report(&mut self) {
        if !self.skipping {
            self.p.mark(self.p.current(), Position::Unsupported);
            self.skipping = true
        }
    }

    fn follow(&self) -> bool {
        let k = self.kind();
        start(k) || matches!(k, And | Or | End) || (self.depth != 0 && k == Right)
    }

    fn sync(&mut self, extra: &[Kind]) {
        while !self.follow() && !extra.contains(&self.kind()) {
            self.p.bump();
        }
    }

    fn need(&mut self, k: Kind, extra: &[Kind]) -> bool {
        if self.eat(k) {
            return true;
        }
        self.report();
        if self.next() == k {
            self.p.bump();
            self.shift();
            return true;
        }
        if extra.contains(&self.kind()) {
            return true;
        }
        self.sync(&[]);
        false
    }

    fn run(&mut self) -> Result<()> {
        while self.kind() != End {
            self.eat(Not);
            if !atom(self.kind()) {
                self.report();
                if atom(self.next()) {
                    self.shift();
                } else {
                    self.sync(&[]);
                }
            }
            if self.eat(Left) {
                self.depth += 1;
                continue;
            }
            match self.kind() {
                Field => self.field()?,
                Search | Function => self.function(),
                Number | Bool | Other | String => self.shift(),
                _ => {}
            }
            loop {
                if self.eat(And) || self.eat(Or) || start(self.kind()) {
                    break;
                }
                if self.depth == 0 {
                    if self.kind() == Right && self.valid {
                        // A premature close during recovery can strand a
                        // variable outside its originally enclosing group.
                        if let Some(t) = self
                            .p
                            .index
                            .checked_sub(1)
                            .and_then(|i| self.p.tokens.get(i))
                            .copied()
                        {
                            self.p.mark(t, Position::Unsupported);
                        }
                    }
                    if self.kind() != End {
                        self.report()
                    }
                    return Ok(());
                }
                self.depth -= 1;
                self.need(Right, &[]);
            }
        }
        Ok(())
    }

    fn field(&mut self) -> Result<()> {
        let field = self.p.index;
        if self.skipping && self.depth == 0 && self.next() == Right {
            self.p.bump();
            self.sync(&[]);
            return Ok(());
        }
        self.shift();
        let negated = self.kind() == Not && matches!(self.next(), Exists | Pattern | Between | In);
        if negated {
            self.shift()
        }
        let op = self.p.current();
        match op.kind {
            Op | Pattern => {
                self.shift();
                self.value(matches!(op.raw, "=" | "==").then_some(Position::Eq), &[]);
            }
            Between => {
                self.shift();
                self.value(None, &[And]);
                if self.need(And, &[Field, Number, Bool, String]) {
                    self.value(None, &[])
                }
            }
            Exists => self.shift(),
            In => {
                self.shift();
                if self.kind() == Catalog
                    || (self.p.current().raw.eq_ignore_ascii_case("query") && self.next() == Left)
                {
                    self.shift();
                    if self.need(Left, &[String]) && self.need(String, &[Right]) {
                        self.need(Right, &[]);
                    }
                } else if matches!(self.kind(), Left | Open) {
                    self.list();
                } else if scalar(self.kind()) || (!negated && self.kind() == Variable) {
                    self.value((!negated).then_some(Position::In), &[]);
                } else {
                    self.report();
                    self.sync(&[]);
                }
            }
            Right if self.depth == 0 => {
                let previous = field.checked_sub(1).and_then(|i| self.p.tokens.get(i));
                if previous.is_some_and(|t| t.kind == Variable)
                    || self.p.vars.last().is_some_and(|v| v.start > op.pos)
                {
                    return Err(Unparsed::Failed(AMBIGUOUS.into()));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn value(&mut self, role: Option<Position>, extra: &[Kind]) {
        let accepts = |k| scalar(k) || (role.is_some() && k == Variable);
        if !accepts(self.kind()) {
            self.report();
            if !accepts(self.next()) {
                self.sync(extra);
                return;
            }
            self.p.bump();
        }
        if let Some(pos) = role {
            self.p.mark(self.p.current(), pos)
        }
        self.shift();
    }

    fn list(&mut self) {
        let end = if self.kind() == Open { Close } else { Right };
        self.shift();
        loop {
            self.value(None, &[Comma, end]);
            if !self.eat(Comma) {
                break;
            }
        }
        self.need(end, &[]);
    }

    fn function(&mut self) {
        let name = self.p.current();
        let search = name.kind == Search;
        let array =
            name.raw.eq_ignore_ascii_case("hasAny") || name.raw.eq_ignore_ascii_case("hasAll");
        self.shift();
        if !self.need(Left, &[Field, Number, Bool, String, Open]) {
            return;
        }
        let mut index = 0;
        loop {
            let array_slot = index == 1 && array;
            let arg = |k| scalar(k) || (!search && k == Open) || (array_slot && k == Variable);
            if !arg(self.kind()) && arg(self.next()) {
                self.report();
                self.p.bump();
            }
            if array_slot && self.kind() == Variable {
                self.p.mark(self.p.current(), Position::Array);
                self.shift();
                break;
            }
            if self.kind() == Open && !search {
                self.list()
            } else {
                self.value(None, &[Comma, Right])
            }
            if !self.eat(Comma) {
                break;
            }
            index += 1;
        }
        self.need(Right, &[]);
    }
}
