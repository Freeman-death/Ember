use crate::sys::text::{scan_utf8, Preview};
use std::io::{self, Read};

const SEARCH_LIMIT: usize = 1_000_000;

pub(super) fn read_search_text(reader: impl Read) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    reader
        .take((SEARCH_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > SEARCH_LIMIT {
        return Ok(None);
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub(super) fn read_preview(reader: impl Read, max_lines: usize) -> io::Result<String> {
    let mut preview = Preview::new(60_000);
    let mut lines = 0;
    let mut started = false;
    let mut pending_cr = false;
    scan_utf8(reader, false, |text| {
        for ch in text.chars() {
            let show = lines < max_lines;
            if !started && show {
                if lines != 0 {
                    preview.push('\n');
                }
                preview.push_str(&format!("{}|", lines + 1));
            }
            if pending_cr && ch != '\n' && show {
                preview.push('\r');
            }
            match ch {
                '\n' => {
                    lines += 1;
                    started = false;
                }
                '\r' => started = true,
                _ => {
                    started = true;
                    if show {
                        preview.push(ch);
                    }
                }
            }
            pending_cr = ch == '\r';
        }
    })?;
    if pending_cr && lines < max_lines {
        preview.push('\r');
    }
    lines += usize::from(started);
    if lines > max_lines {
        preview.push_str(&format!("\n…[{} more lines]", lines - max_lines));
    }
    Ok(preview.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_pulls_no_more_than_limit_plus_one_byte() {
        let mut reader = io::repeat(b'x');
        let mut limited = (&mut reader).take(16 * 1024 * 1024);
        assert!(read_search_text(&mut limited).unwrap().is_none());
        assert_eq!(limited.limit(), 16 * 1024 * 1024 - 1_000_001);
    }

    #[test]
    fn read_matches_str_lines_and_validates_omitted_text() {
        let text = "\r\nfirst\r\r\n\rsecond\nlast\r";
        for limit in 0..=5 {
            let mut expected = text
                .lines()
                .take(limit)
                .enumerate()
                .map(|(i, line)| format!("{}|{line}", i + 1))
                .collect::<Vec<_>>()
                .join("\n");
            if text.lines().count() > limit {
                expected.push_str(&format!("\n…[{} more lines]", text.lines().count() - limit));
            }
            assert_eq!(read_preview(text.as_bytes(), limit).unwrap(), expected);
        }
        let input: &[u8] = b"shown\ninvalid \xff";
        assert_eq!(
            read_preview(input, 1).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
