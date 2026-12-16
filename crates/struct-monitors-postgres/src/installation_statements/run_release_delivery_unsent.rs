Statement {
    name: "release_delivery_unsent",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(1) },
        Parameter { position: 2, pg_type: "int4", binding: Binding::Declared, value: Value::Int4(0) },
        Parameter { position: 3, pg_type: "varchar", binding: Binding::Declared, value: Value::Null },
        Parameter { position: 4, pg_type: "uuid", binding: Binding::Declared, value: Value::Null },
        Parameter { position: 5, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 6, pg_type: "uuid", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 7, pg_type: "varchar", binding: Binding::Declared, value: Value::Text("pending") },
    ],
    columns: &[
        Column { name: "id", pg_type: "varchar" },
    ],
    parts: &[
        "UPDATE ",
        ".monitor_delivery SET attempts=greatest(",
        ".monitor_delivery.attempts - $1::INTEGER, $2::INTEGER), lease_owner=$3::VARCHAR, lease_token=$4::UUID, lease_until=clock_timestamp(), updated_at=clock_timestamp() WHERE ",
        ".monitor_delivery.id = CAST($5::VARCHAR AS TEXT) AND ",
        ".monitor_delivery.lease_token = CAST($6::UUID AS UUID) AND ",
        ".monitor_delivery.status = $7::VARCHAR RETURNING ",
        ".monitor_delivery.id\n",
    ],
}
