Statement {
    name: "close_stale_pending",
    form: Form::Run,
    parameters: &[
        Parameter { position: 1, pg_type: "timestamptz", binding: Binding::Declared, value: Value::Caller },
    ],
    columns: &[
    ],
    parts: &[
        "\n        UPDATE ",
        ".monitor_firings AS f\n           SET state = 'stale_pending',\n               ended_at = $1,\n               updated_at = $1\n          FROM ",
        ".monitors AS m\n         WHERE f.monitor_id = m.id\n           AND f.state = 'pending'\n           AND f.ended_at IS NULL\n           AND f.started_at < $1 - GREATEST(\n                 INTERVAL '1 second' * (m.for_seconds * 2),\n                 INTERVAL '5 minutes'\n               )\n    \n",
    ],
}
