Statement {
    name: "claim_lock_shared",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "text", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
        Column { name: "pg_try_advisory_xact_lock_shared", pg_type: "bool" },
    ],
    parts: &[
        concat!("SELECT ", "pg_try_advisory_xact_lock_shared(hashtextextended(CAST($1 AS text), 0))\n"),
    ],
}
