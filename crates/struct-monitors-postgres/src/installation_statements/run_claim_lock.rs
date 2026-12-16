Statement {
    name: "claim_lock",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "text", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 2, pg_type: "text", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
        Column { name: "pg_advisory_xact_lock", pg_type: "void" },
    ],
    parts: &[
        concat!("SELECT ", "pg_advisory_xact_lock(hashtextextended(CAST($1 AS text), 0)) FROM (SELECT set_config('lock_timeout', CAST($2 AS text), true)) AS settings\n"),
    ],
}
