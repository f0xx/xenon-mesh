//! Hold an incomplete UTF-8 tail across HTTP chunks.
//!
//! Decoding each chunk with `from_utf8_lossy` turns a multi-byte character
//! split across two reads into replacement characters. This buffer emits only
//! complete sequences and keeps 1 to 3 trailing bytes until the next chunk.

#[derive(Default)]
pub struct Utf8Hold {
    tail: Vec<u8>,
}

impl Utf8Hold {
    pub fn push(&mut self, chunk: &[u8]) -> String {
        self.tail.extend_from_slice(chunk);
        self.take_complete(false)
    }

    /// Flush the buffer. An incomplete tail becomes U+FFFD.
    pub fn finish(&mut self) -> String {
        self.take_complete(true)
    }

    fn take_complete(&mut self, eof: bool) -> String {
        let mut out = String::new();
        let mut i = 0;
        while i < self.tail.len() {
            match std::str::from_utf8(self.tail.get(i..).unwrap_or(&[])) {
                Ok(text) => {
                    out.push_str(text);
                    i = self.tail.len();
                    break;
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    if valid > 0 {
                        if let Some(text) = self
                            .tail
                            .get(i..i + valid)
                            .and_then(|b| std::str::from_utf8(b).ok())
                        {
                            out.push_str(text);
                        }
                        i += valid;
                    }
                    match err.error_len() {
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            i += bad;
                        }
                        None => {
                            if eof {
                                out.push('\u{FFFD}');
                                i = self.tail.len();
                            }
                            break;
                        }
                    }
                }
            }
        }
        if i > 0 {
            self.tail.drain(..i.min(self.tail.len()));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_cyrillic_survives_chunk_boundary() {
        let text = "т";
        let bytes = text.as_bytes();
        assert_eq!(bytes.len(), 2);
        let mut hold = Utf8Hold::default();
        assert_eq!(hold.push(&bytes[..1]), "");
        assert_eq!(hold.push(&bytes[1..]), "т");
        assert_eq!(hold.finish(), "");
    }

    #[test]
    fn incomplete_tail_at_eof_becomes_replacement() {
        let mut hold = Utf8Hold::default();
        assert_eq!(hold.push(&[0xD0]), "");
        assert_eq!(hold.finish(), "\u{FFFD}");
    }
}
