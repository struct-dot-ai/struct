//! Node's capture core end to end on the host, against a fake guard runtime: binding, captures at
//! enter, return and throw, and the batch the runtime drains, read back with the codec. The Node
//! harness (`node/harness.test.mjs`) runs the same flow through the built `.wasm` and real
//! JavaScript values.

use serde_json::{json, Value};
use struct_observation_wasm::core::{Core, Exit};
use struct_observation_wasm::fixtures::{
    decode_batch, definitions, record, unsupported_definition, MODULE, SYMBOL,
};
use struct_observation_wasm::host::{
    ErrorField, ErrorFieldName, Handle, Host, Kind, Text, BLOCKED, MISSING,
};
use struct_observation_wasm::MainThread;

/// This test's one-writer proof.
fn proof() -> MainThread {
    // SAFETY: each test drives its own core from its one thread.
    unsafe { MainThread::here() }
}

#[derive(Clone)]
enum Prop {
    Data(Handle),
    Getter,
}

#[derive(Clone)]
enum Js {
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    BigInt(i128),
    Str(String),
    Object(Vec<(String, Prop)>),
    Map(Vec<(String, Handle)>),
    /// A plain array or built-in typed array: each slot a value, a getter, or a hole.
    List(Vec<Option<Prop>>),
    Error {
        name: String,
        message: Option<String>,
        stack: Prop,
    },
    Proxy,
}

/// A handle table of JavaScript-like values. Handle 0 is `undefined`.
struct FakeHost {
    values: Vec<Js>,
    released: Vec<Handle>,
    trace: Option<(u128, u64, u32)>,
    /// What `now_mono_ns` reads.
    mono: u64,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            values: vec![Js::Undefined],
            released: Vec::new(),
            trace: None,
            mono: 1,
        }
    }

    fn add(&mut self, value: Js) -> Handle {
        self.values.push(value);
        Handle::try_from(self.values.len() - 1).unwrap()
    }

    fn get(&self, handle: Handle) -> &Js {
        &self.values[handle as usize]
    }

    fn write(text: &str, out: &mut [u8]) -> (usize, bool) {
        if text.len() <= out.len() {
            out[..text.len()].copy_from_slice(text.as_bytes());
            return (text.len(), false);
        }
        let mut end = out.len();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        out[..end].copy_from_slice(&text.as_bytes()[..end]);
        (end, true)
    }
}

impl Host for FakeHost {
    fn value_kind(&mut self, handle: Handle) -> Kind {
        match self.get(handle) {
            Js::Undefined => Kind::Undefined,
            Js::Null => Kind::Null,
            Js::Bool(_) => Kind::Bool,
            Js::Number(_) => Kind::Number,
            Js::BigInt(_) => Kind::BigInt,
            Js::Str(_) => Kind::String,
            Js::Object(_) => Kind::Object,
            Js::Map(_) => Kind::Map,
            Js::List(_) => Kind::Array,
            Js::Error { .. } => Kind::Error,
            Js::Proxy => Kind::Proxy,
        }
    }

    fn read_number(&mut self, handle: Handle) -> f64 {
        match self.get(handle) {
            Js::Number(number) => *number,
            _ => f64::NAN,
        }
    }

    fn read_bigint_i64(&mut self, handle: Handle) -> Option<i64> {
        match self.get(handle) {
            Js::BigInt(value) => i64::try_from(*value).ok(),
            _ => None,
        }
    }

    fn read_bool(&mut self, handle: Handle) -> bool {
        matches!(self.get(handle), Js::Bool(true))
    }

    fn read_string(&mut self, handle: Handle, out: &mut [u8]) -> Text {
        let Js::Str(text) = self.get(handle).clone() else {
            return Text::NotUtf8;
        };
        match Self::write(&text, out) {
            (len, false) => Text::Whole(len),
            (len, true) => Text::Cut(len),
        }
    }

    fn own_data_property(&mut self, handle: Handle, key: &str) -> Handle {
        match self.get(handle) {
            Js::Proxy => BLOCKED,
            Js::Object(props) => match props.iter().find(|(name, _)| name == key) {
                Some((_, Prop::Data(value))) => *value,
                Some((_, Prop::Getter)) => BLOCKED,
                None => MISSING,
            },
            _ => MISSING,
        }
    }

    fn map_get_string_key(&mut self, handle: Handle, key: &str) -> Handle {
        match self.get(handle) {
            Js::Map(entries) => entries
                .iter()
                .find(|(name, _)| name == key)
                .map_or(MISSING, |(_, value)| *value),
            _ => MISSING,
        }
    }

    fn list_element(&mut self, handle: Handle, index: u32) -> Handle {
        match self.get(handle) {
            Js::List(slots) => match slots.get(index as usize) {
                Some(Some(Prop::Data(value))) => *value,
                Some(Some(Prop::Getter)) => BLOCKED,
                Some(None) | None => MISSING,
            },
            _ => BLOCKED,
        }
    }

    fn error_field(&mut self, handle: Handle, field: ErrorFieldName, out: &mut [u8]) -> ErrorField {
        let Js::Error {
            name,
            message,
            stack,
        } = self.get(handle).clone()
        else {
            return ErrorField::Missing;
        };
        let text = |text: &str, out: &mut [u8]| match Self::write(text, out) {
            (len, false) => ErrorField::Text(len),
            (len, true) => ErrorField::Cut(len),
        };
        match field {
            ErrorFieldName::Type => text(&name, out),
            ErrorFieldName::Message => message.map_or(ErrorField::Missing, |m| text(&m, out)),
            ErrorFieldName::Stack => match stack {
                Prop::Getter => ErrorField::Blocked,
                Prop::Data(value) => match self.get(value).clone() {
                    Js::Str(stack) => text(&stack, out),
                    _ => ErrorField::Blocked,
                },
            },
            ErrorFieldName::IsCancellation => ErrorField::Bool(false),
        }
    }

    fn now_mono_ns(&mut self) -> u64 {
        self.mono
    }

    fn trace_context(&mut self) -> Option<(u128, u64, u32)> {
        self.trace
    }

    fn release(&mut self, handle: Handle) {
        self.released.push(handle);
    }
}

fn loaded() -> (Core, Vec<Value>) {
    let mut core = Core::new();
    core.configure(
        &mut FakeHost::new(),
        br#"{"resource": [["service.name", "planner"]]}"#,
    )
    .unwrap();
    let mut records = Vec::new();
    for (observation, definition) in definitions() {
        let record = record(&definition).unwrap();
        core.load_artifact(observation, record.to_string().as_bytes())
            .unwrap();
        records.push(record);
    }
    (core, records)
}

fn sites(params: Value, kind: &str) -> Vec<u8> {
    json!({
        "file": "/app/src/planner.js",
        "sites": [
            {"symbol": "Other.run", "line": 1, "params": [], "kind": "function"},
            {"symbol": SYMBOL, "line": 12, "params": params, "kind": kind},
        ],
    })
    .to_string()
    .into_bytes()
}

#[test]
fn a_guarded_call_captures_enter_return_and_throw_and_drains_a_batch_the_codec_reads() {
    let (mut core, records) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let refs = core.plan_refs(module);
    assert_eq!(refs.len(), 2);
    assert_eq!(refs[0], 0, "a site no definition targets stays dormant");
    assert_ne!(refs[1], 0);

    let mut host = FakeHost::new();
    host.trace = Some((0x0af7651916cd43dd8448eb211c80319c, 0xb7ad6b7169203331, 1));
    let alpha = host.add(Js::Str("alpha".into()));
    let this = host.add(Js::Object(vec![("name".into(), Prop::Data(alpha))]));
    let limit = host.add(Js::Number(25.0));
    let fast = host.add(Js::Str("fast".into()));
    let blue = host.add(Js::Str("blue".into()));
    let tags = host.add(Js::Map(vec![("primary".into(), blue)]));
    let options = host.add(Js::Object(vec![
        ("mode".into(), Prop::Data(fast)),
        ("tags".into(), Prop::Data(tags)),
        ("secret".into(), Prop::Getter),
    ]));
    let token = core.on_enter(&mut host, proof(), refs[1], this, &[limit, options]);
    assert_ne!(token, 0, "return and unwind definitions wait for the exit");
    let three = host.add(Js::Number(3.0));
    let big = host.add(Js::BigInt(1 << 60));
    let yes = host.add(Js::Bool(true));
    let result = host.add(Js::Object(vec![
        ("total".into(), Prop::Data(three)),
        ("big".into(), Prop::Data(big)),
        ("done".into(), Prop::Data(yes)),
        ("note".into(), Prop::Data(0)),
    ]));
    core.on_exit(&mut host, proof(), token, Exit::Return, result);

    host.trace = None;
    // A Proxy receiver is never read, and a step past `null` is missing.
    let proxy = host.add(Js::Proxy);
    let null = host.add(Js::Null);
    let token = core.on_enter(&mut host, proof(), refs[1], proxy, &[limit, null]);
    let error = host.add(Js::Error {
        name: "TypeError".into(),
        message: Some("bad plan".into()),
        stack: Prop::Getter,
    });
    core.on_exit(&mut host, proof(), token, Exit::Throw, error);
    // An exit for a token already used, or never handed out, does nothing.
    core.on_exit(&mut host, proof(), token, Exit::Throw, error);

    assert!(
        matches!(core.drain(16), Err(size) if size > 16),
        "too small a buffer keeps the batch"
    );
    let batch = core.drain(1 << 20).unwrap().expect("a batch");
    assert_eq!(core.drain(1 << 20), Ok(None));
    let decoded = decode_batch(&batch, &records).unwrap();
    // The paired definition's own events are checked in its own test.
    let events: Vec<Value> = decoded["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["observation"] != "obs_paired")
        .cloned()
        .collect();
    let names: Vec<&str> = events
        .iter()
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "planner.run.started",
            "planner.run.result",
            "planner.run.started",
            "planner.run.failed"
        ]
    );
    let started = &events[0]["fields"];
    assert_eq!(started["planner.limit"], json!({"int": "25"}));
    assert_eq!(started["planner.ratio"], json!({"float": 25.0}));
    assert_eq!(started["planner.mode"], json!({"string": "fast"}));
    assert_eq!(started["planner.tag"], json!({"string": "blue"}));
    assert_eq!(started["planner.owner"], json!({"string": "alpha"}));
    assert_eq!(started["planner.secret"], json!({"state": "blocked_read"}));
    assert_eq!(events[0]["observation"], json!("obs_started"));
    assert_eq!(
        events[0]["trace_id"],
        json!("0af7651916cd43dd8448eb211c80319c")
    );
    let result = &events[1]["fields"];
    assert_eq!(result["planner.total"], json!({"int": "3"}));
    assert_eq!(result["planner.big"], json!({"int": "1152921504606846976"}));
    assert_eq!(result["planner.done"], json!({"bool": true}));
    assert_eq!(result["planner.note"], json!({"state": "missing"}));
    assert_eq!(result["planner.limit"], json!({"int": "25"}));
    // The second call passed `null` options: a step past `null` reads as missing.
    assert_eq!(
        events[2]["fields"]["planner.mode"],
        json!({"state": "missing"})
    );
    assert_eq!(events[2]["trace_id"], Value::Null);
    assert_eq!(
        events[2]["fields"]["planner.owner"],
        json!({"state": "blocked_read"})
    );
    let failed = &events[3]["fields"];
    assert_eq!(failed["error.type"], json!({"string": "TypeError"}));
    assert_eq!(failed["error.message"], json!({"string": "bad plan"}));
    assert_eq!(failed["error.stack"], json!({"state": "blocked_read"}));
    assert_eq!(failed["error.cancelled"], json!({"bool": false}));
    // Every handle the core was handed back for a property, and only those, was released.
    assert!(host.released.contains(&alpha));
    assert!(!host.released.contains(&this));
}

#[test]
fn a_definition_for_another_runtime_or_a_missing_parameter_never_binds() {
    let (mut core, _) = loaded();
    let (_, definition) = definitions().remove(0);
    let mut python = record(&definition).unwrap();
    python["artifact"]["requirements"]["runtime"] = json!("python");
    core.load_artifact("obs_started", python.to_string().as_bytes())
        .unwrap();
    // An arrow function has no `this`, and a destructured second parameter has no name.
    let module = core
        .register_module(MODULE, &sites(json!(["limit", null]), "arrow"))
        .unwrap();
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    let outcome = |id: &str| {
        health["selections"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["observation"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(outcome("obs_started")["outcome"], json!("unavailable"));
    assert_eq!(
        outcome("obs_started")["candidates"][0]["code"],
        json!("unsupported_capability")
    );
    // `result` and `args['limit']` read nothing this arrow lacks: the return definition binds.
    assert_eq!(outcome("obs_result")["outcome"], json!("selected"));
    assert_ne!(core.plan_refs(module)[1], 0);

    let (mut core, _) = loaded();
    core.register_module(MODULE, &sites(json!(["limit", null]), "arrow"))
        .unwrap();
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    let started = health["selections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["observation"] == "obs_started")
        .unwrap()
        .clone();
    assert_eq!(
        started["candidates"][0]["code"],
        json!("parameter_not_found")
    );
}

#[test]
fn binding_again_reuses_each_outputs_plan() {
    let (mut core, _) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let before = core.plan_refs(module);
    // Every later module registration selects and binds again: nothing new is prepared or charged.
    for index in 0..50 {
        core.register_module(&format!("acme.other{index}"), &sites(json!([]), "function"))
            .unwrap();
    }
    assert_eq!(core.plan_refs(module), before);
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert_eq!(health["plans"], json!(8));
}

#[test]
fn bind_and_unbind_cycles_level_off_once_the_reader_passes_retired_plans() {
    let (mut core, _) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(1.0));
    let (_, started) = definitions().remove(0);
    let health = |core: &Core| -> Value { serde_json::from_slice(&core.health()).unwrap() };
    let mut peaks = Vec::new();
    for _ in 0..40 {
        // A new definition replaces the Observation's offer: its old plan's binding is gone.
        let fresh = record(&started).unwrap();
        core.load_artifact("obs_started", fresh.to_string().as_bytes())
            .unwrap();
        let plan_ref = core.plan_refs(module)[1];
        let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[limit]);
        core.on_exit(&mut host, proof(), token, Exit::Return, limit);
        while core.drain(1 << 20).unwrap().is_some() {}
        let now = health(&core);
        peaks.push((
            now["plans"].as_u64().unwrap(),
            now["encoding_bytes"].as_u64().unwrap(),
        ));
    }
    // Eight bound outputs (three point events, the pair's two events, the spanned pair's span and
    // two span updates), plus at most the one retired plan
    // the last drain hasn't seen pass.
    assert!(peaks.iter().all(|(plans, _)| *plans <= 9), "{peaks:?}");
    assert_eq!(peaks.first().map(|p| p.1), peaks.last().map(|p| p.1));
}

#[test]
fn a_paired_definition_saves_its_start_and_ends_with_its_elapsed_time() {
    let (mut core, records) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(7.0));
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[limit]);
    // The start saved `limit`; changing the argument's handle afterwards changes nothing it saved.
    let other = host.add(Js::Number(99.0));
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[other]);
    let error = host.add(Js::Error {
        name: "RangeError".into(),
        message: None,
        stack: Prop::Getter,
    });
    core.on_exit(&mut host, proof(), token, Exit::Throw, error);
    // A start whose gate fails starts no invocation: its end emits nothing.
    let negative = host.add(Js::Number(-1.0));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[negative]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);

    let mut events = Vec::new();
    while let Some(batch) = core.drain(1 << 20).unwrap() {
        let decoded = decode_batch(&batch, &records).unwrap();
        events.extend(decoded["events"].as_array().unwrap().clone());
    }
    let paired: Vec<&Value> = events
        .iter()
        .filter(|event| event["observation"] == "obs_paired")
        .collect();
    assert_eq!(paired.len(), 2, "{paired:?}");
    assert_eq!(paired[0]["event"], json!("planner.run.finished"));
    assert_eq!(paired[0]["fields"]["planner.total"], json!({"int": "3"}));
    assert_eq!(paired[0]["fields"]["planner.limit"], json!({"int": "7"}));
    assert!(paired[0]["fields"]["planner.duration_ns"]["int"].is_string());
    assert_eq!(paired[1]["event"], json!("planner.run.aborted"));
    assert_eq!(
        paired[1]["fields"]["error.type"],
        json!({"string": "RangeError"})
    );
    assert_eq!(paired[1]["fields"]["planner.limit"], json!({"int": "99"}));
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert_eq!(health["open_frames"], json!(0));
}

#[test]
fn a_cached_plan_reference_and_an_open_call_keep_their_site_across_a_rebind() {
    let (mut core, records) = loaded();
    // Both sites take the same parameters, so a definition for either can bind.
    let both = json!({
        "file": "/app/src/planner.js",
        "sites": [
            {"symbol": "Other.run", "line": 1, "params": ["limit", "options"], "kind": "method"},
            {"symbol": SYMBOL, "line": 12, "params": ["limit", "options"], "kind": "method"},
        ],
    });
    let module = core
        .register_module(MODULE, both.to_string().as_bytes())
        .unwrap();
    let refs = core.plan_refs(module);
    assert_eq!(refs[0], 0);
    let run_ref = refs[1];
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(5.0));
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    // A call enters, then a definition for the module's other site binds while it runs.
    let token = core.on_enter(&mut host, proof(), run_ref, 0, &[limit]);
    let mut other = definitions().remove(0).1;
    other["target"]["symbol"] = json!("Other.run");
    let other = record(&other).unwrap();
    core.load_artifact("obs_other", other.to_string().as_bytes())
        .unwrap();
    let refs = core.plan_refs(module);
    assert_eq!(
        refs[1], run_ref,
        "the cached reference still names its site"
    );
    assert_ne!(refs[0], 0);
    assert_ne!(refs[0], run_ref);
    // The open call exits with the bindings it entered with, and the cached reference still
    // captures for its own site only.
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    let token = core.on_enter(&mut host, proof(), run_ref, 0, &[limit]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    let mut all = records.clone();
    all.push(other);
    let mut observations = Vec::new();
    while let Some(batch) = core.drain(1 << 20).unwrap() {
        let decoded = decode_batch(&batch, &all).unwrap();
        for event in decoded["events"].as_array().unwrap() {
            observations.push(event["observation"].as_str().unwrap().to_owned());
        }
    }
    assert!(
        !observations.iter().any(|o| o == "obs_other"),
        "{observations:?}"
    );
    assert_eq!(
        observations.iter().filter(|o| *o == "obs_result").count(),
        2
    );
}

#[test]
fn a_pair_with_span_and_metric_outputs_writes_its_span_and_its_points() {
    let (mut core, records) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    // The active span the guard read: the Observation span's parent.
    host.trace = Some((0x0af7651916cd43dd8448eb211c80319c, 0xb7ad6b7169203331, 1));
    let limit = host.add(Js::Number(5.0));
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[limit]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    let six = host.add(Js::Number(6.0));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[six]);
    let error = host.add(Js::Error {
        name: "TypeError".into(),
        message: None,
        stack: Prop::Getter,
    });
    core.on_exit(&mut host, proof(), token, Exit::Throw, error);
    // At exit, the controller swaps the metric tables at once: their interval is drained too.
    assert!(core.tick(&mut host, proof(), true));

    let mut spans = Vec::new();
    let mut metrics = Vec::new();
    while let Some(batch) = core.drain(1 << 20).unwrap() {
        let decoded = decode_batch(&batch, &records).unwrap();
        spans.extend(decoded["spans"].as_array().unwrap().clone());
        metrics.extend(decoded["metrics"].as_array().unwrap().clone());
    }
    assert_eq!(spans.len(), 2, "{spans:?}");
    let returned = &spans[0];
    assert_eq!(
        returned["trace_id"],
        json!("0af7651916cd43dd8448eb211c80319c")
    );
    assert_eq!(returned["parent_span_id"], json!("b7ad6b7169203331"));
    assert_eq!(returned["completion"], json!("Ended"));
    let contributions = returned["contributions"].as_array().unwrap();
    assert_eq!(contributions.len(), 2);
    assert_eq!(
        contributions[0]["fields"]["planner.limit"],
        json!({"int": "5"})
    );
    assert_eq!(
        contributions[1]["fields"]["planner.total"],
        json!({"int": "3"})
    );
    let thrown = &spans[1]["contributions"].as_array().unwrap()[1];
    assert_eq!(
        thrown["fields"]["error.type"],
        json!({"string": "TypeError"})
    );
    let point = |name: &str| {
        metrics
            .iter()
            .find(|point| point["metric"] == name)
            .unwrap_or_else(|| panic!("no {name} in {metrics:?}"))
            .clone()
    };
    assert_eq!(point("planner.run.calls")["value"], json!({"sum": "1"}));
    assert_eq!(point("planner.run.duration")["value"]["count"], json!(1));
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert_eq!(health["open_spans"], json!(0));
    assert_eq!(health["metric_bindings"], json!(1));
}

#[test]
fn a_definition_with_an_event_and_a_metric_is_selected_and_binds_whole() {
    let (mut core, records) = loaded();
    let (_, result) = definitions().remove(1);
    let fallback = record(&result).unwrap();
    let both = record(&unsupported_definition()).unwrap();
    core.load_offers(
        "obs_result",
        &[both.to_string().as_bytes(), fallback.to_string().as_bytes()],
    )
    .unwrap();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    let selected = health["selections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["observation"] == "obs_result")
        .unwrap()
        .clone();
    assert_eq!(selected["outcome"], json!("selected"));
    assert_eq!(selected["candidates"][0]["state"], json!("selected"));
    assert_eq!(selected["unbound"], Value::Null);
    let plan_ref = core.plan_refs(module)[1];
    assert_ne!(plan_ref, 0);
    let mut host = FakeHost::new();
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    // Its counter reaches the tables too: a forced tick hands the interval over.
    assert!(core.tick(&mut host, proof(), true));
    let mut all = records.clone();
    all.push(both);
    let (mut events, mut metrics) = (Vec::new(), Vec::new());
    while let Some(batch) = core.drain(1 << 20).unwrap() {
        let decoded = decode_batch(&batch, &all).unwrap();
        events.extend(decoded["events"].as_array().unwrap().clone());
        metrics.extend(decoded["metrics"].as_array().unwrap().clone());
    }
    assert!(events.iter().any(|e| e["event"] == "planner.run.counted"));
    assert!(
        metrics.iter().any(|p| p["metric"] == "planner.runs"),
        "{metrics:?}"
    );
}

#[test]
fn a_binding_a_rebind_drops_makes_no_more_captures_for_a_call_already_open() {
    let (mut core, records) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    // The return Observation moves to another definition while the call runs: the call's saved
    // binding is fenced, and its exit reads and captures nothing for it.
    let (_, result_definition) = definitions().remove(1);
    let replacement = record(&result_definition).unwrap();
    core.load_artifact("obs_result", replacement.to_string().as_bytes())
        .unwrap();
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert_eq!(health["refused"]["binding_stopped"], json!(1));
    assert_eq!(health["open_frames"], json!(0));
    let mut all = records.clone();
    all.push(replacement);
    let names = |core: &mut Core| {
        let mut names = Vec::new();
        while let Some(batch) = core.drain(1 << 20).unwrap() {
            let decoded = decode_batch(&batch, &all).unwrap();
            for event in decoded["events"].as_array().unwrap() {
                names.push(event["event"].as_str().unwrap().to_owned());
            }
        }
        names
    };
    assert_eq!(names(&mut core), ["planner.run.started"]);
    // A rebind that keeps a binding (another module registering) doesn't fence it.
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    core.register_module("acme.other", &sites(json!([]), "function"))
        .unwrap();
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    assert_eq!(
        names(&mut core),
        ["planner.run.started", "planner.run.result"]
    );
}

#[test]
fn a_wrapped_token_never_reuses_one_still_open_and_a_module_registers_once() {
    let (mut core, _) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    assert_eq!(
        core.register_module(MODULE, &sites(json!([]), "function")),
        Err("duplicate_module")
    );
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let first = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    assert_eq!(first, 1);
    core.set_next_token(u32::MAX);
    let last = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    assert_eq!(last, u32::MAX);
    // The counter wraps past 1, which call `first` still holds.
    let wrapped = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    assert_eq!(wrapped, 2);
    for token in [first, last, wrapped] {
        core.on_exit(&mut host, proof(), token, Exit::Return, 0);
    }
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert_eq!(health["open_frames"], json!(0));
}

/// An async function's call stays open across awaits, while modules register and configuration
/// changes: its exit runs the bindings still in place at its site, whatever the site list looks
/// like by then, and nothing for an Observation whose binding changed or stopped meanwhile.
#[test]
fn an_open_call_survives_a_rebind_and_a_changed_binding_reports_nothing() {
    let (mut core, records) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(7.0));
    let empty = host.add(Js::Object(Vec::new()));
    let this = host.add(Js::Object(Vec::new()));

    let token = core.on_enter(
        &mut host,
        proof(),
        core.plan_refs(module)[1],
        this,
        &[limit, empty],
    );
    assert_ne!(token, 0);
    // Modules registered after this one rebuild the site list.
    for index in 0..5 {
        core.register_module(
            &format!("@acme/agent/src/other{index}.ts"),
            &sites(json!([]), "function"),
        )
        .unwrap();
    }
    core.on_exit(&mut host, proof(), token, Exit::Return, empty);
    assert_eq!(core.open_frames(), 0);

    let token = core.on_enter(
        &mut host,
        proof(),
        core.plan_refs(module)[1],
        this,
        &[limit, empty],
    );
    assert_ne!(token, 0);
    // `obs_result` now offers another definition: the open call's return reports nothing for it.
    let (_, started) = definitions().remove(0);
    core.load_artifact(
        "obs_result",
        record(&started).unwrap().to_string().as_bytes(),
    )
    .unwrap();
    core.on_exit(&mut host, proof(), token, Exit::Return, empty);
    assert_eq!(core.open_frames(), 0);

    let batch = core.drain(1 << 20).unwrap().expect("a batch");
    let decoded = decode_batch(&batch, &records).unwrap();
    // The point definitions' events; the fixtures' pairs report on their own terms.
    let names: Vec<&str> = decoded["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| {
            matches!(
                e["observation"].as_str(),
                Some("obs_started" | "obs_result")
            )
        })
        .map(|e| e["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "planner.run.started",
            "planner.run.result",
            "planner.run.started"
        ]
    );
}

/// A Proxy, or a value the runtime withholds, read whole as a root is `blocked_read`.
#[test]
fn a_proxy_result_reads_as_blocked() {
    let (mut core, records) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(7.0));
    let proxy = host.add(Js::Proxy);
    let token = core.on_enter(
        &mut host,
        proof(),
        core.plan_refs(module)[1],
        proxy,
        &[limit, proxy],
    );
    core.on_exit(&mut host, proof(), token, Exit::Return, proxy);
    let batch = core.drain(1 << 20).unwrap().expect("a batch");
    let decoded = decode_batch(&batch, &records).unwrap();
    let result = &decoded["events"][1]["fields"];
    assert_eq!(result["planner.total"], json!({"state": "blocked_read"}));
    assert_eq!(result["planner.limit"], json!({"int": "7"}));
    let started = &decoded["events"][0]["fields"];
    assert_eq!(started["planner.mode"], json!({"state": "blocked_read"}));
    assert_eq!(started["planner.owner"], json!({"state": "blocked_read"}));
}

/// A list position reads an own element of a plain array or typed array: a hole or a position past
/// the end is missing, a getter element or any other object (a `Map` here) blocked, and a number
/// a type mismatch.
#[test]
fn a_list_position_reads_an_own_element_and_blocks_anything_else() {
    let definition = json!({
        "target": {"module": MODULE, "symbol": SYMBOL},
        "at": {"event": "return"},
        "capture": {
            "first": {"read": "result[0].id", "type": "int"},
            "hole": {"read": "result[1]", "type": "int"},
            "getter": {"read": "result[2]", "type": "int"},
            "past": {"read": "result[9]", "type": "int"},
            "map": {"read": "args['options'][0]", "type": "int"},
            "number": {"read": "args['limit'][0]", "type": "int"},
        },
        "emit": {"event": {"name": "planner.run.positions", "severity": "info", "attributes": {
            "first": {"field": "first"}, "hole": {"field": "hole"}, "getter": {"field": "getter"},
            "past": {"field": "past"}, "map": {"field": "map"}, "number": {"field": "number"},
        }}},
    });
    let record = record(&definition).unwrap();
    assert_eq!(
        record["artifact"]["requirements"]["capabilities"],
        json!(["read:index-step"])
    );
    let mut core = Core::new();
    core.configure(
        &mut FakeHost::new(),
        br#"{"resource": [["service.name", "planner"]]}"#,
    )
    .unwrap();
    core.load_artifact("obs_positions", record.to_string().as_bytes())
        .unwrap();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(7.0));
    let zero = host.add(Js::Number(0.0));
    let options = host.add(Js::Map(vec![("0".to_owned(), zero)]));
    let id = host.add(Js::Number(42.0));
    let item = host.add(Js::Object(vec![("id".to_owned(), Prop::Data(id))]));
    let result = host.add(Js::List(vec![
        Some(Prop::Data(item)),
        None,
        Some(Prop::Getter),
    ]));
    let plan = core.plan_refs(module)[1];
    assert_ne!(plan, 0);
    let token = core.on_enter(&mut host, proof(), plan, UNDEFINED_THIS, &[limit, options]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    let batch = core.drain(1 << 20).unwrap().expect("a batch");
    let decoded = decode_batch(&batch, &[record]).unwrap();
    let fields = &decoded["events"][0]["fields"];
    assert_eq!(fields["first"], json!({"int": "42"}));
    assert_eq!(fields["hole"], json!({"state": "missing"}));
    assert_eq!(fields["getter"], json!({"state": "blocked_read"}));
    assert_eq!(fields["past"], json!({"state": "missing"}));
    assert_eq!(fields["map"], json!({"state": "blocked_read"}));
    assert_eq!(fields["number"], json!({"state": "type_mismatch"}));
}

const UNDEFINED_THIS: Handle = 0;

#[test]
fn options_are_set_once_and_a_module_lists_each_symbol_once() {
    let (mut core, _) = loaded();
    assert_eq!(
        core.configure(
            &mut FakeHost::new(),
            br#"{"resource": [], "redact": ["planner.mode"]}"#
        ),
        Err("already_configured")
    );
    let twice = json!({
        "sites": [
            {"symbol": SYMBOL, "line": 12, "params": [], "kind": "method"},
            {"symbol": SYMBOL, "line": 40, "params": [], "kind": "method"},
        ],
    });
    assert_eq!(
        core.register_module(MODULE, twice.to_string().as_bytes()),
        Err("duplicate_symbol")
    );
    // The refused module isn't registered: a corrected list registers under the same ID.
    assert!(core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .is_ok());
}

#[test]
fn a_changed_encoding_under_a_kept_definition_is_prepared_and_checked_again() {
    let (mut core, records) = loaded();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let (_, result_definition) = definitions().remove(1);
    let valid = record(&result_definition).unwrap();
    let mut all = records.clone();
    all.push(valid.clone());
    let results = |core: &mut Core| {
        let mut found = 0;
        while let Some(batch) = core.drain(1 << 20).unwrap() {
            let decoded = decode_batch(&batch, &all).unwrap();
            found += decoded["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["event"] == "planner.run.result")
                .count();
        }
        found
    };
    // The same artifact with an encoding whose ID doesn't match its document: not the cached
    // plan, but a new one, which the check refuses.
    let mut mismatched = valid.clone();
    mismatched["encodings"][0]["id"] = json!("0".repeat(64));
    core.load_artifact("obs_result", mismatched.to_string().as_bytes())
        .unwrap();
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    let selected = health["selections"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["observation"] == "obs_result")
        .unwrap()
        .clone();
    assert_eq!(selected["unbound"], json!("encoding_refused"));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    assert_eq!(results(&mut core), 0);
    // The valid encoding again binds and captures.
    core.load_artifact("obs_result", valid.to_string().as_bytes())
        .unwrap();
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    assert_eq!(results(&mut core), 1);
}

/// Every batch drained now: its events, spans and metric points, read with `records`.
fn drained(core: &mut Core, records: &[Value]) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let (mut events, mut spans, mut metrics) = (Vec::new(), Vec::new(), Vec::new());
    while let Some(batch) = core.drain(1 << 20).unwrap() {
        let decoded = decode_batch(&batch, records).unwrap();
        events.extend(decoded["events"].as_array().unwrap().clone());
        spans.extend(decoded["spans"].as_array().unwrap().clone());
        metrics.extend(decoded["metrics"].as_array().unwrap().clone());
    }
    (events, spans, metrics)
}

#[test]
fn a_pair_whose_invocation_is_refused_writes_no_output_at_all() {
    let (mut core, records) = loaded();
    // Room for entries but not for the saved start values: each pair's commit is refused.
    core.set_invocation_limits(struct_capture_core::TrackingLimits {
        max_entries: 1000,
        max_bytes: 1,
    });
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(7.0));
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[limit]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    core.tick(&mut host, proof(), true);
    let (events, spans, metrics) = drained(&mut core, &records);
    assert!(
        !events.iter().any(|e| matches!(
            e["observation"].as_str(),
            Some("obs_paired" | "obs_spanned")
        )),
        "{events:?}"
    );
    assert!(spans.is_empty(), "{spans:?}");
    assert!(metrics.is_empty(), "{metrics:?}");
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert_eq!(health["refused"]["invocation_limit"], json!(2));
    assert_eq!(health["open_spans"], json!(0));
    assert_eq!(health["open_frames"], json!(0));
}

#[test]
fn a_running_span_update_with_no_open_span_is_refused_at_enter_return_and_unwind() {
    let target = json!({"module": MODULE, "symbol": SYMBOL});
    let update = |event: &str| {
        json!({
            "target": target,
            "at": {"event": event},
            "capture": {},
            "emit": {"span_update": {"target": "current", "attributes": {"planner.kind": "node"}}},
        })
    };
    let mut core = Core::new();
    core.configure(
        &mut FakeHost::new(),
        br#"{"resource": [["service.name", "planner"]]}"#,
    )
    .unwrap();
    for (observation, event) in [
        ("obs_enter", "enter"),
        ("obs_return", "return"),
        ("obs_unwind", "unwind"),
    ] {
        let record = record(&update(event)).unwrap();
        core.load_artifact(observation, record.to_string().as_bytes())
            .unwrap();
    }
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    core.on_exit(&mut host, proof(), token, Exit::Return, 0);
    let error = host.add(Js::Error {
        name: "TypeError".into(),
        message: None,
        stack: Prop::Getter,
    });
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    core.on_exit(&mut host, proof(), token, Exit::Throw, error);
    // Two enters, one return, one unwind: each running update refused once.
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert_eq!(health["refused"]["no_open_span"], json!(4));
}

#[test]
fn an_invalid_creator_link_is_counted_and_the_span_keeps_its_valid_links() {
    let target = json!({"module": MODULE, "symbol": SYMBOL});
    let mut definition = struct_observation_wasm::fixtures::spanned_definition(&target);
    let context = json!({
        "trace_id": "3".repeat(32),
        "span_id": "4".repeat(16),
        "trace_flags": 1,
        "remote": true,
        "tracestate": "tenant=demo",
    });
    let mut invalid = context.clone();
    invalid["trace_id"] = json!("invalid");
    definition["emit"]["span"]["links"] = json!([{"context": context}, {"context": invalid}]);
    let record = record(&definition).unwrap();
    let mut core = Core::new();
    core.configure(
        &mut FakeHost::new(),
        br#"{"resource": [["service.name", "planner"]]}"#,
    )
    .unwrap();
    core.load_artifact("obs_linked", record.to_string().as_bytes())
        .unwrap();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(7.0));
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[limit]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    let (_, spans, _) = drained(&mut core, &[record]);
    assert_eq!(spans.len(), 1, "{spans:?}");
    assert_eq!(
        spans[0]["links"].as_array().map(Vec::len),
        Some(1),
        "{spans:?}"
    );
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert_eq!(health["refused"]["invalid_link"], json!(1));
}

#[test]
fn a_tick_waits_a_whole_interval_from_configure_whatever_the_clock_reads() {
    let (mut core, records) = {
        let mut host = FakeHost::new();
        // A monotonic clock already far past one interval when the core is configured.
        host.mono = 3_600_000_000_000;
        let mut core = Core::new();
        core.configure(&mut host, br#"{"resource": [["service.name", "planner"]]}"#)
            .unwrap();
        let mut records = Vec::new();
        for (observation, definition) in definitions() {
            let record = record(&definition).unwrap();
            core.load_artifact(observation, record.to_string().as_bytes())
                .unwrap();
            records.push(record);
        }
        (core, records)
    };
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    host.mono = 3_600_000_000_000;
    let limit = host.add(Js::Number(7.0));
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[limit]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    // An ordinary tick before a whole interval has passed collects nothing.
    host.mono += 59_000_000_000;
    assert!(!core.tick(&mut host, proof(), false));
    let (_, _, metrics) = drained(&mut core, &records);
    assert!(metrics.is_empty(), "{metrics:?}");
    // Past the interval, the tick collects the call's points.
    host.mono += 2_000_000_000;
    assert!(core.tick(&mut host, proof(), false));
    let (_, _, metrics) = drained(&mut core, &records);
    assert!(
        metrics.iter().any(|p| p["metric"] == "planner.run.calls"),
        "{metrics:?}"
    );
}

/// A core configured with `options`, the fixture definitions loaded, the module registered: the
/// core, its records and the plan reference of the guarded site.
fn loaded_with(options: &[u8]) -> (Core, Vec<Value>, u32) {
    let mut core = Core::new();
    core.configure(&mut FakeHost::new(), options).unwrap();
    let mut records = Vec::new();
    for (observation, definition) in definitions() {
        let record = record(&definition).unwrap();
        core.load_artifact(observation, record.to_string().as_bytes())
            .unwrap();
        records.push(record);
    }
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    (core, records, plan_ref)
}

#[test]
fn metric_batches_hold_no_more_records_than_configured() {
    let (mut core, records, plan_ref) =
        loaded_with(br#"{"resource": [["service.name", "planner"]], "batch_records": 1}"#);
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(7.0));
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[limit]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    assert!(core.tick(&mut host, proof(), true));
    let mut sequences = Vec::new();
    let (mut events, mut spans, mut metrics) = (0, 0, Vec::new());
    while let Some(batch) = core.drain(1 << 20).unwrap() {
        let decoded = decode_batch(&batch, &records).unwrap();
        let held = decoded["events"].as_array().unwrap().len()
            + decoded["spans"].as_array().unwrap().len()
            + decoded["metrics"].as_array().unwrap().len();
        assert_eq!(held, 1, "{decoded}");
        events += decoded["events"].as_array().unwrap().len();
        spans += decoded["spans"].as_array().unwrap().len();
        metrics.extend(decoded["metrics"].as_array().unwrap().clone());
        sequences.push(
            decoded["sequence"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap(),
        );
    }
    // Every record once: the events and span of the call, then its counter and histogram points.
    assert!(events > 0 && spans == 1, "{events} {spans}");
    let names: Vec<&str> = metrics
        .iter()
        .filter_map(|p| p["metric"].as_str())
        .collect();
    assert_eq!(
        names.iter().filter(|n| **n == "planner.run.calls").count(),
        1,
        "{names:?}"
    );
    assert_eq!(
        names
            .iter()
            .filter(|n| **n == "planner.run.duration")
            .count(),
        1,
        "{names:?}"
    );
    assert!(
        sequences.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "{sequences:?}"
    );
}

#[test]
fn a_metric_replaced_by_another_kind_under_its_name_registers_at_once() {
    let target = json!({"module": MODULE, "symbol": SYMBOL});
    let metric = |kind: &str| {
        json!({
            "target": target,
            "at": {"event": "return"},
            "capture": {"total": {"read": "result['total']", "type": "int"}},
            "emit": {"metrics": [{"type": kind, "name": "sample.total", "unit": "1",
                                  "value": {"field": "total"}, "attributes": {}}]},
        })
    };
    let counter = record(&metric("counter")).unwrap();
    let gauge = record(&metric("gauge")).unwrap();
    let mut core = Core::new();
    core.configure(
        &mut FakeHost::new(),
        br#"{"resource": [["service.name", "planner"]]}"#,
    )
    .unwrap();
    core.load_artifact("obs_sample", counter.to_string().as_bytes())
        .unwrap();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let call = |core: &mut Core, host: &mut FakeHost| {
        let token = core.on_enter(host, proof(), plan_ref, 0, &[]);
        core.on_exit(host, proof(), token, Exit::Return, result);
    };
    call(&mut core, &mut host);
    // The same name as a gauge, under a new definition: the counter is released first, so the
    // gauge takes the name now, without waiting for another configuration change.
    core.load_artifact("obs_sample", gauge.to_string().as_bytes())
        .unwrap();
    call(&mut core, &mut host);
    assert!(core.tick(&mut host, proof(), true));
    let records = [counter, gauge];
    let mut points = Vec::new();
    while let Some(batch) = core.drain(1 << 20).unwrap() {
        let decoded = decode_batch(&batch, &records).unwrap();
        points.extend(decoded["metrics"].as_array().unwrap().clone());
    }
    let kinds: Vec<String> = points
        .iter()
        .filter(|p| p["metric"] == "sample.total")
        .filter_map(|p| p["value"].as_object()?.keys().next().cloned())
        .collect();
    // The counter's point and the gauge's: one each, of different kinds.
    assert_eq!(kinds.len(), 2, "{points:?}");
    assert_ne!(kinds[0], kinds[1], "{points:?}");
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert_eq!(
        health["refused"]["metric_unregistered"],
        Value::Null,
        "{health}"
    );
}

/// A pair whose span opens at enter and whose return update carries two captured attributes.
fn two_field_pair() -> Value {
    json!({
        "target": {"module": MODULE, "symbol": SYMBOL},
        "start": {
            "at": {"event": "enter"},
            "capture": {"limit": {"read": "args['limit']", "type": "int"}},
        },
        "end": {"events": ["return", "unwind"]},
        "emit": {"span": {"name": "planner.run", "kind": "internal", "parent": "current",
                          "attributes": {"planner.limit": {"field": "limit"}}}},
        "on": [{
            "at": {"event": "return"},
            "capture": {
                "total": {"read": "result['total']", "type": "int"},
                "kept": {"read": "start['limit']", "type": "int"},
            },
            "emit": {"span_update": {"target": "observation", "attributes": {
                "planner.total": {"field": "total"}, "planner.kept": {"field": "kept"},
            }}},
        }],
    })
}

/// The record with only the update encoding changed: its two fields reversed, its ID recomputed.
fn with_reordered_update(record: &Value) -> Value {
    let mut changed = record.clone();
    let creator = record["artifact"]["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|output| {
            output["action_path"]
                .as_str()
                .is_some_and(|p| p.ends_with("/emit/span"))
        })
        .unwrap()["output_id"]
        .clone();
    let update = changed["encodings"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|item| item["definition"]["kind"] == "span" && item["output"] != creator)
        .expect("an update encoding");
    update["definition"]["fields"]
        .as_array_mut()
        .unwrap()
        .reverse();
    let text = update["definition"].to_string();
    update["id"] = json!(
        struct_observation_core::span_encoding::SpanEncoding::from_json(text.as_bytes())
            .unwrap()
            .encoding_id_hex()
    );
    changed
}

#[test]
fn a_changed_span_update_encoding_fences_the_open_pair_and_reuses_no_slot() {
    let original = record(&two_field_pair()).unwrap();
    let changed = with_reordered_update(&original);
    // Only the update encoding differs: the artifact and its IDs are the same.
    assert_eq!(changed["artifact"], original["artifact"]);
    assert_ne!(changed["encodings"], original["encodings"]);
    let mut core = Core::new();
    core.configure(
        &mut FakeHost::new(),
        br#"{"resource": [["service.name", "planner"]]}"#,
    )
    .unwrap();
    core.load_artifact("obs_pair", original.to_string().as_bytes())
        .unwrap();
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let limit = host.add(Js::Number(7.0));
    let three = host.add(Js::Number(3.0));
    let result = host.add(Js::Object(vec![("total".into(), Prop::Data(three))]));
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[limit]);
    core.load_artifact("obs_pair", changed.to_string().as_bytes())
        .unwrap();
    // The drain passes and frees the retired plans; another binding takes their slots.
    while core.drain(1 << 20).unwrap().is_some() {}
    let other = record(&definitions().remove(1).1).unwrap();
    core.load_artifact("obs_other", other.to_string().as_bytes())
        .unwrap();
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    let all = [original, changed.clone(), other];
    let (_, spans, _) = drained(&mut core, &all);
    assert!(spans.is_empty(), "{spans:?}");
    let health: Value = serde_json::from_slice(&core.health()).unwrap();
    assert!(
        health["refused"]["binding_stopped"].as_u64() >= Some(1),
        "{health}"
    );
    assert_eq!(health["refused"]["encode_failed"], Value::Null, "{health}");
    assert_eq!(health["open_spans"], json!(0));
    assert_eq!(health["open_frames"], json!(0));
    // A fresh call's span carries both update attributes under the new encoding.
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[limit]);
    core.on_exit(&mut host, proof(), token, Exit::Return, result);
    let (_, spans, _) = drained(&mut core, &all);
    assert_eq!(spans.len(), 1, "{spans:?}");
    let update = spans[0]["contributions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["fields"].get("planner.kept").is_some())
        .unwrap()
        .clone();
    assert_eq!(update["fields"]["planner.kept"], json!({"int": "7"}));
    assert_eq!(update["fields"]["planner.total"], json!({"int": "3"}));
}

/// A point definition at return with 8 counters (a plan's most actions), named `{prefix}_{n}`.
fn eight_counters(prefix: &str) -> Value {
    let metrics: Vec<Value> = (0..8)
        .map(|i| {
            json!({"type": "counter", "name": format!("{prefix}_{i}"), "unit": "1", "value": 1,
                   "attributes": {}})
        })
        .collect();
    json!({
        "target": {"module": MODULE, "symbol": SYMBOL},
        "at": {"event": "return"},
        "capture": {},
        "emit": {"metrics": metrics},
    })
}

#[test]
fn a_metric_refused_for_want_of_a_slot_registers_on_a_later_tick() {
    let mut core = Core::new();
    core.configure(
        &mut FakeHost::new(),
        br#"{"resource": [["service.name", "planner"]]}"#,
    )
    .unwrap();
    // 128 definitions of 8 counters each: more than the 1,000 instruments the tables hold.
    let mut records = Vec::new();
    for n in 1..=128 {
        let record = record(&eight_counters(&format!("m{n}"))).unwrap();
        core.load_artifact(&format!("obs_{n}"), record.to_string().as_bytes())
            .unwrap();
        records.push(record);
    }
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let plan_ref = core.plan_refs(module)[1];
    let mut host = FakeHost::new();
    let unregistered = |core: &Core| {
        let health: Value = serde_json::from_slice(&core.health()).unwrap();
        health["refused"]["metric_unregistered"]
            .as_u64()
            .unwrap_or(0)
    };
    assert!(
        unregistered(&core) >= 1,
        "{}",
        String::from_utf8_lossy(&core.health())
    );
    let points = |core: &mut Core, host: &mut FakeHost, records: &[Value]| {
        assert!(core.tick(host, proof(), true));
        let mut names = Vec::new();
        while let Some(batch) = core.drain(1 << 20).unwrap() {
            let decoded = decode_batch(&batch, records).unwrap();
            for point in decoded["metrics"].as_array().unwrap() {
                names.push(point["metric"].as_str().unwrap().to_owned());
            }
        }
        names
    };
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    core.on_exit(&mut host, proof(), token, Exit::Return, 0);
    let first = points(&mut core, &mut host, &records);
    assert!(
        !first.iter().any(|name| name == "m128_7"),
        "m128_7 had no slot"
    );
    // The first four definitions go: their slots retire, and come free only once collected.
    let (_, event_only) = definitions().remove(1);
    for n in 1..=4 {
        let event_only = record(&event_only).unwrap();
        core.load_artifact(&format!("obs_{n}"), event_only.to_string().as_bytes())
            .unwrap();
        records.push(event_only);
    }
    // Ticks with nothing new to configure: the refused counters register once slots are free.
    for _ in 0..3 {
        points(&mut core, &mut host, &records);
    }
    let settled = unregistered(&core);
    let token = core.on_enter(&mut host, proof(), plan_ref, 0, &[]);
    core.on_exit(&mut host, proof(), token, Exit::Return, 0);
    let later = points(&mut core, &mut host, &records);
    assert!(later.iter().any(|name| name == "m128_7"), "{later:?}");
    assert!(
        !later.iter().any(|name| name.starts_with("m1_")),
        "the removed definition's"
    );
    assert_eq!(
        unregistered(&core),
        settled,
        "no further refusals once registered"
    );
}

#[test]
fn metric_diagnostics_keep_a_bounded_set_and_a_returning_encoding_counts_in_a_new_epoch() {
    // A counter whose amount is the result's `amount`: a missing one is an invalid measurement.
    let amount = |name: &str| {
        json!({
            "target": {"module": MODULE, "symbol": SYMBOL},
            "at": {"event": "return"},
            "capture": {"amount": {"read": "result['amount']", "type": "int"}},
            "emit": {"metrics": [{"type": "counter", "name": name, "unit": "1",
                                  "value": {"field": "amount"}, "attributes": {}}]},
        })
    };
    let records: Vec<Value> = (0..5)
        .map(|n| record(&amount(&format!("planner.amount{n}"))).unwrap())
        .collect();
    let mut core = Core::new();
    core.configure(
        &mut FakeHost::new(),
        br#"{"resource": [["service.name", "planner"]]}"#,
    )
    .unwrap();
    core.set_counter_encodings_cap(2);
    let module = core
        .register_module(MODULE, &sites(json!(["limit", "options"]), "method"))
        .unwrap();
    let mut host = FakeHost::new();
    let empty = host.add(Js::Object(Vec::new()));
    let one = host.add(Js::Number(1.0));
    let valid = host.add(Js::Object(vec![("amount".into(), Prop::Data(one))]));
    // Each definition in turn takes the Observation, measures one invalid amount and one valid
    // one (a point, so a batch carries the trailer), and is collected.
    let mut counters = Vec::new();
    let mut run = |core: &mut Core, host: &mut FakeHost, record: &Value| {
        core.load_artifact("obs_amount", record.to_string().as_bytes())
            .unwrap();
        // A site's reference is 0 until something binds there: read it after loading.
        let plan_ref = core.plan_refs(module)[1];
        for result in [empty, valid] {
            let token = core.on_enter(host, proof(), plan_ref, 0, &[]);
            core.on_exit(host, proof(), token, Exit::Return, result);
        }
        core.tick(host, proof(), true);
        while let Some(batch) = core.drain(1 << 20).unwrap() {
            let decoded = decode_batch(&batch, &records).unwrap();
            counters.extend(decoded["counters"].as_array().unwrap().clone());
        }
        assert!(
            core.counter_encodings() <= 2,
            "{}",
            core.counter_encodings()
        );
    };
    for record in &records {
        run(&mut core, &mut host, record);
    }
    // The first encoding comes back after being dropped: its new failure counts in a new epoch.
    run(&mut core, &mut host, &records[0]);
    let first = records[0]["encodings"][0]["id"].as_str().unwrap();
    let epochs: std::collections::BTreeSet<u64> = counters
        .iter()
        .filter(|c| c["encoding_id"] == first && c["reason"] == "invalid_measurement")
        .map(|c| c["epoch"].as_u64().unwrap())
        .collect();
    assert_eq!(epochs.len(), 2, "{counters:?}");
    assert!(counters
        .iter()
        .filter(|c| c["encoding_id"] == first)
        .all(|c| c["count"] == json!(1)));
}
