//! Writes down what has changed in a file, as a VCDIFF delta (RFC 3284).
//!
//! Such a delta makes the new content piece by piece: from bytes that it brings along, and from others that
//! are copied out of the old content. Here every byte that has not changed is copied from where it is, as a
//! program that writes to a file leaves the rest in its place. So the old content is not needed.
//!
//! A delta does not say what it was made from, and makes nonsense of anything else. So each window, which is
//! a part of the new content, has a checksum. That is not in the RFC, but in what `xdelta3` writes, and those
//! who read that check it. Only a window of which something is missing here cannot have one.

use std::io::{self, Read, Seek, SeekFrom, Write};

/// `VCD` with the highest bits set, version 0, and no secondary compressor or code table (section 4.1).
const HEADER: [u8; 5] = [0xD6, 0xC3, 0xC4, 0, 0];
/// The window copies something from the old content (section 4.2).
const SOURCE: u8 = 1;
/// The window has an Adler-32 checksum (`xdelta3`).
const CHECKSUM: u8 = 4;
/// The codes for the instructions whose size follows (section 5.6). The address of what is copied is written
/// as it is.
const ADD: u8 = 1;
const COPY: u8 = 19;

/// Writes to `delta` how to make the `length` bytes of `new` from the old content. They only differ from those
/// in the same place there in the parts that have `changed`: from, and up to. These are in order and apart
/// from each other, and end with the file. A `window` is how much of the file is made at a time.
///
/// Whether something `is_missing` in `new` from one place up to another is to be said. Of what has changed, nothing
/// can be.
pub(crate) fn write(
    new: &mut (impl Read + Seek),
    length: u64,
    changed: impl IntoIterator<Item = (u64, u64)>,
    is_missing: impl Fn(u64, u64) -> bool,
    window: usize,
    delta: &mut impl Write,
) -> io::Result<()> {
    delta.write_all(&HEADER)?;
    let mut changed = changed.into_iter().peekable();
    let mut content = Vec::new();
    let mut start = 0;
    while start < length {
        let end = length.min(start + window as u64);
        content.resize((end - start) as usize, 0);
        let mut parts = Vec::new();
        while let Some(&(from, to)) = changed.peek().filter(|(from, _)| *from < end) {
            parts.push((from.max(start), to.min(end)));
            if to > end {
                break; // it goes on in the next window
            }
            changed.next();
        }
        let is_whole = !is_missing(start, end);
        let whole = [(start, end)];
        for &(from, to) in if is_whole { &whole[..] } else { &parts } {
            new.seek(SeekFrom::Start(from))?;
            new.read_exact(&mut content[(from - start) as usize..(to - start) as usize])?;
        }
        write_window(start, &content, &parts, is_whole, delta)?;
        start = end;
    }
    Ok(())
}

/// Writes how to make the `content`, which begins at `start` and has changed in these `parts`. If that is not the
/// `whole` content, only they are.
fn write_window(
    start: u64,
    content: &[u8],
    parts: &[(u64, u64)],
    whole: bool,
    delta: &mut impl Write,
) -> io::Result<()> {
    let end = start + content.len() as u64;
    let (mut data, mut instructions, mut addresses) = (Vec::new(), Vec::new(), Vec::new());
    // Where what is copied begins in the old content, and where it ends.
    let mut copied: Option<(u64, u64)> = None;
    let mut at = start;
    for &(from, to) in parts.iter().chain([&(end, end)]) {
        if at < from {
            let begin = copied.map_or(at, |(begin, _)| begin);
            copied = Some((begin, from));
            instructions.push(COPY);
            put(from - at, &mut instructions);
            put(at - begin, &mut addresses);
        }
        if from < to {
            instructions.push(ADD);
            put(to - from, &mut instructions);
            data.extend_from_slice(&content[(from - start) as usize..(to - start) as usize]);
        }
        at = to;
    }

    let checked = if whole { CHECKSUM } else { 0 };
    let mut head = Vec::new();
    match copied {
        Some((begin, end)) => {
            head.push(SOURCE | checked);
            put(end - begin, &mut head);
            put(begin, &mut head);
        }
        None => head.push(checked),
    }
    let mut lengths = Vec::new();
    put(content.len() as u64, &mut lengths);
    lengths.push(0); // nothing is compressed
    for section in [&data, &instructions, &addresses] {
        put(section.len() as u64, &mut lengths);
    }
    if whole {
        lengths.extend(adler32(content).to_be_bytes());
    }
    let sections = data.len() + instructions.len() + addresses.len();
    put((lengths.len() + sections) as u64, &mut head);
    for part in [&head, &lengths, &data, &instructions, &addresses] {
        delta.write_all(part)?;
    }
    Ok(())
}

/// Writes a number in base 128, the highest digits first (section 2).
fn put(number: u64, to: &mut Vec<u8>) {
    let digits = (64 - number.leading_zeros()).div_ceil(7).max(1);
    for digit in (0..digits).rev() {
        let more = if digit > 0 { 0x80 } else { 0 };
        to.push((number >> (7 * digit)) as u8 & 0x7F | more);
    }
}

/// The checksum of RFC 1950, section 8.
fn adler32(content: &[u8]) -> u32 {
    const BASE: u32 = 65521;
    let (mut a, mut b) = (1, 0);
    // As many bytes as can be added up without an overflow.
    for piece in content.chunks(5552) {
        for byte in piece {
            a += u32::from(*byte);
            b += a;
        }
        a %= BASE;
        b %= BASE;
    }
    b << 16 | a
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn delta(new: &[u8], changed: &[(u64, u64)], window: usize) -> Vec<u8> {
        partial(new, changed, |_, _| false, window)
    }

    fn partial(
        new: &[u8],
        changed: &[(u64, u64)],
        is_missing: impl Fn(u64, u64) -> bool,
        window: usize,
    ) -> Vec<u8> {
        let (mut new, length) = (Cursor::new(new), new.len() as u64);
        let (changed, mut delta) = (changed.iter().copied(), Vec::new());
        write(&mut new, length, changed, is_missing, window, &mut delta).unwrap();
        delta
    }

    /// The example of section 2: 123456789 is 58, 111, 26 and 21 in base 128.
    #[test]
    fn numbers_are_written_as_the_rfc_has_it() {
        for (number, expected) in [
            (0, &[0][..]),
            (127, &[127]),
            (128, &[0x81, 0]),
            (123_456_789, &[0x80 | 58, 0x80 | 111, 0x80 | 26, 21]),
            (
                u64::MAX,
                &[0x81, 255, 255, 255, 255, 255, 255, 255, 255, 127],
            ),
        ] {
            let mut written = Vec::new();
            put(number, &mut written);
            assert_eq!(written, expected, "{number}");
        }
    }

    #[test]
    fn the_checksum_is_that_of_zlib() {
        assert_eq!(adler32(b""), 1);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        // The largest sums that there can be. This number is from Python's `zlib.adler32`.
        assert_eq!(adler32(&[255; 100_000]), 0x149A_302C);
    }

    #[test]
    fn what_has_not_changed_is_copied_from_its_place() {
        let written = delta(b"0123ABC789", &[(4, 7)], 100);
        let expected = [
            &[0xD6, 0xC3, 0xC4, 0, 0][..],
            &[5, 10, 0],           // copies from the 10 bytes at 0, and has a checksum
            &[20, 10, 0, 3, 6, 2], // so long is what follows, the window, and its parts
            &adler32(b"0123ABC789").to_be_bytes(),
            b"ABC",
            &[19, 4, 1, 3, 19, 3], // copy 4, add 3, copy 3
            &[0, 7],               // from 0, and from 7
        ]
        .concat();
        assert_eq!(written, expected);
    }

    /// What is after the end of the old content must not be copied from there.
    #[test]
    fn only_what_is_copied_is_asked_for() {
        let written = delta(b"0123456789", &[(0, 2), (8, 10)], 100);
        assert_eq!(written[5..8], [5, 6, 2], "the 6 bytes at 2");
        let written = delta(b"0123456789", &[(0, 10)], 100);
        assert_eq!(written[5..8], [4, 10 + 1 + 1 + 1 + 1 + 1 + 4 + 2, 10]);
    }

    #[test]
    fn a_file_is_made_window_by_window() {
        // One that goes over from the first window to the second, and one that ends with the second.
        let whole = delta(b"abcdefghijkl", &[(3, 5), (6, 8)], 4);
        let window = |content: &[u8], start: u64, parts: &[(u64, u64)]| {
            let mut window = Vec::new();
            write_window(start, content, parts, true, &mut window).unwrap();
            window
        };
        let windows = [
            window(b"abcd", 0, &[(3, 4)]),
            window(b"efgh", 4, &[(4, 5), (6, 8)]),
            window(b"ijkl", 8, &[]),
        ];
        assert_eq!(whole[5..], windows.concat());
    }

    /// Nobody can know the checksum, or mistake what is there instead of it for content.
    #[test]
    fn a_window_of_which_something_is_missing_has_no_checksum() {
        let missing = |from: u64, to: u64| from < 7 && 6 < to;
        let written = partial(b"0123A5?789ab", &[(4, 5)], missing, 8);
        let first = [
            &[1, 8, 0][..],       // copies from the 8 bytes at 0, and has no checksum
            &[14, 8, 0, 1, 6, 2], // so long is what follows, the window, and its parts
            b"A",
            &[19, 4, 1, 1, 19, 3], // copy 4, add 1, copy 3
            &[0, 5],               // from 0, and from 5
        ]
        .concat();
        assert_eq!(written[5..][..first.len()], first);
        let second = delta(b"0123A5?789ab", &[(4, 5)], 8);
        let second = &second[second.len() - 16..];
        assert_eq!(second[0], 5, "has a checksum");
        assert_eq!(written[5 + first.len()..], *second);
    }
}
