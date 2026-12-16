Statement {
    name: "delete_old_notifications",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "timestamptz", binding: Binding::Declared, value: Value::Caller },
        Parameter { position: 2, pg_type: "timestamptz", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
    ],
    parts: &[
        "DELETE FROM ",
        ".monitor_notifications WHERE ",
        ".monitor_notifications.sent_at < $1::TIMESTAMP WITH TIME ZONE AND (",
        ".monitor_notifications.firing_id IS NULL OR NOT (EXISTS (SELECT ",
        ".monitor_firings.id \nFROM ",
        ".monitor_firings \nWHERE ",
        ".monitor_firings.id = ",
        ".monitor_notifications.firing_id AND (",
        ".monitor_firings.ended_at IS NULL OR ",
        ".monitor_firings.ended_at > $2::TIMESTAMP WITH TIME ZONE))))\n",
    ],
}
