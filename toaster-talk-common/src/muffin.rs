//! The muffin format: a signed binary credential stating which room it opens,
//! optionally for which seat, and optionally until when.
//!
//! This module converts between text, bytes and fields, enforces the parsing rules
//! and computes the fingerprint. It knows nothing about keys: a parsed [`Muffin`]
//! is well formed, **not** authentic. The server's keyring decides that.
//!
//! The payload is every field but the signature. Integers are big-endian, and a field
//! that is absent takes no bytes:
//!
//! | Field | Bytes |
//! |---|---|
//! | Flags | 1 |
//! | Key identifier | 1 |
//! | Baked at (Unix ms) | 6 |
//! | Expiration (Unix ms), with [`HAS_EXPIRY`] | 6 |
//! | Room name | text |
//! | Seat name, with [`HAS_SEAT`] | text |
//! | Description, with [`HAS_DESCRIPTION`] | text |
//! | Signature, not part of the payload | 64 |
//!
//! With [`COMPRESSED`] the text fields are one Huffman-coded run, otherwise each is a
//! length byte and UTF-8. The payload is then XORed with a stream derived from the
//! signature, so that no input shows as a run of one character: nobody can choose
//! text that cancels it, since the signature depends on that text. It is not
//! encryption. The signature and the fingerprint cover the unmasked bytes.
//!
//! A muffin has exactly one valid spelling: a parser encodes what it read and refuses
//! any difference.

use crate::{huffman, is_valid_member_name, is_valid_room_name};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Bytes of the Ed25519 signature that ends every muffin.
pub const SIGNATURE_LEN: usize = 64;

/// Text the signature covers ahead of the payload. Not stored in the muffin; a
/// later format changes it, so muffins of one version fail under another.
const SIGNING_CONTEXT: &[u8] = b"ToasterTalk muffin v2\0";

const HAS_EXPIRY: u8 = 0x01;
const HAS_SEAT: u8 = 0x02;
const HAS_DESCRIPTION: u8 = 0x04;
const COMPRESSED: u8 = 0x08;

/// The most bytes a payload can take: flags, key identifier, two times, two names and
/// a description, the text stored uncompressed. It also keeps the mask's one-byte
/// block counter from running out.
const MAX_PAYLOAD_LEN: usize = 2 + 2 * 6 + 2 * (1 + 40) + (1 + MAX_DESCRIPTION_BYTES);

/// The longest description, in bytes: an uncompressed field's length is one byte.
pub const MAX_DESCRIPTION_BYTES: usize = u8::MAX as usize;

/// The length of the shortest muffin's text. Anything that hides muffins by length
/// must reach down to this.
pub const MIN_TEXT_LEN: usize = 99;

/// The latest time a six-byte millisecond field can hold.
pub const MAX_TIME_MS: u64 = (1 << 48) - 1;

/// Why text or bytes are not a well-formed muffin, or fields cannot make one.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MuffinError {
    #[error("not base64url text")]
    Encoding,
    #[error("too short")]
    Truncated,
    #[error("has surplus bytes")]
    Surplus,
    #[error("is not in its one valid spelling")]
    Spelling,
    #[error("room name is not valid")]
    RoomName,
    #[error("seat name is not valid")]
    SeatName,
    #[error("a description belongs to a seat: a room muffin cannot carry one")]
    DescriptionWithoutSeat,
    #[error(transparent)]
    Description(#[from] DescriptionError),
    #[error("time is out of range")]
    Time,
}

/// Why a description is refused.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DescriptionError {
    #[error("description is {0} bytes, exceeds the maximum of 255")]
    TooLong(usize),
    #[error("description must be UTF-8 without control characters or double quotes")]
    Characters,
}

/// Check a description against the rules shared by muffins and `join`: at most 255
/// bytes, no control characters, and no `"` (the management protocol cannot escape it).
pub fn check_description(text: &str) -> Result<(), DescriptionError> {
    if text.len() > MAX_DESCRIPTION_BYTES {
        Err(DescriptionError::TooLong(text.len()))
    } else if text.chars().any(|c| c.is_control() || c == '"') {
        Err(DescriptionError::Characters)
    } else {
        Ok(())
    }
}

/// The SHA-256 of a muffin's payload. Identifies the muffin without revealing its
/// signature, so it is safe to print, log and store. Text form is 64 hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Fingerprint([u8; 32]);

impl std::fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

impl std::fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

/// Text that is not a fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("a fingerprint is 64 hexadecimal digits")]
pub struct FingerprintError;

impl std::str::FromStr for Fingerprint {
    type Err = FingerprintError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(FingerprintError);
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| FingerprintError)?;
        }
        Ok(Self(out))
    }
}

impl TryFrom<String> for Fingerprint {
    type Error = FingerprintError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<Fingerprint> for String {
    fn from(f: Fingerprint) -> Self {
        f.to_string()
    }
}

/// Everything a muffin states: all of it but the signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    /// Which key signed (or is to sign) this muffin.
    pub key_id: u8,
    /// Unix milliseconds. The muffin is not valid before this time.
    pub baked_at_ms: u64,
    /// Unix milliseconds, or `None` when it never expires.
    pub expires_at_ms: Option<u64>,
    pub room: String,
    /// `None` makes this a room muffin.
    pub seat: Option<String>,
    pub description: Option<String>,
}

impl Payload {
    /// The payload's bytes, refusing any field a parser would refuse.
    pub fn encode(&self) -> Result<Vec<u8>, MuffinError> {
        let seat = self.seat.as_deref();
        let description = self.description.as_deref();
        check_names(&self.room, seat, description)?;
        if self.baked_at_ms > MAX_TIME_MS
            || self
                .expires_at_ms
                .is_some_and(|t| t == 0 || t > MAX_TIME_MS)
        {
            return Err(MuffinError::Time);
        }

        // An empty description is no description.
        let description = description.filter(|d| !d.is_empty());
        let texts: Vec<&[u8]> = [Some(self.room.as_str()), seat, description]
            .into_iter()
            .flatten()
            .map(str::as_bytes)
            .collect();
        let compressed = huffman::encode(&texts);
        let plain_len: usize = texts.iter().map(|t| 1 + t.len()).sum();
        let compress = compressed.len() < plain_len;

        let mut flags = 0;
        for (present, flag) in [
            (self.expires_at_ms.is_some(), HAS_EXPIRY),
            (seat.is_some(), HAS_SEAT),
            (description.is_some(), HAS_DESCRIPTION),
            (compress, COMPRESSED),
        ] {
            if present {
                flags |= flag;
            }
        }
        let mut out = vec![flags, self.key_id];
        for time in [Some(self.baked_at_ms), self.expires_at_ms]
            .into_iter()
            .flatten()
        {
            out.extend_from_slice(&time.to_be_bytes()[2..]);
        }
        if compress {
            out.extend_from_slice(&compressed);
        } else {
            for text in texts {
                // `check_names` bounds every field to 255 bytes.
                out.push(text.len() as u8);
                out.extend_from_slice(text);
            }
        }
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self, MuffinError> {
        let mut rest = bytes;
        let flags = take(&mut rest, 1)?[0];
        let key_id = take(&mut rest, 1)?[0];
        let baked_at_ms = take_time(&mut rest)?;
        let expires_at_ms = if flags & HAS_EXPIRY != 0 {
            Some(take_time(&mut rest)?)
        } else {
            None
        };
        let count = 1 + [HAS_SEAT, HAS_DESCRIPTION]
            .iter()
            .filter(|flag| flags & **flag != 0)
            .count();
        let mut texts = take_texts(&mut rest, count, flags & COMPRESSED != 0)?.into_iter();
        if !rest.is_empty() {
            return Err(MuffinError::Surplus);
        }
        let mut next = || texts.next().map(String::from_utf8);
        let room = next().and_then(Result::ok).ok_or(MuffinError::RoomName)?;
        let seat = match flags & HAS_SEAT {
            0 => None,
            _ => Some(next().and_then(Result::ok).ok_or(MuffinError::SeatName)?),
        };
        let description = match flags & HAS_DESCRIPTION {
            0 => None,
            _ => Some(
                next()
                    .and_then(Result::ok)
                    .ok_or(DescriptionError::Characters)?,
            ),
        };
        let payload = Self {
            key_id,
            baked_at_ms,
            expires_at_ms,
            room,
            seat,
            description,
        };
        // Encoding checks the fields, and settles every other choice of spelling:
        // unassigned flags, empty fields, compression and padding.
        if payload.encode()? != bytes {
            return Err(MuffinError::Spelling);
        }
        Ok(payload)
    }
}

fn check_names(
    room: &str,
    seat: Option<&str>,
    description: Option<&str>,
) -> Result<(), MuffinError> {
    if !is_valid_room_name(room) {
        return Err(MuffinError::RoomName);
    }
    if seat.is_some_and(|s| !is_valid_member_name(s)) {
        return Err(MuffinError::SeatName);
    }
    if let Some(text) = description {
        if seat.is_none() {
            return Err(MuffinError::DescriptionWithoutSeat);
        }
        check_description(text)?;
    }
    Ok(())
}

fn take<'a>(rest: &mut &'a [u8], n: usize) -> Result<&'a [u8], MuffinError> {
    let (head, tail) = rest.split_at_checked(n).ok_or(MuffinError::Truncated)?;
    *rest = tail;
    Ok(head)
}

fn take_time(rest: &mut &[u8]) -> Result<u64, MuffinError> {
    Ok(take(rest, 6)?
        .iter()
        .fold(0, |acc, b| (acc << 8) | u64::from(*b)))
}

/// The bytes of `count` text fields, taken from the front of `rest`.
fn take_texts(
    rest: &mut &[u8],
    count: usize,
    compressed: bool,
) -> Result<Vec<Vec<u8>>, MuffinError> {
    if !compressed {
        return (0..count)
            .map(|_| {
                let len = usize::from(take(rest, 1)?[0]);
                Ok(take(rest, len)?.to_vec())
            })
            .collect();
    }
    let mut decoder = huffman::Decoder::new(rest);
    let texts = (0..count)
        .map(|_| decoder.field(MAX_DESCRIPTION_BYTES))
        .collect::<Result<_, _>>()
        .map_err(|e| match e {
            huffman::DecodeError::Truncated => MuffinError::Truncated,
            huffman::DecodeError::TooLong => MuffinError::Surplus,
        })?;
    take(rest, decoder.consumed())?;
    Ok(texts)
}

/// XOR `payload` with SHA-256(signature, counter) blocks. Applying it twice restores
/// the original.
fn mask(payload: &mut [u8], signature: &[u8; SIGNATURE_LEN]) {
    for (counter, block) in (0..=u8::MAX).zip(payload.chunks_mut(32)) {
        let stream = Sha256::new()
            .chain_update(signature)
            .chain_update([counter])
            .finalize();
        for (byte, key) in block.iter_mut().zip(stream) {
            *byte ^= key;
        }
    }
}

/// The bytes a signature covers for a given encoded payload.
pub fn signed_message(payload: &[u8]) -> Vec<u8> {
    [SIGNING_CONTEXT, payload].concat()
}

/// A well-formed muffin. Parsing does **not** make it authentic.
///
/// Credential-grade: `Debug` omits the signature, and the complete text is reachable
/// only through [`Muffin::to_text`].
#[derive(Clone, PartialEq, Eq)]
pub struct Muffin {
    payload: Payload,
    encoded: Vec<u8>,
    signature: [u8; SIGNATURE_LEN],
}

impl std::fmt::Debug for Muffin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Muffin")
            .field("payload", &self.payload)
            .finish_non_exhaustive()
    }
}

impl Muffin {
    /// Encode `payload` and attach the signature `sign` returns for the message.
    pub fn bake(
        payload: Payload,
        sign: impl FnOnce(&[u8]) -> [u8; SIGNATURE_LEN],
    ) -> Result<Self, MuffinError> {
        let encoded = payload.encode()?;
        let signature = sign(&signed_message(&encoded));
        Ok(Self {
            payload,
            encoded,
            signature,
        })
    }

    /// Parse one line of base64url text. Surrounding whitespace is ignored.
    pub fn parse(text: &str) -> Result<Self, MuffinError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(text.trim())
            .map_err(|_| MuffinError::Encoding)?;
        let (masked, signature) = bytes
            .split_last_chunk::<SIGNATURE_LEN>()
            .ok_or(MuffinError::Truncated)?;
        if masked.len() > MAX_PAYLOAD_LEN {
            return Err(MuffinError::Surplus);
        }
        let mut encoded = masked.to_vec();
        mask(&mut encoded, signature);
        Ok(Self {
            payload: Payload::decode(&encoded)?,
            encoded,
            signature: *signature,
        })
    }

    /// The complete credential as one line of base64url text.
    pub fn to_text(&self) -> String {
        let mut bytes = self.encoded.clone();
        mask(&mut bytes, &self.signature);
        bytes.extend_from_slice(&self.signature);
        URL_SAFE_NO_PAD.encode(bytes)
    }

    pub fn payload(&self) -> &Payload {
        &self.payload
    }

    pub fn signature(&self) -> &[u8; SIGNATURE_LEN] {
        &self.signature
    }

    /// The bytes this muffin's signature must cover.
    pub fn signed_message(&self) -> Vec<u8> {
        signed_message(&self.encoded)
    }

    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint(Sha256::digest(&self.encoded).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload() -> Payload {
        Payload {
            key_id: 1,
            baked_at_ms: 1_767_225_600_123,
            expires_at_ms: None,
            room: "qa-review".into(),
            seat: Some("security".into()),
            description: None,
        }
    }

    fn bake(payload: Payload) -> Muffin {
        Muffin::bake(payload, |_| [7; SIGNATURE_LEN]).unwrap()
    }

    /// Text of `payload_bytes`, masked, followed by a dummy signature.
    fn text_of(payload_bytes: &[u8]) -> String {
        let mut bytes = payload_bytes.to_vec();
        mask(&mut bytes, &[7; SIGNATURE_LEN]);
        bytes.extend_from_slice(&[7; SIGNATURE_LEN]);
        URL_SAFE_NO_PAD.encode(bytes)
    }

    fn parse(payload_bytes: &[u8]) -> Result<Muffin, MuffinError> {
        Muffin::parse(&text_of(payload_bytes))
    }

    /// A payload with every field, its text long enough to be compressed.
    fn full() -> Payload {
        Payload {
            expires_at_ms: Some(MAX_TIME_MS),
            description: Some("reviews the changes for security faults".into()),
            ..payload()
        }
    }

    /// Flags, key identifier and a time, ahead of hand-written text fields.
    fn head(flags: u8) -> Vec<u8> {
        vec![flags, 1, 0, 0, 0, 0, 0, 1]
    }

    // Short names with rare bytes do not compress, so the layout shows as it is.
    #[test]
    fn layout_matches_the_documented_field_order() {
        let p = Payload {
            key_id: 9,
            baked_at_ms: 0x0102_0304_0506,
            expires_at_ms: Some(0x1112_1314_1516),
            room: "Q".into(),
            seat: Some("Z".into()),
            description: Some("~".into()),
        };
        assert_eq!(
            p.encode().unwrap(),
            [
                0x07, 9, 1, 2, 3, 4, 5, 6, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 1, b'Q', 1, b'Z', 1,
                b'~'
            ]
        );
    }

    // Rubric M.31.
    #[test]
    fn absent_fields_take_no_bytes() {
        let p = Payload {
            seat: None,
            room: "Q".into(),
            ..payload()
        };
        let encoded = p.encode().unwrap();
        assert_eq!(encoded.len(), 1 + 1 + 6 + 2);
        assert_eq!(encoded[0], 0);
    }

    #[test]
    fn compressed_text_is_one_padded_run_of_codes() {
        let encoded = full().encode().unwrap();
        assert_eq!(encoded[0], 0x0f);
        let texts = huffman::encode(&[
            b"qa-review",
            b"security",
            b"reviews the changes for security faults",
        ]);
        assert_eq!(encoded[14..], texts);
    }

    #[test]
    fn seat_muffin_text_is_114_characters() {
        assert_eq!(bake(payload()).to_text().len(), 114);
    }

    #[test]
    fn the_shortest_muffin_is_99_characters() {
        let p = Payload {
            room: "e".into(),
            seat: None,
            ..payload()
        };
        assert_eq!(bake(p).to_text().len(), MIN_TEXT_LEN);
    }

    #[test]
    fn the_mask_covers_the_whole_payload() {
        let muffin = bake(full());
        let bytes = URL_SAFE_NO_PAD.decode(muffin.to_text()).unwrap();
        let (masked, signature) = bytes.split_last_chunk::<SIGNATURE_LEN>().unwrap();
        let mut expected = muffin.encoded.clone();
        for (counter, block) in expected.chunks_mut(32).enumerate() {
            let stream = Sha256::digest([signature.as_slice(), &[counter as u8]].concat());
            block.iter_mut().zip(stream).for_each(|(b, k)| *b ^= k);
        }
        assert!(expected.len() > 32, "needs a second block");
        assert_eq!(masked, expected);
    }

    #[test]
    fn signature_covers_the_context_and_the_payload() {
        let mut seen = Vec::new();
        let muffin = Muffin::bake(payload(), |message| {
            seen = message.to_vec();
            [0; SIGNATURE_LEN]
        })
        .unwrap();
        assert!(seen.starts_with(b"ToasterTalk muffin v2\0\x0a\x01"));
        assert_eq!(seen, muffin.signed_message());
    }

    // Rubrics M.34 and M.36.
    #[test]
    fn text_round_trips_every_field() {
        let room = Payload {
            seat: None,
            ..payload()
        };
        let longest = Payload {
            room: "é".repeat(20),
            seat: Some("Z".repeat(40)),
            description: Some("é".repeat(127)),
            ..full()
        };
        let rare = Payload {
            room: "\u{65e5}\u{672c}".into(),
            description: Some("\u{1F35E}".repeat(8)),
            ..full()
        };
        for p in [payload(), full(), room, longest, rare] {
            let muffin = bake(p.clone());
            let parsed = Muffin::parse(&format!(" {}\r\n", muffin.to_text())).unwrap();
            assert_eq!(parsed, muffin);
            assert_eq!(parsed.payload(), &p);
        }
    }

    // Rubric M.34.
    #[test]
    fn text_the_table_would_lengthen_is_stored_as_it_is() {
        let p = Payload {
            description: Some("\u{1F35E}".repeat(20)),
            ..payload()
        };
        let encoded = p.encode().unwrap();
        assert_eq!(encoded[0] & COMPRESSED, 0);
        assert_eq!(encoded.len(), 8 + 10 + 9 + 81);
    }

    // Rubric M.35.
    #[test]
    fn repeated_input_does_not_show() {
        for c in [' ', 'e', 'a', '~'] {
            let p = Payload {
                description: Some(c.to_string().repeat(255)),
                ..payload()
            };
            let muffin = bake(p);
            let text = muffin.to_text();
            // Leave out the dummy signature, which is itself repetitive.
            let shown = &text.as_bytes()[..muffin.encoded.len() * 4 / 3];
            assert!(
                !shown.windows(5).any(|w| w.iter().all(|b| *b == w[0])),
                "{text}"
            );
        }
    }

    #[test]
    fn missing_or_surplus_bytes_are_refused() {
        for p in [payload(), full()] {
            let encoded = p.encode().unwrap();
            for len in 0..encoded.len() {
                assert_eq!(
                    parse(&encoded[..len]),
                    Err(MuffinError::Truncated),
                    "length {len}"
                );
            }
            let surplus = [encoded.as_slice(), &[0]].concat();
            assert_eq!(parse(&surplus), Err(MuffinError::Surplus));
        }
        assert_eq!(parse(&[0; MAX_PAYLOAD_LEN + 1]), Err(MuffinError::Surplus));
        assert_eq!(Muffin::parse(""), Err(MuffinError::Truncated));
    }

    // Rubric M.32.
    #[test]
    fn every_other_spelling_is_refused() {
        let plain = |flags: u8, texts: &[u8]| parse(&[head(flags), texts.to_vec()].concat());
        assert!(plain(0, b"\x01Q").is_ok());
        for bit in [0x10, 0x20, 0x40, 0x80] {
            assert_eq!(plain(bit, b"\x01Q"), Err(MuffinError::Spelling), "{bit:#x}");
        }
        assert_eq!(
            plain(HAS_EXPIRY, b"\0\0\0\0\0\0\x01Q"),
            Err(MuffinError::Time)
        );
        assert_eq!(plain(HAS_SEAT, b"\x01Q\0"), Err(MuffinError::SeatName));
        assert_eq!(
            plain(HAS_SEAT | HAS_DESCRIPTION, b"\x01Q\x01s\0"),
            Err(MuffinError::Spelling)
        );
        assert_eq!(
            plain(HAS_DESCRIPTION, b"\x01Q\x01d"),
            Err(MuffinError::DescriptionWithoutSeat)
        );

        // Compressed although no shorter, and uncompressed although longer.
        let no_shorter = huffman::encode(&[b"e"]);
        assert_eq!(no_shorter.len(), 2);
        assert_eq!(plain(COMPRESSED, &no_shorter), Err(MuffinError::Spelling));
        assert_eq!(plain(0, b"\x09qa-review"), Err(MuffinError::Spelling));
    }

    // Rubric M.32.
    #[test]
    fn padding_must_be_zero() {
        let p = Payload {
            seat: None,
            room: "eeee".into(),
            ..payload()
        };
        let mut encoded = p.encode().unwrap();
        // Four codes of 4 bits and an end of 5 leave 3 bits of padding.
        assert_eq!((encoded[0], encoded.len()), (COMPRESSED, 8 + 3));
        *encoded.last_mut().unwrap() |= 1;
        assert_eq!(parse(&encoded), Err(MuffinError::Spelling));
    }

    // Rubric M.33.
    #[test]
    fn a_muffin_in_the_previous_layout_is_refused() {
        let old = [
            &[1u8, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0][..],
            b"\x09qa-review\x08security\0",
            &[7; SIGNATURE_LEN],
        ]
        .concat();
        assert!(Muffin::parse(&URL_SAFE_NO_PAD.encode(old)).is_err());
    }

    #[test]
    fn text_that_is_not_canonical_base64url_is_refused() {
        let text = bake(payload()).to_text();
        for bad in [
            format!("{text}="),
            text.replacen(|_| true, "+", 1),
            format!("{} {}", &text[..10], &text[10..]),
        ] {
            assert_eq!(Muffin::parse(&bad), Err(MuffinError::Encoding), "{bad}");
        }
    }

    #[test]
    fn invalid_fields_are_refused_on_encoding() {
        let refused = |change: fn(&mut Payload)| {
            let mut p = payload();
            change(&mut p);
            p.encode().unwrap_err()
        };
        assert_eq!(refused(|p| p.room.clear()), MuffinError::RoomName);
        assert_eq!(refused(|p| p.room = "a b".into()), MuffinError::RoomName);
        assert_eq!(
            refused(|p| p.seat = Some("a/b".into())),
            MuffinError::SeatName
        );
        assert_eq!(refused(|p| p.baked_at_ms = 1 << 48), MuffinError::Time);
        assert_eq!(refused(|p| p.expires_at_ms = Some(0)), MuffinError::Time);
        assert_eq!(
            refused(|p| {
                p.seat = None;
                p.description = Some("role".into());
            }),
            MuffinError::DescriptionWithoutSeat
        );
    }

    #[test]
    fn invalid_fields_are_refused_on_parsing() {
        let refused =
            |flags: u8, texts: &[u8]| parse(&[head(flags), texts.to_vec()].concat()).unwrap_err();
        assert_eq!(refused(0, b"\0"), MuffinError::RoomName);
        assert_eq!(refused(0, b"\x01\xff"), MuffinError::RoomName);
        assert_eq!(refused(HAS_SEAT, b"\x01r\x01/"), MuffinError::SeatName);
        for description in [b"\x01\xff", b"\x01\"", b"\x01\n"] {
            assert_eq!(
                refused(
                    HAS_SEAT | HAS_DESCRIPTION,
                    &[b"\x01r\x01s".as_slice(), description].concat()
                ),
                MuffinError::Description(DescriptionError::Characters)
            );
        }
        let overlong = huffman::encode(&[&[b'e'; 256]]);
        assert_eq!(refused(COMPRESSED, &overlong), MuffinError::Surplus);
    }

    #[test]
    fn descriptions_are_limited_in_bytes() {
        assert_eq!(check_description(&"a".repeat(255)), Ok(()));
        assert_eq!(
            check_description(&"é".repeat(128)),
            Err(DescriptionError::TooLong(256))
        );
    }

    #[test]
    fn fingerprint_ignores_the_signature_and_tracks_the_payload() {
        let muffin = bake(payload());
        let resigned = Muffin::bake(payload(), |_| [8; SIGNATURE_LEN]).unwrap();
        assert_eq!(muffin.fingerprint(), resigned.fingerprint());
        let later = Payload {
            baked_at_ms: payload().baked_at_ms + 1,
            ..payload()
        };
        assert_ne!(muffin.fingerprint(), bake(later).fingerprint());
    }

    #[test]
    fn fingerprint_text_round_trips_and_rejects_other_text() {
        let fingerprint = bake(payload()).fingerprint();
        assert_eq!(fingerprint.to_string().parse(), Ok(fingerprint));
        for bad in ["", "ab", &"g".repeat(64), &"é".repeat(32)] {
            assert_eq!(bad.parse::<Fingerprint>(), Err(FingerprintError));
        }
    }

    #[test]
    fn debug_output_omits_the_signature() {
        let shown = format!("{:?}", bake(payload()));
        assert!(
            shown.contains("security") && !shown.contains("7, 7"),
            "{shown}"
        );
    }
}
