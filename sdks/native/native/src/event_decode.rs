//! The CPython binding of the shared compact batch decoder (`rebuild_batch`), for the module's
//! `decode_observation_batch` and the adapter test surface.
#![forbid(unsafe_code)]

/// The codec's decoder over a gzip'd batch's bytes: `decode_observation_batch` in the module.
pub(crate) fn decode_observation_batch<'py>(
    py: pyo3::Python<'py>,
    batch: &[u8],
    definitions: Vec<Vec<u8>>,
) -> pyo3::PyResult<(
    pyo3::Bound<'py, pyo3::types::PyBytes>,
    usize,
    pyo3::Bound<'py, pyo3::types::PyBytes>,
    u64,
)> {
    let decoded = py
        .detach(|| {
            crate::cpython::guard::contain(|| {
                let mut known = std::collections::HashMap::new();
                for definition in &definitions {
                    let definition =
                        struct_observation_codec::EncodingDefinition::from_json(definition)
                            .map_err(|error| format!("{error:?}"))?;
                    known.insert(definition.encoding_id(), std::sync::Arc::new(definition));
                }
                struct_observation_core::event_compact::rebuild_batch(batch, &|id| {
                    known.get(id).cloned()
                })
            })
            .unwrap_or_else(|_| Err("decoder fault".into()))
        })
        .map_err(pyo3::exceptions::PyValueError::new_err)?;
    Ok((
        pyo3::types::PyBytes::new(py, &decoded.otlp),
        decoded.record_count,
        pyo3::types::PyBytes::new(py, &decoded.stream_id),
        decoded.sequence,
    ))
}
