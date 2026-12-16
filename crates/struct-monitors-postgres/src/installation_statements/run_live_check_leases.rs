Statement {
    name: "live_check_leases",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "varchar", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 2, pg_type: "uuid[]", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
        Column { name: "lease_token", pg_type: "uuid" },
    ],
    parts: &[
        "SELECT ",
        ".monitors.lease_token \nFROM ",
        ".monitors \nWHERE ",
        ".monitors.lease_owner = CAST($1::VARCHAR AS TEXT) AND ",
        ".monitors.lease_token = ANY (CAST($2::UUID[] AS UUID[])) AND ",
        ".monitors.lease_until > clock_timestamp()\n",
    ],
}
