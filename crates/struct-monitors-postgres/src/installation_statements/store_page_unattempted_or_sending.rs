Statement {
    name: "page_unattempted_or_sending",
    form: Form::Store,
    parameters: &[
        Parameter { position: 1, pg_type: "text", binding: Binding::Text, value: Value::Caller },
    ],
    columns: &[
        Column { name: "id", pg_type: "varchar" },
        Column { name: "sender", pg_type: "text" },
    ],
    parts: &[
        "SELECT id, CASE WHEN lease_until > clock_timestamp() THEN lease_owner END AS sender FROM ",
        ".monitor_delivery WHERE firing_id = $1 AND action = 'DISPATCH_FIRING' AND status = 'pending' AND (attempts = 0 OR lease_until > clock_timestamp())",
    ],
}
