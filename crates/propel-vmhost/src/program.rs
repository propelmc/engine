//! The program around a machine: reads its [`Spec`], starts it, and does what is asked of it until
//! the guest or whoever asked is gone.

#[cfg(doc)]
use crate::client::Host;
use crate::machine::{End, Machine, Parts};
use crate::net::{self, Setup};
use crate::serial::Log;
use crate::vsock;
use crate::wire::{Reply, Request, Spec, Start};
use propel_proto::guest::{SERIAL_LOG, VSOCK_UDS};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::net::UnixListener;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};

/// Runs a VM as `input` and `output` say ([`crate::wire`]), in the working directory. Returns once it
/// is over, with the process's exit code: 0 when the guest ended or nobody wanted it any more.
/// `parent` is the process id of who does, as the program's argument has it.
///
/// The process is the VM's alone: its threads are never stopped, only left behind. The one that reads
/// `input` does nothing else, so that its end is noticed in the middle of any request.
pub fn run(
    parent: Option<&str>,
    input: impl Read + Send + 'static,
    mut output: impl Write + Send + 'static,
) -> u8 {
    // A thread that panics leaves half a VM behind, which is of no use to anybody.
    std::panic::set_hook(Box::new(|i| {
        crate::log(&format!("the VM host failed: {i}"));
        // SAFETY: ends the process; there is nothing to clean up that the system doesn't.
        unsafe { libc::_exit(101) }
    }));
    // SAFETY: a client that hung up must not end the VM (`main` sets the default for pipes).
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    close_others();
    crate::more_files();
    let Some(parent) = parent.and_then(|p| p.parse().ok()) else {
        crate::log("a VM host is told the process id of who wants the VM");
        return 2;
    };
    // Before anything else, as that one may go at any time.
    if let Err(e) = crate::small_thread("parent", move || outlive(parent)) {
        crate::log(&format!("start a thread: {e}"));
        return 1;
    }
    let mut lines = BufReader::new(input).lines().map_while(Result::ok);
    let Some(line) = lines.next() else {
        return 0;
    };
    let (end, ended) = channel();
    let started = serde_json::from_str(&line)
        .map_err(|e| format!("its first line is no VM: {e}"))
        .and_then(|s| start(s, end.clone()));
    let machine = match started {
        Ok((m, ports)) => {
            say(&mut output, &Reply::Ready { ports });
            m
        }
        Err(e) => {
            crate::log(&e);
            say(&mut output, &Reply::Failed(e));
            return 1;
        }
    };
    let (ask, asked) = channel();
    let answer = move || {
        asked
            .iter()
            .for_each(|l: String| say(&mut output, &reply(&machine, &l)))
    };
    let listen = move || {
        lines.for_each(|l| {
            let _ = ask.send(l);
        });
        let _ = end.send(End::Unwanted);
    };
    let thread = |name: &str, f: Box<dyn FnOnce() + Send>| {
        let t = std::thread::Builder::new().name(name.into()).spawn(f);
        t.map(drop).map_err(|e| e.to_string())
    };
    match thread("answers", Box::new(answer))
        .and_then(|()| thread("requests", Box::new(listen)))
        .and_then(|()| ended.recv().map_err(|e| e.to_string()))
    {
        Ok(End::Off | End::Unwanted) => 0,
        Ok(End::Failed(e)) | Err(e) => {
            crate::log(&format!("the VM failed: {e}"));
            1
        }
    }
}

/// Closes every file but the input, the output and the log. Whatever `parent` was just opening in another
/// thread is here too, since macOS has no way to open one that isn't inherited from the start; a VM runs for
/// days, and would keep a port or a connection of that one's open for as long.
fn close_others() {
    let open = std::fs::read_dir("/dev/fd").into_iter().flatten().flatten();
    let others: Vec<i32> = open
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|fd| *fd > 2)
        .collect();
    for fd in others {
        // SAFETY: nothing here has opened a file yet, and the one the directory was read with is closed
        // already: closing that number again is an error nobody minds.
        unsafe { libc::close(fd) };
    }
}

/// Ends this process as soon as `parent`, which started it, is gone. The end of the input alone doesn't
/// always tell: another child of that one may have got a copy of its other end, since macOS has no way to
/// make a pipe that isn't inherited from the start.
fn outlive(parent: i32) {
    // SAFETY: a new kqueue, one event to watch for, and room for one to come back; `_exit` leaves
    // nothing behind that the system doesn't clean up.
    unsafe {
        let q = libc::kqueue();
        let mut e = libc::kevent {
            ident: parent as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let watched =
            q >= 0 && libc::kevent(q, &raw const e, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0;
        // It may have gone before it was watched: then this process has another parent.
        if libc::getppid() == parent {
            if !watched {
                return; // the input is still there
            }
            while libc::kevent(q, std::ptr::null(), 0, &raw mut e, 1, std::ptr::null()) < 0
                && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
            {}
        }
        libc::_exit(0);
    }
}

fn say(output: &mut impl Write, r: &Reply) {
    if let Ok(mut b) = serde_json::to_vec(r) {
        b.push(b'\n');
        // Whoever doesn't listen any more is noticed at the input's end.
        let _ = output.write_all(&b).and_then(|()| output.flush());
    }
}

fn reply(m: &Machine, line: &str) -> Reply {
    let done = match serde_json::from_str(line) {
        Ok(Request::Pause) => m.pause().map(|()| {
            // Its connections to other servers end with it: nobody asks for that any more ([`Host::link`]).
            m.link.reach(Vec::new());
            Reply::Paused
        }),
        Ok(Request::Backends(b)) => {
            m.link.reach(b);
            Ok(Reply::Linked)
        }
        Ok(Request::Hurry) => {
            m.hurry();
            Ok(Reply::Hurried)
        }
        Ok(Request::Snapshot { vmstate, mem }) => {
            m.snapshot(&vmstate, &mem).map(|bytes| Reply::Saved { bytes })
        }
        Err(e) => Err(format!("not a request: {e}")),
    };
    done.unwrap_or_else(Reply::Failed)
}

fn start(s: Spec, end: Sender<End>) -> Result<(Arc<Machine>, Vec<u16>), String> {
    let failed = |what: &str, e: std::io::Error| format!("{what}: {e}");
    let _ = std::fs::remove_file(VSOCK_UDS);
    let clients = UnixListener::bind(VSOCK_UDS).map_err(|e| failed(VSOCK_UDS, e))?;
    let mut ports = Vec::new();
    for guest in s.ports {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| failed("a port", e))?;
        ports.push((l, guest));
    }
    let here = ports.iter().map(|(l, _)| l.local_addr().map(|a| a.port()));
    let here = here.collect::<Result<_, _>>().map_err(|e| failed("a port", e))?;
    let mut disks = Vec::new();
    for d in s.disks {
        let f = File::options().read(true).write(!d.read_only).open(&d.path);
        disks.push((
            f.map_err(|e| failed(&d.path.display().to_string(), e))?,
            d.read_only,
        ));
    }
    let console = Log::open(SERIAL_LOG.as_ref()).map_err(|e| failed(SERIAL_LOG, e))?;
    let parts = Parts {
        disks,
        console,
        end,
        behind: s.behind,
    };
    let read = |p: &std::path::Path| std::fs::read(p).map_err(|e| failed(&p.display().to_string(), e));
    let m = match s.start {
        Start::Boot {
            kernel,
            cmdline,
            cpus,
            mem_mib,
        } => {
            let img = read(&kernel)?;
            Machine::boot(&img, &cmdline, cpus as usize, mem_mib.into(), parts)?
        }
        Start::Restore { vmstate, mem } => {
            let f = File::open(&mem).map_err(|e| failed(&mem.display().to_string(), e))?;
            Machine::restore(&read(&vmstate)?, f, parts)?
        }
    };
    let setup = Setup {
        ports,
        egress: s.egress,
        off_limits: net::off_limits,
    };
    net::start(m.card.clone(), setup).map_err(|e| failed("the network", e))?;
    let (dev, net) = (m.vsock.clone(), m.link.clone());
    crate::small_thread("vsock", move || vsock::serve(&dev, &net, &clients))
        .map_err(|e| failed("a thread", e))?;
    Ok((m, here))
}
