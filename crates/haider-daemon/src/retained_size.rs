//! Count serialized ownership charges without allocating a second copy.

use std::io::{self, Write};

#[derive(Default)]
struct ByteCount(usize);

impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("serialized size overflow"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The exact compact JSON length used by the retained-heap accounting law.
/// A serialization failure still charges the maximum, so it cannot admit an
/// entry whose retained size is unknown.
pub(crate) fn serialized_json_bytes(value: &impl serde::Serialize) -> usize {
    let mut count = ByteCount::default();
    serde_json::to_writer(&mut count, value).map_or(usize::MAX, |()| count.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialized_ownership_charge_matches_json_and_preserves_failure_bound()
    -> Result<(), serde_json::Error> {
        for seed in 0..64 {
            let value = serde_json::json!({
                "escaped": "\"\\\n\r\t\u{0}".repeat(seed),
                "unicode": "سلام 🦀".repeat(seed),
                "nested": [null, true, seed, -3.25, {"runs": [1, 2, 3]}],
                "large": "x".repeat(seed * 1024),
            });
            assert_eq!(
                serialized_json_bytes(&value),
                serde_json::to_vec(&value)?.len(),
                "seed {seed}"
            );
        }
        let invalid_keys = std::collections::BTreeMap::from([(vec![1, 2], "value")]);
        assert!(serde_json::to_vec(&invalid_keys).is_err());
        assert_eq!(serialized_json_bytes(&invalid_keys), usize::MAX);

        let mut overflow = ByteCount(usize::MAX - 1);
        assert!(overflow.write_all(b"xx").is_err());
        Ok(())
    }
}
