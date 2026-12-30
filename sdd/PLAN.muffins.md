# Plan: Muffins — A Format Agents Can Type
> **Status**: Steps 1 to 5 of [Execution](#execution) are done: the format is implemented, the manual suite passed (13 of 13), the 2.0.1 release is built, and `read` copied 37 muffins to `~/.toaster-talk/muffins.2.0.0.bak`, all accepted. Next is step 6, the redeploy, which needs the Captain's `sudo`; then `bake` and verify. A muffin baked before the redeploy and after `read` is not converted. Read [Execution](#execution).
>
> **Date/Time**: 2026-12-29 21:08

## Problem

An agent has to retype its muffin into the `join` request, and long runs of one character are easy to miscount. A muffin that never expires stores six zero bytes, which appear as 8 or more `A`s. A room muffin also ends its payload with two zero lengths.

## Possible approaches

### ✅ 1. A flags byte says which optional fields are present

An absent field takes no bytes, so there is nothing to repeat. The text stays base64url.

### ❌ 2. An `0xFF` marker in place of the expiration

It covers only the expiration and lowers the latest time that can be stored.

### ❌ 3. A new text encoding with run-length encoding

It needs a codec of our own, and dropping the absent fields already removes the runs seen.

## Recommendation

A muffin starts with a bit mask, stores only what is present, compresses its text and is then masked. Integers are big-endian.

| Field | Bytes | Present |
|---|---|---|
| Flags | 1 | Always |
| Key identifier | 1 | Always |
| Baked at | 6 | Always |
| Expiration | 6 | Flag `0x01` |
| Room name | varies | Always |
| Seat name | varies | Flag `0x02` |
| Description | varies | Flag `0x04` |
| Signature | 64 | Always |

**Text fields.** With flag `0x08` set, the present text fields are Huffman codes, each closed by an end-of-field symbol, packed bit to bit and padded once with zero bits to a whole byte. With it clear, each is a length byte and UTF-8. The [table](#huffman-table) codes single bytes, so any UTF-8 text fits.

**Mask.** The entire payload, meaning every byte before the signature, flags included, is XORed with SHA-256(signature, counter) blocks, the counter being one byte that starts at zero. The signature and fingerprint cover the unmasked bytes. This is not encryption.

Each muffin has exactly one valid spelling:

- Bits `0x10` to `0x40` are unassigned and must be clear.
- Bit `0x80` is reserved and must be clear.
- A field whose flag is set must not be zero or empty.
- The description flag requires the seat flag.
- Flag `0x08` is set exactly when the compressed form is shorter.
- Padding is under 8 bits, all zero.

**Bit `0x80` is kept for growing the mask.** A later format could set it to say that one more byte of flags follows. This first cut defines no such byte.

**The version goes from 2.0.0 to 2.0.1.** **The signing text, which numbers the muffin format, becomes `ToasterTalk muffin v2`.** Every existing muffin stops working and is baked again.

Burns of old muffins no longer match anything that would be accepted. A burn on a muffin that never expires stays listed until it is unburnt or its key is removed.

## Shrinking the text fields

The room name, seat name and description are chosen by users. They should take less space, add no overhead, and never produce text that is hard to retype.

Total size of the three fields across 37 muffins on the Captain's machine, length bytes included:

| Method | All muffins | 9 long descriptions |
|---|---|---|
| As stored today | 1254 | 847 |
| Fixed Huffman table | 802 | 531 |
| Deflate | 1094 | 695 |
| Deflate with a preset dictionary | 849 | 516 |

These measurements used a trial table and dictionary built from this project's documents, leaving out the plans. The final [table](#huffman-table) stores the same fields in 793 bytes, and takes the average muffin from 149 to 125 characters.

### ✅ A. A fixed Huffman table in the format

An end-of-field symbol replaces each length byte, and the fields are packed bit to bit with one final padding. It saves about 12 bytes a muffin, or 16 characters. A spare flag (`0x08`) can mark compressed text, so that unusual text is stored as it is and never grows.

### ❌ B. Deflate

It does worse overall, and matching it up with a dictionary means carrying that dictionary in the format.

### ✅ C. Mask the payload

Compression does not prevent repetition: 200 spaces or `e`s still encode as one repeated character. Masking does, and adds no bytes. A user cannot choose text to cancel the mask, because the signature depends on that text. In a test with a stand-in mask, the longest run from 200 repeated characters was 2.

The stream is a hash of the signature. Using the signature's own bytes would repeat every 64 bytes, and would show parts of the signature twice wherever the payload is zero.

## Execution

Work on the `muffin-encoding-plan` branch. Commit, and do not push: the Captain pulls from this clone.

1. **Implement** the format and its unit tests, update SCHEMA, TDD, the README and `MANUAL-TEST.md`, set the version to 2.0.1, and pass the [build pipeline](POLICY.md#build-pipeline).
2. **Test** with the [manual suite](../toaster-talk-server/tests/MANUAL-TEST.md).
3. **Write the conversion script**, `scripts/convert-muffins-2.0.0-to-2.0.1.sh`, with a `read` and a `bake` step.
4. **Build** the release.
5. **Convert, step one**, while the old server still runs: `read` copies every muffin to a backup directory, then uses the installed `inspect` to list those the server accepts.
6. **Redeploy** as [POLICY.md](POLICY.md#deployment) describes. This drops every ToasterTalk session on the machine, which the Captain accepts. It needs `sudo`, so ask the Captain to run whatever cannot be run unaided.
7. **Convert, step two**: `bake` moves the old files out of the muffin directory and bakes replacements from the list through the new server.
8. **Verify** that a converted muffin joins.

Only the new server can sign the new muffins, and only the old one can say which old muffins still work. That is why the redeploy sits between the two steps.

The script converts the newest muffin of each room and seat, and never a burnt or expired one. It keeps seat and description. A muffin with an expiry gets the whole days it has left, rounded down, and one with less than a day is reported and skipped. Copies of muffins held on other machines stop working and are replaced by hand.

## Architecture

**Changed**

- `toaster-talk-common/src/muffin.rs`: `Payload::encode` and `Payload::decode` handle the flags byte, `Muffin::parse` and `Muffin::to_text` apply the mask, the signing text changes, and the module documentation follows. The `Payload` struct is unchanged, so the server and CLI need no edits for the format.
- [SCHEMA.md](SCHEMA.md#muffin-format): the layout, mask, table and signing text.

**New**

- `toaster-talk-common/src/huffman.rs`: the fixed table, encoding and bounded decoding. Private to the common crate and knows nothing about muffins.

- `scripts/convert-muffins-2.0.0-to-2.0.1.sh`: backs up and replaces the operator's muffins.

**Retired**: nothing.

## Proposed TDD Rubrics

### M.31 Absent fields take no space
- **Given** a muffin without an expiration, seat or description
- **When** it is baked
- **Then** its bytes hold nothing for those fields

### M.32 One spelling per muffin
- **Given** a muffin that breaks any of the one-spelling rules
- **When** an agent joins with it
- **Then** the join is refused as not authentic

### M.33 Old muffins are refused
- **Given** a muffin baked in the previous layout
- **When** an agent joins with it
- **Then** the join is refused as not authentic

### M.34 Text never grows
- **Given** text that the table would make longer
- **When** the muffin is baked
- **Then** the text is stored uncompressed

### M.35 Repeated input does not show
- **Given** a description made of one character repeated 255 times
- **When** the muffin is baked
- **Then** its text has no run of one character longer than 4

### M.36 Text survives the round trip
- **Given** any valid room name, seat name and description, non-ASCII included
- **When** the muffin is baked and parsed
- **Then** all three come back unchanged

### M.37 Conversion keeps the originals
- **Given** muffins in the muffin directory
- **When** the operator converts them
- **Then** every original is in the backup, unchanged

### M.38 Conversion restores no access
- **Given** a burnt or expired muffin
- **When** the operator converts
- **Then** no replacement is baked for it, unless a newer muffin for the same room and seat is accepted

## Huffman table

Code lengths in bits for symbols 0 to 256, sixteen to a row, where 256 is the end of a field. Codes are canonical: assigned in order of length, then symbol, starting from all zeros. The longest is 22 bits.

```
22 22 22 22 22 22 22 22 22 19 06 22 22 19 22 22
22 22 22 22 22 22 22 22 22 22 22 22 22 22 22 22
03 12 10 10 14 15 15 10 09 09 07 12 08 07 08 10
10 09 10 11 11 11 11 11 11 12 10 10 12 12 11 15
17 09 12 10 10 10 11 10 12 11 15 12 11 11 11 11
11 14 10 10 09 12 13 11 13 13 15 11 13 11 16 10
07 04 07 05 04 04 07 06 06 04 12 08 05 05 04 04
06 07 05 04 04 05 07 07 09 08 12 12 09 12 13 22
10 19 17 19 19 16 11 17 17 17 20 20 16 18 19 15
17 17 11 13 10 19 13 16 16 20 14 18 13 17 20 16
14 18 19 22 18 17 14 13 19 18 19 22 19 20 20 19
20 19 18 19 19 20 19 16 13 19 22 21 19 18 21 22
22 22 13 15 22 22 22 22 22 22 22 22 21 22 20 22
20 21 22 22 22 22 22 22 18 18 22 20 22 22 22 22
18 22 09 20 22 22 19 21 20 21 20 19 19 19 22 15
16 22 22 22 22 22 22 22 22 22 22 22 22 22 22 22
05
```

Built from byte counts of the `.md` files at ToasterTalk `29e6319` (17 files, `github/master`) and Scribobulate `1943fad` (98 files, `origin/master`, without `notices/`). Each byte value has its count plus one, and the end of a field has the total byte count divided by 40.
