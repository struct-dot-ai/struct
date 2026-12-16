Statement {
    name: "fence",
    form: Form::Store,
    parameters: &[
        Parameter { position: 1, pg_type: "varchar", binding: Binding::Text, value: Value::Caller },
        Parameter { position: 2, pg_type: "varchar", binding: Binding::Text, value: Value::Caller },
        Parameter { position: 3, pg_type: "uuid", binding: Binding::Text, value: Value::Caller },
    ],
    columns: &[
        Column { name: "cadence_seconds", pg_type: "int4" },
        Column { name: "next_eval_at", pg_type: "timestamptz" },
        Column { name: "retry_eval_at", pg_type: "timestamptz" },
    ],
    parts: &[
        "SELECT leased.cadence_seconds, leased.next_eval_at, leased.retry_eval_at \nFROM (SELECT ",
        ".monitors.cadence_seconds AS cadence_seconds, ",
        ".monitors.next_eval_at AS next_eval_at, ",
        ".monitors.retry_eval_at AS retry_eval_at \nFROM ",
        ".monitors \nWHERE ",
        ".monitors.id = CAST($2::VARCHAR AS TEXT) AND ",
        ".monitors.lease_token = CAST($3::UUID AS UUID) AND ",
        ".monitors.lease_until > clock_timestamp() FOR UPDATE) AS leased",
    ],
}
