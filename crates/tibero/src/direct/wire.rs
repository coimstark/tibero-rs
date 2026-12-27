//! Messages and their fields. See `docs/protocol.md`.

use crate::Error;

/// Longest message that is accepted. Nothing legitimate comes near it.
pub(super) const MAX_BYTES: usize = 1 << 30;
pub(super) const HEADER: usize = 16;

/// Numbers of the messages that this client sends or understands.
pub(super) mod kind {
    pub const CONNECT_REPLY: u32 = 0;
    pub const SESSION_INFO: u32 = 2;
    pub const PREPARE: u32 = 3;
    pub const PREPARED: u32 = 4;
    pub const EXECUTE_DIRECT: u32 = 6;
    pub const EXECUTE: u32 = 7;
    pub const RESULT: u32 = 8;
    pub const ROWS: u32 = 11;
    pub const COUNT: u32 = 13;
    pub const CALLED: u32 = 14;
    pub const BLOCK_DONE: u32 = 15;
    pub const NEED_DATA: u32 = 16;
    pub const FETCH: u32 = 18;
    pub const FETCHED: u32 = 19;
    pub const CLOSE_CURSOR: u32 = 22;
    pub const COMMIT: u32 = 23;
    pub const ROLLBACK: u32 = 24;
    pub const CLOSE_SESSION: u32 = 28;
    pub const LOB_LENGTH: u32 = 33;
    pub const LOB_LENGTH_REPLY: u32 = 34;
    pub const LOB_READ: u32 = 35;
    pub const LOB_DATA: u32 = 36;
    pub const LONG_READ: u32 = 52;
    pub const LONG_DATA: u32 = 53;
    pub const PUT_DATA: u32 = 54;
    pub const CANCEL_STATEMENT: u32 = 65;
    pub const OK: u32 = 75;
    pub const FAILED: u32 = 76;
    pub const PING: u32 = 129;
    pub const LOGIN: u32 = 137;
    pub const READY_FOR_TLS: u32 = 144;
    pub const REQUEST_KEY: u32 = 282;
    pub const KEY: u32 = 283;
}

/// Zero bytes after a field of this length. A field that already ends on a boundary still
/// gets four.
fn padding(length: usize) -> usize {
    4 - length % 4
}

/// A message to the server.
pub(super) struct Request(Vec<u8>);

impl Request {
    pub fn new(kind: u32) -> Self {
        let mut bytes = Vec::with_capacity(64);
        bytes.extend(kind.to_be_bytes());
        // The length is filled in at the end; the sequence number is only used by the server.
        bytes.extend([0; HEADER - 4]);
        Self(bytes)
    }
    pub fn u32(mut self, value: u32) -> Self {
        self.0.extend(value.to_be_bytes());
        self
    }
    pub fn raw(mut self, bytes: &[u8]) -> Self {
        self.0.extend(bytes);
        self
    }
    /// Length, bytes, padding.
    pub fn bytes(self, bytes: &[u8]) -> Self {
        let mut message = self.u32(bytes.len() as u32).raw(bytes);
        message.pad(bytes.len());
        message
    }
    /// A value in the form that cells have too: one length byte, or three for a long value.
    pub fn value(mut self, bytes: &[u8]) -> Result<Self, Error> {
        let start = self.0.len();
        match bytes.len() {
            // No value, or an empty one: Tibero does not tell them apart.
            0 => self.0.extend([0, 0]),
            length @ 1..=SHORT => self.0.push(length as u8),
            length => {
                let length = u16::try_from(length).map_err(|_| Error::Input("Parameter is too long"))?;
                self.0.push(LONG);
                self.0.extend(length.to_be_bytes());
            }
        }
        self.0.extend(bytes);
        let written = self.0.len() - start;
        self.pad(written);
        Ok(self)
    }
    fn pad(&mut self, length: usize) {
        self.0.extend(std::iter::repeat_n(0, padding(length)));
    }
    pub fn finish(mut self) -> Result<zeroize::Zeroizing<Vec<u8>>, Error> {
        let length = self.0.len() - HEADER;
        if length > MAX_BYTES {
            return Err(Error::Input("The statement and its parameters are too large"));
        }
        self.0[4..8].copy_from_slice(&(length as u32).to_be_bytes());
        Ok(zeroize::Zeroizing::new(self.0))
    }
}

/// Longest value with a single length byte.
const SHORT: usize = 250;
const LONG: u8 = 254;

/// Something the server sent does not have the expected form.
pub(super) const MALFORMED: Error = Error::Decode("The server sent a message that this client does not understand");

/// Reads fields and never past the end.
pub(super) struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }
    pub fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        let (taken, rest) = self.0.split_at_checked(length).ok_or(MALFORMED)?;
        self.0 = rest;
        Ok(taken)
    }
    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        Ok(self.take(N)?.try_into().expect("exactly N bytes"))
    }
    pub fn u32(&mut self) -> Result<u32, Error> {
        self.array().map(u32::from_be_bytes)
    }
    /// A number of things of at least `size` bytes each, which must fit in the message.
    pub fn count(&mut self, size: usize) -> Result<usize, Error> {
        // Negative numbers mean "none".
        let count = usize::try_from(self.u32()?.cast_signed()).unwrap_or(0);
        if count.saturating_mul(size) > self.0.len() { Err(MALFORMED) } else { Ok(count) }
    }
    pub fn bytes(&mut self) -> Result<&'a [u8], Error> {
        let length = self.u32()? as usize;
        let bytes = self.take(length)?;
        self.take(padding(length))?;
        Ok(bytes)
    }
    /// The value of a cell. Empty means NULL.
    pub fn cell(&mut self) -> Result<&'a [u8], Error> {
        let length = match self.array::<1>()?[0] {
            length if usize::from(length) <= SHORT => usize::from(length),
            LONG => usize::from(u16::from_be_bytes(self.array()?)),
            _ => return Err(MALFORMED),
        };
        self.take(length)
    }
    #[cfg(test)]
    pub fn rest(&self) -> usize {
        self.0.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_are_padded_by_one_to_four_bytes() {
        for length in 0..9usize {
            let bytes = vec![7; length];
            let message = Request::new(3).bytes(&bytes).u32(9).finish().unwrap();
            assert_eq!(message.len() % 4, 0);
            assert_eq!(message[4..8], ((message.len() - HEADER) as u32).to_be_bytes());
            let mut reader = Reader::new(&message[HEADER..]);
            assert_eq!(reader.bytes().unwrap(), bytes);
            assert_eq!((reader.u32().unwrap(), reader.rest()), (9, 0));
        }
        assert_eq!(Request::new(3).bytes(b"").finish().unwrap()[HEADER..], [0; 8]);
    }

    #[test]
    fn values_have_one_or_three_length_bytes() {
        let written =
            |length: usize| Request::new(5).value(&vec![1; length]).unwrap().finish().unwrap()[HEADER..].to_vec();
        assert_eq!(written(0), [0; 4]);
        assert_eq!(written(3), [3, 1, 1, 1, 0, 0, 0, 0]);
        for length in [1, 250, 251, 65_535] {
            assert_eq!(Reader::new(&written(length)).cell().unwrap().len(), length);
        }
        assert!(Request::new(5).value(&vec![1; 65_536]).is_err());
    }

    #[test]
    fn nothing_is_read_past_the_end() {
        assert!(Reader::new(&[0, 0, 0]).u32().is_err());
        assert!(Reader::new(&[0, 0, 0, 9, 1, 2]).bytes().is_err());
        assert!(Reader::new(&[0, 0, 0, 9]).count(24).is_err());
        assert_eq!(Reader::new(&[0xFF; 4]).count(24).unwrap(), 0);
        assert!(Reader::new(&[4, 1, 2]).cell().is_err());
        assert!(Reader::new(&[255, 1, 2]).cell().is_err());
        assert!(Reader::new(&[254, 1]).cell().is_err());
    }
}
