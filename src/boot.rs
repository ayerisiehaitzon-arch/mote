//! Cold boot, used only once to build the template: load an uncompressed
//! `vmlinux` and an initramfs, then enter the kernel through the x86-64 Linux
//! boot protocol. No firmware, no bootloader.

use kvm_bindings::{kvm_msr_entry, kvm_segment, Msrs, KVM_MAX_CPUID_ENTRIES};

use crate::vm::Vm;
use crate::{err, Result};

const GDT_ADDR: u64 = 0x500;
const IDT_ADDR: u64 = 0x520;
const ZERO_PAGE: u64 = 0x7000;
const BOOT_STACK: u64 = 0x8ff0;
const PML4: u64 = 0x9000;
const PDPT: u64 = 0xa000;
const PD: u64 = 0xb000;
const CMDLINE: u64 = 0x2_0000;
const HIGH_MEMORY: u64 = 0x10_0000;

pub fn load(vm: &mut Vm, kernel: &[u8], initrd: &[u8], cmdline: &str) -> Result<()> {
    let entry = load_elf(vm, kernel)?;

    // The initramfs goes at the very top of RAM, page aligned.
    let top = vm.mem.len() as u64;
    let initrd_addr = top
        .checked_sub(initrd.len() as u64)
        .map(|a| a & !0xfff)
        .filter(|&a| a > 0x400_0000)
        .ok_or("not enough memory for this initramfs; raise --mem")?;
    vm.mem.write(initrd_addr, initrd)?;

    let mut line = cmdline.as_bytes().to_vec();
    line.push(0);
    vm.mem.write(CMDLINE, &line)?;

    write_zero_page(vm, initrd_addr, initrd.len() as u32, line.len() as u32)?;
    setup_cpu(vm, entry)
}

fn load_elf(vm: &mut Vm, elf: &[u8]) -> Result<u64> {
    if elf.len() < 64 || &elf[..4] != b"\x7fELF" || elf[4] != 2 {
        return err("kernel must be an uncompressed 64-bit ELF vmlinux");
    }
    let u64_at = |o: usize| -> Result<u64> {
        let b = elf.get(o..o + 8).ok_or("kernel ELF is truncated")?;
        Ok(u64::from_le_bytes(b.try_into()?))
    };
    let entry = u64_at(24)?;
    let phoff = u64_at(32)? as usize;
    let phentsize = u16::from_le_bytes([elf[54], elf[55]]) as usize;
    let phnum = u16::from_le_bytes([elf[56], elf[57]]) as usize;
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        let kind = u64_at(ph)? as u32;
        if kind != 1 {
            continue; // not PT_LOAD
        }
        let offset = u64_at(ph + 8)? as usize;
        let paddr = u64_at(ph + 24)?;
        let filesz = u64_at(ph + 32)? as usize;
        if filesz == 0 {
            continue;
        }
        let data = elf.get(offset..offset + filesz).ok_or("kernel ELF is truncated")?;
        if paddr < HIGH_MEMORY {
            return err("kernel segment below 1 MiB");
        }
        vm.mem.write(paddr, data)?;
    }
    Ok(entry)
}

/// `struct boot_params`, filled in by offset.
fn write_zero_page(vm: &mut Vm, initrd: u64, initrd_len: u32, cmdline_len: u32) -> Result<()> {
    let mut page = [0u8; 4096];
    let mut put = |off: usize, bytes: &[u8]| page[off..off + bytes.len()].copy_from_slice(bytes);

    put(0x1fe, &0xaa55u16.to_le_bytes()); // boot_flag
    put(0x202, &0x5372_6448u32.to_le_bytes()); // "HdrS"
    put(0x210, &[0xff]); // type_of_loader
    put(0x211, &[0x01]); // loadflags: LOADED_HIGH
    put(0x218, &(initrd as u32).to_le_bytes()); // ramdisk_image
    put(0x21c, &initrd_len.to_le_bytes()); // ramdisk_size
    put(0x228, &(CMDLINE as u32).to_le_bytes()); // cmd_line_ptr
    put(0x230, &0x0100_0000u32.to_le_bytes()); // kernel_alignment
    put(0x238, &cmdline_len.to_le_bytes()); // cmdline_size

    // e820 map: conventional memory, then everything above 1 MiB.
    let entries = [(0u64, 0x9_fc00u64), (HIGH_MEMORY, vm.mem.len() as u64 - HIGH_MEMORY)];
    put(0x1e8, &[entries.len() as u8]);
    for (i, (addr, size)) in entries.iter().enumerate() {
        let off = 0x2d0 + i * 20;
        put(off, &addr.to_le_bytes());
        put(off + 8, &size.to_le_bytes());
        put(off + 16, &1u32.to_le_bytes()); // usable RAM
    }
    vm.mem.write(ZERO_PAGE, &page)
}

/// Put the vCPU straight into 64-bit mode with the first 1 GiB identity mapped.
fn setup_cpu(vm: &mut Vm, entry: u64) -> Result<()> {
    let mut cpuid = vm.kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES)?;
    for e in cpuid.as_mut_slice() {
        match e.function {
            1 => {
                e.ecx |= 1 << 31; // running under a hypervisor
                e.ebx &= 0x00ff_ffff; // APIC id 0
            }
            0xb | 0x1f => e.edx = 0,
            _ => {}
        }
    }
    vm.vcpu.set_cpuid2(&cpuid)?;

    let gdt: [u64; 4] = [0, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff];
    for (i, entry) in gdt.iter().enumerate() {
        vm.mem.write(GDT_ADDR + i as u64 * 8, &entry.to_le_bytes())?;
    }
    vm.mem.write(IDT_ADDR, &0u64.to_le_bytes())?;

    vm.mem.write(PML4, &(PDPT | 3).to_le_bytes())?;
    vm.mem.write(PDPT, &(PD | 3).to_le_bytes())?;
    for i in 0..512u64 {
        vm.mem.write(PD + i * 8, &((i << 21) | 0x83).to_le_bytes())?;
    }

    let code = kvm_segment {
        base: 0,
        limit: 0xfffff,
        selector: 0x10,
        type_: 0xb,
        present: 1,
        s: 1,
        l: 1,
        g: 1,
        ..Default::default()
    };
    let data = kvm_segment { selector: 0x18, type_: 0x3, l: 0, db: 1, ..code };

    let mut sregs = vm.vcpu.get_sregs()?;
    sregs.gdt.base = GDT_ADDR;
    sregs.gdt.limit = 31;
    sregs.idt.base = IDT_ADDR;
    sregs.idt.limit = 7;
    sregs.cs = code;
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.cr3 = PML4;
    sregs.cr4 |= 1 << 5; // PAE
    sregs.cr0 |= 1 | (1 << 31); // PE | PG
    sregs.efer |= (1 << 8) | (1 << 10); // LME | LMA
    vm.vcpu.set_sregs(&sregs)?;

    let mut regs = vm.vcpu.get_regs()?;
    regs.rflags = 2;
    regs.rip = entry;
    regs.rsp = BOOT_STACK;
    regs.rbp = BOOT_STACK;
    regs.rsi = ZERO_PAGE;
    vm.vcpu.set_regs(&regs)?;

    let mut fpu = vm.vcpu.get_fpu()?;
    fpu.fcw = 0x37f;
    fpu.mxcsr = 0x1f80;
    vm.vcpu.set_fpu(&fpu)?;

    let msr = |index, data| kvm_msr_entry { index, data, ..Default::default() };
    let msrs = Msrs::from_entries(&[
        msr(0x1a0, 1),       // IA32_MISC_ENABLE: fast strings
        msr(0x2ff, 0xc06),   // MTRRs on, default write-back
    ])?;
    vm.vcpu.set_msrs(&msrs)?;
    Ok(())
}
