//! Every line the image prints goes to standard output with the name of the process that wrote
//! it in front, `[postgres] ...`, one whole line at a time so lines from different processes never
//! mix.

use std::io::{self, BufRead, BufReader, Read, Write};

/// The longest line printed in one piece. A longer one is printed in pieces of this size.
const MAX_LINE: usize = 64 * 1024;

/// Prints one line from the supervisor itself.
pub fn say(message: impl AsRef<str>) {
    line("supervisor", message.as_ref().as_bytes());
}

/// Prints one line, prefixed with `[name] `.
pub fn line(name: &str, text: &[u8]) {
    let mut buffer = Vec::with_capacity(name.len() + text.len() + 4);
    buffer.push(b'[');
    buffer.extend_from_slice(name.as_bytes());
    buffer.extend_from_slice(b"] ");
    buffer.extend_from_slice(text);
    buffer.push(b'\n');
    let mut out = io::stdout().lock();
    // Nothing useful can be done when standard output is gone.
    let _ = out.write_all(&buffer);
    let _ = out.flush();
}

/// Copies a process's output to standard output, line by line, until the process closes it.
pub fn copy_lines(name: &'static str, source: impl Read) {
    split_lines(source, MAX_LINE, |text| line(name, text));
}

/// Calls `each` with every line of `source`, without its line ending. A line longer than `max`
/// bytes comes in pieces of `max` bytes; a last line without an ending still comes.
fn split_lines(source: impl Read, max: usize, mut each: impl FnMut(&[u8])) {
    let mut reader = BufReader::with_capacity(max.max(1024), source);
    let mut pending: Vec<u8> = Vec::new();
    // A piece was just cut at `max` bytes: a line ending right after it ends that line, not a
    // new empty one.
    let mut cut = false;
    loop {
        let available = match reader.fill_buf() {
            Ok([]) => break,
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if std::mem::take(&mut cut) && available[0] == b'\n' {
            reader.consume(1);
            continue;
        }
        let (through, ends_line) = match available.iter().position(|&byte| byte == b'\n') {
            Some(at) => (at + 1, true),
            None => (available.len(), false),
        };
        let take = through.min(max - pending.len());
        pending.extend_from_slice(&available[..take]);
        reader.consume(take);
        if ends_line && take == through {
            emit(&mut pending, &mut each);
        } else if pending.len() == max {
            emit(&mut pending, &mut each);
            cut = true;
        }
    }
    if !pending.is_empty() {
        emit(&mut pending, &mut each);
    }
}

fn emit(pending: &mut Vec<u8>, each: &mut impl FnMut(&[u8])) {
    let mut text = pending.as_slice();
    if let Some(rest) = text.strip_suffix(b"\n") {
        text = rest.strip_suffix(b"\r").unwrap_or(rest);
    }
    each(text);
    pending.clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(input: &[u8], max: usize) -> Vec<String> {
        let mut found = Vec::new();
        split_lines(input, max, |text| {
            found.push(String::from_utf8_lossy(text).into_owned())
        });
        found
    }

    #[test]
    fn whole_lines_come_without_their_endings() {
        assert_eq!(
            lines(b"one\ntwo\r\n\nlast", 64),
            vec!["one", "two", "", "last"]
        );
        assert!(lines(b"", 64).is_empty());
    }

    #[test]
    fn a_long_line_comes_in_pieces() {
        assert_eq!(
            lines(b"abcdefghij\nxy\n", 4),
            vec!["abcd", "efgh", "ij", "xy"]
        );
        assert_eq!(lines(b"abcd\nef", 4), vec!["abcd", "ef"]);
        assert_eq!(lines(b"abcd\n\n", 4), vec!["abcd", ""]);
    }

    #[test]
    fn bytes_that_are_not_text_pass_through() {
        let mut found = Vec::new();
        split_lines(&b"a\xffb\n"[..], 64, |text| found.push(text.to_vec()));
        assert_eq!(found, vec![b"a\xffb".to_vec()]);
    }
}
