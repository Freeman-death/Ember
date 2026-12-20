//! Bounded streaming UTF-8 decoding and character previews.

use std::io::{self, Read};

const UTF8_ERROR: &str = "stream did not contain valid UTF-8";

pub(crate) fn scan_utf8(
    mut reader: impl Read,
    lossy: bool,
    mut text: impl FnMut(&str),
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    let mut carried = 0;
    loop {
        let read = match reader.read(&mut buffer[carried..]) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let mut remaining = &buffer[..carried + read];
        while !remaining.is_empty() {
            match std::str::from_utf8(remaining) {
                Ok(valid) => {
                    text(valid);
                    remaining = &[];
                }
                Err(error) => {
                    let (valid, invalid) = remaining.split_at(error.valid_up_to());
                    if !valid.is_empty() {
                        text(std::str::from_utf8(valid).map_err(io::Error::other)?);
                    }
                    if error.error_len().is_none() && read != 0 {
                        remaining = invalid;
                        break;
                    }
                    if !lossy {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, UTF8_ERROR));
                    }
                    text("�");
                    remaining = &invalid[error.error_len().unwrap_or(invalid.len())..];
                }
            }
        }
        if read == 0 {
            return Ok(());
        }
        let start = carried + read - remaining.len();
        carried = remaining.len();
        buffer.copy_within(start..start + carried, 0);
    }
}

pub(crate) struct Preview {
    content: String,
    limit: usize,
    omitted: u64,
}

impl Preview {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            content: String::new(),
            limit,
            omitted: 0,
        }
    }

    pub(crate) fn push(&mut self, ch: char) {
        if self.limit > 0 {
            self.content.push(ch);
            self.limit -= 1;
        } else {
            self.omitted += 1;
        }
    }

    pub(crate) fn push_str(&mut self, text: &str) {
        text.chars().for_each(|ch| self.push(ch));
    }

    pub(crate) fn finish(mut self) -> String {
        use std::fmt::Write;
        if self.omitted != 0 {
            let _ = write!(self.content, "…[truncated {} chars]", self.omitted);
        }
        self.content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossy_stream_matches_std_across_every_byte_boundary() {
        let input: &[u8] = b"a\xf0\x9f\x92\x96\xe2\x82!\x80\xf0\x9f";
        let reader = OneByte(input);
        let mut actual = String::new();
        scan_utf8(reader, true, |text| actual.push_str(text)).unwrap();
        assert_eq!(actual, String::from_utf8_lossy(input));
    }

    struct OneByte<'a>(&'a [u8]);

    impl Read for OneByte<'_> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            self.0.read(&mut out[..1])
        }
    }
}
