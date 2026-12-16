use std::collections::BTreeSet;

pub use crate::installation_statements::{Binding, Column, Parameter, Value};
use crate::installation_statements::{Form, Statement as Source, STATEMENTS};

mod bind;
mod pin;
#[cfg(test)]
mod tests;

pub use bind::Argument;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlForm {
    Run,
    Job,
}

pub struct Catalog {
    schema: String,
    controls: Vec<(ControlForm, Statement)>,
    store: Vec<Statement>,
}

pub struct Statement {
    source: &'static Source,
    text: String,
}

impl Statement {
    pub fn name(&self) -> &'static str {
        self.source.name
    }

    pub fn parameters(&self) -> &'static [Parameter] {
        self.source.parameters
    }

    pub fn columns(&self) -> &'static [Column] {
        self.source.columns
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

impl Catalog {
    pub fn open(schema: &str) -> Result<Self, String> {
        let mut catalog = Self {
            schema: String::new(),
            controls: Vec::new(),
            store: Vec::new(),
        };
        let mut pin = pin::Pin::default();
        for source in &STATEMENTS {
            let statement =
                checked(source, &mut pin).map_err(|error| format!("{}: {error}", source.name))?;
            match source.form {
                Form::Run => catalog.controls.push((ControlForm::Run, statement)),
                Form::Job => catalog.controls.push((ControlForm::Job, statement)),
                Form::Store => catalog.store.push(statement),
            }
        }
        catalog.check_inventory()?;
        pin.verify()?;
        if schema.is_empty() || schema.len() > 63 || schema.contains('\0') {
            return Err("a schema name must be 1 to 63 bytes without NUL".into());
        }
        let quoted = format!("\"{}\"", schema.replace('"', "\"\""));
        for entry in catalog
            .controls
            .iter_mut()
            .map(|(_, s)| s)
            .chain(&mut catalog.store)
        {
            let text = entry.source.render(schema)?;
            if text != entry.text.replace(SAMPLE, &quoted) {
                return Err(format!("{}: incorrect schema substitution", entry.name()));
            }
            entry.text = text;
        }
        catalog.schema = schema.to_owned();
        crate::store::check_samples(&catalog)?;
        Ok(catalog)
    }

    pub fn schema(&self) -> &str {
        &self.schema
    }

    pub fn controls(&self) -> impl ExactSizeIterator<Item = (ControlForm, &Statement)> {
        self.controls.iter().map(|(form, entry)| (*form, entry))
    }

    pub fn control(&self, form: ControlForm, name: &str) -> Option<&Statement> {
        self.controls()
            .find_map(|(kind, entry)| (kind == form && entry.name() == name).then_some(entry))
    }

    pub(crate) fn store_entries(&self) -> &[Statement] {
        &self.store
    }

    fn check_inventory(&self) -> Result<(), String> {
        let mut control = BTreeSet::new();
        let mut store = BTreeSet::new();
        let mut jobs = 0;
        for (form, entry) in self.controls() {
            if !control.insert(entry.name()) {
                return Err(format!("duplicate control statement: {}", entry.name()));
            }
            if form == ControlForm::Job {
                jobs += 1;
            }
        }
        for entry in self.store_entries() {
            if !store.insert(entry.name()) {
                return Err(format!("duplicate store statement: {}", entry.name()));
            }
        }
        if control.len() != 26
            || jobs != 4
            || store.len() != 17
            || !control
                .intersection(&store)
                .copied()
                .eq(["insert_delivery", "release"])
        {
            return Err("wrong statement inventory".into());
        }
        Ok(())
    }
}

const SAMPLE: &str = "\"sample\"";
const JOBS: &str = "monitor_evaluator_jobs";

fn checked(source: &'static Source, pin: &mut pin::Pin) -> Result<Statement, String> {
    let sample = source.render("sample")?;
    check_text(source, &sample)?;
    check_columns(source)?;
    let escaped = source.render("a\"b")?;
    if escaped != sample.replace(SAMPLE, "\"a\"\"b\"") {
        return Err("incorrect schema substitution".into());
    }
    pin.record(source, &sample, &escaped);
    let statement = Statement {
        source,
        text: sample,
    };
    statement.check_bindings()?;
    Ok(statement)
}

fn check_text(source: &Source, sample: &str) -> Result<(), String> {
    if source.name.is_empty()
        || sample.trim().is_empty()
        || sample.contains('\0')
        || sample.contains("{{")
        || sample.contains("}}")
    {
        return Err("invalid statement template".into());
    }
    let holes = sample.matches(SAMPLE).count();
    let locks = matches!(
        source.name,
        "claim_lock" | "claim_lock_shared" | "write_guard_lock"
    );
    if (holes == 0) != locks || sample.matches("\"sample\".").count() != holes {
        return Err("incorrect schema qualification".into());
    }
    let expected_jobs = if source.form == Form::Job { holes } else { 0 };
    if sample.matches(JOBS).count() != expected_jobs
        || sample.matches("\"sample\".monitor_evaluator_jobs").count() != expected_jobs
    {
        return Err("incorrect job qualification".into());
    }
    for suffix in sample.split('$').skip(1) {
        let digits = suffix
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .ok_or("missing position")?;
        let position = digits
            .parse::<usize>()
            .map_err(|_| "invalid parameter marker")?;
        if digits.starts_with('0') || position > source.parameters.len() {
            return Err(format!("invalid parameter marker ${digits}"));
        }
    }
    Ok(())
}

fn check_columns(source: &Source) -> Result<(), String> {
    if source.form == Form::Store && source.columns.is_empty() {
        return Err("missing store columns".into());
    }
    let mut names = BTreeSet::new();
    for column in source.columns {
        if column.name.is_empty()
            || !names.insert(column.name)
            || !matches!(
                column.pg_type,
                "bool"
                    | "float8"
                    | "int4"
                    | "int8"
                    | "jsonb"
                    | "numeric"
                    | "text"
                    | "text[]"
                    | "timestamptz"
                    | "timestamptz[]"
                    | "uuid"
                    | "varchar"
                    | "void"
            )
        {
            return Err(format!("invalid result column: {}", column.name));
        }
    }
    Ok(())
}
