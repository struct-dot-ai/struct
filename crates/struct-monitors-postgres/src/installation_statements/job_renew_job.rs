Statement {
    name: "renew_job",
    form: Form::Job,
    parameters: &[
        Parameter { position: 1, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 2, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 3, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 4, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 5, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 6, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 7, pg_type: "int4", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 8, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 9, pg_type: "uuid", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
        Column { name: "lease_until", pg_type: "timestamptz" },
    ],
    parts: &[
        "UPDATE ",
        ".monitor_evaluator_jobs SET lease_until=(clock_timestamp() + make_interval($1::INTEGER, $2::INTEGER, $3::INTEGER, $4::INTEGER, $5::INTEGER, $6::INTEGER, CAST(CAST($7::INTEGER AS INTEGER) AS FLOAT))), updated_at=now() WHERE ",
        ".monitor_evaluator_jobs.name = CAST($8::VARCHAR AS TEXT) AND ",
        ".monitor_evaluator_jobs.lease_token = CAST($9::UUID AS UUID) AND ",
        ".monitor_evaluator_jobs.lease_until > clock_timestamp() RETURNING ",
        ".monitor_evaluator_jobs.lease_until\n",
    ],
}
