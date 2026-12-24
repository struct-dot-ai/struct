//! Finds the function a SIL target names among the modules this process has already loaded. It
//! imports nothing and runs no customer code. `sys.modules`, a module's dictionary and a class's
//! own dictionary are scanned the way [`dict`] scans any dictionary, never hashed, so a module's
//! `__getattr__`, a property or a custom key's `__eq__` can't run. A static or class method is
//! unwrapped through the member table CPython publishes for its type. Every object on the way is
//! told apart by its real type's address.
//!
//! One call is one discovery pass. It holds the GIL throughout and runs no Python, so nothing it
//! looks at can change while it looks, and it returns owned facts, never a borrowed object. Every
//! table entry it visits, and every code slot whose name it may copy, is charged to the pass's
//! budget.

use std::collections::HashMap;
use std::ffi::{c_char, c_int};

use pyo3::ffi;
use pyo3::prelude::*;

use super::dict::{self, Found, ScanStop};
use super::identity::{self, BindingNames};
use super::layout::VerifiedLayout;
use super::object::Borrowed;
use super::types;
use super::version::finalizing;

/// SIL's schema doesn't bound how many dotted parts a symbol has. A class nested this deep is past
/// anything a target needs, and the bound keeps the walk's depth fixed.
const MAX_SYMBOL_PARTS: usize = 8;
/// Bytes of a type's name kept in a detail.
const MAX_NAME_BYTES: usize = 128;
/// Classes an MRO may hold for a name to be searched along it. Past this, a name a class doesn't
/// declare is refused rather than reported missing, since a class further along could declare it.
/// Each class's dictionary is charged to the budget as well.
const MAX_BASES: usize = 64;
/// Entries in a member table. CPython's tables for these two types have three.
const MAX_MEMBERS: usize = 8;
/// `_Py_T_OBJECT` in `Include/descrobject.h`, the member type CPython's own tables use for `__func__`.
/// PyO3 marks its copy deprecated, since new code should declare `Py_T_OBJECT_EX`.
const T_OBJECT: c_int = 6;
/// `co_flags` bits for code that runs as a generator, coroutine or async generator.
const SUSPENDING: c_int =
    ffi::CO_GENERATOR | ffi::CO_COROUTINE | ffi::CO_ITERABLE_COROUTINE | ffi::CO_ASYNC_GENERATOR;

extern "C" {
    // In `Include/funcobject.h`, and exported by every CPython 3.12 build. PyO3 doesn't declare them.
    static mut PyStaticMethod_Type: ffi::PyTypeObject;
    static mut PyClassMethod_Type: ffi::PyTypeObject;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FunctionKind {
    Function,
    StaticMethod,
    ClassMethod,
}

impl FunctionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FunctionKind::Function => "function",
            FunctionKind::StaticMethod => "staticmethod",
            FunctionKind::ClassMethod => "classmethod",
        }
    }
}

/// The declaration a target names, as its loaded code shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct FunctionFacts {
    pub kind: FunctionKind,
    pub qualname: String,
    pub filename: Option<String>,
    pub first_line: i32,
    pub flags: i32,
    pub names: BindingNames,
    /// The code object's address and `co_version`. Together they tell this code object from any
    /// other in the process for as long as it is alive, so a later pass can see that a reload or a
    /// patch replaced it, even by an equal copy. Never meaningful outside the process.
    pub code: (usize, u32),
    pub function: usize,
    pub physical_code: usize,
    /// The target is bound to the standard library's `contextmanager` or `asynccontextmanager`
    /// wrapper, verified, and these facts describe the generator it wraps. Its one item yield
    /// enters the caller's `with` body instead of handing an item to unrelated consumer work,
    /// so a span on it keeps its context across that yield.
    pub scope: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Lookup {
    Function(Box<FunctionFacts>),
    /// `sys.modules` has no module by that name yet.
    ModuleNotLoaded,
    /// The module is loaded, and a name on the symbol's path isn't in it yet. A module that is
    /// still running its body is already in `sys.modules`, so this can change.
    NotDefined(String),
    /// Something is there, but it can't be pinned down to the one declaration the target names.
    Ambiguous(String),
    /// Something is there that this release doesn't bind to.
    Unsupported(String),
    RefusedTarget(String, crate::selection::TargetDetail),
    /// The pass's budget ran out first. A later pass can look.
    Deferred,
}

#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    pub module: &'a str,
    pub symbol: &'a str,
}

/// How a change to an object a lookup read is announced.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Watched {
    /// A module's or a class's own dictionary: a dict watcher.
    Dict,
    /// A class whose MRO the lookup read: a type watcher, for `__bases__` assignment.
    Type,
    /// The function found: a function watcher, for `__code__` assignment.
    Function,
}

/// Everything one target's lookup read, other than the module registry itself, so that a change
/// to any of it can be announced. Addresses of objects that are live while the pass's GIL hold
/// lasts, and meaningful only until then.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Dependencies {
    /// What `sys.modules` held under the target's module name, or 0 for nothing.
    pub module: usize,
    pub objects: Vec<(usize, Watched)>,
    /// Each name looked up in a dictionary above, by the dictionary's address. A write to any other
    /// key can't change this lookup's answer, unless `every_key` is set.
    pub names: Vec<(usize, String)>,
    /// Set when the answer can depend on more than the names, such as a namespace-size or custom-key
    /// refusal or failed `contextlib` verification. Found functions, absent names, and value-only
    /// refusals depend only on the names they read.
    pub every_key: bool,
    /// Set when the lookup was refused for the whole registry (a key in `sys.modules` that isn't
    /// a plain string, a registry that isn't a plain dict or can't be scanned) or for what the
    /// registry holds under the module's name: any change to `sys.modules` asks for a look, since
    /// the module's identity alone can't show the refusal ending.
    pub registry: bool,
    /// Set when the answer came from the value found at the last name alone: a function, or a
    /// value refused for what it is (not a plain function, a wrapper, declared elsewhere). Only
    /// the names read matter then, however the lookup ended.
    pub names_only: bool,
    /// Set when `contextlib` itself couldn't be verified (its namespace's size or keys, say):
    /// that refusal can end by a write to any key it read, so every key counts.
    pub library_failed: bool,
}

impl Dependencies {
    fn add(&mut self, address: usize, watched: Watched) {
        if !self.objects.contains(&(address, watched)) {
            self.objects.push((address, watched));
        }
    }

    fn add_name(&mut self, address: usize, name: &str) {
        if !self
            .names
            .iter()
            .any(|(known, known_name)| *known == address && known_name == name)
        {
            self.names.push((address, name.to_owned()));
        }
    }
}

/// Looks up each target, in one pass that visits at most `budget` dictionary entries and code
/// slots. Targets
/// earlier in the list are looked at first, so a caller can put the ones a short pass missed
/// first next time. If the first target is deferred anyway, it is looked up once more on its own
/// with a fresh budget, so that one which can't fit even alone is refused rather than deferred on
/// every pass. Only then can a pass spend up to twice `budget`.
pub fn resolve(
    layout: VerifiedLayout,
    py: Python<'_>,
    targets: &[Target<'_>],
    budget: usize,
) -> Vec<Lookup> {
    resolve_with_coroutines(layout, py, targets, budget, false)
}

pub fn resolve_with_coroutines(
    layout: VerifiedLayout,
    py: Python<'_>,
    targets: &[Target<'_>],
    budget: usize,
    coroutines: bool,
) -> Vec<Lookup> {
    resolve_recording(layout, py, targets, budget, coroutines, false, None).0
}

/// [`resolve_with_coroutines`], and with `record`, what each lookup read: one entry per target,
/// none without it. The addresses are valid only until the caller runs Python.
///
/// With a `deadline`, the pass stops before a module it reaches after that time, leaving the
/// rest of the targets `Deferred`: it always looks at the first module's targets.
pub fn resolve_recording(
    layout: VerifiedLayout,
    py: Python<'_>,
    targets: &[Target<'_>],
    budget: usize,
    coroutines: bool,
    record: bool,
    deadline: Option<std::time::Instant>,
) -> (Vec<Lookup>, Vec<Dependencies>) {
    let recorded = |count: usize| record.then(|| vec![Dependencies::default(); count]);
    let mut pass = Pass {
        layout,
        coroutines,
        left: budget,
        limit: budget,
        out: vec![Lookup::Deferred; targets.len()],
        read: recorded(targets.len()),
        contextlib: None,
        library: None,
        library_read: Dependencies::default(),
        deadline,
    };
    pass.run(py, targets, 0);
    if let (Some(Lookup::Deferred), Some(first)) = (pass.out.first(), targets.first()) {
        let mut alone = Pass {
            layout,
            coroutines,
            left: budget,
            limit: budget,
            out: vec![Lookup::Deferred],
            read: recorded(1),
            contextlib: pass.contextlib,
            library: None,
            library_read: pass.library_read.clone(),
            deadline: None,
        };
        alone.run(py, std::slice::from_ref(first), 0);
        let lookup = match alone.out.pop() {
            Some(Lookup::Deferred) | None => Lookup::Unsupported(format!(
                "this target needs more dictionary entries and code slots than one discovery \
                 pass may inspect ({budget})"
            )),
            Some(lookup) => lookup,
        };
        if let Some(slot) = pass.out.first_mut() {
            *slot = lookup;
        }
        let read = alone.read.and_then(|mut read| read.pop());
        if let (Some(slot), Some(read)) = (pass.read.as_mut().and_then(|r| r.first_mut()), read) {
            *slot = read;
        }
    }
    let mut read = pass.read.unwrap_or_default();
    for (dependencies, lookup) in read.iter_mut().zip(&pass.out) {
        dependencies.every_key = dependencies.library_failed
            || (!dependencies.names_only
                && !matches!(lookup, Lookup::Function(_) | Lookup::NotDefined(_)));
    }
    (pass.out, read)
}

/// The selected code objects alone. See [`selected_targets`].
pub fn selected_codes(
    py: Python<'_>,
    layout: VerifiedLayout,
    targets: &[Target<'_>],
    expected: &[(usize, u32)],
) -> Option<Vec<Py<PyAny>>> {
    selected_targets(py, layout, targets, expected)
        .map(|selected| selected.into_iter().map(|(code, _)| code).collect())
}

/// What proving `targets` together in one look may visit: one discovery budget per target.
/// Discovery refuses a target that needs more than its budget alone, so a set it selected fits
/// unless a namespace has grown since. A slice spread over many large modules is then proved,
/// where one discovery budget for the whole slice ran out and refused it as changed on every
/// pass, holding back every slice after it. Targets that share a namespace still scan it once,
/// so a slice in one module costs what it did.
fn proof_budget(targets: &[Target<'_>]) -> usize {
    crate::discovery_state::DEFAULT_BUDGET.saturating_mul(targets.len().max(1))
}

/// How many entries a proof look reads to reach these modules: `sys.modules`'s, then each
/// module's namespace (`None` for one that isn't loaded as a plain module with a plain dict).
/// The controller sizes its slices by these. A proof uses [`proof_budget`];
/// growth beyond that budget can refuse the slice once, after which discovery looks again.
/// `None` when the registry can't be read safely: shutting down, not a plain dict, a custom key
/// that could equal a string, or larger than one discovery budget. One pass over the registry;
/// no Python runs.
/// `modules` must be distinct.
pub fn namespace_sizes(
    py: Python<'_>,
    _layout: VerifiedLayout,
    modules: &[&str],
) -> Option<(usize, Vec<Option<usize>>)> {
    if finalizing() {
        return None;
    }
    // SAFETY: the GIL is held, as `py` proves, and the interpreter isn't finalizing, so its
    // module registry is still there. This returns it, borrowed, and calls nothing.
    let registry = unsafe { borrow(py, ffi::PyImport_GetModuleDict()) }
        .filter(|registry| registry.is_exact_dict())?;
    let mut budget = crate::discovery_state::DEFAULT_BUDGET;
    let found = dict::scan_names(registry, modules, &mut budget).ok()?;
    if found.custom_key {
        return None;
    }
    let sizes = found
        .values
        .into_iter()
        .map(|module| {
            let module = module.filter(|module| module.is_exactly(&raw mut ffi::PyModule_Type))?;
            // SAFETY: an exact module. This returns its stored dictionary, borrowed, and the
            // module keeps it alive.
            let namespace = unsafe { borrow(py, ffi::PyModule_GetDict(module.as_ptr())) }?;
            namespace
                .is_exact_dict()
                .then(|| dict::scan_length(namespace))
        })
        .collect();
    Some((dict::scan_length(registry), sizes))
}

/// What the interpreter's module registry holds under one name ([`registered_module`]).
pub enum Registered<'py> {
    /// An exact module, the registry's own entry.
    Module(Bound<'py, PyAny>),
    /// Nothing under that name, and no key that could equal it.
    Absent,
    /// Something it can't say without running Python: an entry that isn't an exact module, a key
    /// that could equal the name, a registry that isn't a plain dict, one past the budget, or an
    /// interpreter that is shutting down.
    Unreadable,
}

/// The module the interpreter's module registry holds under `name`, found by one scan of its
/// table, as discovery finds modules. Unlike `PyImport_GetModule`, this never reads the module's
/// `__spec__` or `_initializing`, and never waits on importlib's module lock, so no Python runs.
pub fn registered_module<'py>(
    py: Python<'py>,
    _layout: VerifiedLayout,
    name: &str,
) -> Registered<'py> {
    if finalizing() {
        return Registered::Unreadable;
    }
    // SAFETY: the GIL is held, as `py` proves, and the interpreter isn't finalizing, so its
    // module registry is still there. This returns it, borrowed, and calls nothing.
    let Some(registry) = (unsafe { borrow(py, ffi::PyImport_GetModuleDict()) })
        .filter(|registry| registry.is_exact_dict())
    else {
        return Registered::Unreadable;
    };
    let mut budget = crate::discovery_state::DEFAULT_BUDGET;
    match dict::scan(registry, name, &mut budget) {
        dict::Scan::Found {
            value,
            custom_key: false,
        } if value.is_exactly(&raw mut ffi::PyModule_Type) => {
            // SAFETY: a live module the registry holds; the new reference keeps it alive.
            Registered::Module(unsafe { Bound::from_borrowed_ptr(py, value.as_ptr()) })
        }
        dict::Scan::NotFound => Registered::Absent,
        _ => Registered::Unreadable,
    }
}

/// Re-resolve selected targets together before preparing or activating hooks. Shared namespaces
/// are scanned once per look, under [`proof_budget`]. The caller holds the GIL throughout;
/// neither discovery nor taking code references runs Python. Each code object comes with whether
/// its target is a verified context manager.
pub fn selected_targets(
    py: Python<'_>,
    layout: VerifiedLayout,
    targets: &[Target<'_>],
    expected: &[(usize, u32)],
) -> Option<Vec<(Py<PyAny>, bool)>> {
    if targets.len() != expected.len() {
        return None;
    }
    let lookups = resolve_with_coroutines(layout, py, targets, proof_budget(targets), true);
    lookups
        .iter()
        .zip(expected)
        .map(|(lookup, expected)| {
            let Lookup::Function(facts) = lookup else {
                return None;
            };
            if facts.code != *expected {
                return None;
            }
            // SAFETY: discovery just obtained this address from a live exact function in the module
            // registry, not from the caller's expected address. No Python has run since, and the GIL
            // prevents mutation. The function still owns the code. Taking a reference cannot dispatch.
            Some((
                unsafe { Bound::from_borrowed_ptr(py, facts.code.0 as *mut ffi::PyObject) }
                    .unbind(),
                facts.scope,
            ))
        })
        .collect()
}

/// The code `function` runs now, resolved back to its original where Struct rewrote it, if that
/// is still exactly `expected` (address and `co_version`): the code a discovery lookup selected,
/// taken without looking its target up again. Whether the target still names `function` is left
/// to the commit's check, which looks every target up again before any capture can start.
pub fn current_code(
    py: Python<'_>,
    _layout: VerifiedLayout,
    function: &Bound<'_, PyAny>,
    expected: (usize, u32),
) -> Option<Py<PyAny>> {
    // SAFETY: the GIL is held, as `py` proves, and the caller's reference keeps `function` alive
    // for this call.
    let function = unsafe { Borrowed::new(function.as_ptr()) }?;
    if !function.is_exactly(&raw mut ffi::PyFunction_Type) {
        return None;
    }
    // SAFETY: an exact function: this returns its stored code, borrowed, which it keeps alive.
    let physical = unsafe { Borrowed::new(ffi::PyFunction_GetCode(function.as_ptr())) }?;
    let original = crate::rewrites::original(py, physical.as_ptr() as usize);
    // SAFETY: `original`, when there is one, owns the reference for this call.
    let code = original
        .as_ref()
        .and_then(|code| unsafe { Borrowed::new(code.as_ptr()) })
        .unwrap_or(physical);
    let declaration = identity::code_declaration(code)?;
    if (code.as_ptr() as usize, declaration.version) != expected {
        return None;
    }
    // SAFETY: a live code object, borrowed above; the new reference keeps it alive.
    Some(unsafe { Bound::from_borrowed_ptr(py, code.as_ptr()) }.unbind())
}

/// A selected code, whether it is a verified context manager, and the code its function runs now.
pub type SelectedCode = (Py<PyAny>, bool, Py<PyAny>);

/// `selected_targets` and `physical_codes` from one look: each target's selected code, whether it
/// is a verified context manager, and the code its function runs now (a rewrite, or the same).
/// `None` unless every target still has the expected code. One look instead of two, for a commit
/// that rechecks both with no Python run in between.
pub fn selected_with_physical(
    py: Python<'_>,
    layout: VerifiedLayout,
    targets: &[Target<'_>],
    expected: &[(usize, u32)],
) -> Option<Vec<SelectedCode>> {
    if targets.len() != expected.len() {
        return None;
    }
    resolve_with_coroutines(layout, py, targets, proof_budget(targets), true)
        .iter()
        .zip(expected)
        .map(|(lookup, expected)| {
            let Lookup::Function(facts) = lookup else {
                return None;
            };
            if facts.code != *expected {
                return None;
            }
            // SAFETY: as in `selected_targets` and `physical_codes`: discovery just obtained both
            // addresses from a live exact function under this GIL, and no Python has run since.
            Some((
                unsafe { Bound::from_borrowed_ptr(py, facts.code.0 as *mut ffi::PyObject) }
                    .unbind(),
                facts.scope,
                unsafe { Bound::from_borrowed_ptr(py, facts.physical_code as *mut ffi::PyObject) }
                    .unbind(),
            ))
        })
        .collect()
}

/// One target on its way down: its index, the parts of its symbol not yet resolved, and the whole
/// symbol, for details.
#[derive(Clone, Copy)]
struct Item<'t> {
    index: usize,
    rest: &'t [&'t str],
    symbol: &'t str,
}

struct Pass {
    layout: VerifiedLayout,
    coroutines: bool,
    left: usize,
    limit: usize,
    out: Vec<Lookup>,
    /// What each target's lookup read, when the caller asked.
    read: Option<Vec<Dependencies>>,
    /// The process's `contextlib`, looked up at most once per pass. The inner `None` is a
    /// `contextlib` that isn't loaded or doesn't have the standard library's shape.
    contextlib: Option<Option<ContextLib>>,
    /// The address of what `sys.modules` holds as `contextlib`, from this pass's registry scan.
    library: Option<usize>,
    /// What verifying `contextlib` read: its namespace, its two decorators, its driver classes and
    /// their methods. Added to every target whose function is one of its wrappers, so a change to
    /// any of it is announced like a change on the target's own path.
    library_read: Dependencies,
    /// When a discovery look should stop: before a module it reaches after this, leaving that
    /// module's targets and the rest deferred (see `resolve_recording`).
    deadline: Option<std::time::Instant>,
}

/// What recognizing `contextlib`'s two generator wrappers takes, as addresses that stay valid for
/// one pass: its globals, and the code of the `helper` each decorator returns.
#[derive(Clone, Copy)]
struct ContextLib {
    globals: usize,
    helper: usize,
    async_helper: usize,
}

const HELPER: &str = "contextmanager.<locals>.helper";
const ASYNC_HELPER: &str = "asynccontextmanager.<locals>.helper";
/// Constants one decorator's code may hold for its `helper` to be looked for among them.
const MAX_CONSTS: usize = 64;

impl Pass {
    /// Records that verifying `contextlib` looked these names up in one of its dictionaries.
    fn read_library_names(&mut self, namespace: Borrowed<'_>, names: &[&str]) {
        if self.read.is_none() {
            return;
        }
        let address = namespace.as_ptr() as usize;
        self.library_read.add(address, Watched::Dict);
        for name in names {
            self.library_read.add_name(address, name);
        }
    }

    /// Records that this item's lookup relied on what verifying `contextlib` read.
    fn depend_on_library(&mut self, item: Item<'_>) {
        let Some(dependencies) = self.read.as_mut().and_then(|read| read.get_mut(item.index))
        else {
            return;
        };
        for &(address, watched) in &self.library_read.objects {
            dependencies.add(address, watched);
        }
        for (address, name) in &self.library_read.names {
            dependencies.add_name(*address, name);
        }
    }

    /// Records that these items' lookups read an object.
    fn depend(&mut self, items: &[Item<'_>], address: usize, watched: Watched) {
        let Some(read) = self.read.as_mut() else {
            return;
        };
        for item in items {
            if let Some(dependencies) = read.get_mut(item.index) {
                dependencies.add(address, watched);
            }
        }
    }

    /// Records that these items' lookups looked these names up in a dictionary.
    fn depend_on_names(&mut self, items: &[Item<'_>], namespace: Borrowed<'_>, names: &[&str]) {
        let Some(read) = self.read.as_mut() else {
            return;
        };
        let address = namespace.as_ptr() as usize;
        for item in items {
            if let Some(dependencies) = read.get_mut(item.index) {
                for name in names {
                    dependencies.add_name(address, name);
                }
            }
        }
    }

    /// Records that these items' lookups were refused for something in the module registry.
    fn depend_on_registry(&mut self, items: &[Item<'_>]) {
        let Some(read) = self.read.as_mut() else {
            return;
        };
        for item in items {
            if let Some(dependencies) = read.get_mut(item.index) {
                dependencies.registry = true;
            }
        }
    }

    /// A value's type, whose descriptor slots these items' lookups read: each heap class in its
    /// MRO, its dictionary and the names that fill those slots.
    ///
    /// A type whose MRO is unreadable or longer than `MAX_BASES` is refused, recording or not:
    /// what decides its slots could not all be watched.
    fn depend_on_descriptor_type(
        &mut self,
        items: &[Item<'_>],
        ty: *mut ffi::PyTypeObject,
    ) -> Option<Lookup> {
        let Some(mut mro) = types::mro(ty).filter(|mro| mro.len() <= MAX_BASES) else {
            // The type itself is watched, so a `__bases__` assignment on it, or on any class
            // above it (CPython tells every subclass), that shortens its MRO is announced.
            if types::is_heap_type(ty) {
                self.depend_on_class(items, ty, types::class_dict(ty));
            }
            return Some(Lookup::Unsupported(format!(
                "a descriptor's type on the way has an unreadable MRO or more than {MAX_BASES} \
                 classes in it"
            )));
        };
        self.read.as_ref()?;
        while let Some(base) = mro.next_class() {
            let Some(base) = base.filter(|base| types::is_heap_type(*base)) else {
                continue;
            };
            let namespace = types::class_dict(base);
            self.depend_on_class(items, base, namespace);
            if let Some(namespace) = namespace {
                self.depend_on_names(items, namespace, &["__get__", "__set__", "__delete__"]);
            }
        }
        None
    }

    /// A heap class whose MRO and own dictionary these items' lookups read. A static builtin
    /// type can't change, so it needs no watcher.
    fn depend_on_class(
        &mut self,
        items: &[Item<'_>],
        class: *mut ffi::PyTypeObject,
        namespace: Option<Borrowed<'_>>,
    ) {
        if !types::is_heap_type(class) {
            return;
        }
        self.depend(items, class as usize, Watched::Type);
        if let Some(namespace) = namespace {
            self.depend(items, namespace.as_ptr() as usize, Watched::Dict);
        }
    }

    /// Looks up `targets`, whose results go from `offset` on in `out`.
    fn run(&mut self, py: Python<'_>, targets: &[Target<'_>], offset: usize) {
        let parts: Vec<Vec<&str>> = targets
            .iter()
            // One part more than the limit is enough to see that a symbol is over it.
            .map(|target| {
                target
                    .symbol
                    .splitn(MAX_SYMBOL_PARTS.saturating_add(1), '.')
                    .collect()
            })
            .collect();
        let mut modules: Vec<(&str, Vec<Item<'_>>)> = Vec::new();
        let mut module_index: HashMap<&str, usize> = HashMap::new();
        for (position, (target, parts)) in targets.iter().zip(&parts).enumerate() {
            let index = position.saturating_add(offset);
            if parts.len() > MAX_SYMBOL_PARTS || parts.iter().any(|part| part.is_empty()) {
                self.set(
                    index,
                    Lookup::Unsupported(format!(
                        "`{}` has more than {MAX_SYMBOL_PARTS} dotted parts, or an empty one",
                        target.symbol
                    )),
                );
                continue;
            }
            let item = Item {
                index,
                rest: parts,
                symbol: target.symbol,
            };
            match module_index
                .get(target.module)
                .and_then(|&i| modules.get_mut(i))
            {
                Some((_, items)) => items.push(item),
                None => {
                    module_index.insert(target.module, modules.len());
                    modules.push((target.module, vec![item]));
                }
            }
        }
        if modules.is_empty() {
            return;
        }
        if finalizing() {
            // Finalization clears the module registry, and asking for it then aborts the process.
            // A finalizer can still run Python, and so this, after that.
            let refusal = Lookup::Unsupported("the interpreter is shutting down".to_owned());
            for (_, items) in &modules {
                self.set_all(items, &refusal);
            }
            return;
        }
        // SAFETY: the GIL is held, as `py` proves, and the interpreter isn't finalizing, so its
        // module registry is still there. This returns it, borrowed, and calls nothing.
        let registry = unsafe { borrow(py, ffi::PyImport_GetModuleDict()) };
        let Some(registry) = registry.filter(|registry| registry.is_exact_dict()) else {
            let refusal = Lookup::Unsupported(
                "the interpreter's module registry isn't a plain dict".to_owned(),
            );
            for (_, items) in &modules {
                self.depend_on_registry(items);
                self.set_all(items, &refusal);
            }
            return;
        };
        let mut names: Vec<&str> = modules.iter().map(|(name, _)| *name).collect();
        // The same scan finds `contextlib`, for a target bound to one of its wrappers.
        let library = names
            .iter()
            .position(|name| *name == "contextlib")
            .unwrap_or_else(|| {
                names.push("contextlib");
                names.len().saturating_sub(1)
            });
        let found = match self.scan(registry, &names) {
            Ok(found) => found,
            Err(lookup) => {
                for (_, items) in &modules {
                    self.depend_on_registry(items);
                    self.set_all(items, &lookup);
                }
                return;
            }
        };
        if !found.custom_key {
            self.library = found
                .values
                .get(library)
                .copied()
                .flatten()
                .map(|module| module.as_ptr() as usize);
        }
        for (position, ((name, items), module)) in modules.iter().zip(found.values).enumerate() {
            if position > 0
                && self
                    .deadline
                    .is_some_and(|deadline| std::time::Instant::now() >= deadline)
            {
                // Out of time: this module's targets and the rest stay deferred.
                break;
            }
            if let (Some(read), Some(module)) = (self.read.as_mut(), module) {
                for item in items {
                    if let Some(dependencies) = read.get_mut(item.index) {
                        dependencies.module = module.as_ptr() as usize;
                    }
                }
            }
            if found.custom_key {
                let refusal = Lookup::Ambiguous(format!(
                    "`sys.modules` holds a key that isn't a plain string, so `{name}` can't be \
                     pinned down"
                ));
                self.depend_on_registry(items);
                self.set_all(items, &refusal);
                continue;
            }
            let Some(module) = module else {
                self.set_all(items, &Lookup::ModuleNotLoaded);
                continue;
            };
            if !module.is_exactly(&raw mut ffi::PyModule_Type) {
                self.depend_on_registry(items);
                // A module subclass, such as `importlib.util.LazyLoader`'s, becomes a plain module
                // by `__class__` assignment when its body runs into its dictionary, which writes
                // nothing to `sys.modules`. That dictionary is watched for every key.
                // SAFETY: `PyModule_Check` reads the type's flags and MRO; for a module it returns
                // its stored dictionary, borrowed, which the module keeps alive.
                let namespace = unsafe {
                    if ffi::PyModule_Check(module.as_ptr()) != 0 {
                        borrow(py, ffi::PyModule_GetDict(module.as_ptr()))
                    } else {
                        None
                    }
                };
                if let Some(namespace) = namespace.filter(|namespace| namespace.is_exact_dict()) {
                    self.depend(items, namespace.as_ptr() as usize, Watched::Dict);
                }
                let refusal = Lookup::Unsupported(format!(
                    "`{name}` in `sys.modules` is {}, not a plain module",
                    type_name(module)
                ));
                self.set_all(items, &refusal);
                continue;
            }
            // SAFETY: an exact module. This returns its stored dictionary, borrowed, and the
            // module keeps it alive.
            let namespace = unsafe { borrow(py, ffi::PyModule_GetDict(module.as_ptr())) };
            let Some(namespace) = namespace.filter(|namespace| namespace.is_exact_dict()) else {
                let refusal =
                    Lookup::Unsupported(format!("`{name}` has no plain dict for its namespace"));
                self.set_all(items, &refusal);
                continue;
            };
            self.namespace(namespace, None, namespace, items.clone());
        }
    }

    /// Resolves the next part of each item's symbol in one namespace, a module's dictionary or a
    /// class's own. `class` is the class it belongs to, if any. `globals` is the module's
    /// dictionary, which a function declared in that module holds as its globals.
    fn namespace<'py>(
        &mut self,
        namespace: Borrowed<'py>,
        class: Option<*mut ffi::PyTypeObject>,
        globals: Borrowed<'py>,
        items: Vec<Item<'_>>,
    ) {
        let mut names: Vec<&str> = Vec::new();
        let mut positions: HashMap<&str, usize> = HashMap::new();
        for item in &items {
            if let Some(&name) = item.rest.first() {
                positions.entry(name).or_insert_with(|| {
                    names.push(name);
                    names.len().saturating_sub(1)
                });
            }
        }
        match class {
            Some(class) => self.depend_on_class(&items, class, Some(namespace)),
            None => self.depend(&items, namespace.as_ptr() as usize, Watched::Dict),
        }
        for item in &items {
            if let Some(&name) = item.rest.first() {
                self.depend_on_names(std::slice::from_ref(item), namespace, &[name]);
            }
        }
        let meta = match class
            .map(|class| self.metaclass(class, &names, &items))
            .transpose()
        {
            Ok(meta) => meta,
            Err(lookup) => {
                self.set_all(&items, &lookup);
                return;
            }
        };
        let found = match self.scan(namespace, &names) {
            Ok(found) => found,
            Err(lookup) => {
                self.set_all(&items, &lookup);
                return;
            }
        };
        let mut classes: Vec<(*mut ffi::PyTypeObject, Borrowed<'py>, Vec<Item<'_>>)> = Vec::new();
        let mut class_index: HashMap<usize, usize> = HashMap::new();
        let mut missing: Vec<(Item<'_>, &str, bool)> = Vec::new();
        for item in items {
            let Some((&name, rest)) = item.rest.split_first() else {
                continue;
            };
            // A hash lookup could find a custom key before, or instead of, an exact match, so with
            // one in the table nothing here can be pinned down. The adapter's attribute reads
            // refuse the same way.
            if found.custom_key {
                let refusal = Lookup::Ambiguous(format!(
                    "a namespace on the way to `{}` holds a key that isn't a plain string, so \
                     `{name}` can't be pinned down",
                    item.symbol
                ));
                self.set(item.index, refusal);
                continue;
            }
            let value = positions
                .get(name)
                .and_then(|&position| found.values.get(position).copied().flatten());
            let meta_value = meta.as_ref().and_then(|meta| {
                positions
                    .get(name)
                    .and_then(|&position| meta.members.get(position).copied().flatten())
            });
            if let Some(descriptor) = meta_value {
                // Whether it is a data descriptor comes from its type's `__get__`, `__set__` and
                // `__delete__`, which a class can gain or lose without touching this namespace.
                if let Some(refusal) =
                    self.depend_on_descriptor_type(&[item], descriptor.type_ptr())
                {
                    self.set(item.index, refusal);
                    continue;
                }
            }
            if meta_value.is_some_and(is_data_descriptor) {
                self.set(
                    item.index,
                    Lookup::Unsupported(format!(
                        "`{name}` on the way to `{}` is shadowed by a metaclass data descriptor",
                        item.symbol
                    )),
                );
                continue;
            }
            let Some(value) = value else {
                if class.is_some() {
                    missing.push((item, name, meta_value.is_some()));
                } else {
                    self.set(item.index, Lookup::NotDefined(name.to_owned()));
                }
                continue;
            };
            if rest.is_empty() {
                // Watched before any check can refuse it: a refused function can become
                // bindable by `__code__` assignment alone, which changes no dictionary.
                if let Some(function) = plain_function(value, class.is_some()) {
                    self.depend(&[item], function.as_ptr() as usize, Watched::Function);
                }
                let lookup = self.function(value, globals, class.is_some(), item);
                if let Some(dependencies) = self.read.as_mut().and_then(|r| r.get_mut(item.index)) {
                    dependencies.names_only = true;
                }
                self.set(item.index, lookup);
                continue;
            }
            // A class stored inside another class can itself be a descriptor. Module lookup
            // doesn't bind descriptors, so only a class-owned step needs this check.
            if class.is_some() {
                // The same for a nested class reached through a class: its metaclass's `__get__`.
                if let Some(refusal) = self.depend_on_descriptor_type(&[item], value.type_ptr()) {
                    self.set(item.index, refusal);
                    continue;
                }
            }
            if class.is_some() && has_descriptor_get(value) {
                self.set(
                    item.index,
                    Lookup::Unsupported(format!(
                        "`{name}` on the way to `{}` is a descriptor, not a stored class binding",
                        item.symbol
                    )),
                );
                continue;
            }
            match class_namespace(value) {
                Ok((class, namespace)) => {
                    let next = Item { rest, ..item };
                    match class_index
                        .get(&(class as usize))
                        .and_then(|&i| classes.get_mut(i))
                    {
                        Some((_, _, items)) => items.push(next),
                        None => {
                            class_index.insert(class as usize, classes.len());
                            classes.push((class, namespace, vec![next]));
                        }
                    }
                }
                Err(what) => {
                    let refusal = Lookup::Unsupported(format!(
                        "`{name}` on the way to `{}` is {what}",
                        item.symbol
                    ));
                    self.set(item.index, refusal);
                }
            }
        }
        if let Some(class) = class {
            self.inherited(class, missing, meta.is_some_and(|meta| meta.fallback));
        }
        for (class, namespace, items) in classes {
            self.namespace(namespace, Some(class), globals, items);
        }
    }

    /// Prove class lookup without calling it. type_getattro checks metaclass data descriptors,
    /// then the class MRO, then other metaclass attributes. CPython's fallback dispatcher is also
    /// safe for an existing declaration when its effective __getattribute__ is type's original.
    /// Dictionaries are scanned once for all requested names, including the lookup controls.
    fn metaclass<'py>(
        &mut self,
        class: *mut ffi::PyTypeObject,
        names: &[&str],
        items: &[Item<'_>],
    ) -> Result<Metaclass<'py>, Lookup> {
        let mut class_mro = checked_mro(class)?;
        if class_mro.next_class() != Some(Some(class)) {
            return Err(Lookup::Unsupported(
                "a class's stored MRO does not start with itself".into(),
            ));
        }
        // SAFETY: a live type, kept alive by the namespace being traversed.
        let meta = unsafe { ffi::Py_TYPE(class.cast()) };
        // What decides the lookup slot and the controls below is recorded before any refusal, so
        // removing a custom `__getattribute__` (from the metaclass or a base supplying it) is
        // announced, and the target looked at again.
        let lookup_controls = ["__getattribute__", "mro", "__getattr__"];
        if let Some(mut controls) = types::mro(meta).filter(|mro| mro.len() <= MAX_BASES) {
            while let Some(base) = controls.next_class() {
                let Some(base) = base else { continue };
                let namespace = types::class_dict(base);
                self.depend_on_class(items, base, namespace);
                if let Some(namespace) = namespace.filter(|_| types::is_heap_type(base)) {
                    self.depend_on_names(items, namespace, &lookup_controls);
                }
            }
        } else {
            // Refused below for its MRO: the metaclass itself is watched, so a `__bases__`
            // assignment that shortens it is announced.
            self.depend_on_class(items, meta, types::class_dict(meta));
        }
        // SAFETY: both types are live and these are public slots. Comparing them calls nothing.
        let default = unsafe { (*meta).tp_getattro.zip(ffi::PyType_Type.tp_getattro) }
            .is_some_and(|(actual, expected)| std::ptr::fn_addr_eq(actual, expected));
        if !default && !super::layout::uses_getattr_hook(self.layout, meta) {
            return Err(Lookup::Unsupported(
                "a metaclass has an unverified __getattribute__ lookup slot".into(),
            ));
        }
        let mut mro = checked_mro(meta)?;
        let mut requested = names.to_vec();
        let [getattribute_index, mro_index, getattr_index] =
            ["__getattribute__", "mro", "__getattr__"].map(|name| {
                requested
                    .iter()
                    .position(|existing| *existing == name)
                    .unwrap_or_else(|| {
                        requested.push(name);
                        requested.len().saturating_sub(1)
                    })
            });
        let mut values = vec![None; requested.len()];
        while let Some(base) = mro.next_class() {
            let namespace = base.and_then(types::class_dict);
            if let Some(base) = base {
                self.depend_on_class(items, base, namespace);
                if let Some(namespace) = namespace.filter(|_| types::is_heap_type(base)) {
                    self.depend_on_names(items, namespace, &requested);
                }
            }
            let namespace = namespace.ok_or_else(|| {
                Lookup::Unsupported("a metaclass has an unreadable MRO dictionary".into())
            })?;
            let found = self.scan(namespace, &requested)?;
            if found.custom_key {
                return Err(Lookup::Ambiguous(
                    "a metaclass namespace holds a key that isn't a plain string".into(),
                ));
            }
            for (value, found) in values.iter_mut().zip(found.values) {
                if value.is_none() {
                    *value = found;
                }
            }
        }
        if !values
            .get(getattribute_index)
            .copied()
            .flatten()
            .is_some_and(types::is_type_getattribute)
        {
            return Err(Lookup::Unsupported(
                "a metaclass overrides __getattribute__".into(),
            ));
        }
        if !values
            .get(mro_index)
            .copied()
            .flatten()
            .is_some_and(types::is_type_mro)
        {
            return Err(Lookup::Unsupported("a metaclass overrides mro()".into()));
        }
        let fallback = values.get(getattr_index).copied().flatten().is_some();
        values.truncate(names.len());
        Ok(Metaclass {
            members: values,
            fallback,
        })
    }

    /// Names a class gets from a base, at any part of the symbol. The target has to name the class
    /// that declares it, or the same body would answer to every subclass's name. Every base's
    /// dictionary is scanned once for all of the class's missing names, in MRO order.
    fn inherited(
        &mut self,
        class: *mut ffi::PyTypeObject,
        missing: Vec<(Item<'_>, &str, bool)>,
        fallback: bool,
    ) {
        if missing.is_empty() {
            return;
        }
        let waiting: Vec<Item<'_>> = missing.iter().map(|(item, _, _)| *item).collect();
        let Some(mut mro) = types::mro(class) else {
            for (item, name, _) in missing {
                self.set(item.index, Lookup::NotDefined(name.to_owned()));
            }
            return;
        };
        if mro.len() > MAX_BASES {
            for (item, _, _) in missing {
                let refusal = Lookup::Unsupported(format!(
                    "a class on the way to `{}` has more than {MAX_BASES} classes in its MRO",
                    item.symbol
                ));
                self.set(item.index, refusal);
            }
            return;
        }
        // Each missing name once, with every item that wants it. A name leaves the map when a base
        // declares it, so each base costs one scan and one pass over what is still missing.
        let mut unresolved: HashMap<&str, Vec<(Item<'_>, bool)>> = HashMap::new();
        for (item, name, meta_declares) in missing {
            unresolved
                .entry(name)
                .or_default()
                .push((item, meta_declares));
        }
        while let Some(base) = mro.next_class() {
            // The class itself, whose dictionary was just scanned.
            if base.is_some_and(|base| std::ptr::eq(base, class)) {
                continue;
            }
            let Some((base, namespace)) =
                base.and_then(|base| types::class_dict(base).map(|namespace| (base, namespace)))
            else {
                continue;
            };
            // Over-attributed to names an earlier base declared: a spurious look, never a miss.
            self.depend_on_class(&waiting, base, Some(namespace));
            let names: Vec<&str> = unresolved.keys().copied().collect();
            if types::is_heap_type(base) {
                self.depend_on_names(&waiting, namespace, &names);
            }
            let found = match self.scan(namespace, &names) {
                Ok(found) => found,
                Err(lookup) => {
                    for (item, _) in unresolved.values().flatten() {
                        self.set(item.index, lookup.clone());
                    }
                    return;
                }
            };
            let base_name = class_name(base);
            if found.custom_key {
                for (item, _) in unresolved.values().flatten() {
                    let refusal = Lookup::Ambiguous(format!(
                        "`{}` isn't declared on its own class, and `{base_name}` holds a key \
                         that isn't a plain string, so it can't be pinned down",
                        item.symbol
                    ));
                    self.set(item.index, refusal);
                }
                return;
            }
            for (name, value) in names.iter().zip(&found.values) {
                if value.is_none() {
                    continue;
                }
                for (item, _) in unresolved.remove(name).unwrap_or_default() {
                    let lookup = Lookup::Ambiguous(format!(
                        "`{}` is inherited from `{base_name}`; target the class that declares it",
                        item.symbol
                    ));
                    self.set(item.index, lookup);
                }
            }
            if unresolved.is_empty() {
                return;
            }
        }
        for (name, items) in unresolved {
            for (item, meta_declares) in items {
                let lookup = if meta_declares {
                    Lookup::Ambiguous(format!(
                        "`{name}` is declared by a metaclass, not the target class"
                    ))
                } else if fallback {
                    Lookup::Unsupported(format!(
                        "`{name}` is absent; resolving it would require metaclass __getattr__"
                    ))
                } else {
                    Lookup::NotDefined(name.to_owned())
                };
                self.set(item.index, lookup);
            }
        }
    }

    /// The facts for a function the target names, or why it isn't one this release binds to.
    fn function(
        &mut self,
        value: Borrowed<'_>,
        globals: Borrowed<'_>,
        in_class: bool,
        item: Item<'_>,
    ) -> Lookup {
        let symbol = item.symbol;
        let (function, kind) = if value.is_exactly(&raw mut ffi::PyFunction_Type) {
            (Some(value), FunctionKind::Function)
        } else if value.is_exactly(&raw mut PyStaticMethod_Type) {
            (
                wrapped_callable(value, &raw mut PyStaticMethod_Type),
                FunctionKind::StaticMethod,
            )
        } else if value.is_exactly(&raw mut PyClassMethod_Type) {
            // A `classmethod` object isn't callable. Only attribute lookup on a class binds it, so
            // one stored in a module raises `TypeError` when called. A `staticmethod` is callable.
            if !in_class {
                return Lookup::Unsupported(format!(
                    "`{symbol}` is a `classmethod` outside a class, which can't be called"
                ));
            }
            (
                wrapped_callable(value, &raw mut PyClassMethod_Type),
                FunctionKind::ClassMethod,
            )
        } else {
            let detail = if value.is_exactly(&raw mut ffi::PyCFunction_Type) {
                (
                    "builtin",
                    "A built-in C function has no Python code to watch.",
                )
            } else {
                match c_name(value.type_ptr()).rsplit('.').next() {
                    Some("_lru_cache_wrapper") => (
                        "lru_cache",
                        "functools.lru_cache replaced the function with a cache wrapper.",
                    ),
                    Some("FunctionWrapper" | "BoundFunctionWrapper") => (
                        "function_wrapper",
                        "A FunctionWrapper object wraps the function, often for tracing.",
                    ),
                    _ => ("not_function", "The target is not a plain Python function."),
                }
            };
            return Lookup::RefusedTarget(
                format!("`{symbol}` is {}, not a Python function", type_name(value)),
                detail,
            );
        };
        let Some(function) = function.filter(|f| f.is_exactly(&raw mut ffi::PyFunction_Type))
        else {
            return Lookup::Unsupported(format!(
                "`{symbol}` is a {} around something other than a plain function",
                kind.as_str()
            ));
        };
        let (function, scope) = match self.context_manager(function, item) {
            Ok(Some(wrapped)) => (wrapped, true),
            Ok(None) => (function, false),
            Err(lookup) => return lookup,
        };
        // SAFETY: an exact function. Both return a stored field, borrowed, and the function keeps
        // it alive.
        let (code, function_globals) = unsafe {
            (
                Borrowed::new(ffi::PyFunction_GetCode(function.as_ptr())),
                Borrowed::new(ffi::PyFunction_GetGlobals(function.as_ptr())),
            )
        };
        let Some(code) = code else {
            return Lookup::Unsupported(format!("`{symbol}` has no code object"));
        };
        let physical_code = code.as_ptr() as usize;
        // Resolve only our registered physical generations back to the retained original.
        // SAFETY: Pass::run holds the GIL throughout this bounded native walk.
        let original =
            crate::rewrites::original(unsafe { Python::assume_attached() }, code.as_ptr() as usize);
        // SAFETY: the GIL is held by the discovery pass, and original owns the reference.
        let code = original
            .as_ref()
            .and_then(|c| unsafe { Borrowed::new(c.as_ptr()) })
            .unwrap_or(code);
        let Some(facts) = identity::code_declaration(code) else {
            return Lookup::Unsupported(format!("`{symbol}` has no plain code object"));
        };
        let Some(qualname) = facts.qualname else {
            return Lookup::Unsupported(format!("`{symbol}` has a qualified name it can't read"));
        };
        // `<locals>`, `<lambda>` and the like: no target can spell these. A wrapper usually comes
        // from another module, so this goes before the module check.
        if qualname.contains('<') {
            let detail = if qualname.ends_with("<lambda>") {
                ("lambda", "A lambda has no matching function declaration.")
            } else {
                (
                    "nested_function",
                    "The running code belongs to an inner function, often a decorator's wrapper, \
                     not the declared name.",
                )
            };
            return Lookup::RefusedTarget(format!("`{symbol}` holds `{qualname}`"), detail);
        }
        if !function_globals.is_some_and(|own| std::ptr::eq(own.as_ptr(), globals.as_ptr())) {
            return Lookup::Ambiguous(format!(
                "`{symbol}` is a function declared in another module; target that module"
            ));
        }
        if qualname != symbol {
            return Lookup::Ambiguous(format!(
                "`{symbol}` is the function declared as `{qualname}`; target that name"
            ));
        }
        if facts.flags & ffi::CO_ITERABLE_COROUTINE != 0 {
            return Lookup::Unsupported(format!(
                "`{symbol}` is a generator-based coroutine (`types.coroutine`), which this \
                 release doesn't capture"
            ));
        }
        if !self.coroutines && facts.flags & SUSPENDING != 0 {
            return Lookup::Unsupported(format!(
                "`{symbol}` is an async function or a generator, which only the lifecycle engine \
                 captures"
            ));
        }
        if facts.version == 0 {
            return Lookup::Unsupported(format!(
                "CPython ran out of code versions, so `{symbol}` can't be told from other code"
            ));
        }
        // Copying a function's names is work the dictionary scans don't count, so each slot is
        // charged too, before anything is copied. Each copy is bounded by `MAX_CODE_TEXT_BYTES`.
        if facts.slots > self.limit {
            return Lookup::Unsupported(format!(
                "`{symbol}` has {} parameter and local slots, more than one discovery pass may \
                 inspect ({})",
                facts.slots, self.limit
            ));
        }
        let Some(left) = self.left.checked_sub(facts.slots) else {
            return Lookup::Deferred;
        };
        self.left = left;
        let Some(names) = identity::binding_names(self.layout, code) else {
            return Lookup::Unsupported(format!("`{symbol}` has a parameter layout it can't read"));
        };
        Lookup::Function(Box::new(FunctionFacts {
            kind,
            qualname,
            filename: facts.filename,
            first_line: facts.first_line,
            flags: facts.flags,
            names,
            code: (code.as_ptr() as usize, facts.version),
            function: function.as_ptr() as usize,
            physical_code,
            scope,
        }))
    }

    /// The generator function a verified `contextlib` wrapper wraps, `None` for a function that
    /// isn't one of those wrappers, or the refusal for one that only looks like it. A name or a
    /// `yield` proves nothing: the wrapper must run `contextlib`'s own `helper` code with
    /// `contextlib`'s globals, close over one generator function of the matching kind, and
    /// `contextlib`'s driver classes must still declare their own enter and exit methods.
    ///
    /// A target bound through a wrapper also depends on what verifying `contextlib` read, and on
    /// the wrapped function, whose `__code__` can be replaced through `__wrapped__`.
    fn context_manager<'py>(
        &mut self,
        function: Borrowed<'py>,
        item: Item<'_>,
    ) -> Result<Option<Borrowed<'py>>, Lookup> {
        let symbol = item.symbol;
        // SAFETY: an exact function. Each returns a stored field, borrowed, which the function
        // keeps alive. The closure is null for a function with no free variables.
        let (code, globals, closure) = unsafe {
            (
                Borrowed::new(ffi::PyFunction_GetCode(function.as_ptr())),
                Borrowed::new(ffi::PyFunction_GetGlobals(function.as_ptr())),
                Borrowed::new(ffi::PyFunction_GetClosure(function.as_ptr())),
            )
        };
        let qualname = code
            .and_then(identity::code_declaration)
            .and_then(|facts| facts.qualname);
        let is_async = match qualname.as_deref() {
            Some(HELPER) => false,
            Some(ASYNC_HELPER) => true,
            _ => return Ok(None),
        };
        let refusal = |why: &str| {
            Lookup::Unsupported(format!(
                "`{symbol}` looks like a `contextlib` context manager, but {why}; only the \
                 standard library's own wrapper is bound"
            ))
        };
        let library = self.contextlib();
        self.depend_on_library(item);
        if !matches!(library, Ok(Some(_))) {
            if let Some(dependencies) = self.read.as_mut().and_then(|r| r.get_mut(item.index)) {
                dependencies.library_failed = true;
            }
        }
        let Some(library) = library? else {
            return Err(refusal("this process's `contextlib` can't be verified"));
        };
        let expected = if is_async {
            library.async_helper
        } else {
            library.helper
        };
        if code.map(|code| code.as_ptr() as usize) != Some(expected)
            || globals.map(|globals| globals.as_ptr() as usize) != Some(library.globals)
        {
            return Err(refusal("its wrapper isn't `contextlib`'s"));
        }
        let wrapped = closure
            .filter(|closure| closure.is_exact_tuple())
            // SAFETY: an exact tuple. `helper` has one free variable, the wrapped function.
            .filter(|closure| unsafe { ffi::PyTuple_GET_SIZE(closure.as_ptr()) } == 1)
            // SAFETY: an exact tuple with one item, which it owns.
            .and_then(|closure| unsafe {
                Borrowed::new(ffi::PyTuple_GET_ITEM(closure.as_ptr(), 0))
            })
            .and_then(super::layout::cell_content)
            .filter(|wrapped| wrapped.is_exactly(&raw mut ffi::PyFunction_Type));
        let Some(wrapped) = wrapped else {
            return Err(refusal("it doesn't wrap a plain function"));
        };
        // Watched before the check below can refuse it, like the target's own function.
        self.depend(&[item], wrapped.as_ptr() as usize, Watched::Function);
        // SAFETY: an exact function, whose code it keeps alive.
        let flags = unsafe { Borrowed::new(ffi::PyFunction_GetCode(wrapped.as_ptr())) }
            .and_then(identity::code_declaration)
            .map(|facts| facts.flags);
        let wanted = if is_async {
            ffi::CO_ASYNC_GENERATOR
        } else {
            ffi::CO_GENERATOR
        };
        if !flags.is_some_and(|flags| flags & SUSPENDING == wanted) {
            return Err(refusal("it doesn't wrap a generator of the matching kind"));
        }
        Ok(Some(wrapped))
    }

    /// Finds `contextlib` among the loaded modules and checks the parts a wrapper is compared
    /// with. An error is a pass that ran out of budget, which a later pass can retry.
    fn contextlib(&mut self) -> Result<Option<ContextLib>, Lookup> {
        if let Some(known) = self.contextlib {
            return Ok(known);
        }
        let found = self.find_contextlib();
        if let Err(Lookup::Deferred) = found {
            return Err(Lookup::Deferred);
        }
        let known = found.ok().flatten();
        self.contextlib = Some(known);
        Ok(known)
    }

    fn find_contextlib(&mut self) -> Result<Option<ContextLib>, Lookup> {
        // SAFETY: this pass's registry scan found the module under the same GIL hold, no Python
        // has run since, and `sys.modules` keeps it alive.
        let module = self
            .library
            .and_then(|module| unsafe { Borrowed::new(module as *mut ffi::PyObject) });
        let Some(module) = module.filter(|module| module.is_exactly(&raw mut ffi::PyModule_Type))
        else {
            return Ok(None);
        };
        // SAFETY: an exact module. This returns its stored dictionary, borrowed.
        let namespace = unsafe { Borrowed::new(ffi::PyModule_GetDict(module.as_ptr())) };
        let Some(namespace) = namespace.filter(|namespace| namespace.is_exact_dict()) else {
            return Ok(None);
        };
        let names = [
            "contextmanager",
            "asynccontextmanager",
            "_GeneratorContextManager",
            "_AsyncGeneratorContextManager",
        ];
        self.read_library_names(namespace, &names);
        let found = self.scan(namespace, &names)?;
        if found.custom_key {
            return Ok(None);
        }
        let value = |index: usize| found.values.get(index).copied().flatten();
        let (Some(sync), Some(asynchronous), Some(driver), Some(async_driver)) =
            (value(0), value(1), value(2), value(3))
        else {
            return Ok(None);
        };
        for decorator in [sync, asynchronous] {
            if decorator.is_exactly(&raw mut ffi::PyFunction_Type) {
                self.library_read
                    .add(decorator.as_ptr() as usize, Watched::Function);
            }
        }
        let helper = decorator_helper(sync, namespace, HELPER);
        let async_helper = decorator_helper(asynchronous, namespace, ASYNC_HELPER);
        let (Some(helper), Some(async_helper)) = (helper, async_helper) else {
            return Ok(None);
        };
        // The file `contextmanager` itself was compiled from. A driver method whose code was
        // replaced carries another file or another qualified name.
        // SAFETY: an exact function, checked by `decorator_helper`, whose code it keeps alive.
        let source = unsafe { Borrowed::new(ffi::PyFunction_GetCode(sync.as_ptr())) }
            .and_then(identity::code_declaration)
            .and_then(|facts| facts.filename);
        let Some(source) = source else {
            return Ok(None);
        };
        let genuine = self.declares(
            driver,
            namespace,
            "_GeneratorContextManager",
            &["__enter__", "__exit__"],
            &source,
        )?;
        let async_genuine = self.declares(
            async_driver,
            namespace,
            "_AsyncGeneratorContextManager",
            &["__aenter__", "__aexit__"],
            &source,
        )?;
        if !(genuine && async_genuine) {
            return Ok(None);
        }
        Ok(Some(ContextLib {
            globals: namespace.as_ptr() as usize,
            helper,
            async_helper,
        }))
    }

    /// Whether a class declares each name itself, as a plain function of this module whose
    /// code still says it is that method, compiled from `source`.
    fn declares(
        &mut self,
        class: Borrowed<'_>,
        globals: Borrowed<'_>,
        owner: &str,
        names: &[&str],
        source: &str,
    ) -> Result<bool, Lookup> {
        let Ok((class, namespace)) = class_namespace(class) else {
            return Ok(false);
        };
        if types::is_heap_type(class) {
            self.library_read.add(class as usize, Watched::Type);
            self.library_read
                .add(namespace.as_ptr() as usize, Watched::Dict);
        }
        self.read_library_names(namespace, names);
        let found = self.scan(namespace, names)?;
        if found.custom_key {
            return Ok(false);
        }
        for (name, value) in names.iter().zip(&found.values) {
            let Some(value) = value.filter(|value| module_function(*value, globals)) else {
                return Ok(false);
            };
            self.library_read
                .add(value.as_ptr() as usize, Watched::Function);
            // SAFETY: an exact function, just checked, whose code it keeps alive.
            let Some(code) = (unsafe { Borrowed::new(ffi::PyFunction_GetCode(value.as_ptr())) })
            else {
                return Ok(false);
            };
            let genuine = identity::code_declaration(code).is_some_and(|facts| {
                facts.qualname.as_deref() == Some(&format!("{owner}.{name}"))
                    && facts.filename.as_deref() == Some(source)
            });
            if !genuine {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Scans a namespace for these names, or says why it couldn't.
    fn scan<'py>(
        &mut self,
        namespace: Borrowed<'py>,
        names: &[&str],
    ) -> Result<Found<'py>, Lookup> {
        let size = dict::scan_length(namespace);
        if size > self.limit {
            return Err(Lookup::Unsupported(format!(
                "a namespace on the way has {size} entries, more than one discovery pass may \
                 scan ({})",
                self.limit
            )));
        }
        dict::scan_names(namespace, names, &mut self.left).map_err(|stop| match stop {
            ScanStop::OverBudget => Lookup::Deferred,
            ScanStop::Fault => Lookup::Unsupported("a namespace couldn't be read".to_owned()),
        })
    }

    fn set(&mut self, index: usize, lookup: Lookup) {
        if let Some(slot) = self.out.get_mut(index) {
            *slot = lookup;
        }
    }

    fn set_all(&mut self, items: &[Item<'_>], lookup: &Lookup) {
        for item in items {
            self.set(item.index, lookup.clone());
        }
    }
}

/// An exact function whose globals are this module's dictionary.
fn module_function(value: Borrowed<'_>, globals: Borrowed<'_>) -> bool {
    value.is_exactly(&raw mut ffi::PyFunction_Type)
        // SAFETY: an exact function. This returns its stored globals, borrowed.
        && unsafe { Borrowed::new(ffi::PyFunction_GetGlobals(value.as_ptr())) }
            .is_some_and(|own| std::ptr::eq(own.as_ptr(), globals.as_ptr()))
}

/// The address of the one nested code object named `qualname` among a decorator's constants.
/// The decorator must be a plain function of the module whose globals these are.
fn decorator_helper(
    decorator: Borrowed<'_>,
    globals: Borrowed<'_>,
    qualname: &str,
) -> Option<usize> {
    if !module_function(decorator, globals) {
        return None;
    }
    // SAFETY: an exact function, whose code it keeps alive.
    let code = unsafe { Borrowed::new(ffi::PyFunction_GetCode(decorator.as_ptr())) }?;
    let consts = super::layout::code_consts(code)?;
    // SAFETY: an exact tuple.
    let size = usize::try_from(unsafe { ffi::PyTuple_GET_SIZE(consts.as_ptr()) }).ok()?;
    if size > MAX_CONSTS {
        return None;
    }
    let mut helper = None;
    for index in 0..size {
        let index = ffi::Py_ssize_t::try_from(index).ok()?;
        // SAFETY: an exact tuple and an index in range. The tuple owns its items.
        let Some(item) = (unsafe { Borrowed::new(ffi::PyTuple_GET_ITEM(consts.as_ptr(), index)) })
        else {
            continue;
        };
        let named = identity::code_declaration(item)
            .and_then(|facts| facts.qualname)
            .is_some_and(|name| name == qualname);
        if named && helper.replace(item.as_ptr() as usize).is_some() {
            return None;
        }
    }
    helper
}

struct Metaclass<'py> {
    members: Vec<Option<Borrowed<'py>>>,
    fallback: bool,
}

fn checked_mro<'py>(class: *mut ffi::PyTypeObject) -> Result<types::Mro<'py>, Lookup> {
    let mro = types::mro(class)
        .ok_or_else(|| Lookup::Unsupported("a class has an unreadable MRO".into()))?;
    if mro.len() == 0 {
        return Err(Lookup::Unsupported("a class has an empty MRO".into()));
    }
    if mro.len() > MAX_BASES {
        return Err(Lookup::Unsupported(format!(
            "a class has more than {MAX_BASES} classes in its MRO"
        )));
    }
    Ok(mro)
}

fn has_descriptor_get(value: Borrowed<'_>) -> bool {
    // SAFETY: the value keeps its real type alive, and the slot is public.
    unsafe { (*value.type_ptr()).tp_descr_get.is_some() }
}

fn is_data_descriptor(value: Borrowed<'_>) -> bool {
    // SAFETY: as above. Only a descriptor with both slots wins over a class's own declaration.
    has_descriptor_get(value) && unsafe { (*value.type_ptr()).tp_descr_set.is_some() }
}

/// # Safety
///
/// The GIL is held, and something else keeps the object alive while `'py` lasts.
unsafe fn borrow<'py>(_py: Python<'py>, pointer: *mut ffi::PyObject) -> Option<Borrowed<'py>> {
    // SAFETY: as the caller promises.
    unsafe { Borrowed::new(pointer) }
}

/// A class and its own dictionary, or what the value is instead.
fn class_namespace<'py>(
    value: Borrowed<'py>,
) -> Result<(*mut ffi::PyTypeObject, Borrowed<'py>), String> {
    // SAFETY: reads flags from the value's real type.
    let is_type =
        unsafe { ffi::PyType_FastSubclass(value.type_ptr(), ffi::Py_TPFLAGS_TYPE_SUBCLASS) } != 0;
    if !is_type {
        return Err(format!("{}, not a class", type_name(value)));
    }
    let class = value.as_ptr().cast::<ffi::PyTypeObject>();
    if !types::is_heap_type(class) {
        return Err("a builtin type, not a Python class".to_owned());
    }
    // The next namespace pass proves lookup slots, MRO order and descriptor precedence for all
    // requested members together. Merely having a custom metaclass is not a refusal.
    types::class_dict(class)
        .map(|namespace| (class, namespace))
        .ok_or_else(|| "a class with no plain dict".to_owned())
}

/// The exact Python function a target's value is, or that the static or class method it is
/// wraps, by the same reads [`Pass::function`] makes. Anything else, such as a callable object or
/// another wrapper, has no code to assign, and `None`.
fn plain_function<'py>(value: Borrowed<'py>, in_class: bool) -> Option<Borrowed<'py>> {
    let function = if value.is_exactly(&raw mut ffi::PyFunction_Type) {
        Some(value)
    } else if value.is_exactly(&raw mut PyStaticMethod_Type) {
        wrapped_callable(value, &raw mut PyStaticMethod_Type)
    } else if in_class && value.is_exactly(&raw mut PyClassMethod_Type) {
        wrapped_callable(value, &raw mut PyClassMethod_Type)
    } else {
        None
    };
    function.filter(|f| f.is_exactly(&raw mut ffi::PyFunction_Type))
}

/// What a static or class method wraps, read at the offset CPython's own member table gives for
/// `__func__`. The table is static data in the type struct, so nothing patched into the type's
/// dictionary reaches it.
fn wrapped_callable<'py>(
    value: Borrowed<'py>,
    wrapper: *mut ffi::PyTypeObject,
) -> Option<Borrowed<'py>> {
    // SAFETY: a static builtin type, and these fields are in the public struct.
    let (mut entry, size) = unsafe { ((*wrapper).tp_members, (*wrapper).tp_basicsize) };
    if entry.is_null() {
        return None;
    }
    for _ in 0..MAX_MEMBERS {
        // SAFETY: a static member table ends in an entry with no name, and this stops there.
        let member = unsafe { &*entry };
        if member.name.is_null() {
            return None;
        }
        // SAFETY: a member's name is a static C string.
        let named = unsafe { std::ffi::CStr::from_ptr(member.name) } == c"__func__";
        if named {
            let offset = usize::try_from(member.offset).ok()?;
            let fits = offset
                .checked_add(size_of::<*mut ffi::PyObject>())
                .zip(usize::try_from(size).ok())
                .is_some_and(|(end, size)| end <= size);
            if member.type_code != T_OBJECT || !fits {
                return None;
            }
            // SAFETY: an exact instance of this type, and the table says it stores an object
            // pointer at this offset, inside the instance. The wrapper keeps that object alive.
            return unsafe {
                let field = value.as_ptr().cast::<u8>().add(offset);
                Borrowed::new(*field.cast::<*mut ffi::PyObject>())
            };
        }
        // SAFETY: this entry had a name, so it isn't the last.
        entry = unsafe { entry.add(1) };
    }
    None
}

/// `a` or `an` and the value's type name, bounded, for a detail.
fn type_name(value: Borrowed<'_>) -> String {
    let name = c_name(value.type_ptr());
    let article = match name.chars().next() {
        Some('a' | 'e' | 'i' | 'o' | 'u' | 'A' | 'E' | 'I' | 'O' | 'U') => "an",
        _ => "a",
    };
    format!("{article} `{name}`")
}

/// A class's qualified name for a detail. A builtin has only its C name.
fn class_name(class: *mut ffi::PyTypeObject) -> String {
    if types::is_heap_type(class) {
        if let Some(qualname) = types::heap_qualname(class) {
            let mut out = String::new();
            if let struct_capture_core::StringRead::Utf8(text) =
                super::text::read_str(qualname, MAX_NAME_BYTES, &mut out)
            {
                return text.to_owned();
            }
        }
    }
    c_name(class)
}

/// `tp_name`, up to [`MAX_NAME_BYTES`]. For a builtin it is static, and for a class it points into
/// the class's own name, which the class keeps for as long as it lives.
fn c_name(ty: *mut ffi::PyTypeObject) -> String {
    // SAFETY: a live type, and `tp_name` is in the public struct.
    let name: *const c_char = unsafe { (*ty).tp_name };
    if name.is_null() {
        return String::from("?");
    }
    let mut bytes = Vec::new();
    for offset in 0..MAX_NAME_BYTES {
        // SAFETY: a C string, read one byte at a time up to its terminator or the bound.
        let byte = unsafe { *name.add(offset) };
        if byte == 0 {
            break;
        }
        bytes.push(byte.to_ne_bytes()[0]);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The installed physical code of each of these proven original identities, in order: `None`
/// for one the look didn't find as that generation. Read in one look under [`proof_budget`], so
/// targets discovery selected one by one are found together however many large modules they
/// span; a fixed budget left the later ones, and the rewritten code they run, without hooks.
pub fn physical_codes(
    py: Python<'_>,
    layout: VerifiedLayout,
    targets: &[Target<'_>],
    expected: &[(usize, u32)],
) -> Vec<Option<Py<PyAny>>> {
    resolve_with_coroutines(layout, py, targets, proof_budget(targets), true)
        .iter()
        .zip(expected)
        .map(|(lookup, expected)| {
            let Lookup::Function(facts) = lookup else {
                return None;
            };
            if facts.code != *expected {
                return None;
            }
            // SAFETY: discovery just obtained the live exact function's code under this GIL;
            // no Python ran before taking this owned reference.
            Some(
                unsafe { Bound::from_borrowed_ptr(py, facts.physical_code as *mut ffi::PyObject) }
                    .unbind(),
            )
        })
        .collect()
}
