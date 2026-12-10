# mote

**Every command gets its own virtual machine. It costs about 7 milliseconds.**

[中文说明](README.zh-CN.md)

[![ci](https://github.com/ayerisiehaitzon-arch/mote/actions/workflows/ci.yml/badge.svg)](https://github.com/ayerisiehaitzon-arch/mote/actions/workflows/ci.yml)

mote runs code you do not trust, such as whatever an AI agent just wrote, inside a fresh hardware-isolated VM, and throws the VM away afterwards.

```console
$ mote run -- python3 -c 'print("hello from a VM that did not exist 20 ms ago")'
hello from a VM that did not exist 20 ms ago

$ mote run --root -- sh -c 'rm -rf /* 2>/dev/null; echo "still standing"'
still standing

$ mote run -f analyse.py -f data.csv -g report.txt -- python3 analyse.py
```

- **Light.** One static binary, about 0.5 MB, from about 1,600 lines of Rust. No daemon, no Docker, no container images. A sandbox uses about 1 MB of memory of its own (6 MB when running Python).
- **Fast.** About 7 ms from calling it to having the result, within a millisecond of [bubblewrap](https://github.com/containers/bubblewrap), a sandbox that uses no VM at all. Over 1,000 sandboxes per second on a desktop CPU.
- **Secure.** A real VM boundary (KVM), with no network card, no disk and no shared folder. The guest can do exactly one thing to the host: write a number to one I/O port.

## Numbers

Whole-process wall clock, 100 runs each, on an AMD Ryzen AI Max+ 395 under WSL2. That is *nested* virtualization, so bare-metal Linux has less overhead to pay; we have not measured it there.

| | median | 95th percentile |
|---|---|---|
| **mote** `true` | 6.6 ms | 7.5 ms |
| **mote** `python3 -c 1` | 24.3 ms | 32.9 ms |
| bubblewrap `true` (no VM, shares your kernel) | 5.9 ms | 6.8 ms |
| no sandbox `true` | 0.7 ms | 1.1 ms |
| no sandbox `python3 -c 1` | 13.7 ms | 15.8 ms |

Run `python3 bench/bench.py` to measure your own machine.

## How it works

```
mote snapshot  (once, ~1 s)          mote run  (every time, ~7 ms)

 boot a minimal Linux VM              map the saved memory copy-on-write
 wait until it is idle         ──►    restore the CPU registers
 save its memory and CPU              hand it your command
                                      collect the output, destroy the VM
```

Nothing boots when you run a command. Each sandbox is a clone of a machine that has already booted, sharing its memory until it writes to it.

Three details make the clone fast and safe:

- **Prefetching.** While making the snapshot, mote runs a throwaway clone and records which memory pages a shell command and a Python script touch. Later clones get those pages mapped before they start instead of stopping thousands of times to ask for them.
- **Fresh randomness.** Clones start from identical memory, including the random number generator. Each one is reseeded from the host before your command runs.
- **No waiting for cleanup.** Tearing a VM down takes longer than running most commands, so mote returns the result first and cleans up behind you.

## Security

Assume everything inside the sandbox is hostile and has root. What stands between it and your machine:

1. **Hardware virtualization.** The code runs against its own kernel. A Linux privilege escalation inside the sandbox wins root on a VM that is about to be deleted.
2. **Almost nothing to attack.** There is no emulated hardware: no virtio, network, disk, PCI or USB. The host code that reads guest input is one short function ([`src/run.rs`](src/run.rs)).
3. **A locked-down host process.** The process driving the VM runs under a seccomp allowlist: it cannot open or map files, create sockets, start programs or make memory executable, and the only `ioctl` it may make is "run the VM". It also closes every inherited file descriptor, wipes the inherited environment, caps its own memory, and drops root if it had it ([`src/jail.rs`](src/jail.rs)).
4. **Unprivileged by default.** Inside the VM your command is an ordinary user unless you pass `--root`.

[`tests/test.sh`](tests/test.sh) checks these, including a [program](tests/hostile.c) that takes root inside the VM and throws malformed messages at the host.

**What this does not protect against:** bugs in KVM or in the CPU itself, including speculative-execution side channels. mote is new and has had no external audit.

## Install

You need x86-64 Linux with `/dev/kvm`. On Windows 11, use WSL2; it works out of the box.

```bash
sudo apt install build-essential flex bison bc libelf-dev libssl-dev cpio xz-utils curl
curl -sSf https://sh.rustup.rs | sh && rustup target add x86_64-unknown-linux-musl

git clone https://github.com/ayerisiehaitzon-arch/mote && cd mote
./scripts/build.sh                       # a few minutes, mostly the guest kernel
sudo install dist/mote /usr/local/bin/
```

## Usage

```
mote run [OPTIONS] [--] COMMAND [ARGS...]

  -t, --timeout SECS      kill the sandbox after this long      [default: 30]
  -i, --stdin             pass stdin to COMMAND
  -f, --file HOST[:NAME]  copy a file into the sandbox (repeatable)
  -g, --get NAME[:HOST]   copy a file out when COMMAND exits (repeatable)
  -e, --env KEY=VALUE     set an environment variable (repeatable)
      --root              run as root inside the sandbox
      --max-output MIB    cap on everything sent back           [default: 16]
      --snapshot DIR      [default: $MOTE_SNAPSHOT or ~/.mote/snapshot]
      --time              report how long it took
```

The exit status is the command's own, `124` on timeout, or `125` if mote itself failed.

Calling it from a program needs no SDK:

```python
import subprocess

result = subprocess.run(
    ["mote", "run", "-t", "5", "-i", "python3"],
    input=untrusted_code, capture_output=True, text=True,
)
```

### Adding software to the sandbox

The sandbox has no network, so install what you need into the image:

```bash
sudo MOTE_PACKAGES="python3 py3-numpy nodejs git" ./scripts/build-rootfs.sh
mote snapshot --kernel dist/vmlinux --rootfs dist/rootfs.cpio --mem 512 \
    --warm node='node -e 1'      # optional: make `mote run node` start faster
```

Packages come from [Alpine Linux](https://pkgs.alpinelinux.org/packages).

## Limits

- No network, on purpose.
- x86-64 Linux hosts only. One virtual CPU per sandbox.
- A snapshot works only on the machine that made it.
- Clones get fresh randomness, but share what the kernel fixed at boot, such as stack canaries and the memory layout of the process that was already running. They still cannot reach each other. Where that matters, give each trust domain its own snapshot.
- Files travel through memory, so this is not the way to move gigabytes.

## License

[Apache-2.0](LICENSE). The guest image you build contains the Linux kernel (GPL-2.0) and Alpine packages under their own licenses.
