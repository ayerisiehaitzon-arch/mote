//! Freeze a booted VM to disk, and bring clones of it back.
//!
//! A snapshot is a directory:
//! * `image`: CPU and interrupt-controller registers in the first 64 KiB, then
//!   guest RAM (sparse), which clones map copy-on-write. It is one file so that
//!   rebuilding a snapshot can never pair old registers with new memory.
//! * `hot`, `hot.python3`, ...: which pages a kind of command touches, so
//!   clones can have them mapped up front instead of faulting one by one.
//!
//! The registers are raw KVM structures, so a snapshot is only valid on the
//! machine (CPU model and kernel) that created it.

use std::fs::{self, File};
use std::mem::size_of;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use kvm_bindings::{
    kvm_clock_data, kvm_cpuid_entry2, kvm_debugregs, kvm_irqchip, kvm_lapic_state, kvm_mp_state,
    kvm_msr_entry, kvm_pit_state2, kvm_regs, kvm_sregs, kvm_vcpu_events, kvm_xcrs, kvm_xsave,
    CpuId, Msrs, KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE,
    KVM_MAX_CPUID_ENTRIES,
};

use crate::vm::{GuestMemory, Vm};
use crate::{err, Result};

const MAGIC: &[u8; 8] = b"MOTE\0\0\0\x02";
/// Where guest memory starts inside the image.
const HEADER: usize = 64 * 1024;
const PAGE: usize = 4096;
const MAX_MSRS_PER_CALL: usize = 256;
const MSR_TSC_DEADLINE: u32 = 0x6e0;
/// MSRs that matter but are missing from KVM's index list on some hosts.
const EXTRA_MSRS: [u32; 5] = [0x10, 0x1a0, 0x277, 0x2ff, MSR_TSC_DEADLINE];

/// A run of neighbouring pages in guest memory.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Range {
    offset: u64,
    len: u64,
    /// Non-zero if the guest wrote to these pages, so each clone needs a copy.
    written: u64,
}

pub struct Snapshot {
    hot: Vec<Range>,
    pub mem_size: u64,
    cpuid: Vec<kvm_cpuid_entry2>,
    msrs: Vec<kvm_msr_entry>,
    mp_state: kvm_mp_state,
    regs: kvm_regs,
    sregs: kvm_sregs,
    xsave: Box<kvm_xsave>,
    xcrs: kvm_xcrs,
    debug_regs: kvm_debugregs,
    lapic: kvm_lapic_state,
    events: kvm_vcpu_events,
    irqchips: [kvm_irqchip; 3],
    pit: kvm_pit_state2,
    clock: kvm_clock_data,
}

impl Snapshot {
    /// Read the state of a stopped VM.
    pub fn capture(vm: &Vm) -> Result<Snapshot> {
        let mut irqchips = [kvm_irqchip::default(); 3];
        for (chip, id) in irqchips
            .iter_mut()
            .zip([KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_IRQCHIP_IOAPIC])
        {
            chip.chip_id = id;
            vm.vm.get_irqchip(chip)?;
        }
        let mut clock = vm.vm.get_clock()?;
        clock.flags = 0;
        Ok(Snapshot {
            hot: Vec::new(),
            mem_size: vm.mem.len() as u64,
            cpuid: vm.vcpu.get_cpuid2(KVM_MAX_CPUID_ENTRIES)?.as_slice().to_vec(),
            msrs: read_msrs(vm)?,
            mp_state: vm.vcpu.get_mp_state()?,
            regs: vm.vcpu.get_regs()?,
            sregs: vm.vcpu.get_sregs()?,
            xsave: Box::new(vm.vcpu.get_xsave()?),
            xcrs: vm.vcpu.get_xcrs()?,
            debug_regs: vm.vcpu.get_debug_regs()?,
            lapic: vm.vcpu.get_lapic()?,
            events: vm.vcpu.get_vcpu_events()?,
            irqchips,
            pit: vm.vm.get_pit2()?,
            clock,
        })
    }

    /// Load this state into a freshly created VM. The order is significant.
    pub fn restore(&self, image: &File) -> Result<Vm> {
        let mem = GuestMemory::copy_on_write(image, HEADER as u64, self.mem_size as usize)?;
        let vm = Vm::new(mem)?;
        vm.vm.set_pit2(&self.pit)?;
        vm.vm.set_clock(&self.clock)?;
        for chip in &self.irqchips {
            vm.vm.set_irqchip(chip)?;
        }
        let cpuid = CpuId::from_entries(&self.cpuid).map_err(|e| format!("cpuid: {e:?}"))?;
        vm.vcpu.set_cpuid2(&cpuid)?;
        vm.vcpu.set_mp_state(self.mp_state)?;
        vm.vcpu.set_regs(&self.regs)?;
        vm.vcpu.set_sregs(&self.sregs)?;
        // SAFETY: we never enable the dynamically sized xstate features, so
        // KVM reads exactly the 4 KiB this struct holds.
        unsafe { vm.vcpu.set_xsave(&self.xsave)? };
        vm.vcpu.set_xcrs(&self.xcrs)?;
        vm.vcpu.set_debug_regs(&self.debug_regs)?;
        vm.vcpu.set_lapic(&self.lapic)?;
        for chunk in self.msrs.chunks(MAX_MSRS_PER_CALL) {
            let msrs = Msrs::from_entries(chunk).map_err(|e| format!("msrs: {e:?}"))?;
            let n = vm.vcpu.set_msrs(&msrs)?;
            if n != chunk.len() {
                return err(format!("host refused MSR {:#x}; rebuild the snapshot", chunk[n].index));
            }
        }
        vm.vcpu.set_vcpu_events(&self.events)?;
        prefetch(&vm, &self.hot);
        Ok(vm)
    }

    /// Pick the page list that suits `program`, falling back to the general one.
    pub fn use_profile(&mut self, dir: &Path, program: &[u8]) {
        let name = program.rsplit(|&b| b == b'/').next().unwrap_or_default();
        let name = String::from_utf8_lossy(name);
        // `python`, `python3` and `python3.12` all want the same pages.
        let name = if name.starts_with("python") { "python3" } else { &name };
        let specific = dir.join(format!("hot.{name}"));
        self.hot = load_hot(if specific.is_file() { specific } else { dir.join("hot") });
    }

    /// Write a new image into `dir`, replacing the old one in a single step.
    pub fn save(&self, dir: &Path, memory: &[u8]) -> Result<()> {
        fs::create_dir_all(dir)?;
        let mut out = MAGIC.to_vec();
        put(&mut out, &self.mem_size);
        put_vec(&mut out, &self.cpuid);
        put_vec(&mut out, &self.msrs);
        put(&mut out, &self.mp_state);
        put(&mut out, &self.regs);
        put(&mut out, &self.sregs);
        put(&mut out, &*self.xsave);
        put(&mut out, &self.xcrs);
        put(&mut out, &self.debug_regs);
        put(&mut out, &self.lapic);
        put(&mut out, &self.events);
        put(&mut out, &self.irqchips);
        put(&mut out, &self.pit);
        put(&mut out, &self.clock);
        if out.len() > HEADER {
            return err("CPU state does not fit in the image header");
        }

        let tmp = dir.join(format!("image.tmp.{}", std::process::id()));
        let file = File::create(&tmp)?;
        file.set_len((HEADER + memory.len()) as u64)?;
        file.write_all_at(&out, 0)?;
        // Skip zero pages so the file stays sparse.
        for (i, page) in memory.chunks(PAGE).enumerate() {
            if page.iter().any(|&b| b != 0) {
                file.write_all_at(page, (HEADER + i * PAGE) as u64)?;
            }
        }
        drop(file);
        // Page lists recorded for the previous image no longer apply.
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with("hot") {
                fs::remove_file(entry.path()).ok();
            }
        }
        fs::rename(tmp, dir.join("image"))?;
        Ok(())
    }

    /// Read the registers, and return the open image to map memory from.
    pub fn load(dir: &Path) -> Result<(Snapshot, File)> {
        let image = File::open(dir.join("image")).map_err(|e| {
            format!("no snapshot at {} ({e}). Create one with `mote snapshot`.", dir.display())
        })?;
        let mut data = vec![0; HEADER];
        image.read_exact_at(&mut data, 0).map_err(|_| "snapshot is truncated; rebuild it")?;
        let mut r = data
            .strip_prefix(MAGIC.as_slice())
            .ok_or("snapshot was made by a different version of mote; rebuild it")?;
        let r = &mut r;
        // SAFETY (all `get` calls): plain C structures made of integers, for
        // which every bit pattern is valid.
        let snapshot = unsafe {
            Snapshot {
                hot: Vec::new(),
                mem_size: get(r)?,
                cpuid: get_vec(r)?,
                msrs: get_vec(r)?,
                mp_state: get(r)?,
                regs: get(r)?,
                sregs: get(r)?,
                xsave: Box::new(get(r)?),
                xcrs: get(r)?,
                debug_regs: get(r)?,
                lapic: get(r)?,
                events: get(r)?,
                irqchips: get(r)?,
                pit: get(r)?,
                clock: get(r)?,
            }
        };
        Ok((snapshot, image))
    }
}

/// Which guest pages this clone has touched so far, read from the host's own
/// page tables.
pub fn touched_pages(vm: &Vm) -> Result<Vec<Range>> {
    const PRESENT: u64 = 1 << 63;
    const FILE_BACKED: u64 = 1 << 61; // still the shared snapshot page
    let pagemap = File::open("/proc/self/pagemap")?;
    let base = vm.mem.as_slice().as_ptr() as u64 / PAGE as u64;
    let mut entries = vec![0u8; vm.mem.len() / PAGE * 8];
    pagemap.read_exact_at(&mut entries, base * 8)?;

    let mut ranges: Vec<Range> = Vec::new();
    for (i, e) in entries.as_chunks::<8>().0.iter().enumerate() {
        let e = u64::from_le_bytes(*e);
        if e & PRESENT == 0 {
            continue;
        }
        let offset = (i * PAGE) as u64;
        let written = u64::from(e & FILE_BACKED == 0);
        match ranges.last_mut() {
            Some(r) if r.offset + r.len == offset && r.written == written => r.len += PAGE as u64,
            _ => ranges.push(Range { offset, len: PAGE as u64, written }),
        }
    }
    Ok(ranges)
}

pub fn save_hot(path: &Path, ranges: &[Range]) -> Result<()> {
    let mut out = Vec::new();
    for r in ranges {
        put(&mut out, r);
    }
    fs::write(path, out)?;
    Ok(())
}

/// Only an optimization, so a missing or odd file just means a slower start.
fn load_hot(path: PathBuf) -> Vec<Range> {
    let data = fs::read(path).unwrap_or_default();
    data.as_chunks::<{ size_of::<Range>() }>()
        .0
        .iter()
        // SAFETY: three integers, and the chunk has exactly that size.
        .map(|c| unsafe { std::ptr::read_unaligned(c.as_ptr().cast::<Range>()) })
        .collect()
}

/// Map the hot pages before the guest runs: first into this process, then into
/// the second-level page tables the CPU walks for the guest. Best effort.
fn prefetch(vm: &Vm, ranges: &[Range]) {
    const MADV_POPULATE_WRITE: i32 = 23;
    /// `_IOWR(KVMIO, 0xd5, struct kvm_pre_fault_memory)`, Linux 6.11+.
    const KVM_PRE_FAULT_MEMORY: u32 = 0xc040_aed5;
    let base = vm.mem.as_slice().as_ptr();
    let size = vm.mem.len() as u64;
    for r in ranges {
        if r.offset.checked_add(r.len).is_none_or(|end| end > size) {
            continue;
        }
        // Pages the guest will write get their private copy now.
        if r.written != 0 {
            // SAFETY: the range was just checked to be inside guest memory.
            unsafe { libc::madvise(base.add(r.offset as usize) as *mut _, r.len as usize, MADV_POPULATE_WRITE) };
        }

        // struct { gpa, size, flags, padding[5] }; the kernel advances it.
        let mut arg = [r.offset, r.len, 0, 0, 0, 0, 0, 0];
        while arg[1] > 0 {
            // SAFETY: `arg` has the size the ioctl number encodes.
            let rc = unsafe { libc::ioctl(vm.vcpu.as_raw_fd(), KVM_PRE_FAULT_MEMORY as _, &mut arg) };
            if rc != 0 {
                break;
            }
        }
    }
}

/// Every MSR that can be both read now and written back later.
fn read_msrs(vm: &Vm) -> Result<Vec<kvm_msr_entry>> {
    let mut wanted = vm.kvm.get_msr_index_list()?.as_slice().to_vec();
    wanted.extend(EXTRA_MSRS);
    wanted.sort_unstable();
    wanted.dedup();
    // The deadline timer must be restored after the TSC it is compared with.
    wanted.retain(|&i| i != MSR_TSC_DEADLINE);
    wanted.push(MSR_TSC_DEADLINE);

    let mut found = Vec::new();
    for index in wanted {
        let entry = kvm_msr_entry { index, ..Default::default() };
        let mut one = Msrs::from_entries(&[entry]).map_err(|e| format!("msrs: {e:?}"))?;
        if vm.vcpu.get_msrs(&mut one)? != 1 {
            continue;
        }
        // Writing a value back unchanged is harmless, and tells us now rather
        // than at restore time whether the host will accept it.
        if matches!(vm.vcpu.set_msrs(&one), Ok(1)) {
            found.push(one.as_slice()[0]);
        }
    }
    Ok(found)
}

fn put<T>(out: &mut Vec<u8>, value: &T) {
    // SAFETY: reading the bytes of a live value.
    let bytes = unsafe { std::slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) };
    out.extend_from_slice(bytes);
}

fn put_vec<T>(out: &mut Vec<u8>, values: &[T]) {
    put(out, &(values.len() as u64));
    for v in values {
        put(out, v);
    }
}

/// # Safety
/// `T` must be valid for any bit pattern.
unsafe fn get<T>(data: &mut &[u8]) -> Result<T> {
    if data.len() < size_of::<T>() {
        return err("snapshot state is truncated");
    }
    let value = std::ptr::read_unaligned(data.as_ptr().cast::<T>());
    *data = &data[size_of::<T>()..];
    Ok(value)
}

/// # Safety
/// `T` must be valid for any bit pattern.
unsafe fn get_vec<T>(data: &mut &[u8]) -> Result<Vec<T>> {
    let n: u64 = get(data)?;
    if n > 4096 {
        return err("snapshot state is corrupt");
    }
    (0..n).map(|_| get(data)).collect()
}
