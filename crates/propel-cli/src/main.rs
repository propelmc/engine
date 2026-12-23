//! The `propel-engine` binary: the whole program is [`propel_cli::run`], given the real
//! arguments and the process's unlocked stdout and stderr. On a Mac it is also the VM host
//! ([`propel_vmhost`]).

use std::process::ExitCode;

fn main() -> ExitCode {
    // Not a command for people: the daemon starts itself again as the host of one VM.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().is_some_and(|a| a == propel_vmhost::COMMAND) {
            let parent = args.next();
            let parent = parent.as_ref().and_then(|p| p.to_str());
            return ExitCode::from(propel_vmhost::run(parent, std::io::stdin(), std::io::stdout()));
        }
    }
    // `propel-engine … | head` should end quietly, like any Unix tool, not fail its next write.
    // SAFETY: called before any other thread exists; SIG_DFL is a valid disposition.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    // The unlocked handles: each write takes the lock for itself. Holding `stdout().lock()` /
    // `stderr().lock()` here for the whole run would deadlock every other thread's
    // `print!`/`eprint!` — `propel-engine serve` logs from its API and supervisor threads.
    ExitCode::from(propel_cli::run(
        std::env::args_os(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    ))
}
