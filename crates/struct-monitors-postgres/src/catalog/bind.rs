use super::{Binding, Form, Parameter, Statement, Value};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Argument<'a> {
    Null,
    Text(&'a str),
    Int4(i32),
    Float8(f64),
    UnixMicros(i64),
    Uuid([u8; 16]),
    TextArray(&'a [&'a str]),
    UuidArray(&'a [[u8; 16]]),
}

impl Statement {
    /// Supply only caller positions, in order, including any the text does not read.
    /// The result includes constants and has one value per parameter.
    pub fn bind<'a>(&self, callers: &[(usize, Argument<'a>)]) -> Result<Vec<Argument<'a>>, String> {
        let mut supplied = callers.iter().copied();
        let mut values = Vec::with_capacity(self.parameters().len());
        for parameter in self.parameters() {
            let position = parameter.position;
            let argument = match parameter.value {
                Value::Caller => match supplied.next() {
                    Some((n, argument)) if n == position => argument,
                    _ => return Err(format!("missing or misplaced argument at ${position}")),
                },
                Value::Null => Argument::Null,
                Value::Int4(value) => Argument::Int4(value),
                Value::Float8(value) => Argument::Float8(value),
                Value::Text(value) => Argument::Text(value),
            };
            if !accepts(parameter, argument) {
                return Err(format!("wrong argument type at ${position}"));
            }
            values.push(argument);
        }
        if supplied.next().is_some() {
            return Err("extra caller argument".into());
        }
        Ok(values)
    }

    pub(super) fn check_bindings(&self) -> Result<(), String> {
        let mut callers = Vec::new();
        for (index, parameter) in self.parameters().iter().enumerate() {
            let position = index + 1;
            if parameter.position != position {
                return Err(format!("expected parameter ${position}"));
            }
            let binding = match self.source.form {
                Form::Run | Form::Job => Binding::Declared,
                Form::Store => match parameter.pg_type {
                    "text" | "varchar" | "uuid" => Binding::Text,
                    "int4" => Binding::Int,
                    "float8" => Binding::Float,
                    "timestamptz" => Binding::Time,
                    _ => return Err(format!("unknown store type at ${position}")),
                },
            };
            if parameter.binding != binding {
                return Err(format!("wrong binding at ${position}"));
            }
            match parameter.value {
                Value::Caller => callers.push((position, sample(parameter)?)),
                Value::Null if matches!(parameter.pg_type, "varchar" | "uuid" | "timestamptz") => {}
                Value::Int4(_) if parameter.pg_type == "int4" => {}
                Value::Float8(value) if parameter.pg_type == "float8" && value.is_finite() => {}
                Value::Text(value) if parameter.pg_type == "varchar" && !value.contains('\0') => {}
                _ => return Err(format!("wrong constant at ${position}")),
            }
        }
        self.bind(&callers)?;
        Ok(())
    }
}

fn accepts(parameter: &Parameter, argument: Argument<'_>) -> bool {
    match argument {
        Argument::Null => parameter.binding == Binding::Declared || parameter.value == Value::Null,
        Argument::Text(_) => {
            matches!(parameter.pg_type, "text" | "varchar")
                || parameter.binding == Binding::Text && parameter.pg_type == "uuid"
        }
        Argument::Uuid(_) => parameter.pg_type == "uuid" && parameter.binding == Binding::Declared,
        Argument::Int4(_) => parameter.pg_type == "int4",
        Argument::Float8(_) => parameter.pg_type == "float8",
        Argument::UnixMicros(_) => parameter.pg_type == "timestamptz",
        Argument::TextArray(_) => parameter.pg_type == "text[]",
        Argument::UuidArray(_) => parameter.pg_type == "uuid[]",
    }
}

fn sample(parameter: &Parameter) -> Result<Argument<'static>, String> {
    Ok(match parameter.pg_type {
        "text" | "varchar" => Argument::Text("sample"),
        "uuid" if parameter.binding == Binding::Text => {
            Argument::Text("00000000-0000-4000-8000-000000000001")
        }
        "uuid" => Argument::Uuid([1; 16]),
        "int4" => Argument::Int4(3),
        "float8" => Argument::Float8(1.5),
        "timestamptz" => Argument::UnixMicros(1_790_000_000_000_000),
        "text[]" => Argument::TextArray(&["sample"]),
        "uuid[]" => Argument::UuidArray(&[[1; 16]]),
        _ => return Err(format!("unknown parameter type at ${}", parameter.position)),
    })
}
