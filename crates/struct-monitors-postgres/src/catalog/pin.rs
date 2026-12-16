use super::{Binding, Form, Source, Value};
use crate::sha256::hex_digest;

#[derive(Default)]
pub(super) struct Pin(Vec<u8>);

impl Pin {
    fn number(&mut self, value: usize) {
        self.0.extend((value as u64).to_be_bytes());
    }

    fn string(&mut self, value: &str) {
        self.number(value.len());
        self.0.extend_from_slice(value.as_bytes());
    }

    pub(super) fn record(&mut self, source: &Source, sample: &str, escaped: &str) {
        self.string(match source.form {
            Form::Run => "Run",
            Form::Job => "Job",
            Form::Store => "Store",
        });
        self.string(source.name);
        self.number(source.parameters.len());
        for parameter in source.parameters {
            self.number(parameter.position);
            self.string(parameter.pg_type);
            self.string(match parameter.binding {
                Binding::Declared => "Declared",
                Binding::Text => "Text",
                Binding::Int => "Int",
                Binding::Float => "Float",
                Binding::Time => "Time",
            });
            match parameter.value {
                Value::Caller => self.string("Caller"),
                Value::Null => self.string("Null"),
                Value::Int4(value) => {
                    self.string("Int4");
                    self.0.extend(value.to_be_bytes());
                }
                Value::Float8(value) => {
                    self.string("Float8");
                    self.0.extend(value.to_be_bytes());
                }
                Value::Text(value) => {
                    self.string("Text");
                    self.string(value);
                }
            }
        }
        self.number(source.columns.len());
        for column in source.columns {
            self.string(column.name);
            self.string(column.pg_type);
        }
        self.string(&hex_digest(sample.as_bytes()));
        self.string(&hex_digest(escaped.as_bytes()));
    }

    pub(super) fn verify(self) -> Result<(), String> {
        if hex_digest(&self.0) != crate::CATALOG_PIN {
            return Err("statement catalog digest mismatch".into());
        }
        Ok(())
    }
}
