//! The command line: a role to run, or `migrate`.
//!
//! The role comes from the first argument, else from `STRUCT_ROLE`, else it is `all`. `migrate`
//! is a command, not a role: it is read from the argument only. `migrate --unlock HOLDER` clears a
//! ClickHouse migration lock left by a process that is gone, the one a failed start names.

use std::ffi::OsString;
use std::fmt;

/// The environment variable that names the role when no argument does.
pub const ROLE_VARIABLE: &str = "STRUCT_ROLE";

/// The version this binary was built as.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The command that only brings the databases to head.
pub const MIGRATE: &str = "migrate";

/// `migrate`'s option that clears a lock left behind.
pub const UNLOCK: &str = "--unlock";

/// What one process of the server does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Every role, in one process.
    All,
    /// Takes telemetry and Observation batches in, and reads the batches it queues.
    Ingest,
    /// Serves the HTTP API.
    Api,
    /// Runs the monitor loops.
    Evaluator,
}

impl Role {
    pub const EVERY: [Role; 4] = [Role::All, Role::Ingest, Role::Api, Role::Evaluator];

    pub fn name(self) -> &'static str {
        match self {
            Role::All => "all",
            Role::Ingest => "ingest",
            Role::Api => "api",
            Role::Evaluator => "evaluator",
        }
    }

    pub fn named(name: &str) -> Option<Role> {
        Role::EVERY.into_iter().find(|role| role.name() == name)
    }

    pub fn runs_api(self) -> bool {
        matches!(self, Role::All | Role::Api)
    }

    /// Ingest, and the reader of the batches it queues in this process.
    pub fn runs_ingest(self) -> bool {
        matches!(self, Role::All | Role::Ingest)
    }

    pub fn runs_evaluator(self) -> bool {
        matches!(self, Role::All | Role::Evaluator)
    }
}

/// Where the role came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Argument,
    Variable,
    Default,
}

impl Source {
    pub fn describe(self) -> &'static str {
        match self {
            Source::Argument => "the argument",
            Source::Variable => ROLE_VARIABLE,
            Source::Default => "the default",
        }
    }
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Version,
    Help,
    /// Bring PostgreSQL and ClickHouse to head, then exit.
    Migrate,
    /// Clear ClickHouse's migration lock if this holder holds it, then exit.
    Unlock(String),
    Run(Role, Source),
}

/// A command line the binary refuses.
#[derive(Debug, PartialEq, Eq)]
pub enum UsageError {
    UnknownRole {
        given: String,
        source: Source,
    },
    NotUnicode(Source),
    UnknownOption(String),
    TooManyArguments,
    /// `--unlock` without the holder to clear.
    UnlockWithoutHolder,
}

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UsageError::UnknownRole { given, source } => {
                write!(f, "unknown role `{given}`")?;
                if *source == Source::Variable {
                    write!(f, " in {ROLE_VARIABLE}")?;
                }
                write!(f, "; the roles are {}", role_names())
            }
            UsageError::NotUnicode(Source::Variable) => {
                write!(f, "{ROLE_VARIABLE} is not valid UTF-8")
            }
            UsageError::NotUnicode(_) => write!(f, "an argument is not valid UTF-8"),
            UsageError::UnknownOption(option) => write!(f, "unknown option `{option}`"),
            UsageError::TooManyArguments => write!(f, "give one role or `migrate` at most"),
            UsageError::UnlockWithoutHolder => write!(
                f,
                "`migrate --unlock` takes the holder a failed start named, in quotes"
            ),
        }
    }
}

/// Reads the command line: the arguments after the program's name, and the value of
/// `STRUCT_ROLE`. An argument names the role over the variable; an empty variable counts as unset.
pub fn parse(arguments: &[OsString], variable: Option<&OsString>) -> Result<Command, UsageError> {
    fn text(argument: &OsString) -> Result<&str, UsageError> {
        argument
            .to_str()
            .ok_or(UsageError::NotUnicode(Source::Argument))
    }
    let mut given = None;
    let mut unlock = None;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        match text(argument)? {
            "-V" | "--version" => return Ok(Command::Version),
            "-h" | "--help" => return Ok(Command::Help),
            UNLOCK if given == Some(MIGRATE) && unlock.is_none() => {
                // The holder is the next argument, whatever it starts with.
                let holder = arguments.next().ok_or(UsageError::UnlockWithoutHolder)?;
                let holder = text(holder)?;
                if holder.trim().is_empty() {
                    return Err(UsageError::UnlockWithoutHolder);
                }
                unlock = Some(holder.to_owned());
            }
            option if option.starts_with('-') => {
                return Err(UsageError::UnknownOption(option.to_owned()))
            }
            role if given.is_none() => given = Some(role),
            _ => return Err(UsageError::TooManyArguments),
        }
    }
    if let Some(holder) = unlock {
        return Ok(Command::Unlock(holder));
    }
    let (given, source) = match (given, variable) {
        (Some(MIGRATE), _) => return Ok(Command::Migrate),
        (Some(role), _) => (role, Source::Argument),
        (None, Some(value)) => {
            let value = value
                .to_str()
                .ok_or(UsageError::NotUnicode(Source::Variable))?
                .trim();
            if value.is_empty() {
                return Ok(Command::Run(Role::All, Source::Default));
            }
            (value, Source::Variable)
        }
        (None, None) => return Ok(Command::Run(Role::All, Source::Default)),
    };
    match Role::named(given) {
        Some(role) => Ok(Command::Run(role, source)),
        None => Err(UsageError::UnknownRole {
            given: given.to_owned(),
            source,
        }),
    }
}

/// The role names as a sentence, in their order.
pub fn role_names() -> String {
    let names: Vec<_> = Role::EVERY.iter().map(|role| role.name()).collect();
    let (last, rest) = names.split_last().expect("there are roles");
    format!("{} and {last}", rest.join(", "))
}

pub fn usage() -> String {
    format!(
        "Usage: struct-server [ROLE]\n       \
         struct-server migrate\n       \
         struct-server migrate --unlock HOLDER\n\
         \n\
         Runs Struct in one role: {roles}. Without an argument the role is read\n\
         from {ROLE_VARIABLE}, and without that it is all. Every start first brings PostgreSQL\n\
         and ClickHouse to the schema this build carries.\n\
         \n\
         `migrate` only brings PostgreSQL and ClickHouse to that schema, and makes the Kafka\n\
         topics that are missing when Kafka is set, then exits. With --unlock it clears\n\
         ClickHouse's migration lock instead, if HOLDER holds it: the holder a failed start\n\
         names, once that process is gone.\n\
         \n\
         Settings are read from the environment: see the crate's README.\n\
         \n\
         Options:\n  \
           -h, --help     Print this help\n  \
           -V, --version  Print the version\n",
        roles = role_names(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn run(arguments: &[&str], variable: Option<&str>) -> Result<Command, UsageError> {
        parse(&args(arguments), variable.map(OsString::from).as_ref())
    }

    #[test]
    fn every_role_is_read_from_the_argument() {
        for role in Role::EVERY {
            assert_eq!(
                run(&[role.name()], None),
                Ok(Command::Run(role, Source::Argument))
            );
        }
    }

    #[test]
    fn every_role_is_read_from_the_variable() {
        for role in Role::EVERY {
            assert_eq!(
                run(&[], Some(role.name())),
                Ok(Command::Run(role, Source::Variable))
            );
        }
    }

    #[test]
    fn the_argument_wins_over_the_variable() {
        assert_eq!(
            run(&["api"], Some("ingest")),
            Ok(Command::Run(Role::Api, Source::Argument))
        );
        assert_eq!(
            run(&["api"], Some("not-a-role")),
            Ok(Command::Run(Role::Api, Source::Argument))
        );
    }

    #[test]
    fn without_either_the_role_is_all() {
        assert_eq!(run(&[], None), Ok(Command::Run(Role::All, Source::Default)));
        assert_eq!(
            run(&[], Some("")),
            Ok(Command::Run(Role::All, Source::Default))
        );
        assert_eq!(
            run(&[], Some("  ")),
            Ok(Command::Run(Role::All, Source::Default))
        );
    }

    #[test]
    fn the_variable_is_trimmed_but_names_are_exact() {
        assert_eq!(
            run(&[], Some(" evaluator\n")),
            Ok(Command::Run(Role::Evaluator, Source::Variable))
        );
        assert_eq!(
            run(&[], Some("API")),
            Err(UsageError::UnknownRole {
                given: "API".into(),
                source: Source::Variable
            })
        );
        assert_eq!(
            run(&[" api"], None),
            Err(UsageError::UnknownRole {
                given: " api".into(),
                source: Source::Argument
            })
        );
    }

    #[test]
    fn an_unknown_role_names_where_it_came_from() {
        let from_argument = run(&["web"], None).unwrap_err();
        assert_eq!(
            from_argument.to_string(),
            "unknown role `web`; the roles are all, ingest, api and evaluator"
        );
        let from_variable = run(&[], Some("web")).unwrap_err();
        assert_eq!(
            from_variable.to_string(),
            "unknown role `web` in STRUCT_ROLE; the roles are all, ingest, api and evaluator"
        );
    }

    #[test]
    fn migrate_is_a_command_read_from_the_argument_only() {
        assert_eq!(run(&["migrate"], None), Ok(Command::Migrate));
        assert_eq!(run(&["migrate"], Some("api")), Ok(Command::Migrate));
        assert_eq!(
            run(&[], Some("migrate")),
            Err(UsageError::UnknownRole {
                given: "migrate".into(),
                source: Source::Variable
            })
        );
        assert_eq!(
            run(&["migrate", "api"], None),
            Err(UsageError::TooManyArguments)
        );
    }

    #[test]
    fn migrate_unlock_takes_the_holder_whatever_it_holds() {
        let holder = "host=a pid=1 started_ms=2 id=00ff struct-telemetry=0.1.0";
        assert_eq!(
            run(&["migrate", "--unlock", holder], None),
            Ok(Command::Unlock(holder.into()))
        );
        assert_eq!(
            run(&["migrate", "--unlock", "-odd"], None),
            Ok(Command::Unlock("-odd".into()))
        );
        assert_eq!(
            run(&["migrate", "--unlock"], None),
            Err(UsageError::UnlockWithoutHolder)
        );
        assert_eq!(
            run(&["migrate", "--unlock", " "], None),
            Err(UsageError::UnlockWithoutHolder)
        );
        assert_eq!(
            run(&["--unlock", holder], None),
            Err(UsageError::UnknownOption("--unlock".into()))
        );
        assert_eq!(
            run(&["api", "--unlock", holder], None),
            Err(UsageError::UnknownOption("--unlock".into()))
        );
        assert_eq!(
            run(&["migrate", "--unlock", "a", "--unlock", "b"], None),
            Err(UsageError::UnknownOption("--unlock".into()))
        );
    }

    #[test]
    fn options_and_extra_arguments() {
        assert_eq!(run(&["--version"], None), Ok(Command::Version));
        assert_eq!(run(&["api", "-V"], None), Ok(Command::Version));
        assert_eq!(run(&["-h"], Some("api")), Ok(Command::Help));
        assert_eq!(
            run(&["--role=api"], None),
            Err(UsageError::UnknownOption("--role=api".into()))
        );
        assert_eq!(
            run(&["api", "ingest"], None),
            Err(UsageError::TooManyArguments)
        );
    }

    #[cfg(unix)]
    #[test]
    fn text_that_is_not_unicode_is_refused() {
        use std::os::unix::ffi::OsStringExt;
        let bad = OsString::from_vec(vec![0x61, 0xff]);
        assert_eq!(
            parse(std::slice::from_ref(&bad), None),
            Err(UsageError::NotUnicode(Source::Argument))
        );
        assert_eq!(
            parse(&[], Some(&bad)),
            Err(UsageError::NotUnicode(Source::Variable))
        );
    }

    #[test]
    fn each_role_runs_its_parts() {
        let runs = |role: Role| (role.runs_ingest(), role.runs_api(), role.runs_evaluator());
        assert_eq!(runs(Role::All), (true, true, true));
        assert_eq!(runs(Role::Ingest), (true, false, false));
        assert_eq!(runs(Role::Api), (false, true, false));
        assert_eq!(runs(Role::Evaluator), (false, false, true));
    }
}
