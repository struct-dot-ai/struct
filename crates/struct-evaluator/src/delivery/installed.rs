//! The delivery queue's sender uses the schema opened by the installation's store.

include!("shared.rs");

impl NativeSender {
    /// The sender for the tables in `schema`, reading on `pool`.
    pub fn new(
        pool: PgPool,
        schema: &struct_store::Schema,
        notifier: Notifier,
        web_url: Option<String>,
    ) -> NativeSender {
        NativeSender {
            pool,
            schema: schema.quoted(),
            notifier,
            web_url,
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
