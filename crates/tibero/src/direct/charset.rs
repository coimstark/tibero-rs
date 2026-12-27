//! Text in the character set of the database.

use crate::Error;
use encoding_rs::*;
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Charset {
    Utf8,
    /// Big-endian.
    Utf16,
    Latin1,
    Other(&'static Encoding),
}

const UNENCODABLE: Error = Error::Input("The text has characters that the character set of the database does not have");
const UNDECODABLE: Error = Error::Decode("The value is not valid text in the character set of the database");

impl Charset {
    /// The number is the one that the server uses.
    pub fn from_number(number: u32) -> Result<Self, Error> {
        Ok(match number {
            // Databases that call themselves ASCII often hold UTF-8. Anything else is an error.
            0 | 3 => Self::Utf8,
            1 | 2 => Self::Other(EUC_KR),
            4 => Self::Utf16,
            5..=7 | 27 => Self::Other(SHIFT_JIS),
            8 | 9 => Self::Other(EUC_JP),
            11 => Self::Other(GBK),
            12 => Self::Other(WINDOWS_1252),
            13 | 28 | 29 => Self::Other(BIG5),
            14 => Self::Other(WINDOWS_1251),
            15 => Self::Latin1,
            16 => Self::Other(ISO_8859_2),
            17 => Self::Other(WINDOWS_1254),
            18 => Self::Other(ISO_8859_15),
            19 => Self::Other(KOI8_R),
            20 => Self::Other(ISO_8859_5),
            21 => Self::Other(IBM866),
            22 => Self::Other(WINDOWS_874),
            23 => Self::Other(WINDOWS_1253),
            24 => Self::Other(ISO_8859_7),
            25 => Self::Other(WINDOWS_1256),
            26 => Self::Other(ISO_8859_6),
            30 => Self::Other(GB18030),
            31 => Self::Other(ISO_8859_8),
            // 10 is TCVN3 and 32 is EUC-TW.
            _ => return Err(Error::Input("The character set of this database is not supported")),
        })
    }

    pub fn encode(self, text: &str) -> Result<Cow<'_, [u8]>, Error> {
        Ok(match self {
            Self::Utf8 => text.as_bytes().into(),
            Self::Utf16 => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            Self::Latin1 => {
                text.chars().map(|ch| u8::try_from(ch).map_err(|_| UNENCODABLE)).collect::<Result<Vec<_>, _>>()?.into()
            }
            Self::Other(encoding) => match encoding.encode(text) {
                (_, _, true) => return Err(UNENCODABLE),
                (bytes, _, false) => bytes,
            },
        })
    }

    pub fn decode(self, bytes: &[u8]) -> Result<String, Error> {
        match self {
            Self::Utf8 => std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| UNDECODABLE),
            Self::Utf16 => utf16(bytes),
            Self::Latin1 => Ok(bytes.iter().map(|byte| char::from(*byte)).collect()),
            Self::Other(encoding) => encoding
                .decode_without_bom_handling_and_without_replacement(bytes)
                .map(Cow::into_owned)
                .ok_or(UNDECODABLE),
        }
    }
}

/// UTF-16, big-endian. Values of CLOB columns have this form in every database.
pub(super) fn utf16(bytes: &[u8]) -> Result<String, Error> {
    let (units, []) = bytes.as_chunks::<2>() else { return Err(UNDECODABLE) };
    char::decode_utf16(units.iter().map(|unit| u16::from_be_bytes(*unit)))
        .collect::<Result<_, _>>()
        .map_err(|_| UNDECODABLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_round_trips_or_fails_but_is_never_replaced() {
        for (number, text, bytes) in [
            (3, "é日", "é日".as_bytes()),
            (2, "한글", &[0xC7, 0xD1, 0xB1, 0xDB][..]),
            (4, "é😀", &[0, 0xE9, 0xD8, 0x3D, 0xDE, 0]),
            (15, "é\u{80}", &[0xE9, 0x80]),
            (12, "€", &[0x80]),
        ] {
            let charset = Charset::from_number(number).unwrap();
            assert_eq!(charset.encode(text).unwrap(), bytes);
            assert_eq!(charset.decode(bytes).unwrap(), text);
        }
        for (number, bytes) in [(0, &[0xFF][..]), (3, &[0xE9]), (4, &[1]), (4, &[0xD8, 0]), (2, &[0xFF, 0xFF])] {
            assert!(Charset::from_number(number).unwrap().decode(bytes).is_err(), "{number}");
        }
        assert!(Charset::Latin1.encode("€").is_err());
        assert!(Charset::from_number(2).unwrap().encode("😀").is_err());
        assert!(Charset::from_number(10).is_err());
    }
}
