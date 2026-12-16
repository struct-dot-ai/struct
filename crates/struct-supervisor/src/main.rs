//! struct-supervisor: the Struct image's first process. It reads the image's settings, starts
//! PostgreSQL and ClickHouse when they are bundled, the schema step, the collector and the
//! Struct binary in that order, keeps them running, and stops them in order. See the image's
//! README for the settings and the behaviour.

mod clickhouse;
mod config;
mod image;
mod log;
mod runtime;

use std::process::exit;

use config::Config;
use image::Image;
use runtime::{Runtime, Signals, EXIT_MISCONFIGURED};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "Usage: struct-supervisor

The Struct image's first process. It takes no arguments: its settings are STRUCT_*
environment variables, which the image's README lists.

Options:
  -h, --help     Print this help
  -V, --version  Print the version
";

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => {}
        ["-V" | "--version"] => {
            println!("struct-supervisor {VERSION}");
            return;
        }
        ["-h" | "--help"] => {
            print!("{USAGE}");
            return;
        }
        _ => {
            eprint!("struct-supervisor: it takes no arguments\n\n{USAGE}");
            exit(EXIT_MISCONFIGURED);
        }
    }

    // Before any thread starts, so every thread inherits the blocked signals.
    let signals = Signals::block();
    // Processes the children leave behind become this process's to reap even when it is not
    // the container's first process (for example under `docker run --init`).
    // SAFETY: prctl with these arguments only sets a flag on this process.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }

    log::say(format!("struct-supervisor {VERSION}"));
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(problems) => {
            for problem in problems {
                log::say(format!("setting: {problem}"));
            }
            log::say("not starting: correct the settings above; the image's README lists them");
            exit(EXIT_MISCONFIGURED);
        }
    };
    log::say(config.summary());

    let mut image = match Image::new(config) {
        Ok(image) => image,
        Err(problem) => {
            log::say(format!("not starting: {problem}"));
            exit(EXIT_MISCONFIGURED);
        }
    };
    if let Err(problem) = image.prepare() {
        log::say(format!("not starting: {problem}"));
        exit(EXIT_MISCONFIGURED);
    }

    let runtime = Runtime::new(signals, image.units());
    let code = runtime.run(&mut image);
    exit(code);
}
