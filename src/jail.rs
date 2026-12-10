//! Confine the process that runs the guest.
//!
//! Hardware virtualization is the first wall. If a guest ever got through it,
//! it would land in a process that cannot open or map a file, create a socket,
//! start a program or make memory executable, that holds none of the caller's
//! descriptors or environment, cannot grow much, and is no longer root.

use std::io;

use crate::{err, Result};

const NOBODY: u32 = 65534;
/// `_IO(KVMIO, 0x80)`
const KVM_RUN: u32 = 0xae80;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;

/// Everything the vCPU loop needs after setup. Anything else kills the process.
const ALLOWED: &[libc::c_long] = &[
    libc::SYS_write,
    libc::SYS_close,
    libc::SYS_brk,
    libc::SYS_munmap,
    libc::SYS_mremap,
    libc::SYS_madvise,
    libc::SYS_futex,
    libc::SYS_clock_gettime,
    libc::SYS_rt_sigreturn,
    libc::SYS_rt_sigprocmask,
    libc::SYS_sigaltstack,
    libc::SYS_exit,
    libc::SYS_exit_group,
];

/// Overwrite the environment we inherited. The process that faces the guest has
/// no use for it, and callers often keep secrets there.
pub fn scrub_environment() {
    extern "C" {
        static environ: *const *mut libc::c_char;
    }
    // SAFETY: single-threaded, and nothing reads the environment afterwards.
    unsafe {
        let mut entry = environ;
        while !entry.is_null() && !(*entry).is_null() {
            std::ptr::write_bytes(*entry, 0, libc::strlen(*entry));
            entry = entry.add(1);
        }
    }
}

/// Bound what this process can still allocate or write, in case it ever ends
/// up running someone else's code.
pub fn limit_resources(max_file: u64) -> Result<()> {
    const HEADROOM: u64 = 32 << 20;
    let statm = std::fs::read_to_string("/proc/self/statm")?;
    let pages: u64 = statm
        .split_whitespace()
        .next()
        .and_then(|p| p.parse().ok())
        .ok_or("cannot read /proc/self/statm")?;
    for (resource, value) in [
        (libc::RLIMIT_AS, pages * 4096 + HEADROOM),
        (libc::RLIMIT_FSIZE, max_file),
        (libc::RLIMIT_CORE, 0),
    ] {
        // SAFETY: reading and lowering our own limits.
        unsafe {
            let mut limit: libc::rlimit = std::mem::zeroed();
            if libc::getrlimit(resource, &mut limit) != 0 {
                return err(format!("getrlimit: {}", io::Error::last_os_error()));
            }
            limit.rlim_max = limit.rlim_max.min(value);
            limit.rlim_cur = limit.rlim_max;
            if libc::setrlimit(resource, &limit) != 0 {
                return err(format!("setrlimit: {}", io::Error::last_os_error()));
            }
        }
    }
    Ok(())
}

/// Die when the supervisor does. Call after changing user, which clears this.
pub fn die_with_parent(parent: i32) -> Result<()> {
    // SAFETY: setting and reading process attributes.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
            return err(format!("prctl: {}", io::Error::last_os_error()));
        }
        // It may have died before the line above ran.
        if libc::getppid() != parent {
            return err("the supervising process is gone");
        }
    }
    Ok(())
}

/// Close every file descriptor that is not listed.
pub fn close_all_except(keep: &[i32]) -> Result<()> {
    let mut keep: Vec<u32> = keep.iter().map(|&fd| fd as u32).collect();
    keep.sort_unstable();
    let mut from = 0;
    for next in keep.into_iter().map(Some).chain([None]) {
        let to = match next {
            Some(fd) if fd == from => {
                from += 1;
                continue;
            }
            Some(fd) => fd - 1,
            None => u32::MAX,
        };
        // SAFETY: closes descriptors only; the ones still in use are skipped.
        if unsafe { libc::syscall(libc::SYS_close_range, from, to, 0) } != 0 {
            return err(format!("close_range: {}", io::Error::last_os_error()));
        }
        from = next.map_or(u32::MAX, |fd| fd + 1);
    }
    Ok(())
}

pub fn drop_privileges() -> Result<()> {
    // SAFETY: plain syscalls; the process is single-threaded here.
    unsafe {
        if libc::geteuid() == 0
            && (libc::setgroups(0, std::ptr::null()) != 0
                || libc::setgid(NOBODY) != 0
                || libc::setuid(NOBODY) != 0)
        {
            return err(format!("cannot drop root: {}", io::Error::last_os_error()));
        }
    }
    Ok(())
}

pub fn seccomp() -> Result<()> {
    const LOAD: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
    const JEQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
    const JSET: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
    const RET: u16 = 0x06; // BPF_RET | BPF_K
    // offsets into `struct seccomp_data`
    const NR: u32 = 0;
    const ARCH: u32 = 4;
    const ARG1: u32 = 24;
    const ARG2: u32 = 32;
    const ARG3: u32 = 40;

    let op = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
    let allow = op(RET, 0, 0, libc::SECCOMP_RET_ALLOW);
    let kill = op(RET, 0, 0, libc::SECCOMP_RET_KILL_PROCESS);

    let mut filter = vec![op(LOAD, 0, 0, ARCH), op(JEQ, 1, 0, AUDIT_ARCH_X86_64), kill, op(LOAD, 0, 0, NR)];

    // ioctl: running the vCPU, and no other ioctl.
    filter.extend([
        op(JEQ, 0, 4, libc::SYS_ioctl as u32),
        op(LOAD, 0, 0, ARG1),
        op(JEQ, 0, 1, KVM_RUN),
        allow,
        kill,
    ]);
    // mmap: fresh anonymous memory for the allocator. Never a file (the
    // caller's redirected stdout is one), never executable.
    filter.extend([
        op(JEQ, 0, 6, libc::SYS_mmap as u32),
        op(LOAD, 0, 0, ARG3), // flags
        op(JSET, 0, 3, libc::MAP_ANONYMOUS as u32),
        op(LOAD, 0, 0, ARG2), // protection
        op(JSET, 1, 0, libc::PROT_EXEC as u32),
        allow,
        kill,
    ]);
    // mprotect: anything but making memory executable.
    filter.extend([
        op(JEQ, 0, 4, libc::SYS_mprotect as u32),
        op(LOAD, 0, 0, ARG2),
        op(JSET, 1, 0, libc::PROT_EXEC as u32),
        allow,
        kill,
    ]);
    for &nr in ALLOWED {
        filter.extend([op(JEQ, 0, 1, nr as u32), allow]);
    }
    filter.push(kill);

    let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
    // SAFETY: `program` points at `filter`, which outlives both calls.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
            || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) != 0
        {
            return err(format!("cannot install seccomp filter: {}", io::Error::last_os_error()));
        }
    }
    Ok(())
}
