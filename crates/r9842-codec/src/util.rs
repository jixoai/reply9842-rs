//! Small internal formatting helpers.

use std::fmt;

/// Displays the first 8 bytes of a 32-byte digest as lowercase hex.
pub(crate) struct ShortHex<'a>(pub(crate) &'a [u8; 32]);

impl fmt::Display for ShortHex<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in &self.0[..8] {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}
