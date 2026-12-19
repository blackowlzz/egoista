//! A streaming UTF-8 decoder: what node's `StringDecoder` does for a PTY's output. A character
//! split across two reads is held back until its end arrives; bytes that can never be UTF-8
//! become U+FFFD.

#[derive(Debug, Default)]
pub(crate) struct Utf8Stream {
    held: Vec<u8>,
}

impl Utf8Stream {
    /// Decodes `bytes` after whatever was held back, appending to `out`.
    pub fn push(&mut self, bytes: &[u8], out: &mut String) {
        let joined;
        let mut input: &[u8] = if self.held.is_empty() {
            bytes
        } else {
            self.held.extend_from_slice(bytes);
            joined = std::mem::take(&mut self.held);
            &joined
        };
        loop {
            match std::str::from_utf8(input) {
                Ok(text) => {
                    out.push_str(text);
                    return;
                }
                Err(error) => {
                    let (valid, rest) = input.split_at(error.valid_up_to());
                    // SAFETY-free: `valid` was just checked.
                    out.push_str(std::str::from_utf8(valid).unwrap_or_default());
                    match error.error_len() {
                        Some(bad) => {
                            out.push('\u{FFFD}');
                            input = &rest[bad..];
                        }
                        None => {
                            // An incomplete character at the end: wait for the rest.
                            self.held = rest.to_vec();
                            return;
                        }
                    }
                }
            }
        }
    }

    /// Whatever is still held back, as replacement characters (the stream ended).
    pub fn finish(&mut self, out: &mut String) {
        if !self.held.is_empty() {
            out.push_str(&String::from_utf8_lossy(&self.held));
            self.held.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_a_split_character_until_its_end_arrives() {
        let bytes = "aé€😀b".as_bytes();
        for split in 0..bytes.len() {
            let mut stream = Utf8Stream::default();
            let mut out = String::new();
            stream.push(&bytes[..split], &mut out);
            stream.push(&bytes[split..], &mut out);
            assert_eq!(out, "aé€😀b", "split at {split}");
        }
    }

    #[test]
    fn replaces_bytes_that_are_never_utf8() {
        let mut stream = Utf8Stream::default();
        let mut out = String::new();
        stream.push(b"a\xffb\xe2\x82", &mut out);
        assert_eq!(out, "a\u{FFFD}b");
        stream.finish(&mut out);
        assert_eq!(out, "a\u{FFFD}b\u{FFFD}");
    }
}
