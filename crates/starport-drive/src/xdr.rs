//! How numbers and names travel in NFS, see RFC 4506.

/// What was sent makes no sense.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Garbage;

pub type Read<T> = Result<T, Garbage>;

/// Takes a message apart.
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Read<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(count).ok_or(Garbage)?;
        self.0 = rest;
        Ok(taken)
    }

    pub fn array<const N: usize>(&mut self) -> Read<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| Garbage)
    }

    pub fn u32(&mut self) -> Read<u32> {
        self.array().map(u32::from_be_bytes)
    }

    pub fn u64(&mut self) -> Read<u64> {
        self.array().map(u64::from_be_bytes)
    }

    pub fn flag(&mut self) -> Read<bool> {
        self.u32().map(|flag| flag != 0)
    }

    /// Something that says how long it is, filled up to a multiple of four.
    pub fn bytes(&mut self) -> Read<&'a [u8]> {
        let length = self.u32()? as usize;
        let bytes = self.take(length)?;
        self.take(length.wrapping_neg() % 4)?;
        Ok(bytes)
    }

    pub fn option<T>(&mut self, read: impl FnOnce(&mut Self) -> Read<T>) -> Read<Option<T>> {
        if self.flag()? { read(self).map(Some) } else { Ok(None) }
    }
}

/// Puts one together.
#[derive(Default)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn u32(&mut self, value: u32) -> &mut Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn u64(&mut self, value: u64) -> &mut Self {
        self.0.extend_from_slice(&value.to_be_bytes());
        self
    }

    pub fn flag(&mut self, value: bool) -> &mut Self {
        self.u32(value.into())
    }

    pub fn raw(&mut self, bytes: &[u8]) -> &mut Self {
        self.0.extend_from_slice(bytes);
        self
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        self.u32(bytes.len() as u32).raw(bytes);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_can_be_read() {
        let mut writer = Writer::default();
        writer.u32(7).bytes(b"hello").flag(true).u64(1 << 40).bytes(b"").flag(false);
        assert_eq!(writer.0.len() % 4, 0);
        let mut reader = Reader(&writer.0);
        assert_eq!(reader.u32(), Ok(7));
        assert_eq!(reader.bytes(), Ok(&b"hello"[..]));
        assert_eq!(reader.option(Reader::u64), Ok(Some(1 << 40)));
        assert_eq!(reader.bytes(), Ok(&b""[..]));
        assert_eq!(reader.option(Reader::u64), Ok(None));
        assert_eq!(reader.u32(), Err(Garbage));
    }

    #[test]
    fn lengths_are_not_trusted() {
        assert_eq!(Reader(&[0xff; 8]).bytes(), Err(Garbage));
        assert_eq!(Reader(&[0, 0, 0, 1, b'a']).bytes(), Err(Garbage), "the filling is missing");
    }
}
