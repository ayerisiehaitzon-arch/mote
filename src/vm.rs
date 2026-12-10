//! A KVM virtual machine with one vCPU and nothing attached to it.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

use kvm_bindings::{kvm_pit_config, kvm_userspace_memory_region, KVM_PIT_SPEAKER_DUMMY};
use kvm_ioctls::{Kvm, VcpuFd, VmFd};

use crate::{err, proto, Result};

/// Guest RAM: one contiguous mapping starting at guest-physical address 0.
pub struct GuestMemory {
    ptr: *mut u8,
    len: usize,
}

impl GuestMemory {
    /// Zeroed memory, used to boot the template.
    pub fn anonymous(len: usize) -> Result<Self> {
        Self::map(len, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0)
    }

    /// A copy-on-write view of the memory stored at `offset` in a snapshot.
    /// Pages are shared between all sandboxes until one of them writes, and
    /// writes never reach the file.
    pub fn copy_on_write(file: &File, offset: u64, len: usize) -> Result<Self> {
        let actual = file.metadata()?.len();
        if actual < offset + len as u64 {
            return err("snapshot is truncated; rebuild it");
        }
        Self::map(len, libc::MAP_PRIVATE, file.as_raw_fd(), offset)
    }

    fn map(len: usize, flags: i32, fd: i32, offset: u64) -> Result<Self> {
        // SAFETY: a fresh mapping at an address chosen by the kernel.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                flags | libc::MAP_NORESERVE,
                fd,
                offset as libc::off_t,
            )
        };
        if ptr == libc::MAP_FAILED {
            return err(format!("mmap guest memory: {}", io::Error::last_os_error()));
        }
        Ok(GuestMemory { ptr: ptr.cast(), len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: the mapping lives as long as `self`. Only used while the
        // vCPU is stopped.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    pub fn write(&mut self, addr: u64, data: &[u8]) -> Result<()> {
        let start = usize::try_from(addr).ok();
        match start.and_then(|s| s.checked_add(data.len()).map(|e| (s, e))) {
            Some((s, e)) if e <= self.len => {
                // SAFETY: bounds checked just above.
                unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(s), data.len()) };
                Ok(())
            }
            _ => err(format!("write of {} bytes at {addr:#x} is outside guest memory", data.len())),
        }
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `map` returned.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

pub struct Vm {
    // Field order matters: the vCPU and VM must close before memory is unmapped.
    pub vcpu: VcpuFd,
    pub vm: VmFd,
    pub kvm: Kvm,
    pub mem: GuestMemory,
    /// See [`proto`]. Not part of snapshots: every VM gets a blank one.
    pub mailbox: GuestMemory,
}

impl Vm {
    pub fn new(mem: GuestMemory) -> Result<Vm> {
        let kvm = Kvm::new().map_err(|e| {
            format!("cannot open /dev/kvm ({e}). Is virtualization enabled, and are you in the kvm group?")
        })?;
        let vm = kvm.create_vm()?;
        let mailbox = GuestMemory::anonymous(proto::MAILBOX_SIZE)?;
        // Registering memory waits for a kernel grace period, which is far
        // shorter while the VM has no interrupt controller or timer yet.
        for (slot, (addr, m)) in [(0, &mem), (proto::MAILBOX_ADDR, &mailbox)].into_iter().enumerate() {
            let region = kvm_userspace_memory_region {
                slot: slot as u32,
                flags: 0,
                guest_phys_addr: addr,
                memory_size: m.len() as u64,
                userspace_addr: m.as_slice().as_ptr() as u64,
            };
            // SAFETY: both mappings are owned by the returned struct and
            // outlive the VM.
            unsafe { vm.set_user_memory_region(region)? };
        }
        vm.set_tss_address(0xfffb_d000)?;
        vm.create_irq_chip()?;
        vm.create_pit2(kvm_pit_config { flags: KVM_PIT_SPEAKER_DUMMY, ..Default::default() })?;
        let vcpu = vm.create_vcpu(0)?;
        Ok(Vm { vcpu, vm, kvm, mem, mailbox })
    }
}
