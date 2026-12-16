//! The CPython binding of the shared configuration parser (`struct_observation_core::config_package`):
//! `parse_config_package`, which reads the state held now from Python with the GIL held, runs the
//! shared parser with it released, and builds the new state's dictionaries.
//!
//! Two things stay in Python, because only Python can do them exactly: reading an overlay's
//! `expiresAt` with `datetime.fromisoformat`, and the deadline arithmetic on it (see the shared
//! module's documentation).
#![forbid(unsafe_code)]

use std::collections::HashMap;

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::{PyBytes, PyDict, PyFrozenSet, PyList, PyString, PyTuple};
use struct_observation_core::config_package::{
    run, Bytes, Declared, Entry, Held as KeptObjects, Limits, OverlayEntry, Staging, Used,
};
use struct_observation_core::ordered::OrderedMap;
use struct_observation_core::strict_json::Text;

use crate::cpython::guard;
use crate::installer::Pacer;

/// What the Python SDK already holds: Python references, kept so a held record goes back to
/// Python as the same object.
pub(crate) struct PyHeld;

impl KeptObjects for PyHeld {
    type Key = Py<PyAny>;
    type Bytes = PyBackedBytes;
    type Overlay = Py<PyAny>;
    type Used = Py<PyAny>;
}

/// Staged records by ID, each keeping the Python key it was held under.
type Records = OrderedMap<Text, Entry<Bytes<PyHeld>, Py<PyAny>>>;

/// A key as WTF-8. A `str` holding a lone surrogate has no UTF-8 form, so it goes through Python's
/// `surrogatepass` encoder, which gives exactly the bytes the parser would have produced.
fn key_text(key: &Bound<'_, PyAny>) -> PyResult<Text> {
    // Exactly `str`, so `encode` below is the built-in one.
    let key = key.cast_exact::<PyString>()?;
    if let Ok(text) = key.to_str() {
        return Ok(Box::from(text.as_bytes()));
    }
    let bytes = key.call_method1("encode", ("utf-8", "surrogatepass"))?;
    Ok(Box::from(bytes.cast::<PyBytes>()?.as_bytes()))
}

fn key_object<'py>(py: Python<'py>, key: &[u8]) -> PyResult<Bound<'py, PyAny>> {
    match std::str::from_utf8(key) {
        Ok(text) => Ok(PyString::new(py, text).into_any()),
        Err(_) => Ok(PyString::from_encoded_object(
            PyBytes::new(py, key).as_any(),
            Some(c"utf-8"),
            Some(c"surrogatepass"),
        )?
        .into_any()),
    }
}

/// Reads held records into `known` (to compare against) and `into` (to carry), both reserved
/// beforehand by `Staging::reserve_held`.
fn held_records(
    mapping: &Bound<'_, PyDict>,
    mut known: Option<&mut HashMap<Text, Bytes<PyHeld>>>,
    mut into: Option<&mut Records>,
    pacer: &mut Pacer,
) -> PyResult<()> {
    let py = mapping.py();
    // A held state's dicts are never changed after it is built, so iterating across offers is safe.
    for (key, value) in mapping.iter() {
        // IDs can be up to a record long, so look at the clock before each one.
        pacer.pace_now(py);
        let id = key_text(&key)?;
        let bytes = PyBackedBytes::from(value.cast_into::<PyBytes>()?);
        if let Some(map) = into.as_deref_mut() {
            map.insert(
                id.clone(),
                Entry {
                    key: Some(key.unbind()),
                    value: Bytes::Held(bytes.clone_ref(py)),
                },
            );
        }
        if let Some(map) = known.as_deref_mut() {
            map.insert(id, Bytes::Held(bytes));
        }
    }
    Ok(())
}

/// The records as a dict, in order. Each record's Rust copy is freed as soon as Python has its
/// own, so the two copies of a large scope never exist together.
fn records_dict<'py>(
    py: Python<'py>,
    map: &mut Records,
    pacer: &mut Pacer,
) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    // Rust-only, and IDs can be long: copy them with the GIL released.
    let ids: Vec<Text> = py.detach(|| map.keys().cloned().collect());
    pacer.reset();
    for id in ids {
        // A record can be up to the record limit, so look at the clock before each copy.
        pacer.pace_now(py);
        let Some(entry) = map.remove(&id) else {
            continue;
        };
        let key = match entry.key {
            Some(key) => key.into_bound(py),
            None => key_object(py, &id)?,
        };
        match entry.value {
            Bytes::Held(bytes) => out.set_item(key, bytes)?,
            Bytes::New(bytes) => out.set_item(key, PyBytes::new(py, &bytes))?,
        }
    }
    Ok(out)
}

/// Releases what staging still holds: Rust-only state with the GIL released, and Python
/// references a stretch at a time, as the installer does.
fn release(py: Python<'_>, staging: Staging<PyHeld>, pacer: &mut Pacer) {
    let Staging {
        known,
        mut definitions,
        mut observations,
        mut used,
        mut overlays,
        seen,
        touched,
        overlays_used,
        overlay_times,
        retired,
        ..
    } = staging;
    py.detach(|| drop((seen, touched, overlays_used, overlay_times)));
    pacer.reset();
    let mut pace = || pacer.step(py);
    for map in [known.definitions, known.observations] {
        for entry in map {
            pace();
            drop(entry);
        }
    }
    // Rust strings and integers only, and one string per held overlay.
    py.detach(|| drop(known.overlay_generations));
    definitions.clear_paced(&mut pace);
    observations.clear_paced(&mut pace);
    used.clear_paced(&mut pace);
    overlays.clear_paced(&mut pace);
    for value in retired {
        pace();
        drop(value);
    }
}

/// `(definitions, observations, overlays, used)` from the state held now.
type Held<'py> = (
    Bound<'py, PyDict>,
    Bound<'py, PyDict>,
    Bound<'py, PyList>,
    Bound<'py, PyDict>,
);

/// Verify a payload and stage the state it produces. See the module documentation.
///
/// `held` is None for a first package. Otherwise it is `(definitions, observations, overlays, used)`
/// from the state held now, where `overlays` lists `(id, Overlay, expiry_generation, record_bytes)`.
/// `same_epoch` says whether the scope's incarnation is unchanged, so held observations and overlay
/// generations still bind.
///
/// Returns `(state, overlay_times, rejection)`. `state` is `(definitions, observations, used,
/// overlays)` when nothing was refused; a new overlay's value is `(revision, expires_at, generation,
/// record_bytes)` and a held one's is its `Overlay`. `rejection` is `(code, capacity)`.
#[pyfunction]
#[pyo3(signature = (compressed, declared, limits, held, same_epoch))]
pub fn parse_config_package<'py>(
    py: Python<'py>,
    compressed: Bound<'py, PyBytes>,
    declared: (i64, i64, String, bool),
    limits: (i64, i64, i64, i64, i64),
    held: Option<Held<'py>>,
    same_epoch: bool,
) -> PyResult<Bound<'py, PyTuple>> {
    // The GIL-held edges run under the guard too, so no panic can reach the host as a
    // BaseException.
    guard::contain(|| parse(py, compressed, declared, limits, held, same_epoch))
        .map_err(|_| fault())?
}

fn fault() -> PyErr {
    PyRuntimeError::new_err("configuration parser fault")
}

fn parse<'py>(
    py: Python<'py>,
    compressed: Bound<'py, PyBytes>,
    declared: (i64, i64, String, bool),
    limits: (i64, i64, i64, i64, i64),
    held: Option<Held<'py>>,
    same_epoch: bool,
) -> PyResult<Bound<'py, PyTuple>> {
    let declared = Declared {
        compressed_bytes: declared.0,
        decoded_bytes: declared.1,
        sha256: declared.2,
        changes: declared.3,
    };
    let limits = Limits {
        record_bytes: limits.0,
        observations: limits.1,
        offers: limits.2,
        overlays: limits.3,
        decoded_bytes: limits.4,
    };
    let mut staging = Staging::<PyHeld>::default();
    // Reading the held state and building the new one hold the GIL, so both offer it as they go.
    let mut pacer = Pacer::new();
    if let Some((definitions, observations, overlays, used)) = &held {
        let carry = declared.changes;
        let sizes = (
            definitions.len(),
            observations.len(),
            overlays.len(),
            used.len(),
        );
        {
            // Growing a large table rehashes it in one step no pacing can split, so every table
            // the held state goes into is sized first, with the GIL released.
            let staging = &mut staging;
            py.detach(|| staging.reserve_held(sizes, carry, same_epoch));
        }
        held_records(
            definitions,
            Some(&mut staging.known.definitions),
            carry.then_some(&mut staging.definitions),
            &mut pacer,
        )?;
        if same_epoch || carry {
            held_records(
                observations,
                same_epoch.then_some(&mut staging.known.observations),
                carry.then_some(&mut staging.observations),
                &mut pacer,
            )?;
        }
        for item in overlays.iter() {
            pacer.pace_now(py);
            let (id, overlay, generation, record_bytes): (
                Bound<'_, PyAny>,
                Bound<'_, PyAny>,
                i64,
                i64,
            ) = item.extract()?;
            let text = key_text(&id)?;
            if same_epoch {
                staging
                    .known
                    .overlay_generations
                    .insert(text.clone(), generation);
            }
            if carry {
                staging.overlays.insert(
                    text,
                    Entry {
                        key: Some(id.unbind()),
                        value: OverlayEntry::Held {
                            overlay: overlay.unbind(),
                            record_bytes,
                        },
                    },
                );
            }
        }
        if carry {
            for (key, value) in used.iter() {
                pacer.pace_now(py);
                let ids = value
                    .try_iter()?
                    .map(|id| key_text(&id?))
                    .collect::<PyResult<Vec<Text>>>()?;
                staging.used.insert(
                    key_text(&key)?,
                    Entry {
                        key: Some(key.unbind()),
                        value: Used::Held(value.unbind(), ids),
                    },
                );
            }
        }
    }
    let payload = PyBackedBytes::from(compressed);
    let outcome = {
        let staging = &mut staging;
        py.detach(|| guard::contain(|| run(staging, &payload, &declared, &limits)))
    };
    pacer.reset();
    let outcome = outcome.map_err(|_| fault())?;
    let times = PyList::empty(py);
    for time in &staging.overlay_times {
        pacer.step(py);
        times.append(key_object(py, time)?)?;
    }
    let state = match outcome {
        Err(rejection) => {
            let refusal = (rejection.code, rejection.capacity);
            release(py, staging, &mut pacer);
            return PyTuple::new(
                py,
                [
                    py.None().into_bound(py),
                    times.into_any(),
                    refusal.into_pyobject(py)?.into_any(),
                ],
            );
        }
        Ok(()) => {
            let used = PyDict::new(py);
            for id in staging.used.keys() {
                pacer.pace_now(py);
                let Some(entry) = staging.used.get(id) else {
                    continue;
                };
                let key = match &entry.key {
                    Some(key) => key.bind(py).clone(),
                    None => key_object(py, id)?,
                };
                match &entry.value {
                    Used::Held(set, _) => used.set_item(key, set.bind(py))?,
                    Used::New(ids) => {
                        let names = ids
                            .iter()
                            .map(|id| key_object(py, id))
                            .collect::<PyResult<Vec<_>>>()?;
                        used.set_item(key, PyFrozenSet::new(py, names)?)?;
                    }
                }
            }
            let overlays = PyDict::new(py);
            for id in staging.overlays.keys() {
                pacer.pace_now(py);
                let Some(entry) = staging.overlays.get(id) else {
                    continue;
                };
                let key = match &entry.key {
                    Some(key) => key.bind(py).clone(),
                    None => key_object(py, id)?,
                };
                match &entry.value {
                    OverlayEntry::Held { overlay, .. } => {
                        overlays.set_item(key, overlay.bind(py))?
                    }
                    OverlayEntry::New {
                        revision,
                        expires_at,
                        generation,
                        record_bytes,
                    } => overlays.set_item(
                        key,
                        (
                            *revision,
                            key_object(py, expires_at)?,
                            *generation,
                            *record_bytes,
                        ),
                    )?,
                }
            }
            (
                records_dict(py, &mut staging.definitions, &mut pacer)?,
                records_dict(py, &mut staging.observations, &mut pacer)?,
                used,
                overlays,
            )
                .into_pyobject(py)?
                .into_any()
        }
    };
    release(py, staging, &mut pacer);
    PyTuple::new(py, [state, times.into_any(), py.None().into_bound(py)])
}
