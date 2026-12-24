//! The WebAssembly module's exports and imports (Seam B). Every export runs on Node's main
//! thread, one at a time; each makes the [`MainThread`] proof it hands the ring.
//!
//! Memory: the runtime asks for room with `alloc`, writes its bytes there, passes the pointer and
//! length, and gives the room back with `free`. Byte results are copied into a buffer the runtime
//! passes with its capacity; a negative return is the size it needs.

use std::cell::{Cell, RefCell};

use crate::core::{Core, Exit, MainThread};
use crate::host::{ErrorField, ErrorFieldName, Handle, Host, Kind, Text};

#[link(wasm_import_module = "struct_host")]
extern "C" {
    fn value_kind(handle: u32) -> u32;
    fn read_number(handle: u32) -> f64;
    fn read_bigint_i64(handle: u32, out: *mut i64) -> u32;
    fn read_bool(handle: u32) -> u32;
    fn read_string(handle: u32, buf: *mut u8, cap: u32, out_len: *mut u32) -> u32;
    fn own_data_property(handle: u32, key: *const u8, key_len: u32) -> u32;
    fn map_get_string_key(handle: u32, key: *const u8, key_len: u32) -> u32;
    fn list_element(handle: u32, index: u32) -> u32;
    fn error_field(handle: u32, field: u32, buf: *mut u8, cap: u32, out_len: *mut u32) -> u32;
    fn now_wall_ns() -> u64;
    fn now_mono_ns() -> u64;
    fn trace_context(out: *mut u8) -> u32;
    fn fill_random(buf: *mut u8, len: u32) -> u32;
    fn release(handle: u32);
}

/// The imports, as the core reads them.
struct WasmHost;

fn len32(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

impl Host for WasmHost {
    fn value_kind(&mut self, handle: Handle) -> Kind {
        // SAFETY: an import taking and returning plain integers.
        Kind::from_code(unsafe { value_kind(handle) })
    }

    fn read_number(&mut self, handle: Handle) -> f64 {
        // SAFETY: an import taking and returning plain numbers.
        unsafe { read_number(handle) }
    }

    fn read_bigint_i64(&mut self, handle: Handle) -> Option<i64> {
        let mut value = 0_i64;
        // SAFETY: `value` is a valid, exclusive `i64` for the call, which writes at most it.
        (unsafe { read_bigint_i64(handle, &mut value) } == 1).then_some(value)
    }

    fn read_bool(&mut self, handle: Handle) -> bool {
        // SAFETY: an import taking and returning plain integers.
        unsafe { read_bool(handle) != 0 }
    }

    fn read_string(&mut self, handle: Handle, out: &mut [u8]) -> Text {
        let mut len = 0_u32;
        // SAFETY: `out` is valid and exclusive for its length, which the call never writes past,
        // and `len` is a valid `u32`.
        let status = unsafe { read_string(handle, out.as_mut_ptr(), len32(out.len()), &mut len) };
        let len = usize::try_from(len).unwrap_or(0).min(out.len());
        match status {
            0 => Text::Whole(len),
            1 => Text::Cut(len),
            _ => Text::NotUtf8,
        }
    }

    fn own_data_property(&mut self, handle: Handle, key: &str) -> Handle {
        // SAFETY: `key` is valid for its length for the call, which only reads it.
        unsafe { own_data_property(handle, key.as_ptr(), len32(key.len())) }
    }

    fn map_get_string_key(&mut self, handle: Handle, key: &str) -> Handle {
        // SAFETY: as `own_data_property`.
        unsafe { map_get_string_key(handle, key.as_ptr(), len32(key.len())) }
    }

    fn list_element(&mut self, handle: Handle, index: u32) -> Handle {
        // SAFETY: an import taking and returning plain integers.
        unsafe { list_element(handle, index) }
    }

    fn error_field(&mut self, handle: Handle, field: ErrorFieldName, out: &mut [u8]) -> ErrorField {
        let mut len = 0_u32;
        // SAFETY: as `read_string`.
        let status = unsafe {
            error_field(
                handle,
                field as u32,
                out.as_mut_ptr(),
                len32(out.len()),
                &mut len,
            )
        };
        let len = usize::try_from(len).unwrap_or(0).min(out.len());
        match status {
            0 => ErrorField::Text(len),
            1 => ErrorField::Cut(len),
            2 => ErrorField::Bool(false),
            3 => ErrorField::Bool(true),
            4 => ErrorField::Missing,
            _ => ErrorField::Blocked,
        }
    }

    fn now_mono_ns(&mut self) -> u64 {
        // SAFETY: an import with no arguments.
        unsafe { now_mono_ns() }
    }

    fn trace_context(&mut self) -> Option<(u128, u64, u32)> {
        let mut bytes = [0_u8; 25];
        // SAFETY: `bytes` is valid and exclusive for 25 bytes, all the call writes.
        if unsafe { trace_context(bytes.as_mut_ptr()) } != 1 {
            return None;
        }
        let (trace, rest) = bytes.split_at(16);
        let (span, flags) = rest.split_at(8);
        Some((
            u128::from_be_bytes(trace.try_into().ok()?),
            u64::from_be_bytes(span.try_into().ok()?),
            u32::from(*flags.first()?),
        ))
    }

    fn release(&mut self, handle: Handle) {
        // SAFETY: an import taking a plain integer.
        unsafe { release(handle) }
    }
}

/// Batch seeds and stream IDs come from the runtime's `crypto.getRandomValues`, through
/// `getrandom`'s custom backend (`.cargo/config.toml` selects it for this target).
///
/// # Safety
///
/// `getrandom` calls this with `dest` valid for `len` bytes.
#[no_mangle]
unsafe extern "Rust" fn __getrandom_v03_custom(
    dest: *mut u8,
    len: usize,
) -> Result<(), getrandom::Error> {
    // SAFETY: `dest` is valid for `len` bytes, per this function's contract.
    if unsafe { fill_random(dest, len32(len)) } == 1 && u32::try_from(len).is_ok() {
        Ok(())
    } else {
        Err(getrandom::Error::UNSUPPORTED)
    }
}

fn wall_now() -> Option<u64> {
    // SAFETY: an import with no arguments.
    let now = unsafe { now_wall_ns() };
    (now != 0).then_some(now)
}

/// The exports' one-writer proof.
fn main_thread() -> MainThread {
    // SAFETY: this build has no threads (wasm32-unknown-unknown without the atomics feature):
    // the exports, the only callers, all run on the one thread that instantiated the module, one
    // call at a time, and `with_core` refuses a call made while another is in progress.
    unsafe { MainThread::here() }
}

thread_local! {
    static CORE: RefCell<Core> = RefCell::new(Core::new());
    static LAST_ERROR: Cell<&'static str> = const { Cell::new("") };
}

const OK: u32 = 0;
const FAILED: u32 = 1;

/// Runs `body` on the core, or fails when the core is already in use (a host function that called
/// back in), which the main thread's one-call-at-a-time rule rules out.
fn with_core<T>(failed: T, body: impl FnOnce(&mut Core) -> T) -> T {
    CORE.with(|core| match core.try_borrow_mut() {
        Ok(mut core) => body(&mut core),
        Err(_) => {
            LAST_ERROR.with(|last| last.set("reentrant"));
            failed
        }
    })
}

fn status(outcome: Result<(), &'static str>) -> u32 {
    match outcome {
        Ok(()) => OK,
        Err(reason) => {
            LAST_ERROR.with(|last| last.set(reason));
            FAILED
        }
    }
}

/// Records why a call that returns a reference failed, and returns the failed reference, 0.
fn no_reference(reason: &'static str) -> u32 {
    LAST_ERROR.with(|last| last.set(reason));
    0
}

/// The bytes the runtime wrote at `ptr`.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes for the lifetime the caller picks, or `len` zero.
unsafe fn bytes<'a>(ptr: *const u8, len: u32) -> &'a [u8] {
    let len = usize::try_from(len).unwrap_or(0);
    if ptr.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: per this function's contract.
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

/// Copies `data` to `out` when it fits: its length, or minus the length it needs.
///
/// # Safety
///
/// `out` must be valid and exclusive for `cap` bytes.
unsafe fn copy_out(data: &[u8], out: *mut u8, cap: u32) -> i32 {
    let needed = i32::try_from(data.len()).unwrap_or(i32::MAX);
    if data.len() > usize::try_from(cap).unwrap_or(0) || out.is_null() {
        return needed.saturating_neg();
    }
    // SAFETY: `out` is valid for `cap` bytes, and `data` is no longer.
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), out, data.len()) };
    needed
}

/// Room for `len` bytes the runtime writes into, or null.
#[no_mangle]
pub extern "C" fn alloc(len: u32) -> *mut u8 {
    let Ok(len) = usize::try_from(len) else {
        return std::ptr::null_mut();
    };
    let mut room = Vec::<u8>::with_capacity(len.max(1));
    let ptr = room.as_mut_ptr();
    std::mem::forget(room);
    ptr
}

/// Gives back room `alloc` made.
///
/// # Safety
///
/// `ptr` and `len` must be exactly what one `alloc` returned and was given, once.
#[no_mangle]
pub unsafe extern "C" fn free(ptr: *mut u8, len: u32) {
    if ptr.is_null() {
        return;
    }
    let len = usize::try_from(len).unwrap_or(0).max(1);
    // SAFETY: `ptr` came from a `Vec<u8>` with this capacity, per this function's contract.
    drop(unsafe { Vec::from_raw_parts(ptr, 0, len) });
}

/// The reason the last call that returned a failure failed, as UTF-8.
///
/// # Safety
///
/// `out` must be valid and exclusive for `cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn last_error(out: *mut u8, cap: u32) -> i32 {
    let reason = LAST_ERROR.with(Cell::get);
    // SAFETY: per this function's contract.
    unsafe { copy_out(reason.as_bytes(), out, cap) }
}

/// The runtime's options (JSON: `resource`, `schema_url`, `redact`, `batch_records`). First.
///
/// # Safety
///
/// `ptr` must be valid for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn configure(ptr: *const u8, len: u32) -> u32 {
    struct_observation_core::wall_clock::set_host_wall_clock(wall_now);
    // SAFETY: per this function's contract.
    let options = unsafe { bytes(ptr, len) };
    with_core(FAILED, |core| {
        status(core.configure(&mut WasmHost, options))
    })
}

/// A full `struct-config/1` package: its descriptor JSON and its gzip'd payload.
///
/// # Safety
///
/// Each pointer must be valid for its length.
#[no_mangle]
pub unsafe extern "C" fn init(
    descriptor: *const u8,
    descriptor_len: u32,
    payload: *const u8,
    payload_len: u32,
) -> u32 {
    // SAFETY: per this function's contract.
    let (descriptor, payload) = unsafe {
        (
            bytes(descriptor, descriptor_len),
            bytes(payload, payload_len),
        )
    };
    with_core(FAILED, |core| status(core.load_config(descriptor, payload)))
}

/// One definition record, offered alone by the baseline Observation `observation`.
///
/// # Safety
///
/// Each pointer must be valid for its length.
#[no_mangle]
pub unsafe extern "C" fn load_artifact(
    observation: *const u8,
    observation_len: u32,
    record: *const u8,
    record_len: u32,
) -> u32 {
    // SAFETY: per this function's contract.
    let (observation, record) = unsafe {
        (
            bytes(observation, observation_len),
            bytes(record, record_len),
        )
    };
    let Ok(observation) = std::str::from_utf8(observation) else {
        return status(Err("invalid_observation"));
    };
    with_core(FAILED, |core| {
        status(core.load_artifact(observation, record))
    })
}

/// A transformed module: its ID (`target.module`) and its sites (JSON). Returns the module
/// reference `bind` takes, or 0 on failure.
///
/// # Safety
///
/// Each pointer must be valid for its length.
#[no_mangle]
pub unsafe extern "C" fn register_module(
    module: *const u8,
    module_len: u32,
    sites: *const u8,
    sites_len: u32,
) -> u32 {
    // SAFETY: per this function's contract.
    let (module, sites) = unsafe { (bytes(module, module_len), bytes(sites, sites_len)) };
    let Ok(module) = std::str::from_utf8(module) else {
        return no_reference("invalid_module");
    };
    with_core(0, |core| match core.register_module(module, sites) {
        Ok(index) => u32::try_from(index.saturating_add(1)).unwrap_or(0),
        Err(reason) => no_reference(reason),
    })
}

/// Writes each of a module's sites' plan references (0 = dormant) as `u32`s: how many, or minus
/// how many there are when `cap` (in entries) is too small.
///
/// # Safety
///
/// `out` must be valid and exclusive for `cap` `u32`s.
#[no_mangle]
pub unsafe extern "C" fn bind(module: u32, out: *mut u32, cap: u32) -> i32 {
    let refs = with_core(Vec::new(), |core| {
        usize::try_from(module)
            .ok()
            .and_then(|module| module.checked_sub(1))
            .map(|module| core.plan_refs(module))
            .unwrap_or_default()
    });
    let count = i32::try_from(refs.len()).unwrap_or(i32::MAX);
    if refs.len() > usize::try_from(cap).unwrap_or(0) || out.is_null() {
        return count.saturating_neg();
    }
    // SAFETY: `out` is valid for `cap` entries, and `refs` is no longer.
    unsafe { std::ptr::copy_nonoverlapping(refs.as_ptr(), out, refs.len()) };
    count
}

/// A guarded call starts. `args` holds `args_len` handles. Returns the token for `on_exit`, or 0.
///
/// # Safety
///
/// `args` must be valid for `args_len` `u32`s.
#[no_mangle]
pub unsafe extern "C" fn on_enter(
    plan_ref: u32,
    this: u32,
    args: *const u32,
    args_len: u32,
) -> u32 {
    let len = usize::try_from(args_len).unwrap_or(0);
    let args: &[u32] = if args.is_null() || len == 0 {
        &[]
    } else {
        // SAFETY: per this function's contract.
        unsafe { std::slice::from_raw_parts(args, len) }
    };
    with_core(0, |core| {
        core.on_enter(&mut WasmHost, main_thread(), plan_ref, this, args)
    })
}

/// A guarded call ends: `kind` 0 returned `value`, 1 threw it.
#[no_mangle]
pub extern "C" fn on_exit(token: u32, kind: u32, value: u32) {
    let exit = if kind == 0 { Exit::Return } else { Exit::Throw };
    with_core((), |core| {
        core.on_exit(&mut WasmHost, main_thread(), token, exit, value)
    });
}

/// The controller's tick, from the runtime's unref'd timer: ends spans open over an hour and swaps
/// the metric tables every collection interval (now, with `force` nonzero, at exit). Returns 1
/// when a collected interval waits for `drain`.
#[no_mangle]
pub extern "C" fn tick(force: u32) -> u32 {
    with_core(0, |core| {
        u32::from(core.tick(&mut WasmHost, main_thread(), force != 0))
    })
}

/// The next format 2 batch, uncompressed: its length, 0 when nothing is queued or randomness is
/// unavailable (records stay queued), or minus the capacity it needs (the batch stays queued).
///
/// # Safety
///
/// `out` must be valid and exclusive for `cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn drain(out: *mut u8, cap: u32) -> i32 {
    let capacity = usize::try_from(cap).unwrap_or(0);
    let batch = with_core(Ok(None), |core| core.drain(capacity));
    match batch {
        Ok(None) => 0,
        // SAFETY: per this function's contract.
        Ok(Some(body)) => unsafe { copy_out(&body, out, cap) },
        Err(needed) => i32::try_from(needed).unwrap_or(i32::MAX).saturating_neg(),
    }
}

/// Counters and selection outcomes, as JSON: its length, or minus the capacity it needs.
///
/// # Safety
///
/// `out` must be valid and exclusive for `cap` bytes.
#[no_mangle]
pub unsafe extern "C" fn health(out: *mut u8, cap: u32) -> i32 {
    let report = with_core(Vec::new(), |core| core.health());
    // SAFETY: per this function's contract.
    unsafe { copy_out(&report, out, cap) }
}
