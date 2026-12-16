use super::value::{Bind, PgType, Value};

/// A statement with its values: what [`super::exec::run`] sends.
#[derive(Clone, Debug, PartialEq)]
pub struct Bound {
    pub name: String,
    pub sql: String,
    pub params: Vec<Bind>,
}

#[derive(Clone, Copy)]
pub(super) struct Slot<'a> {
    pub(super) position: usize,
    pub(super) name: &'a str,
    pub(super) ty: PgType,
    pub(super) constant: Option<&'a Value>,
}

impl Bound {
    pub(super) fn parameters<'a>(
        statement: &str,
        slots: impl ExactSizeIterator<Item = Slot<'a>> + Clone,
        args: &[(String, Value)],
    ) -> Result<Vec<Bind>, String> {
        for (name, _) in args {
            if !slots
                .clone()
                .any(|slot| slot.constant.is_none() && slot.name == name.as_str())
            {
                return Err(format!("{statement}: no caller parameter is named {name}"));
            }
        }
        let mut params = Vec::with_capacity(slots.len());
        for slot in slots {
            let position = slot.position;
            let name = slot.name;
            let value = match slot.constant {
                Some(value) => value,
                None => args
                    .iter()
                    .find(|(key, _)| key.as_str() == name)
                    .map(|(_, value)| value)
                    .ok_or_else(|| format!("{statement}: no value for ${position} ({name})"))?,
            };
            params.push(
                Bind::new(slot.ty, value)
                    .map_err(|error| format!("{statement}: ${position} ({name}): {error}"))?,
            );
        }
        Ok(params)
    }
}
