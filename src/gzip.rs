//! Reading a value that arrived compressed.
//!
//! A blob column is where gzip lands: XML and JSON go to a fraction of their
//! size, and a writer that cares about the size of the file cares about it
//! more than about the value being readable where it sits.

use flate2::read::MultiGzDecoder;
use std::io::Read;

/// What a gzip stream opens with.
const MAGIC: [u8; 2] = [0x1F, 0x8B];

/// The bytes a gzip stream holds, or None for a value that is not one — or
/// not one worth holding.
///
/// The two magic bytes only say what to try; they are two bytes, and plenty of
/// values that are not gzip open with them. What makes trying safe is that the
/// answer is checked rather than assumed: a stream that is not gzip after all
/// fails to inflate, and every member ends with a checksum of what went in, so
/// bytes that decoded to something else are caught. A false start comes back
/// as None instead of as invented content.
///
/// Ratios are unbounded — a few kilobytes can name a gigabyte — so what comes
/// out is capped. A stream with more to give is declined outright: a value
/// that stops in an arbitrary place looks like the value, and this one would
/// have no way to say it was not.
pub fn inflate(bytes: &[u8], limit: usize) -> Option<Vec<u8>> {
    if !bytes.starts_with(&MAGIC) {
        return None;
    }

    // Read one byte past the cap, because getting it is what says the stream
    // had more to give
    let mut out = Vec::new();
    MultiGzDecoder::new(bytes)
        .take(limit as u64 + 1)
        .read_to_end(&mut out)
        .ok()?;

    (out.len() <= limit).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn gzipped(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn test_a_compressed_document_comes_back_whole() {
        let document = br#"<?xml version="1.0"?><a>text</a>"#;

        let inflated = inflate(&gzipped(document), 1024).unwrap();

        assert_eq!(inflated, document);
    }

    #[test]
    fn test_a_stream_of_several_members_is_read_to_the_end() {
        // What every parallel gzip writes, and what `gunzip` reads as one
        // value rather than as the first of several
        let mut stream = gzipped(b"first ");
        stream.extend(gzipped(b"second"));

        assert_eq!(inflate(&stream, 1024).unwrap(), b"first second");
    }

    #[test]
    fn test_bytes_that_are_not_gzip_are_left_alone() {
        assert_eq!(inflate(b"<?xml version=\"1.0\"?>", 1024), None);
        assert_eq!(inflate(&[], 1024), None);
    }

    #[test]
    fn test_the_magic_alone_is_not_taken_as_proof() {
        // Opening like a gzip stream is what makes it worth trying; the
        // checksum at the end of one is what settles it
        let mut not_gzip = vec![0x1F, 0x8B];
        not_gzip.extend_from_slice(&[0x42; 64]);

        assert_eq!(inflate(&not_gzip, 1024), None);
    }

    #[test]
    fn test_a_stream_cut_short_is_declined() {
        // Half a member decodes to a prefix of the value, and nothing in the
        // bytes says that is what it is
        let stream = gzipped(&[b'x'; 4096]);

        assert_eq!(inflate(&stream[..stream.len() - 8], 1_000_000), None);
    }

    #[test]
    fn test_content_that_would_not_fit_is_declined() {
        // Compression hides how much there is to inflate: this stream is a
        // few dozen bytes and holds a megabyte
        let stream = gzipped(&vec![0u8; 1024 * 1024]);
        assert!(stream.len() < 2048, "{} bytes", stream.len());

        assert_eq!(inflate(&stream, 4096), None);
        assert!(inflate(&stream, 1024 * 1024).is_some());
    }

    #[test]
    fn test_a_value_that_fills_the_cap_exactly_still_fits() {
        let stream = gzipped(&vec![7u8; 1000]);

        assert_eq!(inflate(&stream, 1000).unwrap().len(), 1000);
    }
}
