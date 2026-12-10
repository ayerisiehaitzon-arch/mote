//! PID 1 inside the sandbox.
//!
//! It boots once, reports READY, and is frozen there. Every sandbox is a clone
//! that wakes up on the following line, reads one request, runs it, and ends.

#[allow(dead_code)]
#[path = "../../src/proto.rs"]
mod proto;

use std::arch::asm;
use std::ffi::{CStr, OsStr};
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicPtr, Ordering};

/// Unless `--root` is given, the command runs as this unprivileged user, so it
/// cannot even reach the port that talks to the host without first breaking the
/// guest kernel.
const USER: u32 = 1000;
const WORK: &str = "/work";
const CHUNK: usize = 32 * 1024;

/// Where the shared mailbox is mapped.
static MAILBOX: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());

fn main() {
    if let Err(e) = run() {
        if MAILBOX.load(Ordering::Relaxed).is_null() {
            // No way to tell the host. Exiting panics the kernel, which does.
            println!("mote-agent: {e}");
            std::process::exit(1);
        }
        send(proto::STDERR, format!("mote-agent: {e}\n").as_bytes());
        send(proto::EXIT, &125i32.to_le_bytes());
    }
    loop {
        // SAFETY: nothing left to do; the host destroys the VM.
        unsafe { libc::pause() };
    }
}

fn run() -> io::Result<()> {
    setup_system()?;
    open_channel()?;

    send(proto::READY, &[]);
    // ------ the snapshot is taken here. Every sandbox begins below. ------

    let body = receive_request();
    let request = proto::Request::decode(&body)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad request"))?;

    reseed(&request.seed)?;
    set_clock(request.unix_nanos);

    for file in &request.files {
        let path = Path::new(WORK).join(OsStr::from_bytes(&file.name));
        write_input(&path, &file.data, file.mode)?;
    }

    let status = execute(&request)?;

    for (index, name) in request.wanted.iter().enumerate() {
        send_file(index as u32, &Path::new(WORK).join(OsStr::from_bytes(name)));
    }
    send(proto::EXIT, &status.to_le_bytes());
    Ok(())
}

// ---------------------------------------------------------------- channel

fn open_channel() -> io::Result<()> {
    // SAFETY: asking for access to exactly the four bytes of one I/O port.
    check(unsafe { libc::syscall(libc::SYS_ioperm, proto::PORT as libc::c_ulong, 4u64, 1u64) } as i32)?;
    let memory = fs::OpenOptions::new().read(true).write(true).open("/dev/mem")?;
    // SAFETY: mapping the mailbox, which is not part of the kernel's RAM.
    let address = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            proto::MAILBOX_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            memory.as_raw_fd(),
            proto::MAILBOX_ADDR as libc::off_t,
        )
    };
    if address == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    MAILBOX.store(address.cast(), Ordering::Relaxed);
    Ok(())
}

/// Put `payload` in the mailbox and tell the host.
fn send(kind: u8, payload: &[u8]) {
    let len = payload.len().min(proto::MAILBOX_SIZE);
    let number = u32::from(kind) << 24 | len as u32;
    // SAFETY: the mailbox is mapped and `len` fits in it. The `out` stops the
    // CPU until the host has dealt with the message.
    unsafe {
        std::ptr::copy_nonoverlapping(payload.as_ptr(), MAILBOX.load(Ordering::Relaxed), len);
        asm!("out dx, eax", in("dx") proto::PORT, in("eax") number, options(nostack, preserves_flags));
    }
}

/// Collect the request, one mailbox at a time.
fn receive_request() -> Vec<u8> {
    let mut data = Vec::new();
    let mut total = 4;
    while data.len() < total {
        send(proto::MORE, &[]);
        // SAFETY: the host filled the mailbox while we were stopped.
        let mailbox = unsafe {
            std::slice::from_raw_parts(MAILBOX.load(Ordering::Relaxed), proto::MAILBOX_SIZE)
        };
        if data.is_empty() {
            total = 4 + u32::from_le_bytes([mailbox[0], mailbox[1], mailbox[2], mailbox[3]]) as usize;
            data.reserve(total);
        }
        data.extend_from_slice(&mailbox[..proto::MAILBOX_SIZE.min(total - data.len())]);
    }
    data.split_off(4)
}

// ---------------------------------------------------------------- setup

fn check(result: i32) -> io::Result<i32> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn mount(kind: &CStr, target: &CStr, options: &CStr) -> io::Result<()> {
    // SAFETY: NUL-terminated strings.
    check(unsafe {
        libc::mkdir(target.as_ptr(), 0o755);
        libc::mount(kind.as_ptr(), target.as_ptr(), kind.as_ptr(), 0, options.as_ptr().cast())
    })
    .map(drop)
    .map_err(|e| io::Error::new(e.kind(), format!("mount {target:?}: {e}")))
}

fn setup_system() -> io::Result<()> {
    mount(c"proc", c"/proc", c"")?;
    mount(c"sysfs", c"/sys", c"")?;
    mount(c"devtmpfs", c"/dev", c"mode=0755")?;
    mount(c"devpts", c"/dev/pts", c"")?;
    mount(c"tmpfs", c"/dev/shm", c"mode=1777")?;
    mount(c"tmpfs", c"/tmp", c"mode=1777")?;
    mount(c"tmpfs", c"/work", c"mode=0755,uid=1000,gid=1000")?;
    for (link, target) in [
        ("/dev/fd", "/proc/self/fd"),
        ("/dev/stdin", "/proc/self/fd/0"),
        ("/dev/stdout", "/proc/self/fd/1"),
        ("/dev/stderr", "/proc/self/fd/2"),
    ] {
        std::os::unix::fs::symlink(target, link).ok();
    }
    // SAFETY: a valid name and its length.
    unsafe { libc::sethostname(c"mote".as_ptr(), 4) };
    loopback_up();
    Ok(())
}

/// `ip link set lo up`: programs may talk to themselves. There is nothing else.
fn loopback_up() {
    // SAFETY: a zeroed ifreq naming "lo", passed to the matching ioctls.
    unsafe {
        let socket = libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0);
        if socket < 0 {
            return;
        }
        let mut request: libc::ifreq = std::mem::zeroed();
        request.ifr_name[0] = b'l' as libc::c_char;
        request.ifr_name[1] = b'o' as libc::c_char;
        if libc::ioctl(socket, libc::SIOCGIFFLAGS as _, &mut request) == 0 {
            request.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short;
            libc::ioctl(socket, libc::SIOCSIFFLAGS as _, &request);
        }
        libc::close(socket);
    }
}

// ---------------------------------------------------------------- per clone

/// Clones share their memory image, including the random number generator.
/// Mix in the host's fresh seed and force a reseed before anything runs.
fn reseed(seed: &[u8; 64]) -> io::Result<()> {
    #[repr(C)]
    struct RandPoolInfo {
        entropy_count: i32,
        buf_size: i32,
        buf: [u8; 64],
    }
    const RNDADDENTROPY: u32 = 0x4008_5203;
    const RNDRESEEDCRNG: u32 = 0x5207;
    let info = RandPoolInfo { entropy_count: 512, buf_size: 64, buf: *seed };
    let random = fs::OpenOptions::new().write(true).open("/dev/urandom")?;
    // SAFETY: `info` matches `struct rand_pool_info`.
    unsafe {
        check(libc::ioctl(random.as_raw_fd(), RNDADDENTROPY as _, &info))?;
        check(libc::ioctl(random.as_raw_fd(), RNDRESEEDCRNG as _))?;
    }
    Ok(())
}

/// The clone's clock stopped when the snapshot was taken.
fn set_clock(unix_nanos: u64) {
    let time = libc::timespec {
        tv_sec: (unix_nanos / 1_000_000_000) as _,
        tv_nsec: (unix_nanos % 1_000_000_000) as _,
    };
    // SAFETY: a valid timespec.
    unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &time) };
}

fn write_input(path: &Path, data: &[u8], mode: u32) -> io::Result<()> {
    use std::os::unix::fs::{chown, PermissionsExt};
    if let Some(parent) = path.parent() {
        let missing: Vec<PathBuf> =
            parent.ancestors().take_while(|p| !p.exists()).map(Into::into).collect();
        fs::create_dir_all(parent)?;
        for dir in missing {
            chown(dir, Some(USER), Some(USER))?;
        }
    }
    fs::write(path, data)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    chown(path, Some(USER), Some(USER))
}

fn execute(request: &proto::Request) -> io::Result<i32> {
    let Some((program, arguments)) = request.argv.split_first() else {
        return Ok(0);
    };
    let program = OsStr::from_bytes(program);

    // SAFETY: a constant name; the new descriptor is owned by the File.
    let mut stdin = unsafe {
        File::from_raw_fd(check(libc::memfd_create(c"stdin".as_ptr(), libc::MFD_CLOEXEC))?)
    };
    stdin.write_all(&request.stdin)?;
    stdin.rewind()?;

    let mut command = Command::new(program);
    command
        .args(arguments.iter().map(|a| OsStr::from_bytes(a)))
        .env_clear()
        .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", WORK)
        .env("USER", "sandbox")
        .env("LANG", "C.UTF-8")
        .envs(request.env.iter().filter_map(|kv| {
            let eq = kv.iter().position(|&b| b == b'=')?;
            Some((OsStr::from_bytes(&kv[..eq]), OsStr::from_bytes(&kv[eq + 1..])))
        }))
        .current_dir(WORK)
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if !request.root {
        command.uid(USER).gid(USER);
    }

    // Permission to use an I/O port survives fork and exec, even into another
    // user. Give it up in the child before the command starts.
    // SAFETY: one system call between fork and exec.
    unsafe {
        command.pre_exec(|| {
            let port = proto::PORT as libc::c_ulong;
            check(libc::syscall(libc::SYS_ioperm, port, 4u64, 0u64) as i32).map(drop)
        });
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            send(proto::STDERR, format!("mote: {}: {e}\n", program.to_string_lossy()).as_bytes());
            return Ok(if e.kind() == io::ErrorKind::NotFound { 127 } else { 126 });
        }
    };

    let out = child.stdout.take().expect("piped");
    let err = child.stderr.take().expect("piped");
    // SAFETY: our own child, not yet waited for.
    let pidfd = check(unsafe { libc::syscall(libc::SYS_pidfd_open, child.id(), 0) } as i32)?;
    forward(pidfd, [(out.as_raw_fd(), proto::STDOUT), (err.as_raw_fd(), proto::STDERR)])?;

    let status = child.wait()?;
    Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

/// Stream both pipes to the host until the command exits.
fn forward(pidfd: i32, pipes: [(i32, u8); 2]) -> io::Result<()> {
    let watch = |fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let mut fds = [watch(pipes[0].0), watch(pipes[1].0), watch(pidfd)];
    for (fd, _) in pipes {
        // SAFETY: setting a flag on a descriptor we own.
        check(unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) })?;
    }
    let mut buffer = vec![0u8; CHUNK];
    let mut exited = false;
    // After exit, a background process may still hold the pipes open and keep
    // writing; take what is already there, within reason, and stop.
    let mut leftover = 128;
    while !exited {
        // SAFETY: three valid pollfds.
        if unsafe { libc::poll(fds.as_mut_ptr(), 3, -1) } < 0 {
            continue;
        }
        exited = fds[2].revents != 0;
        for (slot, (fd, kind)) in fds.iter_mut().zip(pipes) {
            if slot.fd < 0 || (slot.revents == 0 && !exited) {
                continue;
            }
            loop {
                // SAFETY: reading into our buffer.
                let n = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), CHUNK) };
                if n > 0 {
                    send(kind, &buffer[..n as usize]);
                    if exited {
                        leftover -= 1;
                    }
                    if !exited || leftover == 0 {
                        break;
                    }
                } else {
                    if n == 0 {
                        slot.fd = -1; // end of file: stop polling it
                    }
                    break;
                }
            }
        }
    }
    Ok(())
}

fn send_file(index: u32, path: &Path) {
    let result = (|| -> io::Result<()> {
        let mut file = File::open(path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
        }
        let mut buffer = vec![0u8; 4 + CHUNK];
        buffer[..4].copy_from_slice(&index.to_le_bytes());
        loop {
            let n = file.read(&mut buffer[4..])?;
            if n == 0 {
                return Ok(());
            }
            send(proto::FILE_DATA, &buffer[..4 + n]);
        }
    })();
    match result {
        Ok(()) => send(proto::FILE_DONE, &index.to_le_bytes()),
        Err(e) => send(
            proto::STDERR,
            format!("mote: cannot get {}: {e}\n", path.display()).as_bytes(),
        ),
    }
}
