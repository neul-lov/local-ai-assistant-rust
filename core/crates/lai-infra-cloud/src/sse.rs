//! Server-sent events, cut out of a byte stream.

/// A provider that never ends a line does not fill the memory.
const MAX_LINE_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub struct Lines {
    buffer: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Data(String),
    Done,
}

impl Lines {
    /// Add bytes; the complete `data:` events in them, in order. `Err` when a line has no end.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Event>, ()> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=end).collect();
            events.extend(Self::event(&line));
        }
        if self.buffer.len() > MAX_LINE_BYTES {
            return Err(());
        }
        Ok(events)
    }

    /// The last line, when the stream ended without a line break.
    pub fn finish(&mut self) -> Option<Event> {
        let line = std::mem::take(&mut self.buffer);
        Self::event(&line)
    }

    fn event(line: &[u8]) -> Option<Event> {
        // A whole line is valid UTF-8 even when the network cut a character in two.
        let line = String::from_utf8_lossy(line);
        let data = line.trim_end().strip_prefix("data:")?.trim_start();
        match data {
            "" => None,
            "[DONE]" => Some(Event::Done),
            data => Some(Event::Data(data.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_survive_any_split() {
        let text = ": keep-alive\r\ndata: {\"a\":\"가나\"}\r\n\r\ndata: [DONE]\n";
        let bytes = text.as_bytes();
        for cut in 0..bytes.len() {
            let mut lines = Lines::default();
            let mut got = lines.push(&bytes[..cut]).unwrap();
            got.extend(lines.push(&bytes[cut..]).unwrap());
            assert_eq!(
                got,
                [Event::Data("{\"a\":\"가나\"}".into()), Event::Done],
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn a_last_line_without_a_break_counts_and_an_endless_one_is_refused() {
        let mut lines = Lines::default();
        assert_eq!(lines.push(b"data: x"), Ok(vec![]));
        assert_eq!(lines.finish(), Some(Event::Data("x".into())));
        assert!(lines.push(&vec![b'a'; MAX_LINE_BYTES + 1]).is_err());
    }
}
