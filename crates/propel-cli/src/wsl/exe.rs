//! Running `wsl.exe`. With `WSL_UTF8=1` its own messages are UTF-8 (older WSLs ignore it and write
//! UTF-16LE: [`decode_output`] takes either). It runs in [`fixed_cwd`], never the caller's directory.

use super::INSTALL_WSL;
use propel_core::windows::decode_output;
use propel_core::{PropelError, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Runs `wsl.exe`.
pub trait Wslctl: Send + Sync {
    /// `wsl.exe ARGS` with `input` on its stdin (none: empty) and its output captured: stdout
    /// on success, else an error carrying the tail of its output.
    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<String>;
    /// [`Wslctl::run`], killed after `limit` (a session into a stalled distro never ends).
    fn run_within(&self, args: &[&str], limit: Duration) -> Result<String> {
        let _ = limit;
        self.run(args, None)
    }
    /// `wsl.exe ARGS` on this terminal (`vm shell`): its exit status.
    fn attach(&self, args: &[&str]) -> Result<i32>;
    /// `wsl.exe ARGS`, detached: it outlives this process (the holder session).
    fn spawn(&self, args: &[&str]) -> Result<()>;
}

/// The real `wsl.exe`.
#[derive(Debug, Clone)]
pub struct RealWslctl {
    /// `wsl.exe` in `%SystemRoot%\System32` ([`propel_core::windows::system_exe`]), unless a
    /// test names a stub.
    pub program: PathBuf,
}

impl Default for RealWslctl {
    fn default() -> Self {
        RealWslctl {
            program: propel_core::windows::system_exe("wsl.exe"),
        }
    }
}

/// `wsl.exe ARGS` for an error message: a long argument (a script) shortened.
pub fn show_args(args: &[&str]) -> String {
    args.iter()
        .map(|a| {
            if a.chars().count() > 60 {
                format!("{}…", a.chars().take(40).collect::<String>())
            } else {
                (*a).to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

const NOT_INSTALLED: &str = "wsl.exe is not available: Windows Subsystem for Linux isn't installed";

/// `wsl.exe` missing: WSL isn't installed.
pub fn not_installed() -> PropelError {
    PropelError::EnvUnsupported {
        message: NOT_INSTALLED.into(),
        remedy: Some(INSTALL_WSL.into()),
    }
}

/// Whether `e` is [`not_installed`] (not an old WSL, whose remedy is the same).
pub fn is_not_installed(e: &PropelError) -> bool {
    matches!(e, PropelError::EnvUnsupported { message, .. } if message == NOT_INSTALLED)
}

/// `system_root` if it is an absolute directory, else the temp directory.
fn windows_cwd(system_root: Option<&std::ffi::OsStr>) -> PathBuf {
    system_root
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// Where every `wsl.exe` runs: `%SystemRoot%` (else the temp directory) on Windows, `/`
/// elsewhere (the tests' stubs). A Windows process holds its working directory open, so the
/// caller's (or `%LOCALAPPDATA%\propel`'s) could then be neither removed nor renamed while the
/// detached holder ([`super::guest::HOLD_SCRIPT`]) lives — `uninstall --purge` among them.
fn fixed_cwd() -> PathBuf {
    if cfg!(windows) {
        windows_cwd(std::env::var_os("SystemRoot").as_deref())
    } else {
        PathBuf::from("/")
    }
}

impl RealWslctl {
    /// `wsl.exe` in [`fixed_cwd`].
    fn base(&self) -> Command {
        let mut c = Command::new(&self.program);
        c.current_dir(fixed_cwd());
        c
    }

    /// [`Self::base`] with `WSL_UTF8=1` and no console window.
    fn command(&self, args: &[&str]) -> Command {
        let mut c = self.base();
        c.args(args).env("WSL_UTF8", "1");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            /// No console window flashing up for a captured run.
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    }

    fn spawn_error(&self, e: &std::io::Error) -> PropelError {
        if e.kind() == std::io::ErrorKind::NotFound {
            not_installed()
        } else {
            PropelError::Internal(format!("running {}: {e}", self.program.display()))
        }
    }
}

/// A finished `wsl.exe ARGS`: its stdout on success, else an error with its output's tail
/// (`wsl.exe` writes its own errors to stdout).
fn finished(args: &[&str], out: &std::process::Output) -> Result<String> {
    let stdout = decode_output(&out.stdout);
    if out.status.success() {
        Ok(stdout)
    } else {
        let stderr = decode_output(&out.stderr);
        Err(PropelError::Internal(format!(
            "`wsl.exe {}` failed ({}): {}",
            show_args(args),
            out.status,
            tail_of(&format!("{stdout}\n{stderr}"))
        )))
    }
}

impl Wslctl for RealWslctl {
    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<String> {
        let mut child = self
            .command(args)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| self.spawn_error(&e))?;
        // Written on a thread while the output is read: a large input never deadlocks on a full
        // pipe either way.
        let writer = child
            .stdin
            .take()
            .zip(input.map(<[u8]>::to_vec))
            .map(|(mut w, bytes)| {
                std::thread::spawn(move || {
                    use std::io::Write;
                    w.write_all(&bytes)
                })
            });
        let out = child
            .wait_with_output()
            .map_err(|e| PropelError::Internal(format!("waiting for `wsl.exe {}`: {e}", show_args(args))))?;
        let written = writer.map(|w| {
            w.join()
                .unwrap_or_else(|_| Err(std::io::Error::other("the writer panicked")))
        });
        // A failed `wsl.exe` (a distro that wouldn't start) stops reading its stdin: its own
        // message is the error, not the broken pipe that follows from it.
        let stdout = finished(args, &out)?;
        if let Some(Err(e)) = written {
            return Err(PropelError::Internal(format!(
                "writing to `wsl.exe {}`: {e}",
                show_args(args)
            )));
        }
        Ok(stdout)
    }

    fn run_within(&self, args: &[&str], limit: Duration) -> Result<String> {
        let mut child = self
            .command(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| self.spawn_error(&e))?;
        let failed = |why: String| PropelError::Internal(format!("`wsl.exe {}` {why}", show_args(args)));
        // Drained meanwhile, so a chatty child never blocks on a full pipe.
        fn drain(r: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
            std::thread::spawn(move || {
                let mut v = Vec::new();
                if let Some(mut r) = r {
                    let _ = r.read_to_end(&mut v);
                }
                v
            })
        }
        let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
        let deadline = Instant::now() + limit;
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                r => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(failed(match r {
                        Err(e) => format!("can't be waited for: {e}"),
                        _ => format!("gave no answer within {} s", limit.as_secs_f32()),
                    }));
                }
            }
        };
        let out = std::process::Output {
            status,
            stdout: stdout.join().unwrap_or_default(),
            stderr: stderr.join().unwrap_or_default(),
        };
        finished(args, &out)
    }

    fn attach(&self, args: &[&str]) -> Result<i32> {
        let mut c = self.base();
        c.args(args);
        let st = c.status().map_err(|e| self.spawn_error(&e))?;
        Ok(exit_code(st))
    }

    fn spawn(&self, args: &[&str]) -> Result<()> {
        let mut c = self.command(args);
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            /// Not attached to this console (it outlives it), in a process group of its own
            /// (Ctrl-C here doesn't end it).
            const DETACHED: u32 = 0x0000_0008 | 0x0000_0200 | 0x0800_0000;
            /// Out of this process's job: an SSH session or a terminal that kills its job on
            /// close would end the holder, and WSL would stop the distro under live instances.
            const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
            const ERROR_ACCESS_DENIED: i32 = 5;
            c.creation_flags(DETACHED | CREATE_BREAKAWAY_FROM_JOB);
            match c.spawn() {
                // A job that forbids breaking away: detached inside it, as well as it can be.
                Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                    c.creation_flags(DETACHED);
                }
                r => return r.map(drop).map_err(|e| self.spawn_error(&e)),
            }
        }
        // Never waited for: it runs as long as the daemon does.
        c.spawn().map(drop).map_err(|e| self.spawn_error(&e))
    }
}

/// The last few non-empty lines of `text`, joined.
pub fn tail_of(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let tail = &lines[lines.len().saturating_sub(4)..];
    if tail.is_empty() {
        "no output".to_owned()
    } else {
        tail.join(" / ")
    }
}

/// The exit code a shell reports for a child that ended with `st`: its own code, or 128 + the
/// signal that killed it (Unix).
pub fn exit_code(st: std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&st) {
        return 128 + sig;
    }
    st.code().unwrap_or(1)
}

#[cfg(test)]
mod tests;
