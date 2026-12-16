use sqlx::postgres::{PgArguments, Postgres};
use sqlx::query::Query;
use struct_monitors::store::{StoreError, StoreResult};
use struct_monitors_postgres_core::catalog::{Argument, Binding, Catalog};
use struct_monitors_postgres_core::store::{self, Slot};

use crate::codec::PgTime;
use crate::store::{q, Value};

pub(crate) struct Prepared<'a> {
    plan: store::Plan<'a>,
}

fn programming_error(name: &str, detail: impl std::fmt::Display) -> StoreError {
    StoreError::Database(format!("ProgrammingError: {name}: {detail}"))
}

pub(crate) fn prepare<'a>(catalog: &'a Catalog, name: &'static str) -> StoreResult<Prepared<'a>> {
    let plan = store::plan(catalog, name).map_err(|error| programming_error(name, error))?;
    Ok(Prepared { plan })
}

impl Prepared<'_> {
    pub(crate) fn bind<'q>(
        &'q self,
        values: &[(Slot, Value<'q>)],
    ) -> StoreResult<Query<'q, Postgres, PgArguments>> {
        let statement = self.plan.statement();
        let name = statement.name();
        let mut callers = Vec::new();
        let arguments = self
            .plan
            .bind(|slot| {
                if callers.iter().any(|(key, _)| *key == slot) {
                    return Err(format!("duplicate plan slot {slot:?}"));
                }
                let &(_, value) = values
                    .iter()
                    .find(|(key, _)| *key == slot)
                    .ok_or_else(|| format!("missing slot {slot:?}"))?;
                callers.push((slot, value));
                Ok(match value {
                    Value::Text(text) => Argument::Text(text),
                    Value::Int(number) => Argument::Int4(number),
                    Value::Time(time) => Argument::UnixMicros(time.unix_micros()),
                })
            })
            .map_err(|error| programming_error(name, error))?;
        if callers.len() != values.len() {
            return Err(programming_error(name, "extra or duplicate caller slot"));
        }
        if arguments.len() != statement.parameters().len() {
            return Err(programming_error(name, "wrong parameter count"));
        }

        let mut times = callers.into_iter().filter_map(|(_, value)| match value {
            Value::Time(time) => Some(PgTime(time)),
            _ => None,
        });
        let mut query = q(statement.text());
        let mut arguments = arguments.into_iter();
        for parameter in statement.parameters() {
            query = match (parameter.binding, arguments.next()) {
                (Binding::Text, Some(Argument::Text(text))) => query.bind(text),
                (Binding::Int, Some(Argument::Int4(number))) => query.bind(number),
                (Binding::Float, Some(Argument::Float8(number))) => query.bind(number),
                (Binding::Text, Some(Argument::Null)) => query.bind(None::<&str>),
                (Binding::Time, Some(Argument::Null)) => query.bind(None::<PgTime>),
                (Binding::Time, Some(Argument::UnixMicros(micros))) => {
                    let time = times
                        .next()
                        .filter(|time| time.0.unix_micros() == micros)
                        .ok_or_else(|| programming_error(name, "mismatched timestamp"))?;
                    query.bind(time)
                }
                _ => {
                    return Err(programming_error(
                        name,
                        format_args!("invalid binding at ${}", parameter.position),
                    ))
                }
            };
        }
        if times.next().is_some() {
            return Err(programming_error(name, "unused timestamp"));
        }
        Ok(query)
    }
}
