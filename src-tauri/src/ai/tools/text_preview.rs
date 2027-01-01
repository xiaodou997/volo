use std::io::{self, ErrorKind, Read};

const LIMIT: usize = 4096;
const CHUNK: usize = 64 * 1024;

fn invalid_text() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "stream did not contain valid UTF-8")
}

/// Keep only the preview. Validate to EOF: the suffix still determines
/// whether this is text and the label counts bytes read, not metadata.
pub(super) fn read(mut reader: impl Read) -> io::Result<String> {
    let mut buf = [0; CHUNK];
    let mut carry = 0;
    let mut total = 0u64;
    let mut preview = String::new();
    loop {
        let count = match reader.read(&mut buf[carry..]) {
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Ok(0) if carry != 0 => return Err(invalid_text()),
            Ok(0) => break,
            result => result?,
        };
        let end = carry + count;
        let valid = match std::str::from_utf8(&buf[..end]) {
            Ok(_) => end,
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => {
                // read_to_string reports a later I/O error before a UTF-8
                // error. Preserve that precedence without keeping the tail.
                io::copy(&mut reader, &mut io::sink())?;
                return Err(invalid_text());
            }
        };
        // The only possible split inside these validated bytes is at
        // the preview limit. Count the entire character even if omitted.
        if total < LIMIT as u64 {
            let keep = valid.min(LIMIT - total as usize);
            if let Some(chunk) = buf[..keep].utf8_chunks().next() {
                preview.push_str(chunk.valid());
            }
        }
        total += valid as u64;
        // At most three bytes of a UTF-8 character can straddle reads.
        carry = end - valid;
        buf.copy_within(valid..end, 0);
    }
    if total > LIMIT as u64 {
        preview.push_str(&format!("\n...（内容已截断，原文共 {total} 字节）"));
    }
    Ok(preview)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_preview_matches_the_original_prefix_across_short_reads() {
        struct Fragmented<'a>(&'a [u8], usize);
        impl Read for Fragmented<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let max = self.1.min(buf.len());
                self.0.read(&mut buf[..max])
            }
        }

        for size in [0, 5, LIMIT - 1, LIMIT, LIMIT + 1] {
            let text = "x".repeat(size);
            let expected = if size <= LIMIT {
                text.clone()
            } else {
                format!("{}\n...（内容已截断，原文共 {size} 字节）", &text[..LIMIT])
            };
            assert_eq!(read(text.as_bytes()).unwrap(), expected);
        }
        // The four-byte character crosses the preview boundary. It must
        // not be replaced by a later byte even when reads are one byte long.
        let prefix = "x".repeat(LIMIT - 2);
        let text = format!("{prefix}🌕{}", "a中é".repeat(12000));
        let expected = format!("{prefix}\n...（内容已截断，原文共 {} 字节）", text.len());
        for size in [1, 2, 3, 7, LIMIT, CHUNK - 1, CHUNK] {
            assert_eq!(read(Fragmented(text.as_bytes(), size)).unwrap(), expected);
        }
    }

    #[test]
    fn file_preview_rejects_invalid_or_incomplete_text_after_the_cutoff() {
        let mut bytes = vec![b'a'; CHUNK - 1];
        for tail in [
            b"\xff".as_slice(),
            b"\xf0\x9f\x8c",
            b"\xe4\xb8!",
            b"\xed\xa0\x80",
        ] {
            bytes.truncate(CHUNK - 1);
            bytes.extend_from_slice(tail);
            assert_eq!(read(&bytes[..]).unwrap_err().kind(), ErrorKind::InvalidData);
        }
    }

    #[test]
    fn file_preview_retries_interrupted_reads_but_propagates_late_errors() {
        struct Flaky(u8, u8);
        impl Read for Flaky {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 => {
                        buf.fill(self.1);
                        Ok(buf.len())
                    }
                    2 => Err(ErrorKind::Interrupted.into()),
                    _ => Err(ErrorKind::PermissionDenied.into()),
                }
            }
        }
        for byte in [b'a', 0xff] {
            assert_eq!(
                read(Flaky(0, byte)).unwrap_err().kind(),
                ErrorKind::PermissionDenied
            );
        }
    }
}
