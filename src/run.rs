//! The vCPU loop. Everything arriving from the guest is hostile input.

use std::ops::ControlFlow;

use kvm_ioctls::VcpuExit;

use crate::vm::Vm;
use crate::{err, proto, Result};

const SERIAL_DATA: u16 = 0x3f8;
const SERIAL_STATUS: u16 = 0x3fd;
const KEYBOARD_COMMAND: u16 = 0x64;

/// Run the guest, handing it `request` piece by piece as it asks, and passing
/// every other message it sends to `on_message`, until that breaks.
///
/// The whole "device model" is this function: one port, plus two serial
/// registers so a kernel can print its boot log with `--debug`.
pub fn drive(
    vm: &mut Vm,
    request: &[u8],
    debug: bool,
    mut on_message: impl FnMut(u8, &[u8]) -> Result<ControlFlow<()>>,
) -> Result<()> {
    let mut sent = 0;
    loop {
        let exit = match vm.vcpu.run() {
            Ok(exit) => exit,
            Err(e) if e.errno() == libc::EINTR || e.errno() == libc::EAGAIN => continue,
            Err(e) => return err(format!("KVM_RUN: {e}")),
        };
        match exit {
            VcpuExit::IoOut(proto::PORT, data) => {
                let Ok(bytes) = <[u8; 4]>::try_from(data) else {
                    return err("guest sent a malformed message");
                };
                let number = u32::from_le_bytes(bytes);
                let (kind, len) = ((number >> 24) as u8, (number & 0x00ff_ffff) as usize);
                if len > proto::MAILBOX_SIZE {
                    return err("guest sent an oversized message");
                }
                if kind == proto::MORE {
                    let n = proto::MAILBOX_SIZE.min(request.len() - sent);
                    vm.mailbox.write(0, &request[sent..sent + n])?;
                    sent += n;
                } else if on_message(kind, &vm.mailbox.as_slice()[..len])?.is_break() {
                    // The guest is stopped (it has one CPU, and we are not
                    // running it), so the payload cannot change under us.
                    return Ok(());
                }
            }
            VcpuExit::IoOut(SERIAL_DATA, data) => {
                if debug {
                    // SAFETY: writing a valid buffer to stderr.
                    unsafe { libc::write(2, data.as_ptr().cast(), data.len()) };
                }
            }
            VcpuExit::IoIn(SERIAL_STATUS, data) => data.fill(0x60), // always ready
            VcpuExit::IoOut(KEYBOARD_COMMAND, [0xfe, ..]) => {
                return err("guest rebooted (kernel panic?); try `mote snapshot --debug`");
            }
            VcpuExit::IoIn(_, data) => data.fill(0),
            VcpuExit::MmioRead(_, data) => data.fill(0),
            VcpuExit::IoOut(..) | VcpuExit::MmioWrite(..) => {}
            VcpuExit::Shutdown => return err("guest crashed (triple fault)"),
            other => return err(format!("unexpected VM exit: {other:?}")),
        }
    }
}
