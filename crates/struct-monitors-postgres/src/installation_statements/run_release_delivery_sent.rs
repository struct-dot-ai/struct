Statement {
    name: "release_delivery_sent",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 2, pg_type: "uuid", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 3, pg_type: "varchar", binding: Binding::Declared, value: Value::Text("pending") },
    ],
    columns: &[
        Column { name: "id", pg_type: "varchar" },
    ],
    parts: &[
        "UPDATE ",
        ".monitor_delivery SET lease_until=clock_timestamp(), updated_at=clock_timestamp() WHERE ",
        ".monitor_delivery.id = CAST($1::VARCHAR AS TEXT) AND ",
        ".monitor_delivery.lease_token = CAST($2::UUID AS UUID) AND ",
        ".monitor_delivery.status = $3::VARCHAR RETURNING ",
        ".monitor_delivery.id\n",
    ],
}
