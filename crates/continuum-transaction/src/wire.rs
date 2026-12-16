//! Big-endian, length-prefixed encoding helpers. Decoding is strict: every
//! length is bounded and trailing bytes are an error, so a value has one encoding.

use continuum_kernel::{ChangeId, GitObjectId};
use sha2::{Digest, Sha256};

/// Why bytes are not a valid record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed(pub &'static str);

pub(crate) fn sha256(domain: &[u8], bytes: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(domain);
    hash.update(bytes);
    hash.finalize().into()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn put_u16(out: &mut Vec<u8>, n: u16) {
    out.extend_from_slice(&n.to_be_bytes());
}

pub(crate) fn put_u32(out: &mut Vec<u8>, n: usize) {
    // Every count is bounded far below u32::MAX by the types that write it.
    debug_assert!(u32::try_from(n).is_ok(), "count {n} over u32");
    out.extend_from_slice(&u32::try_from(n).unwrap_or(u32::MAX).to_be_bytes());
}

/// A text field, length first. Callers pass only validated names of at most
/// 256 bytes, so the length always fits.
pub(crate) fn put_text(out: &mut Vec<u8>, text: &str) {
    debug_assert!(text.len() <= usize::from(u16::MAX), "text over u16 length");
    put_u16(out, u16::try_from(text.len()).unwrap_or(u16::MAX));
    out.extend_from_slice(text.as_bytes());
}

pub(crate) fn put_change(out: &mut Vec<u8>, id: &ChangeId) {
    put_u16(out, id.schema_version());
    out.push(id.hash_algorithm());
    out.extend_from_slice(id.digest());
}

pub(crate) fn put_object(out: &mut Vec<u8>, id: &GitObjectId) {
    out.push(id.format());
    out.extend_from_slice(id.as_bytes());
}

/// A cursor over bytes being decoded.
pub(crate) struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], Malformed> {
        if self.0.len() < n {
            return Err(Malformed("truncated"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], Malformed> {
        let bytes = self.take(N)?;
        bytes.try_into().map_err(|_| Malformed("truncated"))
    }

    pub fn u8(&mut self) -> Result<u8, Malformed> {
        Ok(self.array::<1>()?[0])
    }

    pub fn u16(&mut self) -> Result<u16, Malformed> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    /// A count of at most `max` items.
    pub fn count(&mut self, max: usize) -> Result<usize, Malformed> {
        let n = u32::from_be_bytes(self.array()?) as usize;
        if n > max {
            return Err(Malformed("count over its bound"));
        }
        Ok(n)
    }

    pub fn text(&mut self) -> Result<&'a str, Malformed> {
        let len = usize::from(self.u16()?);
        std::str::from_utf8(self.take(len)?).map_err(|_| Malformed("text is not UTF-8"))
    }

    pub fn change(&mut self) -> Result<ChangeId, Malformed> {
        let schema = self.u16()?;
        let hash = self.u8()?;
        let digest = self.array()?;
        ChangeId::from_parts(schema, hash, digest).map_err(|_| Malformed("change id"))
    }

    pub fn object(&mut self) -> Result<GitObjectId, Malformed> {
        match self.u8()? {
            1 => Ok(GitObjectId::Sha1(self.array()?)),
            2 => Ok(GitObjectId::Sha256(self.array()?)),
            _ => Err(Malformed("git object format")),
        }
    }

    pub fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }

    pub fn finish(self) -> Result<(), Malformed> {
        if self.0.is_empty() {
            return Ok(());
        }
        Err(Malformed("trailing bytes"))
    }
}
