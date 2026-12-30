//! A fixed Huffman code over bytes, for short runs of text.
//!
//! Symbols 0 to 255 are bytes and [`END`] closes a field. The code is canonical, so the
//! code lengths alone define it: codes are assigned in order of length, then symbol,
//! starting from all zeros. Fields are packed bit to bit, most significant bit first,
//! and the last byte is padded with zero bits.
//!
//! The lengths were built from byte counts of the Markdown files of ToasterTalk
//! (commit 29e6319) and Scribobulate (commit 1943fad, without `notices/`): each byte
//! has its count plus one, and [`END`] the total byte count divided by 40. Changing one changes the format of everything encoded with this table.

/// The end-of-field symbol.
const END: usize = 256;
const SYMBOLS: usize = END + 1;
/// The longest code, in bits.
const MAX_BITS: usize = 22;

/// Code length in bits of every symbol, sixteen to a row.
#[rustfmt::skip]
const LENGTHS: [u8; SYMBOLS] = [
    22, 22, 22, 22, 22, 22, 22, 22, 22, 19,  6, 22, 22, 19, 22, 22,
    22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22,
     3, 12, 10, 10, 14, 15, 15, 10,  9,  9,  7, 12,  8,  7,  8, 10,
    10,  9, 10, 11, 11, 11, 11, 11, 11, 12, 10, 10, 12, 12, 11, 15,
    17,  9, 12, 10, 10, 10, 11, 10, 12, 11, 15, 12, 11, 11, 11, 11,
    11, 14, 10, 10,  9, 12, 13, 11, 13, 13, 15, 11, 13, 11, 16, 10,
     7,  4,  7,  5,  4,  4,  7,  6,  6,  4, 12,  8,  5,  5,  4,  4,
     6,  7,  5,  4,  4,  5,  7,  7,  9,  8, 12, 12,  9, 12, 13, 22,
    10, 19, 17, 19, 19, 16, 11, 17, 17, 17, 20, 20, 16, 18, 19, 15,
    17, 17, 11, 13, 10, 19, 13, 16, 16, 20, 14, 18, 13, 17, 20, 16,
    14, 18, 19, 22, 18, 17, 14, 13, 19, 18, 19, 22, 19, 20, 20, 19,
    20, 19, 18, 19, 19, 20, 19, 16, 13, 19, 22, 21, 19, 18, 21, 22,
    22, 22, 13, 15, 22, 22, 22, 22, 22, 22, 22, 22, 21, 22, 20, 22,
    20, 21, 22, 22, 22, 22, 22, 22, 18, 18, 22, 20, 22, 22, 22, 22,
    18, 22,  9, 20, 22, 22, 19, 21, 20, 21, 20, 19, 19, 19, 22, 15,
    16, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22, 22,
     5,
];

/// The canonical code that follows from [`LENGTHS`], in the forms each direction needs.
struct Code {
    /// Each symbol's code, in its low `LENGTHS[symbol]` bits.
    codes: [u32; SYMBOLS],
    /// How many codes have each length.
    count: [u32; MAX_BITS + 1],
    /// Every symbol, in the order codes were assigned.
    sorted: [u16; SYMBOLS],
}

const CODE: Code = build();

const fn build() -> Code {
    let mut codes = [0; SYMBOLS];
    let mut count = [0; MAX_BITS + 1];
    let mut sorted = [0; SYMBOLS];
    let (mut next, mut assigned, mut bits) = (0u32, 0, 1);
    while bits <= MAX_BITS {
        next <<= 1;
        let mut symbol = 0;
        while symbol < SYMBOLS {
            if LENGTHS[symbol] as usize == bits {
                codes[symbol] = next;
                sorted[assigned] = symbol as u16;
                count[bits] += 1;
                next += 1;
                assigned += 1;
            }
            symbol += 1;
        }
        bits += 1;
    }
    Code {
        codes,
        count,
        sorted,
    }
}

/// Encode each field followed by [`END`], then pad to a whole byte.
pub(crate) fn encode(fields: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    // Bits not yet written out sit at the low end of `pending`.
    let (mut pending, mut held) = (0u64, 0u32);
    for field in fields {
        for symbol in field.iter().map(|b| usize::from(*b)).chain([END]) {
            let length = u32::from(LENGTHS[symbol]);
            pending = (pending << length) | u64::from(CODE.codes[symbol]);
            held += length;
            while held >= 8 {
                held -= 8;
                out.push((pending >> held) as u8);
            }
        }
    }
    if held > 0 {
        out.push((pending << (8 - held)) as u8);
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DecodeError {
    /// The bytes ran out inside a field.
    Truncated,
    /// A field is longer than the caller allows.
    TooLong,
}

/// Reads fields one after another from the front of some bytes.
pub(crate) struct Decoder<'a> {
    bytes: &'a [u8],
    bit: usize,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit: 0 }
    }

    /// The next field, of at most `max` bytes.
    pub(crate) fn field(&mut self, max: usize) -> Result<Vec<u8>, DecodeError> {
        let mut out = Vec::new();
        loop {
            match u8::try_from(self.symbol()?) {
                Ok(_) if out.len() == max => return Err(DecodeError::TooLong),
                Ok(byte) => out.push(byte),
                Err(_) => return Ok(out),
            }
        }
    }

    /// The bytes read so far, counting a partly read one.
    pub(crate) fn consumed(&self) -> usize {
        self.bit.div_ceil(8)
    }

    fn symbol(&mut self) -> Result<u16, DecodeError> {
        // Walk the lengths, keeping the first code and first index of each.
        let (mut code, mut first, mut index) = (0, 0, 0);
        for &count in &CODE.count[1..] {
            let byte = self.bytes.get(self.bit / 8).ok_or(DecodeError::Truncated)?;
            code |= u32::from(byte >> (7 - self.bit % 8)) & 1;
            self.bit += 1;
            if code - first < count {
                return Ok(CODE.sorted[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        unreachable!("the code is complete, so every {MAX_BITS} bits hold a symbol")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_is_complete() {
        let used: u64 = LENGTHS
            .iter()
            .map(|l| 1 << (MAX_BITS - usize::from(*l)))
            .sum();
        assert_eq!(used, 1 << MAX_BITS);
    }

    #[test]
    fn codes_are_assigned_by_length_then_symbol() {
        // The only 3-bit code is the space, and the first 4-bit code follows it.
        assert_eq!((LENGTHS[32], CODE.codes[32]), (3, 0));
        assert_eq!((LENGTHS[usize::from(b'a')], CODE.codes[97]), (4, 0b0010));
    }

    #[test]
    fn every_byte_round_trips() {
        let all: Vec<u8> = (0..=255).collect();
        let encoded = encode(&[&all, b"", b"agent"]);
        let mut decoder = Decoder::new(&encoded);
        for expected in [all.as_slice(), b"", b"agent"] {
            assert_eq!(decoder.field(256).unwrap(), expected);
        }
        assert_eq!(decoder.consumed(), encoded.len());
    }

    #[test]
    fn short_and_overlong_fields_are_refused() {
        let encoded = encode(&[b"agent"]);
        assert_eq!(
            Decoder::new(&encoded[..encoded.len() - 1]).field(255),
            Err(DecodeError::Truncated)
        );
        assert_eq!(Decoder::new(&encoded).field(4), Err(DecodeError::TooLong));
    }
}
