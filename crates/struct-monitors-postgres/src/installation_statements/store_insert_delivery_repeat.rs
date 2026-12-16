Statement {
    name: "insert_delivery_repeat",
    form: Form::Store,
    parameters: &[
        Parameter { position: 1, pg_type: "varchar", binding: Binding::Text, value: Value::Caller },
        Parameter { position: 2, pg_type: "varchar", binding: Binding::Text, value: Value::Caller },
        Parameter { position: 3, pg_type: "varchar", binding: Binding::Text, value: Value::Caller },
        Parameter { position: 4, pg_type: "varchar", binding: Binding::Text, value: Value::Caller },
        Parameter { position: 5, pg_type: "varchar", binding: Binding::Text, value: Value::Caller },
        Parameter { position: 6, pg_type: "varchar", binding: Binding::Text, value: Value::Caller },
        Parameter { position: 7, pg_type: "int4", binding: Binding::Int, value: Value::Caller },
        Parameter { position: 8, pg_type: "varchar", binding: Binding::Text, value: Value::Text("pending") },
    ],
    columns: &[
        Column { name: "id", pg_type: "varchar" },
    ],
    parts: &[
        "INSERT INTO ",
        ".monitor_delivery (id, monitor_id, firing_id, action, status, attempts, next_attempt_at, created_at, updated_at) SELECT CAST($1::VARCHAR AS TEXT) AS anon_1, CAST($3::VARCHAR AS TEXT) AS anon_3, CAST($4::VARCHAR AS TEXT) AS anon_4, CAST($5::VARCHAR AS TEXT) AS anon_5, CAST($6::VARCHAR AS TEXT) AS anon_6, CAST($7::INTEGER AS INTEGER) AS anon_7, clock_timestamp() AS clock_timestamp_1, clock_timestamp() AS clock_timestamp__1, clock_timestamp() AS clock_timestamp__2 \nWHERE NOT (EXISTS (SELECT * \nFROM ",
        ".monitor_delivery \nWHERE ",
        ".monitor_delivery.firing_id = CAST($4::VARCHAR AS TEXT) AND ",
        ".monitor_delivery.status = $8::VARCHAR)) RETURNING ",
        ".monitor_delivery.id",
    ],
}
