Statement {
    name: "insert_delivery",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 2, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 3, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 4, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 5, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 6, pg_type: "int4", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 7, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
        Column { name: "id", pg_type: "varchar" },
    ],
    parts: &[
        "INSERT INTO ",
        ".monitor_delivery (id, monitor_id, firing_id, action, status, attempts, next_attempt_at, created_at, updated_at) VALUES (CAST($1::VARCHAR AS TEXT), CAST($2::VARCHAR AS TEXT), CAST($3::VARCHAR AS TEXT), CAST($4::VARCHAR AS TEXT), CAST($5::VARCHAR AS TEXT), CAST($6::INTEGER AS INTEGER), clock_timestamp(), clock_timestamp(), clock_timestamp()) ON CONFLICT (firing_id, action) WHERE action IN ('DISPATCH_FIRING', 'DISPATCH_RESOLVED') DO NOTHING RETURNING ",
        ".monitor_delivery.id\n",
    ],
}
