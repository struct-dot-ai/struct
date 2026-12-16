Statement {
    name: "finish_delivery",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 2, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 3, pg_type: "varchar", binding: Binding::Declared, value: Value::Null },
        Parameter { position: 4, pg_type: "uuid", binding: Binding::Declared, value: Value::Null },
        Parameter { position: 5, pg_type: "timestamptz", binding: Binding::Declared, value: Value::Null },
        Parameter { position: 6, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 7, pg_type: "uuid", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 8, pg_type: "varchar", binding: Binding::Declared, value: Value::Text("pending") },
    ],
    columns: &[
        Column { name: "id", pg_type: "varchar" },
    ],
    parts: &[
        "UPDATE ",
        ".monitor_delivery SET status=CAST($1::VARCHAR AS TEXT), last_error_kind=coalesce(CAST($2::VARCHAR AS TEXT), ",
        ".monitor_delivery.last_error_kind), lease_owner=$3::VARCHAR, lease_token=$4::UUID, lease_until=$5::TIMESTAMP WITH TIME ZONE, finished_at=clock_timestamp(), updated_at=clock_timestamp() WHERE ",
        ".monitor_delivery.id = CAST($6::VARCHAR AS TEXT) AND ",
        ".monitor_delivery.lease_token = CAST($7::UUID AS UUID) AND ",
        ".monitor_delivery.status = $8::VARCHAR RETURNING ",
        ".monitor_delivery.id\n",
    ],
}
