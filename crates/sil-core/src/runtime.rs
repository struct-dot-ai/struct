//! The runtimes SIL definitions are written for, and how each one names a target's module.
//!
//! A document's `runtime` is part of every one of its definitions' identity, so a definition for
//! Node never shares an artifact with the same definition for Python.

/// The runtime a definition is written for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Runtime {
    /// CPython. A target's module is a dotted import path, such as `acme.jobs`.
    Python,
    /// Node.js. A target's module is the package name and the file's path inside the package, such
    /// as `@acme/agent/src/planner.ts`.
    Node,
    /// Ruby. A target names a prepared app file and a direct instance method.
    Ruby,
    /// Go. A target names a package import path and a prepared package function.
    Go,
    Rust,
}

impl Runtime {
    /// Every runtime, in the order the schema lists them.
    pub const ALL: &'static [Runtime] = &[
        Runtime::Python,
        Runtime::Node,
        Runtime::Ruby,
        Runtime::Go,
        Runtime::Rust,
    ];

    /// The name a document's `runtime` and an artifact's `requirements.runtime` use.
    pub const fn as_str(self) -> &'static str {
        match self {
            Runtime::Python => "python",
            Runtime::Node => "node",
            Runtime::Ruby => "ruby",
            Runtime::Go => "go",
            Runtime::Rust => "rust",
        }
    }

    /// The runtime with this name, or `None` for any other text.
    pub fn parse(name: &str) -> Option<Self> {
        Runtime::ALL
            .iter()
            .copied()
            .find(|runtime| runtime.as_str() == name)
    }

    /// Whether `module` is a module name this runtime uses.
    pub(crate) fn names_module(self, module: &str) -> bool {
        match self {
            Runtime::Python => is_python_module(module),
            Runtime::Node => is_node_module(module),
            Runtime::Ruby => is_ruby_module(module),
            Runtime::Go => is_go_package(module),
            Runtime::Rust => crate::rust_profile::names_module(module),
        }
    }

    /// What a module name looks like on this runtime, for a diagnostic.
    pub(crate) const fn module_example(self) -> &'static str {
        match self {
            Runtime::Python => "a dotted import path, such as acme.jobs",
            Runtime::Node => {
                "the package name and the file's path inside the package, such as \
                 @acme/agent/src/planner.ts"
            }
            Runtime::Ruby => "an app-owned Ruby file, such as app/services/checkout.rb",
            Runtime::Go => "a Go package import path, such as acme.example/checkout/internal/order",
            Runtime::Rust => "a Rust crate path, such as acme_jobs::retry",
        }
    }
}

pub(crate) const GO_COMPLETION_ATTRIBUTE: &str = "observation.go.completion";

pub(crate) fn go_completion(event: &str) -> Option<&'static str> {
    match event {
        "return" => Some("return"),
        "unwind" => Some("error_return"),
        _ => None,
    }
}

fn is_go_package(name: &str) -> bool {
    let Some((host, path)) = name.split_once('/') else {
        return false;
    };
    host.contains('.')
        && host.split('.').all(|part| {
            !part.is_empty()
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
        && path.split('/').all(|part| {
            !part.is_empty()
                && !part.ends_with('.')
                && part.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'~' | b'+')
                })
        })
}

pub(crate) fn is_go_identifier(name: &str) -> bool {
    !matches!(
        name,
        "_" | "break"
            | "case"
            | "chan"
            | "const"
            | "continue"
            | "default"
            | "defer"
            | "else"
            | "fallthrough"
            | "for"
            | "func"
            | "go"
            | "goto"
            | "if"
            | "import"
            | "interface"
            | "map"
            | "package"
            | "range"
            | "return"
            | "select"
            | "struct"
            | "switch"
            | "type"
            | "var"
    ) && name
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_ruby_module(name: &str) -> bool {
    let Some(path) = name
        .strip_prefix("app/")
        .and_then(|path| path.strip_suffix(".rb"))
    else {
        return false;
    };
    name.len() <= 255
        && path.contains('/')
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

/// The source file extensions a Node target's module can end with.
const NODE_EXTENSIONS: [&str; 8] = ["js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts"];

/// A Python module: dotted identifiers, such as `acme.jobs`.
fn is_python_module(module: &str) -> bool {
    module.split('.').all(|part| {
        let mut characters = part.chars();
        characters
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
            && characters.all(|rest| rest.is_ascii_alphanumeric() || rest == '_')
    })
}

/// A Node module: a package name, optionally scoped, then at least one path segment, ending in a
/// JavaScript or TypeScript source file. `@acme/agent/src/planner.ts` and
/// `web/app/(shop)/[id]/page.tsx` are modules; `acme.jobs`, `@acme/agent` and
/// `agent/../planner.ts` aren't.
fn is_node_module(module: &str) -> bool {
    let mut parts = module.split('/');
    let package = match parts.next() {
        Some(scope) if scope.starts_with('@') => {
            is_package_part(&scope[1..]) && parts.next().is_some_and(is_package_part)
        }
        Some(name) => is_package_part(name),
        None => false,
    };
    let mut file = None;
    for part in parts {
        if !is_path_part(part) {
            return false;
        }
        file = Some(part);
    }
    package
        && file
            .and_then(|file| file.rsplit_once('.'))
            .is_some_and(|(stem, extension)| {
                !stem.is_empty() && NODE_EXTENSIONS.contains(&extension)
            })
}

/// One part of an npm package name: lowercase, starting with a letter or digit.
fn is_package_part(part: &str) -> bool {
    let mut characters = part.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && characters.all(|rest| {
            rest.is_ascii_lowercase()
                || rest.is_ascii_digit()
                || matches!(rest, '.' | '_' | '~' | '-')
        })
}

/// One folder or file name in a package. Brackets, parentheses, `@`, `+` and `$` appear in
/// framework route files, such as Next.js's `[id]`, `(group)` and `@slot`.
fn is_path_part(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(
                    character,
                    '.' | '_' | '~' | '-' | '(' | ')' | '[' | ']' | '@' | '+' | '$'
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for runtime in Runtime::ALL {
            assert_eq!(Runtime::parse(runtime.as_str()), Some(*runtime));
        }
        assert_eq!(Runtime::parse("Python"), None);
        assert_eq!(Runtime::parse("nodejs"), None);
        assert_eq!(Runtime::parse(""), None);
    }

    #[test]
    fn python_modules_are_dotted_identifiers() {
        for module in ["acme", "acme.jobs", "_private.mod_2", "A.B"] {
            assert!(Runtime::Python.names_module(module), "{module}");
            assert!(!Runtime::Node.names_module(module), "{module}");
        }
        for module in [
            "",
            "acme.",
            ".acme",
            "acme..jobs",
            "2acme",
            "acme-jobs",
            "acme/jobs.py",
        ] {
            assert!(!Runtime::Python.names_module(module), "{module}");
        }
    }

    #[test]
    fn node_modules_are_a_package_and_a_source_file_in_it() {
        for module in [
            "@acme/agent/src/planner.ts",
            "agent/index.js",
            "web/app/(shop)/[id]/page.tsx",
            "web/app/@modal/default.jsx",
            "site/routes/posts.$slug.tsx",
            "kit/src/routes/+page.mts",
            "lib.v2/dist/a.cjs",
        ] {
            assert!(Runtime::Node.names_module(module), "{module}");
            assert!(!Runtime::Python.names_module(module), "{module}");
        }
        for module in [
            "",
            "agent",
            "@acme/agent",
            "@acme/agent/",
            "agent/src/",
            "agent/src/planner",
            "agent/src/planner.py",
            "agent/src/.ts",
            "agent/../planner.ts",
            "agent/./planner.ts",
            "agent//planner.ts",
            "Agent/planner.ts",
            "@Acme/agent/planner.ts",
            "@/agent/planner.ts",
            "agent/src/plan ner.ts",
            "agent/src/planner.ts#x",
            "agent\\planner.ts",
        ] {
            assert!(!Runtime::Node.names_module(module), "{module}");
        }
    }
}
