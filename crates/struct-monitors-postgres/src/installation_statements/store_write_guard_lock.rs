Statement {
    name: "write_guard_lock",
    form: Form::Store,
    parameters: &[
        Parameter { position: 1, pg_type: "text", binding: Binding::Text, value: Value::Caller },
    ],
    columns: &[
        Column { name: "pg_try_advisory_xact_lock", pg_type: "bool" },
    ],
    parts: &[
        concat!("SELECT ", "pg_try_advisory_xact_lock(hashtextextended($1, 0))"),
    ],
}
