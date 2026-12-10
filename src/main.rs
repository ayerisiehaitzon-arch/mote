//! mote: every command gets its own virtual machine.

mod boot;
mod jail;
#[allow(dead_code)] // the guest agent uses the other half
mod proto;
mod run;
mod snapshot;
mod vm;

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::ops::ControlFlow;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use snapshot::Snapshot;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub fn err<T>(message: impl Into<String>) -> Result<T> {
    Err(message.into().into())
}

const USAGE: &str = "\
mote: every command gets its own virtual machine.

USAGE
    mote snapshot --kernel VMLINUX --rootfs ROOTFS.cpio [--mem MIB] [--out DIR]
                  [--warm NAME=COMMAND]... [--debug]
        Boot once and freeze the result. Needed once per machine.
        --warm makes runs of program NAME start faster, by noting what
        memory COMMAND uses. Shell and Python are already covered.

    mote run [OPTIONS] [--] COMMAND [ARGS...]
        Run COMMAND in a fresh clone of the snapshot, then throw the clone away.

RUN OPTIONS
    -t, --timeout SECS      kill the sandbox after this long      [default: 30]
    -i, --stdin             pass this process's stdin to COMMAND
    -f, --file HOST[:NAME]  copy a host file into the sandbox (repeatable)
    -g, --get NAME[:HOST]   copy a file out after COMMAND exits (repeatable)
    -e, --env KEY=VALUE     set an environment variable (repeatable)
        --root              run as root inside the sandbox
        --max-output MIB    cap on everything the sandbox sends back [default: 16]
        --snapshot DIR      [default: $MOTE_SNAPSHOT or ~/.mote/snapshot]
        --time              report how long the whole run took

The sandbox has no network, no disk and no view of your files.

EXIT STATUS
    COMMAND's own status; 124 on timeout; 125 if mote itself failed.
";

fn main() {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let result = match args.first().and_then(|a| a.to_str()) {
        Some("run") => cmd_run(&args[1..]),
        Some("snapshot") => cmd_snapshot(&args[1..]),
        Some("-V" | "--version") => {
            println!("mote {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        None | Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            Ok(0)
        }
        Some(other) => err(format!("unknown command `{other}` (try `mote --help`)")),
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("mote: {e}");
            std::process::exit(125);
        }
    }
}

fn default_snapshot_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MOTE_SNAPSHOT") {
        return dir.into();
    }
    let home = std::env::var_os("HOME").unwrap_or_else(|| "/root".into());
    Path::new(&home).join(".mote/snapshot")
}

/// The value following a flag.
fn value<'a>(args: &mut std::slice::Iter<'a, OsString>, flag: &str) -> Result<&'a OsString> {
    args.next().ok_or_else(|| format!("{flag} needs a value").into())
}

fn number<T: std::str::FromStr>(v: &OsString, flag: &str) -> Result<T> {
    v.to_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("{flag}: not a number: {v:?}").into())
}

// ---------------------------------------------------------------- snapshot

fn cmd_snapshot(args: &[OsString]) -> Result<i32> {
    let (mut kernel, mut rootfs, mut out) = (None, None, default_snapshot_dir());
    let (mut mem_mib, mut debug) = (256usize, false);
    let mut warm = Vec::new();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--kernel") => kernel = Some(PathBuf::from(value(&mut args, "--kernel")?)),
            Some("--rootfs") => rootfs = Some(PathBuf::from(value(&mut args, "--rootfs")?)),
            Some("--out") => out = value(&mut args, "--out")?.into(),
            Some("--mem") => mem_mib = number(value(&mut args, "--mem")?, "--mem")?,
            Some("--debug") => debug = true,
            Some("--warm") => {
                let v = value(&mut args, "--warm")?.to_str().ok_or("--warm: not UTF-8")?;
                let (name, command) = v.split_once('=').ok_or("--warm expects NAME=COMMAND")?;
                if name.is_empty() || name.contains('/') {
                    return err("--warm: NAME must be a plain program name");
                }
                warm.push((name.to_string(), command.to_string()));
            }
            _ => return err(format!("unknown option {a:?}")),
        }
    }
    let kernel = kernel.ok_or("--kernel is required")?;
    let rootfs = rootfs.ok_or("--rootfs is required")?;
    // The boot page tables and the PCI hole bound what one memory region can be.
    if !(96..=3072).contains(&mem_mib) {
        return err("--mem must be between 96 and 3072 MiB");
    }
    let read = |p: &Path| fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let (kernel, rootfs) = (read(&kernel)?, read(&rootfs)?);

    let started = Instant::now();
    let mut vm = vm::Vm::new(vm::GuestMemory::anonymous(mem_mib << 20)?)?;
    let console = if debug {
        "earlycon=uart8250,io,0x3f8 keep_bootcon loglevel=7"
    } else {
        "quiet loglevel=0"
    };
    let cmdline = format!("reboot=k panic=-1 rdinit=/init no_timer_check tsc=reliable {console}");
    boot::load(&mut vm, &kernel, &rootfs, &cmdline)?;

    // SAFETY: SIGALRM's default action ends the process if the guest hangs.
    unsafe { libc::alarm(30) };
    run::drive(&mut vm, &[], debug, |kind, payload| {
        if kind == proto::READY {
            return Ok(ControlFlow::Break(()));
        }
        io::stderr().write_all(payload)?;
        if kind == proto::EXIT {
            return err("the guest agent failed to start");
        }
        Ok(ControlFlow::Continue(()))
    })?;

    // KVM only finishes the port write on the next entry. Enter once with
    // `immediate_exit` set so it completes without running any guest code.
    vm.vcpu.set_kvm_immediate_exit(1);
    match vm.vcpu.run() {
        Err(e) if e.errno() == libc::EINTR => {}
        other => return err(format!("could not pause the guest: {other:?}")),
    }
    vm.vcpu.set_kvm_immediate_exit(0);

    Snapshot::capture(&vm)?.save(&out, vm.mem.as_slice())?;
    drop(vm);
    profile(&out, &warm)?;
    println!(
        "snapshot ready: {} ({} MiB guest, booted and saved in {} ms)",
        out.display(),
        mem_mib,
        started.elapsed().as_millis()
    );
    Ok(0)
}

/// Run a throwaway clone for each kind of command and note which memory it
/// needed, so later clones can have it ready before they start.
fn profile(dir: &Path, extra: &[(String, String)]) -> Result<()> {
    let built_in = [
        ("hot".to_string(), "ls / >/dev/null".to_string()),
        ("hot.python3".to_string(), "python3 -c 'import json, re'".to_string()),
    ];
    // Loaded without any page list: prefetching during a recording would make
    // every prefetched page look as if it had been used.
    let (snapshot, image) = Snapshot::load(dir)?;
    let extra = extra.iter().map(|(name, cmd)| (format!("hot.{name}"), cmd.clone()));
    for (i, (file, command)) in built_in.into_iter().chain(extra).enumerate() {
        let path = dir.join(file);
        let mut vm = snapshot.restore(&image)?;
        let mut request = new_request();
        request.argv = ["/bin/sh", "-c", &command].map(|s| s.as_bytes().to_vec()).to_vec();
        let mut status = None;
        let mut complaint = Vec::new();
        run::drive(&mut vm, &request.encode(), false, |kind, payload| {
            match kind {
                proto::EXIT => {
                    status = payload.try_into().ok().map(i32::from_le_bytes);
                    return Ok(ControlFlow::Break(()));
                }
                proto::STDERR if complaint.len() < 4096 => complaint.extend_from_slice(payload),
                _ => {}
            }
            Ok(ControlFlow::Continue(()))
        })?;
        match status {
            Some(0) => snapshot::save_hot(&path, &snapshot::touched_pages(&vm)?)?,
            // This image simply has no Python; nothing to prepare for.
            Some(127) if i == 1 => {}
            _ => {
                io::stderr().write_all(&complaint)?;
                return err(format!("warm-up command failed: {command}"));
            }
        }
    }
    Ok(())
}

fn new_request() -> proto::Request {
    proto::Request {
        seed: [0; 64],
        unix_nanos: 0,
        root: false,
        argv: vec![],
        env: vec![],
        stdin: vec![],
        files: vec![],
        wanted: vec![],
    }
}

// ---------------------------------------------------------------- run

struct RunOptions {
    snapshot: PathBuf,
    timeout: Duration,
    max_output: u64,
    time: bool,
    request: proto::Request,
    /// Host destinations, parallel to `request.wanted`.
    destinations: Vec<PathBuf>,
}

fn parse_run(args: &[OsString]) -> Result<RunOptions> {
    let mut o = RunOptions {
        snapshot: default_snapshot_dir(),
        timeout: Duration::from_secs(30),
        max_output: 16 << 20,
        time: false,
        request: new_request(),
        destinations: vec![],
    };
    let mut args = args.iter();
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("-t" | "--timeout") => {
                let secs: f64 = number(value(&mut args, "--timeout")?, "--timeout")?;
                o.timeout = Duration::try_from_secs_f64(secs).map_err(|_| "bad --timeout")?;
            }
            Some("-i" | "--stdin") => {
                io::stdin().read_to_end(&mut o.request.stdin)?;
            }
            Some("-f" | "--file") => {
                let (host, name) = split_pair(value(&mut args, "--file")?);
                let host = PathBuf::from(host);
                let name = match name {
                    Some(n) => n,
                    None => base_name(&host)?,
                };
                let at = |e: io::Error| format!("{}: {e}", host.display());
                let mode = fs::metadata(&host).map_err(at)?.permissions().mode() & 0o777;
                let data = fs::read(&host).map_err(at)?;
                o.request.files.push(proto::InputFile { name: name.into_vec(), mode, data });
            }
            Some("-g" | "--get") => {
                let (name, host) = split_pair(value(&mut args, "--get")?);
                let host = match host {
                    Some(h) => PathBuf::from(h),
                    None => PathBuf::from(base_name(Path::new(&name))?),
                };
                o.request.wanted.push(name.into_vec());
                o.destinations.push(host);
            }
            Some("-e" | "--env") => {
                let kv = value(&mut args, "--env")?;
                if !kv.as_bytes().contains(&b'=') {
                    return err("--env expects KEY=VALUE");
                }
                o.request.env.push(kv.as_bytes().to_vec());
            }
            Some("--max-output") => {
                let mib: u64 = number(value(&mut args, "--max-output")?, "--max-output")?;
                o.max_output = mib.saturating_mul(1 << 20);
            }
            Some("--snapshot") => o.snapshot = value(&mut args, "--snapshot")?.into(),
            Some("--time") => o.time = true,
            Some("--root") => o.request.root = true,
            Some("--") => break,
            Some(flag) if flag.starts_with('-') => return err(format!("unknown option {flag}")),
            _ => {
                o.request.argv.push(a.as_bytes().to_vec());
                break;
            }
        }
    }
    o.request.argv.extend(args.map(|a| a.as_bytes().to_vec()));
    if o.request.argv.is_empty() {
        return err("nothing to run");
    }
    Ok(o)
}

fn split_pair(v: &OsString) -> (OsString, Option<OsString>) {
    let b = v.as_bytes();
    match b.iter().rposition(|&c| c == b':') {
        Some(i) => (
            OsString::from_vec(b[..i].to_vec()),
            Some(OsString::from_vec(b[i + 1..].to_vec())),
        ),
        None => (v.clone(), None),
    }
}

fn base_name(p: &Path) -> Result<OsString> {
    p.file_name()
        .map(Into::into)
        .ok_or_else(|| format!("{}: not a file name", p.display()).into())
}

fn cmd_run(args: &[OsString]) -> Result<i32> {
    let started = Instant::now();
    let mut o = parse_run(args)?;

    // SAFETY: filling a buffer we own.
    if unsafe { libc::getrandom(o.request.seed.as_mut_ptr().cast(), 64, 0) } != 64 {
        return err("getrandom failed");
    }
    o.request.unix_nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;

    let (mut snapshot, image) = Snapshot::load(&o.snapshot)?;
    snapshot.use_profile(&o.snapshot, &o.request.argv[0]);
    let request = o.request.encode();

    // Files coming out are collected in anonymous memory, so the process that
    // talks to the guest never needs permission to open anything.
    let outputs = (0..o.destinations.len())
        .map(|_| memfd())
        .collect::<Result<Vec<_>>>()?;

    let mut fds = [0; 2];
    // SAFETY: `fds` has room for both descriptors.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return err(format!("pipe: {}", io::Error::last_os_error()));
    }
    // SAFETY: freshly created descriptors that nothing else owns.
    let (reports, report_tx) = unsafe { (File::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };

    // SAFETY: always succeeds.
    let supervisor = unsafe { libc::getpid() };
    // SAFETY: the process is single-threaded.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return err(format!("fork: {}", io::Error::last_os_error()));
    }
    if child == 0 {
        drop(reports);
        let sandbox = Sandbox {
            supervisor,
            outputs: &outputs,
            reports: &report_tx,
            max_output: o.max_output,
        };
        let status = match sandbox.run(&snapshot, image, &request) {
            Ok(()) => 0,
            Err(e) => {
                let line = format!("mote: {e}\n");
                write_fd(2, line.as_bytes()).ok();
                125
            }
        };
        // SAFETY: leave without running destructors; the kernel reclaims all.
        unsafe { libc::_exit(status) };
    }
    drop(report_tx);

    let code = supervise(child, reports, outputs, &o)?;
    if o.time {
        warn_without_blocking(&format!(
            "mote: {:.1} ms\n",
            started.elapsed().as_secs_f64() * 1000.0
        ));
    }
    Ok(code)
}

/// What the child process needs besides the snapshot.
struct Sandbox<'a> {
    supervisor: i32,
    outputs: &'a [File],
    reports: &'a OwnedFd,
    max_output: u64,
}

impl Sandbox<'_> {
    /// The child process: restore, lock down, run. Never opens a host file once
    /// the guest is executing.
    fn run(&self, snapshot: &Snapshot, image: File, request: &[u8]) -> Result<()> {
        let &Sandbox { supervisor, outputs, reports, max_output } = self;
        jail::scrub_environment();
        let mut vm = snapshot.restore(&image)?;
        drop(image);
        jail::limit_resources(file_size_limit(max_output))?;
        // Keep only what the vCPU loop uses. Whatever else the caller happened
        // to leave open must not be reachable from here.
        let mut keep = vec![1, 2, vm.vcpu.as_raw_fd(), reports.as_raw_fd()];
        keep.extend(outputs.iter().map(|f| f.as_raw_fd()));
        jail::close_all_except(&keep)?;
        jail::drop_privileges()?;
        jail::die_with_parent(supervisor)?;
        jail::seccomp()?;

        let mut budget = max_output;
        let report = |tag: u8, v: i32| -> Result<()> {
            let mut msg = [tag, 0, 0, 0, 0];
            msg[1..].copy_from_slice(&v.to_le_bytes());
            write_fd(reports.as_raw_fd(), &msg)
        };
        let result = run::drive(&mut vm, request, false, |kind, payload| {
            budget = budget
                .checked_sub(payload.len() as u64)
                .ok_or("output limit exceeded (see --max-output)")?;
            match kind {
                proto::STDOUT => write_fd(1, payload)?,
                proto::STDERR => write_fd(2, payload)?,
                proto::FILE_DATA | proto::FILE_DONE => {
                    let index = payload.get(..4).ok_or("short file message")?;
                    let index = u32::from_le_bytes(index.try_into()?);
                    let file = outputs.get(index as usize).ok_or("guest sent a file nobody asked for")?;
                    if kind == proto::FILE_DATA {
                        write_fd(file.as_raw_fd(), &payload[4..])?;
                    } else {
                        report(b'D', index as i32)?;
                    }
                }
                proto::EXIT => {
                    let status = payload.try_into().map_err(|_| "bad exit message")?;
                    // Let go of the caller's pipes first: the supervisor returns
                    // as soon as it hears this, while the VM is still being torn
                    // down in the background.
                    // SAFETY: nothing writes to these descriptors again.
                    unsafe {
                        libc::close(0);
                        libc::close(1);
                        libc::close(2);
                    }
                    report(b'X', i32::from_le_bytes(status))?;
                    return Ok(ControlFlow::Break(()));
                }
                _ => return err("guest sent an unknown message"),
            }
            Ok(ControlFlow::Continue(()))
        });
        std::mem::forget(vm);
        result
    }
}

/// Largest file the child may write. A redirected stdout or stderr may already
/// be a big file, so allow for what is in it.
fn file_size_limit(max_output: u64) -> u64 {
    let existing = [1, 2].map(|fd| {
        // SAFETY: `stat` is filled in by the call before it is read.
        unsafe {
            let mut stat: libc::stat = std::mem::zeroed();
            let regular = libc::fstat(fd, &mut stat) == 0 && stat.st_mode & libc::S_IFMT == libc::S_IFREG;
            if regular { stat.st_size as u64 } else { 0 }
        }
    });
    max_output.saturating_add(existing[0].max(existing[1]))
}

/// The parent process: enforce the timeout, then deliver requested files.
///
/// It assumes the child may no longer be running our code, so nothing here
/// waits on the child without the deadline applying.
fn supervise(child: i32, mut reports: File, outputs: Vec<File>, o: &RunOptions) -> Result<i32> {
    let deadline = Instant::now() + o.timeout;
    let mut complete = vec![false; outputs.len()];
    let mut pending = Vec::new();
    let status = 'wait: loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            kill_and_reap(child);
            warn_without_blocking(&format!("mote: timed out after {:?}\n", o.timeout));
            return Ok(124);
        }
        let ms = left.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
        let mut fd = libc::pollfd { fd: reports.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        if unsafe { libc::poll(&mut fd, 1, ms) } != 1 {
            continue;
        }
        // Take only what is there: `poll` promised this read will not block.
        let mut chunk = [0u8; 64];
        let n = reports.read(&mut chunk)?;
        if n == 0 {
            return died(child);
        }
        pending.extend_from_slice(&chunk[..n]);
        while pending.len() >= 5 {
            let tag = pending[0];
            let v = i32::from_le_bytes(pending[1..5].try_into()?);
            pending.drain(..5);
            if tag != b'D' {
                break 'wait v;
            }
            if let Some(c) = complete.get_mut(v as usize) {
                *c = true;
            }
        }
    };
    // Nothing more is wanted from it. Not waiting: teardown takes a while.
    // SAFETY: our own child, not yet reaped.
    unsafe { libc::kill(child, libc::SIGKILL) };

    // The child enforces --max-output; check again before touching the disk.
    let mut total = 0;
    for file in &outputs {
        total += file.metadata()?.len();
    }
    if total > o.max_output {
        return err("the sandbox returned more than --max-output");
    }
    for ((mut file, done), dest) in outputs.into_iter().zip(complete).zip(&o.destinations) {
        if !done {
            continue; // the guest already explained why on stderr
        }
        file.rewind()?;
        let mut out = File::create(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        io::copy(&mut file, &mut out)?;
    }
    Ok(status)
}

fn kill_and_reap(child: i32) -> i32 {
    let mut wait = 0;
    // SAFETY: our own child, not yet reaped.
    unsafe {
        libc::kill(child, libc::SIGKILL);
        libc::waitpid(child, &mut wait, 0);
    }
    wait
}

/// The sandbox process stopped talking without reporting an exit status.
fn died(child: i32) -> Result<i32> {
    // If it already exited, killing it changes nothing and we learn why.
    let wait = kill_and_reap(child);
    if libc::WIFSIGNALED(wait) && libc::WTERMSIG(wait) == libc::SIGSYS {
        return err("the sandbox process made a forbidden system call and was killed");
    }
    Ok(125)
}

/// Print to stderr only if that cannot block: the caller may not be reading it.
fn warn_without_blocking(line: &str) {
    let mut fd = libc::pollfd { fd: 2, events: libc::POLLOUT, revents: 0 };
    // SAFETY: one valid pollfd.
    if unsafe { libc::poll(&mut fd, 1, 0) } == 1 && fd.revents & libc::POLLOUT != 0 {
        write_fd(2, line.as_bytes()).ok();
    }
}

fn memfd() -> Result<File> {
    // SAFETY: a constant, NUL-terminated name.
    let fd = unsafe { libc::memfd_create(c"mote-output".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return err(format!("memfd_create: {}", io::Error::last_os_error()));
    }
    // SAFETY: freshly created and unowned.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn write_fd(fd: i32, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
        // SAFETY: writing from a valid slice.
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        match n {
            n if n > 0 => data = &data[n as usize..],
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return err(format!("write: {}", io::Error::last_os_error())),
        }
    }
    Ok(())
}
