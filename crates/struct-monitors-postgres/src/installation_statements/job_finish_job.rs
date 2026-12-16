Statement {
    name: "finish_job",
    form: Form::Job,
    parameters: &[
        Parameter { position: 1, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 2, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 3, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 4, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 5, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 6, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 7, pg_type: "int4", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 8, pg_type: "varchar", binding: Binding::Declared, value: Value::Null },
        Parameter { position: 9, pg_type: "uuid", binding: Binding::Declared, value: Value::Null },
        Parameter { position: 10, pg_type: "timestamptz", binding: Binding::Declared, value: Value::Null },
        Parameter { position: 11, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 12, pg_type: "uuid", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
        Column { name: "name", pg_type: "varchar" },
    ],
    parts: &[
        "UPDATE ",
        ".monitor_evaluator_jobs SET next_run_at=(clock_timestamp() + make_interval($1::INTEGER, $2::INTEGER, $3::INTEGER, $4::INTEGER, $5::INTEGER, $6::INTEGER, CAST(CAST($7::INTEGER AS INTEGER) AS FLOAT))), lease_owner=$8::VARCHAR, lease_token=$9::UUID, lease_until=$10::TIMESTAMP WITH TIME ZONE, updated_at=clock_timestamp() WHERE ",
        ".monitor_evaluator_jobs.name = CAST($11::VARCHAR AS TEXT) AND ",
        ".monitor_evaluator_jobs.lease_token = CAST($12::UUID AS UUID) RETURNING ",
        ".monitor_evaluator_jobs.name\n",
    ],
}
