//! Turning Docker stream frames into lines.
//!
//! Frames are not lines: one line can span several frames (Docker splits at
//! 16 KiB, and a TTY stream arrives in whatever chunks the socket gives) and
//! one frame can hold many lines. One assembler per stream (stdout, stderr,
//! tty) keeps the unfinished tail until its `\n` arrives.

/// One complete line, without its `\n`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawLine {
    pub bytes: Vec<u8>,
    /// Bytes past the size limit were thrown away.
    pub truncated: bool,
}

#[derive(Debug)]
pub(crate) struct LineAssembler {
    buf: Vec<u8>,
    max_bytes: usize,
    truncated: bool,
}

impl LineAssembler {
    /// Lines longer than `max_bytes` keep their first `max_bytes` bytes.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_bytes: max_bytes.max(1),
            truncated: false,
        }
    }

    /// Adds one frame and appends every line it completes to `out`.
    pub fn push(&mut self, mut data: &[u8], out: &mut Vec<RawLine>) {
        while !data.is_empty() {
            let (segment, complete) = match data.iter().position(|&b| b == b'\n') {
                Some(pos) => (&data[..pos], Some(pos + 1)),
                None => (data, None),
            };
            self.append(segment);
            match complete {
                Some(next) => {
                    out.push(self.take());
                    data = &data[next..];
                }
                None => break,
            }
        }
    }

    /// The unfinished line, if any (the stream ended without a final `\n`).
    pub fn flush(&mut self) -> Option<RawLine> {
        if self.buf.is_empty() && !self.truncated {
            return None;
        }
        Some(self.take())
    }

    fn append(&mut self, segment: &[u8]) {
        let room = self.max_bytes.saturating_sub(self.buf.len());
        if segment.len() > room {
            self.buf.extend_from_slice(&segment[..room]);
            self.truncated = true;
        } else {
            self.buf.extend_from_slice(segment);
        }
    }

    fn take(&mut self) -> RawLine {
        let line = RawLine {
            bytes: std::mem::take(&mut self.buf),
            truncated: self.truncated,
        };
        self.truncated = false;
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(asm: &mut LineAssembler, frames: &[&[u8]]) -> Vec<String> {
        let mut out = Vec::new();
        for f in frames {
            asm.push(f, &mut out);
        }
        out.into_iter()
            .map(|l| String::from_utf8(l.bytes).unwrap())
            .collect()
    }

    #[test]
    fn line_across_frames_and_many_lines_in_one_frame() {
        let mut asm = LineAssembler::new(1024);
        let lines = feed(&mut asm, &[b"one\ntwo\nthr", b"ee", b"\nfour"]);
        assert_eq!(lines, vec!["one", "two", "three"]);
        let rest = asm.flush().unwrap();
        assert_eq!(rest.bytes, b"four");
        assert!(asm.flush().is_none());
    }

    #[test]
    fn empty_lines_are_kept_as_lines() {
        let mut asm = LineAssembler::new(1024);
        assert_eq!(feed(&mut asm, &[b"\n\nx\n"]), vec!["", "", "x"]);
    }

    #[test]
    fn long_lines_are_cut_and_flagged() {
        let mut asm = LineAssembler::new(4);
        let mut out = Vec::new();
        asm.push(b"abcdefgh", &mut out);
        asm.push(b"ij\nok\n", &mut out);
        assert_eq!(
            out,
            vec![
                RawLine {
                    bytes: b"abcd".to_vec(),
                    truncated: true
                },
                RawLine {
                    bytes: b"ok".to_vec(),
                    truncated: false
                },
            ]
        );
    }
}
