Statement {
    name: "write_back_dropped",
    form: Form::Store,
    parameters: &[
        Parameter { position: 1, pg_type: "varchar", binding: Binding::Text, value: Value::Null },
        Parameter { position: 2, pg_type: "uuid", binding: Binding::Text, value: Value::Null },
        Parameter { position: 3, pg_type: "timestamptz", binding: Binding::Time, value: Value::Null },
        Parameter { position: 4, pg_type: "int4", binding: Binding::Int, value: Value::Int4(0) },
        Parameter { position: 5, pg_type: "varchar", binding: Binding::Text, value: Value::Caller },
        Parameter { position: 6, pg_type: "uuid", binding: Binding::Text, value: Value::Caller },
    ],
    columns: &[
        Column { name: "id", pg_type: "varchar" },
        Column { name: "next_eval_at", pg_type: "timestamptz" },
        Column { name: "db_now", pg_type: "timestamptz" },
    ],
    parts: &[
        "UPDATE ",
        ".monitors SET lease_owner=$1::VARCHAR, lease_token=$2::UUID, lease_until=$3::TIMESTAMP WITH TIME ZONE, attempts=$4::INTEGER, updated_at=now() WHERE ",
        ".monitors.id = CAST($5::VARCHAR AS TEXT) AND ",
        ".monitors.lease_token = CAST($6::UUID AS UUID) RETURNING ",
        ".monitors.id, ",
        ".monitors.next_eval_at, clock_timestamp() AS db_now",
    ],
}
