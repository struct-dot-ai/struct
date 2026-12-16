use std::sync::Arc;

use struct_monitors_postgres_core::catalog::{
    Argument, Binding, Catalog, ControlForm, Statement, Value as ParameterValue,
};

use super::bound::{Bound, Slot};
use super::value::{Bind, PgType, Value};
use crate::model::PolledHold;

pub trait ControlTemplate {
    fn bind(&self, schema: Option<&str>, args: &[(String, Value)]) -> Result<Bound, String>;
}

pub trait ControlSource: Send + Sync + 'static {
    type Template<'a>: ControlTemplate
    where
        Self: 'a;

    fn template(&self, name: &str) -> Result<Self::Template<'_>, String>;

    fn polled_template(
        &self,
        zero: &str,
        one: &str,
        polled: &PolledHold,
    ) -> Result<Self::Template<'_>, String>;

    fn polled_health(&self, name: &str, polled: &PolledHold) -> Result<Self::Template<'_>, String>;
}

pub struct InstalledTemplate<'a> {
    statement: &'a Statement,
    schema: Option<&'a str>,
    callers: Addresses,
}

pub(super) fn validate(catalog: &Catalog) -> Result<(), String> {
    for (form, statement) in catalog.controls() {
        let (expected, callers) = addresses(statement.name())?;
        if form != expected
            || !statement
                .parameters()
                .iter()
                .filter(|p| p.value == ParameterValue::Caller)
                .map(|p| p.position)
                .eq(callers.iter().map(|&(position, _)| position))
        {
            return Err(format!("{}: wrong control positions", statement.name()));
        }
    }
    Ok(())
}

impl ControlSource for Arc<Catalog> {
    type Template<'a> = InstalledTemplate<'a>;

    fn template(&self, name: &str) -> Result<InstalledTemplate<'_>, String> {
        let (form, callers) = addresses(name)?;
        let statement = self
            .control(form, name)
            .ok_or_else(|| format!("the contracts export no statement {name}"))?;
        let scoped =
            form == ControlForm::Run && !matches!(name, "claim_lock" | "claim_lock_shared");
        Ok(InstalledTemplate {
            statement,
            schema: scoped.then(|| self.schema()),
            callers,
        })
    }

    fn polled_template(
        &self,
        zero: &str,
        one: &str,
        polled: &PolledHold,
    ) -> Result<InstalledTemplate<'_>, String> {
        self.template(if polled.unread.is_empty() { zero } else { one })
    }

    fn polled_health(&self, name: &str, _: &PolledHold) -> Result<InstalledTemplate<'_>, String> {
        self.template(name)
    }
}

impl ControlTemplate for InstalledTemplate<'_> {
    fn bind(&self, schema: Option<&str>, args: &[(String, Value)]) -> Result<Bound, String> {
        let statement = self.statement;
        let name = statement.name();
        if let Some(expected) = self.schema {
            let actual = schema
                .ok_or_else(|| format!("{name}: the statement names the installation's schema"))?;
            if actual != expected {
                return Err(format!("{name}: the request names another schema"));
            }
        }
        let mut slots = Vec::with_capacity(self.callers.len());
        for &(position, key) in self.callers {
            let invalid = || format!("{name}: invalid caller position ${position}");
            let parameter = statement
                .parameters()
                .get(position - 1)
                .filter(|p| p.position == position && p.binding == Binding::Declared)
                .ok_or_else(invalid)?;
            slots.push(Slot {
                position,
                name: key,
                ty: PgType::parse(parameter.pg_type).ok_or_else(invalid)?,
                constant: None,
            });
        }
        let typed = Bound::parameters(name, slots.iter().copied(), args)?;
        let inputs = typed
            .iter()
            .map(Bind::control_input)
            .collect::<Result<Vec<_>, _>>()?;
        let supplied = self
            .callers
            .iter()
            .zip(&inputs)
            .map(|(&(position, _), input)| (position, input.argument()))
            .collect::<Vec<_>>();
        let values = statement.bind(&supplied)?;
        if values.len() != statement.parameters().len() {
            return Err(format!("{name}: wrong number of bound arguments"));
        }
        let mut params = Vec::with_capacity(values.len());
        let mut actual = typed.iter();
        for (parameter, value) in statement.parameters().iter().zip(values) {
            if parameter.value == ParameterValue::Caller {
                let bind = actual
                    .next()
                    .ok_or_else(|| format!("{name}: missing bound argument"))?;
                params.push(bind.clone());
            } else {
                let ty = PgType::parse(parameter.pg_type)
                    .ok_or_else(|| format!("{name}: unrecognized parameter type"))?;
                let literal = match value {
                    Argument::Null => Value::Null,
                    Argument::Text(text) => Value::text(text),
                    Argument::Int4(number) => Value::Int(i64::from(number)),
                    Argument::Float8(number) => Value::Float(number),
                    _ => return Err(format!("{name}: unsupported control constant")),
                };
                params.push(Bind::new(ty, &literal)?);
            }
        }
        Ok(Bound {
            name: name.to_string(),
            sql: statement.text().to_string(),
            params,
        })
    }
}

type Addresses = &'static [(usize, &'static str)];

fn addresses(name: &str) -> Result<(ControlForm, Addresses), String> {
    use ControlForm::{Job, Run};
    Ok(match name {
        "claim_deliveries" => (
            Run,
            &[
                (2, "replica"),
                (9, "lease_seconds"),
                (11, "context_key"),
                (12, "pipeline"),
                (16, "claim_limit"),
            ],
        ),
        "claim_deliveries_ids" => (
            Run,
            &[
                (2, "replica"),
                (9, "lease_seconds"),
                (11, "context_key"),
                (12, "pipeline"),
                (16, "ids"),
                (17, "claim_limit"),
            ],
        ),
        "claim_job" => (Job, &[(1, "replica"), (8, "lease_seconds"), (9, "name")]),
        "claim_lock" => (Run, &[(1, "key"), (2, "lock_timeout")]),
        "claim_lock_shared" => (Run, &[(1, "key")]),
        "claim_round" => (
            Run,
            &[
                (2, "replica"),
                (9, "lease_seconds"),
                (11, "context_key"),
                (13, "pipeline"),
                (14, "running_here"),
                (39, "hold_seconds"),
                (40, "context_cap"),
                (41, "places"),
                (63, "held_limit"),
            ],
        ),
        "close_stale_pending" => (Run, &[(1, "now")]),
        "delete_finished_deliveries" => (Run, &[(8, "older_than")]),
        "delete_old_firings" => (Run, &[(1, "cutoff")]),
        "delete_old_notifications" => (Run, &[(1, "sent_at_1"), (2, "ended_at_1")]),
        "find_orphaned_all_clears" => {
            (Run, &[(5, "ended_at_1"), (6, "ended_at_2"), (8, "param_1")])
        }
        "finish_delivery" => (
            Run,
            &[
                (1, "status"),
                (2, "error_kind"),
                (6, "delivery_id"),
                (7, "token"),
            ],
        ),
        "finish_job" => (Job, &[(7, "next_run_in"), (11, "name"), (12, "token")]),
        "health_totals" => (
            Run,
            &[
                (7, "hold_seconds"),
                (12, "switch_context_key"),
                (13, "owner_pipeline"),
            ],
        ),
        "insert_delivery" => (
            Run,
            &[
                (1, "id"),
                (2, "monitor_id"),
                (3, "firing_id"),
                (4, "action"),
                (5, "status"),
                (6, "attempts"),
                (7, "context_key"),
            ],
        ),
        "late" => (
            Run,
            &[
                (7, "hold_seconds"),
                (14, "grace_seconds"),
                (15, "switch_context_key"),
                (16, "owner_pipeline"),
            ],
        ),
        "live_check_leases" => (Run, &[(1, "replica"), (2, "tokens")]),
        "release" => (Run, &[(4, "monitor_id"), (5, "token")]),
        "release_delivery_sent" => (Run, &[(1, "delivery_id"), (2, "token")]),
        "release_delivery_unsent" => (Run, &[(5, "delivery_id"), (6, "token")]),
        "release_job" => (Job, &[(1, "name"), (2, "token")]),
        "renew_checks" => (Run, &[(7, "lease_seconds"), (8, "replica"), (9, "tokens")]),
        "renew_deliveries" => (Run, &[(7, "lease_seconds"), (8, "replica"), (9, "tokens")]),
        "renew_job" => (Job, &[(7, "lease_seconds"), (8, "name"), (9, "token")]),
        "retry_delivery" => (
            Run,
            &[
                (7, "retry_at"),
                (8, "error_kind"),
                (12, "delivery_id"),
                (13, "token"),
            ],
        ),
        "stale" => (
            Run,
            &[
                (1, "resumed_at"),
                (8, "grace_seconds"),
                (9, "switch_context_key"),
                (10, "owner_pipeline"),
            ],
        ),
        _ => return Err(format!("the contracts export no statement {name}")),
    })
}
