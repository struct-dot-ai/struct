"""Require an explicit review of each CPython item the adapter uses."""

import re
from pathlib import Path

PACKAGE = Path(__file__).resolve().parents[1]
ADAPTER = PACKAGE / "native" / "src" / "cpython"
# Native reads outside the adapter that run inside hooks (the policy and trace-context reads, whose
# proofs run Python), held to the same audit for every CPython item they name.
READS = [
    PACKAGE / "native" / "src" / name
    for name in ("policy_native.rs", "context_native.rs", "host_interrupt.rs", "span_context.rs")
]
# Calls the forbidden-call check allows in a read file, only inside the named functions, which run
# at arm time (beside the Python proof) and never in a hook.
ARM_ONLY = {("policy_native.rs", "build"): {"PyObject_GetAttr"}}
# Each supported CPython version's table of private shapes and numbers (`v312.rs`, ...).
VERSION_TABLE = re.compile(r"v3\d+\.rs")
# Keep the audited API list with the qualification tests. Before adding an item,
# check whether it can run user code or handle signals on the capture path.
AUDITED_NAMES = frozenset(
    """
    CO_ASYNC_GENERATOR CO_COROUTINE CO_GENERATOR CO_ITERABLE_COROUTINE CO_OPTIMIZED CO_VARARGS
    CO_VARKEYWORDS METH_NOARGS PyASCIIObject PyBaseExceptionObject PyBool_Type PyBytesObject
    PyBytes_Size PyBytes_Type PyCFunction_GetFlags PyCFunction_GetFunction PyCFunction_GetSelf
    PyCFunction_Type PyCellObject PyCell_Type PyClassMethod_Type PyCodeObject PyCode_Addr2Line
    PyCode_GetCode PyCode_Type PyCompactUnicodeObject PyContextVar_CheckExact PyContextVar_Get
    PyContextVar_New PyContextVar_Reset PyContextVar_Set PyDictObject PyDictOrValues
    PyDict_AddWatcher PyDict_Check PyDict_ClearWatcher PyDict_DelItemString PyDict_New
    PyDict_Next PyDict_SetItemString PyDict_Type PyDict_Unwatch PyDict_Watch PyErr_Clear
    PyErr_GetHandledException PyErr_GetRaisedException PyErr_Occurred PyErr_SetRaisedException
    PyEval_GetFrame PyExc_BaseException PyExc_RuntimeError PyException_GetCause
    PyException_GetContext PyException_GetTraceback PyException_SetContext PyFloat_AS_DOUBLE
    PyFloat_Type PyFrameObject PyFrame_GetCode PyFrame_GetGenerator PyFrame_GetLineNumber
    PyFrame_Type PyFunctionObject PyFunction_AddWatcher PyFunction_GetClosure
    PyFunction_GetCode PyFunction_GetGlobals PyFunction_Type PyHeapTypeObject
    PyImport_GetModuleDict PyList_GET_ITEM PyList_GET_SIZE PyList_Type
    PyLong_AsLongLongAndOverflow PyLong_AsNativeBytes
    PyLong_AsUnsignedLong PyLong_AsUnsignedLongLong PyLong_Type PyMemberDef PyMemberDescrObject
    PyMemberDescr_Type PyMethodDescrObject PyMethodDescr_Type PyMethod_Function PyMethod_Type
    PyModule_Check PyModule_GetDict PyModule_Type PyObject PyObject_GenericGetAttr
    PyObject_GenericGetDict PyObject_GetAttr PyObject_IsTrue PyObject_SetAttrString
    PyStaticMethod_Type PyThreadState_GetDict PyThread_get_thread_ident PyTraceBack_Type
    PyTracebackObject PyTuple_GET_ITEM PyTuple_GET_SIZE PyTuple_New PyTuple_Type PyTypeObject
    PyType_AddWatcher PyType_Check PyType_ClearWatcher PyType_FastSubclass PyType_FromSpec
    PyType_GetDict PyType_GetFlags PyType_GetSlot PyType_HasFeature PyType_IsSubtype
    PyType_Slot PyType_Spec PyType_Type PyType_Unwatch PyType_Watch PyUnicodeObject
    PyUnicode_1BYTE_KIND PyUnicode_2BYTE_KIND PyUnicode_4BYTE_KIND PyUnicode_AsUTF8AndSize
    PyUnicode_Compare PyUnicode_CompareWithASCIIString PyUnicode_DATA PyUnicode_FromString
    PyUnicode_GET_LENGTH PyUnicode_GetLength PyUnicode_IS_ASCII PyUnicode_KIND PyUnicode_Type
    PyVarObject PyWeakref_GetObject PyWeakref_NewRef PyWrapperDescrObject PyWrapperDescr_Type
    Py_ASNATIVEBYTES_LITTLE_ENDIAN Py_ASNATIVEBYTES_REJECT_NEGATIVE
    Py_ASNATIVEBYTES_UNSIGNED_BUFFER Py_AUDIT_READ Py_AddPendingCall Py_DECREF Py_False
    Py_INCREF Py_IsFinalizing Py_None Py_RELATIVE_OFFSET Py_TPFLAGS_BASE_EXC_SUBCLASS
    Py_TPFLAGS_DEFAULT Py_TPFLAGS_HAVE_GC Py_TPFLAGS_HEAPTYPE Py_TPFLAGS_MANAGED_DICT
    Py_TPFLAGS_TYPE_SUBCLASS Py_TPFLAGS_VALID_VERSION_TAG Py_TYPE Py_T_OBJECT_EX Py_True
    Py_Version Py_ssize_t Py_tp_getattro Py_tp_members Py_tp_traverse _PyLong_AsByteArray
    _PyStackRef _Py_IsFinalizing _Py_T_OBJECT getattrofunc traverseproc visitproc
    """.split()
)


def code_lines(source: Path) -> str:
    return "\n".join(
        line for line in source.read_text().splitlines() if not line.lstrip().startswith("//")
    )


def test_every_cpython_item_the_adapter_names_is_audited():
    named = set()
    for source in [*ADAPTER.rglob("*.rs"), *READS]:
        text = code_lines(source)
        named.update(re.findall(r"(?<!std::)\bffi::([A-Za-z_][A-Za-z0-9_]*)", text))
        # Functions PyO3 doesn't declare, which `layout.rs` declares itself.
        declared = r"^\s*(?:pub(?:\(\w+\))?\s+)?(?:unsafe\s+|safe\s+)?fn\s+(_?Py[A-Za-z0-9_]*)\("
        named.update(re.findall(declared, text, re.MULTILINE))
        statics = r"^\s*(?:pub(?:\(\w+\))?\s+)?static\s+mut\s+(_?Py[A-Za-z0-9_]*)\s*:"
        named.update(re.findall(statics, text, re.MULTILINE))
    assert named, "the adapter names no CPython items, so this test is looking in the wrong place"

    assert sorted(named - AUDITED_NAMES) == []


def test_nothing_that_can_check_signals_or_run_getters_is_called():
    # Each of these can reach `PyErr_CheckSignals` or customer code, directly or through a format.
    forbidden = re.compile(
        r"\b(PyObject_(Repr|Str|GetAttr|GetAttrString|GetItem|RichCompare|Hash|IsInstance)"
        r"|PyFrame_GetVar|PyFrame_GetVarString|PyErr_Format|PyErr_CheckSignals|PyDict_GetItem\w*"
        r"|PyUnicode_FromFormat\w*|_PyType_Lookup)\b"
    )
    offenders = {}
    for source in [*ADAPTER.rglob("*.rs"), *READS]:
        text = code_lines(source)
        for match in forbidden.finditer(text):
            functions = re.findall(r"\bfn\s+(\w+)", text[: match.start()])
            within = functions[-1] if functions else None
            if match.group(0) not in ARM_ONLY.get((source.name, within), set()):
                offenders[f"{source.name}:{within}"] = match.group(0)
    assert offenders == {}


def test_only_the_layout_file_and_version_tables_read_private_layouts():
    private = re.compile(
        r"dk_nentries|dk_kind|DictKeysHeader|UnicodeEntry|\.sub\(3\)|ma_keys"
        r"|CodeHeader|FrameHeader|InterpreterFrame|localsplus|co_localsplus"
    )
    offenders = [
        source.name
        for source in ADAPTER.rglob("*.rs")
        if source.name != "layout.rs"
        and not VERSION_TABLE.fullmatch(source.name)
        and private.search(source.read_text())
    ]
    assert offenders == []
