Statement {
    name: "release",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(1) },
        Parameter { position: 2, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 3, pg_type: "timestamptz", binding: Binding::Declared, value: Value::Null },
        Parameter { position: 4, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 5, pg_type: "uuid", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
        Column { name: "id", pg_type: "varchar" },
    ],
    parts: &[
        "UPDATE ",
        ".monitors SET lease_until=clock_timestamp(), attempts=greatest(",
        ".monitors.attempts - $1::INTEGER, $2::INTEGER), claimed_at=$3::TIMESTAMP WITH TIME ZONE, updated_at=",
        ".monitors.updated_at WHERE ",
        ".monitors.id = CAST($4::VARCHAR AS TEXT) AND ",
        ".monitors.lease_token = CAST($5::UUID AS UUID) AND ",
        ".monitors.lease_until > clock_timestamp() RETURNING ",
        ".monitors.id\n",
    ],
}
