//! The only door between a sandbox and the host.
//!
//! There is no virtio, no network card, no disk and no shared folder. There is
//! a 64 KiB *mailbox* of memory both sides can see, and one thing the guest can
//! do to get the host's attention: write a 32-bit number to one I/O port.
//!
//! ```text
//! number = kind << 24 | length
//! ```
//!
//! `length` bytes of payload are already in the mailbox. For [`MORE`] the host
//! instead fills the mailbox with the next part of the [`Request`] before the
//! guest resumes.
//!
//! Both the host and the guest agent compile this file.

/// The I/O port the guest writes to.
pub const PORT: u16 = 0x700;

/// Guest-physical address of the mailbox, well above any guest RAM.
pub const MAILBOX_ADDR: u64 = 0xd000_0000;

/// Largest payload one message can carry.
pub const MAILBOX_SIZE: usize = 64 * 1024;

/// The guest wants the next [`MAILBOX_SIZE`] bytes of the request.
pub const MORE: u8 = b'M';
/// The template has booted. The host snapshots the VM at this exact point.
pub const READY: u8 = b'R';
pub const STDOUT: u8 = b'O';
pub const STDERR: u8 = b'E';
/// Payload: `u32` index into [`Request::wanted`], then file bytes.
pub const FILE_DATA: u8 = b'F';
/// Payload: `u32` index. The file was sent completely.
pub const FILE_DONE: u8 = b'D';
/// Payload: `i32` exit status. Always the last message.
pub const EXIT: u8 = b'X';

/// A file copied into the sandbox before the command starts.
pub struct InputFile {
    pub name: Vec<u8>,
    pub mode: u32,
    pub data: Vec<u8>,
}

/// Everything a sandbox learns about the outside world.
pub struct Request {
    /// Fresh randomness. Every clone starts from identical memory, so without
    /// this every sandbox would produce the same "random" numbers.
    pub seed: [u8; 64],
    pub unix_nanos: u64,
    /// Run as root inside the sandbox instead of an unprivileged user.
    pub root: bool,
    pub argv: Vec<Vec<u8>>,
    pub env: Vec<Vec<u8>>,
    pub stdin: Vec<u8>,
    pub files: Vec<InputFile>,
    /// Paths (relative to /work) to send back after the command exits.
    pub wanted: Vec<Vec<u8>>,
}

impl Request {
    /// Encode as `[body length: u32][body]`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![0; 4];
        out.extend_from_slice(&self.seed);
        out.extend_from_slice(&self.unix_nanos.to_le_bytes());
        out.push(self.root as u8);
        put_list(&mut out, &self.argv);
        put_list(&mut out, &self.env);
        put_bytes(&mut out, &self.stdin);
        put_u32(&mut out, self.files.len() as u32);
        for f in &self.files {
            put_bytes(&mut out, &f.name);
            put_u32(&mut out, f.mode);
            put_bytes(&mut out, &f.data);
        }
        put_list(&mut out, &self.wanted);
        let body = (out.len() - 4) as u32;
        out[..4].copy_from_slice(&body.to_le_bytes());
        out
    }

    /// Decode a body (without the length prefix).
    pub fn decode(body: &[u8]) -> Option<Request> {
        let mut r = Reader(body);
        let seed = r.take(64)?.try_into().ok()?;
        let unix_nanos = u64::from_le_bytes(r.take(8)?.try_into().ok()?);
        let root = r.take(1)?[0] != 0;
        let argv = r.list()?;
        let env = r.list()?;
        let stdin = r.bytes()?.to_vec();
        let mut files = Vec::new();
        for _ in 0..r.u32()? {
            files.push(InputFile {
                name: r.bytes()?.to_vec(),
                mode: r.u32()?,
                data: r.bytes()?.to_vec(),
            });
        }
        let wanted = r.list()?;
        Some(Request { seed, unix_nanos, root, argv, env, stdin, files, wanted })
    }
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

fn put_list(out: &mut Vec<u8>, list: &[Vec<u8>]) {
    put_u32(out, list.len() as u32);
    for item in list {
        put_bytes(out, item);
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.0.len() {
            return None;
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    fn list(&mut self) -> Option<Vec<Vec<u8>>> {
        let mut v = Vec::new();
        for _ in 0..self.u32()? {
            v.push(self.bytes()?.to_vec());
        }
        Some(v)
    }
}
