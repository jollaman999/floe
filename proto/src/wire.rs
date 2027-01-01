use crate::error::ProtoError;

pub(crate) struct Enc(pub(crate) Vec<u8>);

impl Enc {
    pub(crate) fn new(tag: u8) -> Self {
        Self(vec![tag])
    }

    pub(crate) fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    pub(crate) fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }

    pub(crate) fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }

    pub(crate) fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }

    pub(crate) fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }

    pub(crate) fn bool(&mut self, v: bool) {
        self.0.push(u8::from(v));
    }

    pub(crate) fn bytes(&mut self, v: &[u8]) -> Result<(), ProtoError> {
        let len = u32::try_from(v.len()).map_err(|_| ProtoError::TooLarge {
            len: v.len(),
            max: u32::MAX as usize,
        })?;
        self.u32(len);
        self.0.extend_from_slice(v);
        Ok(())
    }

    pub(crate) fn str(&mut self, v: &str) -> Result<(), ProtoError> {
        self.bytes(v.as_bytes())
    }

    pub(crate) fn count(&mut self, n: usize) -> Result<(), ProtoError> {
        let n = u32::try_from(n).map_err(|_| ProtoError::TooLarge {
            len: n,
            max: u32::MAX as usize,
        })?;
        self.u32(n);
        Ok(())
    }
}

pub(crate) struct Dec<'a> {
    buf: &'a [u8],
}

impl<'a> Dec<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self { buf }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtoError> {
        if self.buf.len() < n {
            return Err(ProtoError::Truncated);
        }
        let (head, rest) = self.buf.split_at(n);
        self.buf = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ProtoError> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, ProtoError> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16, ProtoError> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, ProtoError> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, ProtoError> {
        Ok(u64::from_be_bytes(self.array()?))
    }

    pub(crate) fn i32(&mut self) -> Result<i32, ProtoError> {
        Ok(i32::from_be_bytes(self.array()?))
    }

    pub(crate) fn bool(&mut self) -> Result<bool, ProtoError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(ProtoError::BadBool(b)),
        }
    }

    pub(crate) fn bytes32(&mut self) -> Result<[u8; 32], ProtoError> {
        self.array()
    }

    pub(crate) fn bytes64(&mut self) -> Result<[u8; 64], ProtoError> {
        self.array()
    }

    pub(crate) fn bytes(&mut self) -> Result<Vec<u8>, ProtoError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.to_vec())
    }

    /// Passes over what [`Dec::bytes`] would return; returns its length.
    pub(crate) fn skip_bytes(&mut self) -> Result<usize, ProtoError> {
        let len = self.u32()? as usize;
        Ok(self.take(len)?.len())
    }

    /// Bytes left.
    pub(crate) fn left(&self) -> usize {
        self.buf.len()
    }

    pub(crate) fn string(&mut self) -> Result<String, ProtoError> {
        String::from_utf8(self.bytes()?).map_err(|_| ProtoError::BadUtf8)
    }

    /// Element count of a list. Elements are decoded one by one, so a huge count
    /// fails with `Truncated` instead of allocating.
    pub(crate) fn count(&mut self) -> Result<usize, ProtoError> {
        Ok(self.u32()? as usize)
    }

    pub(crate) fn finish(self) -> Result<(), ProtoError> {
        if self.buf.is_empty() {
            Ok(())
        } else {
            Err(ProtoError::TrailingBytes)
        }
    }
}
