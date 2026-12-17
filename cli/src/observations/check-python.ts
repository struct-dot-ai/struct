import { spawnSync } from 'node:child_process';
import { accessSync, constants, realpathSync, statSync } from 'node:fs';
import { delimiter, dirname, isAbsolute, relative, resolve, sep } from 'node:path';
import type { Candidate, Finding } from './check-types.js';

// Compile source into CPython code objects without importing the application or
// invoking its functions. This tests binding only, never runtime value availability.
// A nested field may be blocked even when present (e.g. Pydantic __getattr__).
const ANALYZE = String.raw`
import ast, dis, hashlib, json, re, sys, types
from pathlib import Path
from functools import lru_cache

root = Path(sys.argv[1]).resolve()

class Unknown(Exception):
    pass

@lru_cache(maxsize=8)
def module_code(module):
    # Cache failed reads and parses too, without retaining tracebacks or source.
    # Selection and capture checks still run separately for each definition.
    try:
        return read_module(module)
    except Unknown as error:
        return str(error)
    except (ValueError, OSError, SyntaxError, RecursionError, OverflowError):
        return "source_unavailable"

def read_module(module):
    # --root is the import root. Never follow a symlink into a different tree.
    path = root
    parts = module.split(".")
    for index, part in enumerate(parts):
        if not part.isidentifier():
            raise Unknown("invalid_module")
        path = path / part
        if path.is_symlink():
            raise Unknown("symlink")
        if index < len(parts) - 1:
            # Python selects a regular package before a sibling .py module,
            # but selects the .py module before a namespace directory.
            init = path / "__init__.py"
            sibling = path.with_suffix(".py")
            if init.is_symlink() or sibling.is_symlink():
                raise Unknown("symlink")
            if not init.is_file() and sibling.is_file():
                raise Unknown("ambiguous_module")
    files = []
    for file in (path.with_suffix(".py"), path / "__init__.py"):
        if file.is_symlink():
            raise Unknown("symlink")
        if file.is_file():
            files.append(file)
    if len(files) != 1:
        raise Unknown("ambiguous_module" if files else "module_not_found")
    file = files[0]
    with file.open("rb") as f:
        data = f.read(8 * 1024 * 1024 + 1)
    if len(data) > 8 * 1024 * 1024:
        raise Unknown("source_too_large")
    # Decode explicitly. A coding cookie must not load a codec from the project.
    source = data.decode("utf-8-sig")
    digest = "sha256:" + hashlib.sha256(data).hexdigest()
    return file.relative_to(root).as_posix(), ast.parse(source), compile(source, "<source>", "exec"), digest

def dotted(node):
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        return dotted(node.value) + "." + node.attr
    return ""

@lru_cache(maxsize=8)
def mutations(tree):
    # Look outside the declaring class too. Worker.run = replacement does
    # not change the class body's STORE_NAME or its nested code objects.
    names = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and isinstance(node.ctx, (ast.Store, ast.Del)):
            names.add(dotted(node))
        elif isinstance(node, ast.Call) and dotted(node.func) in ("setattr", "delattr") and len(node.args) >= 2:
            key = node.args[1]
            name = key.value if isinstance(key, ast.Constant) and isinstance(key.value, str) else "*"
            names.add(dotted(node.args[0]) + "." + name)
    return names

@lru_cache(maxsize=64)
def writes(code):
    names = {}
    for ins in dis.get_instructions(code):
        if ins.opname in ("STORE_NAME", "STORE_GLOBAL", "DELETE_NAME", "DELETE_GLOBAL"):
            names.setdefault(ins.argval, []).append(ins.opname)
        elif ins.opname == "IMPORT_STAR" or ins.argrepr == "INTRINSIC_IMPORT_STAR":
            names["*"] = True
    return names

def inert_value(value):
    # Class statements evaluate defaults, arguments and some annotations
    # before the class exists. Calls and overloaded operators are not inert.
    if value is None or isinstance(value, (ast.Name, ast.Constant)):
        return True
    if isinstance(value, (ast.Tuple, ast.List)):
        return all(inert_value(x) for x in value.elts)
    if isinstance(value, ast.Dict):
        return all(isinstance(k, ast.Constant) for k in value.keys) and all(map(inert_value, value.values))
    return (isinstance(value, ast.UnaryOp) and isinstance(value.op, (ast.USub, ast.UAdd))
            and isinstance(value.operand, ast.Constant))

def inert_signature(fn):
    args = fn.args
    params = [*args.posonlyargs, *args.args, *args.kwonlyargs, args.vararg, args.kwarg]
    return (not getattr(fn, "type_params", None) and inert_value(fn.returns)
            and all(inert_value(p.annotation) for p in params if p)
            and all(map(inert_value, args.defaults)) and all(map(inert_value, args.kw_defaults)))

def inert_descriptor(value, module, bindings, local):
    # A descriptor can replace a sibling function via __set_name__. Trust only
    # a direct construction of a stable, local class without creation effects.
    if not isinstance(value, ast.Call) or not isinstance(value.func, ast.Name):
        return False
    if not all(map(inert_value, value.args)) or not all(
            kw.arg and inert_value(kw.value) for kw in value.keywords):
        return False
    name = value.func.id
    if name in local or bindings.get(name) != ["STORE_NAME"]:
        return False
    if any(m.startswith(name + ".") for m in mutations(module)):
        return False
    options = [n for n in module.body if isinstance(n, ast.ClassDef) and n.name == name]
    if len(options) != 1 or options[0].bases or options[0].keywords or options[0].decorator_list:
        return False
    for stmt in options[0].body:
        if isinstance(stmt, ast.Pass):
            continue
        if not isinstance(stmt, ast.FunctionDef) or stmt.decorator_list or not inert_signature(stmt):
            return False
        if stmt.name in ("__new__", "__init__", "__set_name__") and not all(
                isinstance(s, ast.Pass) for s in stmt.body):
            return False
    return True

def inert_fields(node, module, bindings, local):
    for item in node.body:
        # A replacement class namespace object can run arbitrary hooks even
        # for a plain annotation (e.g. __annotations__.__setitem__).
        if getattr(item, "name", None) in ("__annotations__", "__annotate__", "__slots__"):
            return False
        if isinstance(item, ast.Pass) or (isinstance(item, ast.Expr) and isinstance(item.value, ast.Constant)):
            continue
        if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
            if not inert_signature(item):
                return False
            if any(isinstance(d, ast.Name) and d.id in local for d in item.decorator_list):
                raise Unknown("decorated_target")
            if any(not isinstance(d, ast.Name) or d.id in bindings
                   or d.id not in ("staticmethod", "classmethod", "property")
                   for d in item.decorator_list):
                return False
            continue
        if isinstance(item, ast.ClassDef) and not item.keywords and not item.bases and not item.decorator_list:
            if getattr(item, "type_params", None) or not inert_fields(item, module, bindings, local):
                return False
            continue
        if isinstance(item, ast.AnnAssign) and inert_value(item.annotation):
            targets = [item.target]
        elif isinstance(item, ast.Assign):
            targets = item.targets
        else:
            return False
        if any(not isinstance(t, ast.Name) or (t.id.startswith("__") and t.id.endswith("__"))
               for t in targets):
            return False
        value = item.value
        if value is None or isinstance(value, ast.Constant):
            continue
        if isinstance(value, ast.Name) and value.id == "property" and "property" not in bindings:
            continue
        if not inert_descriptor(value, module, bindings, local):
            return False
    return True

def ordinary_lookup(node, body, module, code, bindings, seen, meta=False):
    # Follow only unambiguous local bases. Their metaclasses or inherited
    # __init_subclass__ hooks can replace a method before discovery sees it.
    if node in seen or node.decorator_list or getattr(node, "type_params", None):
        return False
    if any(kw.arg != "metaclass" for kw in node.keywords):
        return False
    if meta and (not node.bases or any(not isinstance(s, ast.Pass) for s in node.body)):
        return False
    if not inert_fields(node, module, bindings, writes(body)):
        return False
    seen.add(node)
    for parent, is_meta in ([(base, meta) for base in node.bases]
                            + [(kw.value, True) for kw in node.keywords]):
        if not isinstance(parent, ast.Name):
            return False
        name = parent.id
        if name == ("type" if is_meta else "object"):
            if name in bindings:
                return False
            continue
        if bindings.get(name) != ["STORE_NAME"]:
            return False
        options = [n for n in module.body if isinstance(n, ast.ClassDef) and n.name == name]
        bodies = [v for v in code.co_consts if isinstance(v, types.CodeType) and v.co_name == name]
        if len(options) != 1 or len(bodies) != 1 or "__init_subclass__" in writes(bodies[0]):
            return False
        if not ordinary_lookup(options[0], bodies[0], module, code, bindings, seen.copy(), is_meta):
            return False
        if any(m.startswith(name + ".") and (is_meta or m.split(".")[1] in
               ("__init_subclass__", "__bases__", "*")) for m in mutations(module)):
            return False
    return True

def function_code(tree, code, symbol):
    module = tree
    globals_code = code
    bindings = writes(code)
    shadowed = set()
    parts = symbol.split(".")
    for index, name in enumerate(parts):
        last = index == len(parts) - 1
        kind = (ast.FunctionDef, ast.AsyncFunctionDef) if last else ast.ClassDef
        nodes = [n for n in tree.body if isinstance(n, kind) and n.name == name]
        if not nodes:
            raise Unknown("symbol_not_found")
        changes = mutations(tree)
        path = ".".join(parts[index:])
        if any(path + suffix in changes for suffix in (".__code__", ".__func__.__code__", ".*")):
            raise Unknown("dynamic_binding")
        for end in range(index + 1, len(parts)):
            owner = ".".join(parts[index:end])
            if owner + "." + parts[end] in changes or owner + ".*" in changes:
                raise Unknown("dynamic_binding")
        scope = writes(code) if index else bindings
        if "*" in scope or scope.get(name) != ["STORE_NAME"]:
            raise Unknown("dynamic_binding")
        matches = [v for v in code.co_consts if isinstance(v, types.CodeType) and v.co_name == name]
        if len(nodes) != 1 or len(matches) != 1:
            raise Unknown("dynamic_binding")
        # A nested class header can resolve bases in the enclosing class body.
        # Do not infer global identity for its bases in that case.
        if not last and ((index and (nodes[0].bases or nodes[0].keywords)) or
                         not ordinary_lookup(nodes[0], matches[0], module, globals_code, bindings, set())):
            raise Unknown("dynamic_binding")
        shadowed.update(scope)
        tree, code = nodes[0], matches[0]
        if len(tree.decorator_list) > 1:
            raise Unknown("decorated_target")
        for decorator in tree.decorator_list:
            if not (last and index and isinstance(decorator, ast.Name)
                    and decorator.id in ("staticmethod", "classmethod") and decorator.id not in shadowed):
                raise Unknown("decorated_target")
    return code

# Collect reads from every phase and predicates in outputs, including branches.
def reads(value):
    if isinstance(value, list):
        for item in value:
            yield from reads(item)
    elif isinstance(value, dict):
        for key, item in value.items():
            if key == "path":
                yield from expression(item)
            elif key != "literal":
                yield from reads(item)

def expression(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict) and "if" in value:
        yield from reads(value["if"])
        yield from expression(value["then"])
        yield from expression(value["else"])
    elif not isinstance(value, dict) or "literal" not in value:
        raise Unknown("unmodeled_read")

def phase_reads(phase):
    for capture in phase.get("capture", {}).values():
        yield from expression(capture["read"])
    yield from reads(phase.get("when"))
    for metric in phase.get("emit", {}).get("metrics", []):
        yield from reads(metric.get("when"))

def check(definition, location):
    target = definition["target"]
    result = module_code(target["module"])
    if isinstance(result, str):
        return "unknown", result
    file, tree, code, digest = result
    location["file"] = file
    code = function_code(tree, code, target["symbol"])
    # Same partition as the native CPython identity and selection adapters.
    count = code.co_argcount + code.co_kwonlyargcount + bool(code.co_flags & 4) + bool(code.co_flags & 8)
    parameters = code.co_varnames[:count]
    local_names = set(code.co_varnames + code.co_cellvars + code.co_freevars)
    # The subprocess has its own output limit. Bound repeated evidence before
    # writing it, keeping all parameters for the actual binding test below.
    shown = []
    size = 2
    for name in parameters:
        size += len(name.encode("utf-8")) + 2 + bool(shown)
        if len(shown) == 12 or size > 256:
            location["parametersTruncated"] = True
            break
        shown.append(name)
    location.update(line=code.co_firstlineno, parameters=shown)
    phases = [definition, *definition.get("on", [])]
    if "start" in definition:
        phases.append(definition["start"])
    if not any("at" in phase for phase in phases):
        raise Unknown("missing_point")
    uncertain = None
    for phase in phases:
        at = phase.get("at", {})
        if at.get("event") == "location" and at["location"]["source_digest"] != digest:
            return "incompatible", "source_digest_mismatch"
        if at and at["event"] not in ("enter", "return", "unwind"):
            uncertain = "source_proof_required"
        for read in phase_reads(phase):
            match = re.fullmatch(r"""(args|locals)\[(['"])(\w+)\2\](.*)""", read)
            if match:
                group, _, name, tail = match.groups()
                if name not in (parameters if group == "args" else local_names):
                    return "incompatible", "parameter_not_found"
                if tail:
                    uncertain = "field_requires_runtime"
            elif re.fullmatch(r"""start\[(['"])(\w+)\1\]""", read):
                continue
            elif read.startswith(("result.", "result[", "start[")):
                uncertain = "field_requires_runtime"
            elif read not in ("result", "duration_ns", "duration_s") and not read.startswith("exception."):
                uncertain = "unmodeled_read"
    if uncertain:
        return "unknown", uncertain
    return "compatible", "source_binding"

def finding(source):
    location = {}
    try:
        status, reason = check(json.loads(source), location)
    except Unknown as error:
        status, reason = "unknown", str(error)
    except (ValueError, TypeError, KeyError, AttributeError, OSError, SyntaxError, RecursionError):
        status, reason = "unknown", "source_unavailable"
    return dict(location, status=status, reason=reason)

json.dump([finding(source) for source in json.load(sys.stdin)], sys.stdout, ensure_ascii=False, separators=(",", ":"))
`;

function isFinding(value: unknown): value is Finding {
  if (!value || typeof value !== 'object') return false;
  const { status, reason, file, line, parameters, parametersTruncated } = value as Finding;
  const fields = ['status', 'reason', 'file', 'line', 'parameters', 'parametersTruncated'];
  if (parametersTruncated !== undefined && (parametersTruncated !== true || !parameters)) return false;
  if (Object.keys(value).some((key) => !fields.includes(key))) return false;
  if (typeof reason !== 'string' || !/^[a-z_]{1,64}$/.test(reason)) return false;
  if (file !== undefined && (typeof file !== 'string' || !/^[\p{ID_Continue}/]+\.py$/u.test(file)))
    return false;
  if (line !== undefined && (!Number.isSafeInteger(line) || line <= 0)) return false;
  if (
    parameters !== undefined &&
    (!Array.isArray(parameters) ||
      parameters.length > 12 ||
      Buffer.byteLength(JSON.stringify(parameters)) > 256 ||
      !parameters.every((p) => typeof p === 'string' && /^[\p{ID_Continue}]+$/u.test(p)))
  )
    return false;
  if (status === 'unknown') return true;
  if (!file || !line || !parameters) return false;
  return (
    (status === 'compatible' && reason === 'source_binding') ||
    (status === 'incompatible' &&
      ['parameter_not_found', 'source_digest_mismatch'].includes(reason))
  );
}

// checkRoot has already canonicalized the service root. Check both the search
// directory and the final executable, including virtualenv links. Do not ask
// spawn to repeat a PATH lookup or inherit Python configuration from the app.
function interpreter(root: string): string | undefined {
  function outside(path: string) {
    const rel = relative(root, path);
    return rel === '..' || rel.startsWith('..' + sep) || isAbsolute(rel);
  }
  const binary = process.platform === 'win32' ? 'python3.exe' : 'python3';
  for (const entry of (process.env.PATH ?? '').split(delimiter)) {
    if (!isAbsolute(entry) || !outside(entry)) continue;
    try {
      const directory = realpathSync.native(entry);
      if (!outside(directory)) continue;
      const executable = realpathSync.native(resolve(directory, binary));
      if (!outside(executable) || !statSync(executable).isFile()) continue;
      accessSync(executable, constants.X_OK);
      return executable;
    } catch {
      // Skip missing or inaccessible entries, as in a normal executable search.
    }
  }
}

export async function checkPython(root: string, candidates: Candidate[]): Promise<Finding[]> {
  if (!candidates.length) return [];
  const unknown = (reason: string): Finding[] =>
    candidates.map(() => ({ status: 'unknown', reason }));
  const executable = interpreter(root);
  if (!executable) return unknown('python_unavailable');
  const result = spawnSync(
    executable,
    ['-I', '-S', '-B', '-X', 'utf8', '-c', ANALYZE, resolve(root)],
    {
      cwd: dirname(process.execPath),
      env: {},
      input: JSON.stringify(candidates.map(({ source }) => source)),
      encoding: 'utf8',
      timeout: 15_000,
      maxBuffer: 8 * 1024 * 1024,
    }
  );
  if (result.error || result.status !== 0) {
    return unknown(
      (result.error as NodeJS.ErrnoException)?.code === 'ENOENT'
        ? 'python_unavailable'
        : 'python_analysis_failed'
    );
  }
  try {
    const output = JSON.parse(result.stdout);
    if (Array.isArray(output) && output.length === candidates.length && output.every(isFinding))
      return output;
  } catch {
    // A non-CPython executable or wrapper may not speak the analyzer protocol.
  }
  return unknown('python_analysis_failed');
}
