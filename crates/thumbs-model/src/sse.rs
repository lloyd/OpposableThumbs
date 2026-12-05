//! A server-sent events parser, small enough to read in one sitting.  Both
//! APIs stream SSE, and neither needs more of the spec than `event:` and
//! `data:` lines separated by blank lines.

/// One dispatched event.  `event` is `None` when the server sent no `event:`
/// line, which is how OpenAI-compatible servers stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Turns arbitrary byte chunks into events.  Bytes are buffered until a full
/// line arrives, so a chunk boundary can fall anywhere, even inside a
/// multi-byte character.
#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    event: Option<String>,
    data: Option<String>,
}

impl SseParser {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<SseEvent> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line: Vec<u8> = self.buf.drain(..=nl).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.line(&String::from_utf8_lossy(&line), &mut out);
        }
        out
    }

    /// Dispatches whatever is pending when the stream closes without a final
    /// blank line, which some servers do.
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            self.line(
                String::from_utf8_lossy(&rest).trim_end_matches('\r'),
                &mut out,
            );
        }
        self.dispatch(&mut out);
        out
    }

    fn line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.dispatch(out);
            return;
        }
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => self.event = Some(value.to_string()),
            "data" => match &mut self.data {
                Some(d) => {
                    d.push('\n');
                    d.push_str(value);
                }
                None => self.data = Some(value.to_string()),
            },
            _ => {}
        }
    }

    fn dispatch(&mut self, out: &mut Vec<SseEvent>) {
        let event = self.event.take();
        if let Some(data) = self.data.take() {
            out.push(SseEvent { event, data });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut p = SseParser::default();
        let mut out: Vec<SseEvent> = chunks.iter().flat_map(|c| p.push(c)).collect();
        out.extend(p.finish());
        out
    }

    #[test]
    fn splits_events_on_blank_lines() {
        let got = all(&[b"data: one\n\ndata: two\n\n"]);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].data, "one");
        assert_eq!(got[1].data, "two");
        assert_eq!(got[0].event, None);
    }

    #[test]
    fn handles_crlf_named_events_and_comments() {
        let got = all(&[b": ping\r\nevent: message_start\r\ndata: {}\r\n\r\n"]);
        assert_eq!(
            got,
            vec![SseEvent {
                event: Some("message_start".into()),
                data: "{}".into()
            }]
        );
    }

    #[test]
    fn joins_lines_split_across_chunks_and_inside_utf8() {
        let bytes = "data: caf\u{e9}\n\n".as_bytes();
        let cut = bytes.iter().position(|&b| b == 0xc3).unwrap() + 1;
        let got = all(&[&bytes[..3], &bytes[3..cut], &bytes[cut..]]);
        assert_eq!(got[0].data, "caf\u{e9}");
    }

    #[test]
    fn multi_line_data_and_unterminated_tail() {
        let got = all(&[b"data: a\ndata: b\n\ndata: [DONE]"]);
        assert_eq!(got[0].data, "a\nb");
        assert_eq!(got[1].data, "[DONE]");
    }
}
