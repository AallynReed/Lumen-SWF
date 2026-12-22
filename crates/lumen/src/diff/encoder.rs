/// Versioned, domain-separated encoding for bytes compared inside the diff engine.
pub(in crate::diff) struct CanonEncoder<'a>(&'a mut Vec<u8>);

impl<'a> CanonEncoder<'a> {
    pub(in crate::diff) fn new(bytes: &'a mut Vec<u8>, domain: u8) -> Self {
        bytes.extend_from_slice(&[1, domain]);
        Self(bytes)
    }

    pub(in crate::diff) fn byte(&mut self, value: u8) {
        self.0.push(value);
    }

    pub(in crate::diff) fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(in crate::diff) fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(in crate::diff) fn i64(&mut self, value: i64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    pub(in crate::diff) fn bytes(&mut self, value: &[u8]) {
        self.u64(value.len() as u64);
        self.0.extend_from_slice(value);
    }

    pub(in crate::diff) fn text(&mut self, value: &str) {
        self.bytes(value.as_bytes());
    }

    pub(in crate::diff) fn sequence(&mut self, write: impl FnOnce(&mut Self) -> u64) {
        let start = self.0.len();
        self.u64(0);
        let count = write(self);
        self.0[start..start + 8].copy_from_slice(&count.to_le_bytes());
    }
}
