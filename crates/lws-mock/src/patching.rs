//! Changing a part of a data resource with `PATCH`, in VCDIFF (RFC 3284).

use std::time::SystemTime;

use bytes::Bytes;
use hyper::header::{CONTENT_TYPE, ETAG, HeaderName, IF_MATCH};
use hyper::http::request::Parts;

use crate::answer::{Answer, text};
use crate::{Resource, State};

pub const VCDIFF: &str = "application/vcdiff";

impl State {
    /// Answers `OPTIONS`.
    pub fn patches_taken(&self, path: &str) -> Answer {
        if let Some(status) = self.settings.options_status {
            return Answer::status(status);
        }
        let Some(resource) = self.resources.get(path) else {
            return Answer::status(404);
        };
        let accept = HeaderName::from_static("accept-patch");
        let mut answer = Answer::status(204);
        let own = match essence(&resource.media_type) {
            "application/json" => Some("application/json-patch+json"),
            "text/turtle" => Some("application/sparql-update"),
            _ => None,
        };
        if let Some(own) = own {
            answer = answer.header(accept.clone(), own);
        }
        if self.settings.patch_window.is_some() && self.is_patched(resource) {
            answer = answer.header(accept, format!("text/x-other, {VCDIFF}; version=1"));
        }
        answer
    }

    fn is_patched(&self, resource: &Resource) -> bool {
        let wanted = self.settings.patched_type;
        !resource.container && wanted.is_none_or(|wanted| wanted == essence(&resource.media_type))
    }

    /// Applies a patch to the resource at `path`.
    pub fn patch_content(&mut self, request: &Parts, path: &str, patch: Bytes) -> Answer {
        if let Some(status) = self.settings.patch_status {
            return Answer::status(status);
        }
        let Some(patched) = self.resources.get(path).map(|r| self.is_patched(r)) else {
            return Answer::status(404);
        };
        let Some(window) = self.settings.patch_window else {
            return Answer::status(405);
        };
        if !patched || text(request, CONTENT_TYPE) != Some(VCDIFF) {
            return Answer::status(415);
        }
        let resource = self.resources.get_mut(path).expect("it was there");
        let Some(expected) = text(request, IF_MATCH) else {
            return Answer::status(428);
        };
        if expected != resource.etag() {
            return Answer::status(412);
        }
        let new = match apply(&resource.data, &patch, window) {
            Ok(new) => new,
            Err(status) => return Answer::status(status),
        };
        self.versions += 1;
        resource.data = new.into();
        resource.version = self.versions;
        resource.modified = SystemTime::now();
        self.stored.push(path.to_owned());
        self.patches.push(patch);
        let answer = Answer::status(204);
        if self.settings.etag_on_writes {
            answer.header(ETAG, resource.etag())
        } else {
            answer
        }
    }
}

/// A media type without its parameters.
fn essence(media_type: &str) -> &str {
    media_type.split(';').next().unwrap_or_default()
}

/// What there is to read of a patch.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, length: u64) -> Result<&'a [u8], u16> {
        let length = usize::try_from(length).map_err(|_| 400u16)?;
        let (taken, rest) = self.0.split_at_checked(length).ok_or(400u16)?;
        self.0 = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8, u16> {
        Ok(self.take(1)?[0])
    }

    fn number(&mut self) -> Result<u64, u16> {
        let mut number = 0u64;
        loop {
            let digit = self.byte()?;
            number = number.checked_mul(128).ok_or(400u16)? + u64::from(digit % 128);
            if digit < 128 {
                return Ok(number);
            }
        }
    }
}

/// Applies a patch, or says with which status it is refused. It knows two instructions, to add bytes and to
/// copy some from the old content, and only those codes for them whose size follows.
fn apply(old: &[u8], patch: &[u8], largest: u64) -> Result<Vec<u8>, u16> {
    let mut patch = Reader(patch);
    if patch.take(5)? != [b'V' | 128, b'C' | 128, b'D' | 128, 0, 0] {
        return Err(400);
    }
    let mut new = Vec::new();
    while !patch.0.is_empty() {
        let (source, checked) = match patch.byte()? {
            1 => (true, false),
            4 => (false, true),
            5 => (true, true),
            0 => (false, false),
            _ => return Err(400),
        };
        let mut segment: &[u8] = &[];
        if source {
            let (length, position) = (patch.number()?, patch.number()?);
            // It was made from something else if that is not there.
            let mut old = Reader(old);
            old.take(position).map_err(|_| 409u16)?;
            segment = old.take(length).map_err(|_| 409u16)?;
        }
        let length = patch.number()?;
        let mut window = Reader(patch.take(length)?);
        let length = window.number()?;
        if length > largest {
            return Err(413);
        }
        if window.byte()? != 0 {
            return Err(422);
        }
        let (data, codes, addresses) = (window.number()?, window.number()?, window.number()?);
        let sum = if checked { window.take(4)? } else { &[] };
        let mut data = Reader(window.take(data)?);
        let mut codes = Reader(window.take(codes)?);
        let mut addresses = Reader(window.take(addresses)?);
        let mut made = Vec::new();
        while !codes.0.is_empty() {
            let code = codes.byte()?;
            let size = codes.number()?;
            match code {
                1 => made.extend_from_slice(data.take(size)?),
                19 => {
                    let mut from = Reader(segment);
                    from.take(addresses.number()?)?;
                    made.extend_from_slice(from.take(size)?);
                }
                _ => return Err(400),
            }
        }
        let nothing_is_left = [window, data, addresses].iter().all(|r| r.0.is_empty());
        if made.len() as u64 != length || !nothing_is_left {
            return Err(400);
        }
        if checked && sum != checksum(&made).to_be_bytes() {
            return Err(409);
        }
        new.extend(made);
    }
    Ok(new)
}

/// Adler-32, as RFC 1950 defines it.
fn checksum(content: &[u8]) -> u32 {
    let (mut a, mut b) = (1u64, 0u64);
    for byte in content {
        a += u64::from(*byte);
        b += a; // which has room for more than 100 MB
    }
    (b % 65521 * 65536 + a % 65521) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_of_the_rfc_is_applied() {
        // "abcd" from the beginning, then "wxyz", then "mnop" from the end.
        let old = b"abcdefghijklmnop";
        let body = [
            &[12, 0, 4, 6, 2][..],
            b"wxyz",
            &[19, 4, 1, 4, 19, 4],
            &[0, 12],
        ]
        .concat();
        let length = body.len() as u8;
        let patch = [&[0xD6, 0xC3, 0xC4, 0, 0, 1, 16, 0, length][..], &body].concat();
        assert_eq!(apply(old, &patch, 12).unwrap(), b"abcdwxyzmnop");
        assert_eq!(apply(old, &patch, 11), Err(413));
        assert_eq!(apply(&old[..15], &patch, 12), Err(409));
        assert_eq!(apply(old, &patch[..patch.len() - 1], 12), Err(400));
    }

    #[test]
    fn a_wrong_checksum_is_a_conflict() {
        let patch = |sum: u32| {
            let body = [&[3, 0, 3, 2, 0][..], &sum.to_be_bytes(), b"abc", &[1, 3]].concat();
            let length = body.len() as u8;
            [&[0xD6, 0xC3, 0xC4, 0, 0, 4, length][..], &body].concat()
        };
        // From Python's `zlib.adler32`.
        assert_eq!(apply(b"", &patch(0x024D_0127), 10).unwrap(), b"abc");
        assert_eq!(apply(b"", &patch(0x024D_0128), 10), Err(409));
    }
}
