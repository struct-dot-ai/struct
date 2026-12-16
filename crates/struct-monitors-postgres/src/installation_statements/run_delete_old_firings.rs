Statement {
    name: "delete_old_firings",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "timestamptz", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
    ],
    parts: &[
        "\n        DELETE FROM ",
        ".monitor_firings\n         WHERE ended_at IS NOT NULL\n           AND ended_at < $1\n           AND state IN ('resolved', 'no_data', 'evaluation_error', 'stale_pending', 'pending', 'expired')\n    \n",
    ],
}
