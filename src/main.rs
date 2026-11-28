//! stele CLI entry point (SPEC §5.1).
//!
//! Dispatch and the process contract (§5.3) live in `stele::cli`; `main` only forwards argv,
//! catches a would-be panic as the §5.3 internal-error exit (`3`), and forwards the exit code.

use std::env::args_os;
use std::panic::catch_unwind;
use std::process::exit;
use stele::cli::run;
use stele::model::ExitCode;
use stele::sys::sigpipe_default;

fn main() {
    sigpipe_default();
    // Lossy, never `env::args` (it panics on a non-UTF-8 argument, outside the guard below);
    // dispatch refuses the U+FFFD it leaves as a §5.3 bad flag.
    let args: Vec<String> = args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    #[expect(
        clippy::as_conversions,
        reason = "the discriminants are the §5.3 process exit codes"
    )]
    let internal = ExitCode::Internal as i32;
    let code = catch_unwind(|| run(&args)).unwrap_or_else(|_| {
        eprintln!("stele: internal error (unexpected panic)");
        internal
    });
    exit(code);
}
