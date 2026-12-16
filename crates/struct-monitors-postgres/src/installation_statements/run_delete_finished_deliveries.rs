Statement {
    name: "delete_finished_deliveries",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "varchar", binding: Binding::Declared, value: Value::Text("pending") },
        Parameter { position: 2, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 3, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 4, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 5, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 6, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 7, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 8, pg_type: "int4", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
    ],
    parts: &[
        "DELETE FROM ",
        ".monitor_delivery WHERE ",
        ".monitor_delivery.status != $1::VARCHAR AND ",
        ".monitor_delivery.finished_at < clock_timestamp() - make_interval($2::INTEGER, $3::INTEGER, $4::INTEGER, $5::INTEGER, $6::INTEGER, $7::INTEGER, CAST(CAST($8::INTEGER AS INTEGER) AS FLOAT))\n",
    ],
}
