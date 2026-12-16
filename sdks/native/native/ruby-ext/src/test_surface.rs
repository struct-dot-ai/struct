//! Test-only entry points, behind the `test-surface` feature. Never enabled for a published gem.
//!
//! `StructSDK::Native.decode_batch(body, encodings)` reads one gzip'd format 2 batch back with the
//! shared decoder (`rebuild_batch`, the consumer's own rebuild) and answers each OTLP log record
//! as `[event_name, {attribute => value}]`, so the Ruby tests check what Struct would store.
//! `StructSDK::Native._set_fork_guarded(flag)` acts as if the fork handlers had failed to register
//! (or had registered), so the tests can check that `Runtime.create` refuses without them.
//! `StructSDK::Native._key_equals(key, literal)` asks the Ruby reader whether a Hash key matches.
//! `_observation_barrier` schedules a one-shot interrupt point at a prepared check's exit.

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::os::raw::{c_int, c_void};
use std::sync::Arc;

use magnus::{prelude::*, Error, IntoValue, RArray, RModule, RString, Ruby, Value};
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as Any;
use prost::Message;
use struct_observation_codec::EncodingDefinition;

fn rebuild(
    ruby: &Ruby,
    body: RString,
    encodings: Vec<String>,
) -> Result<ExportLogsServiceRequest, Error> {
    let fail = |message: String| Error::new(ruby.exception_runtime_error(), message);
    // SAFETY: the argument is not changed while this test-only call runs.
    let gzip = unsafe { body.as_slice() }.to_vec();
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(gzip.as_slice())
        .read_to_end(&mut raw)
        .map_err(|error| fail(error.to_string()))?;
    let mut known = HashMap::new();
    for encoding in &encodings {
        let definition = EncodingDefinition::from_json(encoding.as_bytes())
            .map_err(|error| fail(format!("{error:?}")))?;
        known.insert(definition.encoding_id(), Arc::new(definition));
    }
    let rebuilt =
        struct_observation_core::event_compact::rebuild_batch(&raw, &|id| known.get(id).cloned())
            .map_err(fail)?;
    ExportLogsServiceRequest::decode(rebuilt.otlp.as_slice())
        .map_err(|error| fail(error.to_string()))
}

fn scalar(ruby: &Ruby, value: Option<&Any>) -> Value {
    match value {
        Some(Any::StringValue(text)) => ruby.str_new(text).as_value(),
        Some(Any::IntValue(number)) => ruby.integer_from_i64(*number).as_value(),
        Some(Any::BoolValue(flag)) => (*flag).into_value_with(ruby),
        Some(Any::DoubleValue(number)) => ruby.float_from_f64(*number).as_value(),
        _ => ruby.qnil().as_value(),
    }
}

/// `StructSDK::Native.decode_resource(body, encodings)`: the batch's resource attributes as
/// `[[key, value], ...]`, in the order they were sent.
fn decode_resource(ruby: &Ruby, body: RString, encodings: Vec<String>) -> Result<RArray, Error> {
    let request = rebuild(ruby, body, encodings)?;
    let out = ruby.ary_new();
    for resource in request
        .resource_logs
        .iter()
        .filter_map(|logs| logs.resource.as_ref())
    {
        for pair in &resource.attributes {
            let value = pair.value.as_ref().and_then(|value| value.value.as_ref());
            out.push((pair.key.as_str(), scalar(ruby, value)))?;
        }
    }
    Ok(out)
}

fn decode_batch(ruby: &Ruby, body: RString, encodings: Vec<String>) -> Result<RArray, Error> {
    let request = rebuild(ruby, body, encodings)?;
    let out = ruby.ary_new();
    for record in request
        .resource_logs
        .iter()
        .flat_map(|resource| &resource.scope_logs)
        .flat_map(|scope| &scope.log_records)
    {
        let attributes = ruby.hash_new();
        for pair in &record.attributes {
            let value = pair.value.as_ref().and_then(|value| value.value.as_ref());
            attributes.aset(pair.key.as_str(), scalar(ruby, value))?;
        }
        out.push((record.event_name.as_str(), attributes))?;
    }
    Ok(out)
}

fn decode_timestamps(ruby: &Ruby, body: RString, encodings: Vec<String>) -> Result<RArray, Error> {
    let request = rebuild(ruby, body, encodings)?;
    let out = ruby.ary_new();
    for record in request
        .resource_logs
        .iter()
        .flat_map(|resource| &resource.scope_logs)
        .flat_map(|scope| &scope.log_records)
    {
        out.push(record.time_unix_nano)?;
    }
    Ok(out)
}

/// `StructSDK::Native._key_equals(key, literal)`: whether the Ruby reader takes `key` as the Hash
/// key a `['literal']` step names, as Ruby's `String#eql?` would.
fn key_equals(key: RString, literal: String) -> bool {
    use magnus::rb_sys::AsRawValue;
    use struct_capture_core::ObjectAccess;
    // SAFETY: this call holds the VM lock, and `key` is one of its own arguments.
    let mut access =
        unsafe { crate::access::RubyAccess::new(crate::access::Frame::Returned(key.as_raw())) };
    access.key_equals(key.as_raw(), &literal).unwrap_or(false)
}

unsafe extern "C" {
    fn raise(sig: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
}

#[derive(Clone, Copy)]
pub(crate) enum Barrier {
    Signal(c_int),
    Peer { notify: c_int, wait: c_int },
}

impl Barrier {
    pub(crate) fn pause(self) {
        match self {
            Self::Signal(signal) => {
                // SAFETY: sends a test-selected signal to the calling test thread only.
                unsafe { raise(signal) };
            }
            Self::Peer { notify, wait } => {
                struct Fds {
                    notify: c_int,
                    wait: c_int,
                }
                unsafe extern "C" fn wait_for_peer(data: *mut c_void) -> *mut c_void {
                    // SAFETY: `data` points to the `Fds` below; no Ruby state is touched here.
                    let fds = unsafe { &*data.cast::<Fds>() };
                    fn byte_io(mut operation: impl FnMut() -> isize) -> bool {
                        loop {
                            let written = operation();
                            if written >= 0
                                || std::io::Error::last_os_error().kind() != ErrorKind::Interrupted
                            {
                                return written == 1;
                            }
                        }
                    }
                    let mut byte = 1u8;
                    // SAFETY: the test owns the descriptors and the byte is initialized and live.
                    unsafe {
                        if byte_io(|| write(fds.notify, std::ptr::from_ref(&byte).cast(), 1)) {
                            byte_io(|| read(fds.wait, std::ptr::from_mut(&mut byte).cast(), 1));
                        }
                    }
                    std::ptr::null_mut()
                }
                let mut fds = Fds { notify, wait };
                // SAFETY: the callback borrows `fds` only until it returns. The fixture writes
                // the release byte after queuing its interrupt. Ruby can deliver the interrupt
                // when it retakes the lock; no Rust guard or capture borrow spans that point.
                unsafe {
                    rb_sys::rb_thread_call_without_gvl(
                        Some(wait_for_peer),
                        std::ptr::from_mut(&mut fds).cast(),
                        None,
                        std::ptr::null_mut(),
                    );
                }
            }
        }
    }
}

fn observation_barrier(
    site: Value,
    phase: Value,
    signal: c_int,
    notify: c_int,
    wait: c_int,
) -> bool {
    let barrier = if signal > 0 {
        Barrier::Signal(signal)
    } else if notify >= 0 && wait >= 0 {
        Barrier::Peer { notify, wait }
    } else {
        return false;
    };
    crate::capture::set_test_barrier(site, phase, barrier)
}

pub(crate) fn define(module: RModule) -> Result<(), Error> {
    module.define_module_function("_key_equals", magnus::function!(key_equals, 2))?;
    module.define_singleton_method(
        "_observation_barrier",
        magnus::function!(observation_barrier, 5),
    )?;
    module.define_module_function("decode_resource", magnus::function!(decode_resource, 2))?;
    module.define_module_function("decode_timestamps", magnus::function!(decode_timestamps, 2))?;
    module.define_module_function(
        "_set_fork_guarded",
        magnus::function!(struct_delivery_core::fork::set_guarded, 1),
    )?;
    module.define_module_function("decode_batch", magnus::function!(decode_batch, 2))
}
