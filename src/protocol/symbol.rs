//! In-memory storage for one cell's grapheme cluster.

use std::fmt;
use std::ops::Deref;

use compact_str::CompactString;
use serde::{Deserialize, Serialize};

/// The text of one cell. It serializes exactly like `String`, but a cell almost always
/// holds a few bytes, so the text is stored inline: frames are built, cloned, and dropped
/// for every full render and must not allocate per cell.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CellSymbol(CompactString);

impl CellSymbol {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Deref for CellSymbol {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Debug for CellSymbol {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), formatter)
    }
}

impl From<&str> for CellSymbol {
    fn from(symbol: &str) -> Self {
        Self(symbol.into())
    }
}

impl From<String> for CellSymbol {
    fn from(symbol: String) -> Self {
        Self(symbol.into())
    }
}

impl PartialEq<str> for CellSymbol {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for CellSymbol {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl<Context> bincode::Decode<Context> for CellSymbol {
    fn decode<D: bincode::de::Decoder<Context = Context>>(
        decoder: &mut D,
    ) -> Result<Self, bincode::error::DecodeError> {
        String::decode(decoder).map(Self::from)
    }
}

bincode::impl_borrow_decode!(CellSymbol);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cell_symbol_shares_the_string_encoding() {
        let config = bincode::config::standard();
        for text in ["", " ", "한", "👩‍👩‍👧‍👦", &"e\u{301}".repeat(40)] {
            let symbol = CellSymbol::from(text);
            let encoded = bincode::serde::encode_to_vec(&symbol, config).unwrap();
            assert_eq!(
                encoded,
                bincode::serde::encode_to_vec(text.to_owned(), config).unwrap()
            );
            let (decoded, _): (CellSymbol, _) =
                bincode::decode_from_slice(&encoded, config).unwrap();
            assert_eq!(decoded, symbol);
            let (decoded, _): (CellSymbol, _) =
                bincode::serde::decode_from_slice(&encoded, config).unwrap();
            assert_eq!(decoded, symbol);
            assert_eq!(
                serde_json::to_string(&symbol).unwrap(),
                serde_json::to_string(text).unwrap()
            );
        }
    }
}
