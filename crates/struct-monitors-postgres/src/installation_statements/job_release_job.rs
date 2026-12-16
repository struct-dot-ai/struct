Statement {
    name: "release_job",
    form: Form::Job,
    parameters: &[
        Parameter { position: 1, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 2, pg_type: "uuid", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
    ],
    parts: &[
        "UPDATE ",
        ".monitor_evaluator_jobs SET lease_until=clock_timestamp(), updated_at=now() WHERE ",
        ".monitor_evaluator_jobs.name = CAST($1::VARCHAR AS TEXT) AND ",
        ".monitor_evaluator_jobs.lease_token = CAST($2::UUID AS UUID)\n",
    ],
}
