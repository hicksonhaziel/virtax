//! The serial output already on the host survives a rewind.
use std::collections::VecDeque;

#[derive(Debug, PartialEq)]
pub enum Reply {
    Right,
    Wrong,
    Damaged,
}

pub fn reply(line: &str, nonce: u32) -> Reply {
    let fields: Vec<_> = line.split(' ').collect();
    let [id, count, ticks] = fields.as_slice() else {
        return Reply::Damaged;
    };
    if !fields.iter().all(|s| s.bytes().all(|b| b.is_ascii_digit()))
        || count.parse::<u32>().is_err()
        || ticks.parse::<u64>().is_err()
    {
        return Reply::Damaged;
    }
    match id.parse::<u32>() {
        Ok(got) if got == nonce => Reply::Right,
        Ok(_) => Reply::Wrong,
        Err(_) => Reply::Damaged,
    }
}

#[derive(Default)]
pub struct Reader {
    pending: Vec<u8>,
    tail: VecDeque<u8>,
    run: Option<u32>,
    pub panic_expected: bool,
    pub replacing_root: bool,
    pub panics: usize,
    kernel: usize,
    cuts: usize,
}

impl Reader {
    pub fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        self.tail.extend(bytes);
        self.tail.drain(..self.tail.len().saturating_sub(4096));
    }

    pub fn tail(&self) -> Vec<u8> {
        self.tail.iter().copied().collect()
    }

    pub fn mark(&mut self) {
        self.run = Some(0);
    }

    fn inspect(&mut self, line: &str) {
        assert!(!line.contains("COUNTER ERROR"), "{line}");
        assert!(
            self.replacing_root || !line.contains("EXT4-fs error"),
            "{line}"
        );
        if line.contains("Kernel panic") {
            assert!(self.panic_expected, "unexpected panic: {line}");
            self.panics += 1;
        }
        // PostgreSQL also emits WARNING. A kernel line starts with uptime.
        let kernel = line
            .strip_prefix('[')
            .and_then(|s| s.split_once(']'))
            .is_some_and(|(stamp, _)| {
                stamp.trim().split_once('.').is_some_and(|(s, us)| {
                    [s, us]
                        .iter()
                        .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                })
            });
        assert!(
            !(kernel && line.contains("WARNING:"))
                && !line.contains("BUG:")
                && !line.contains("detected stalls")
                && !line.contains("soft lockup")
                && !line.contains("hard LOCKUP")
                && !line.contains("blocked for more than"),
            "{line}"
        );
    }

    pub fn take(&mut self, label: &str) -> Option<String> {
        while let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
            let bytes: Vec<_> = self.pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&bytes);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                continue;
            }
            if let Some(answer) = line.strip_prefix(label) {
                println!("{line}");
                self.inspect(line);
                return Some(answer.to_owned());
            }
            if label == "BOTH "
                && line.starts_with('B')
                && ["B", "BO", "BOT", "BOTH"].iter().any(|p| {
                    line.strip_prefix(p)
                        .is_some_and(|s| s.is_empty() || s.starts_with('['))
                })
            {
                println!("{line}");
                self.inspect(line);
                return Some(String::new());
            }
            if let Some(run) = self.run {
                println!("KERNEL run={run} {line}");
                self.kernel += 1;
            } else {
                println!("{line}");
            }
            self.inspect(line);
            assert!(
                !line.contains("BOTH "),
                "damaged or unsolicited reply: {line}"
            );
        }
        None
    }

    pub fn cut(&mut self, run: u32) {
        self.run = Some(run);
        self.drain();
    }

    /// The next job starts after the cut. Stop has no result, so there
    /// may be no next cut to label its trailing output before finish().
    pub fn job_boundary(&mut self, completed: u32) {
        self.cut(completed);
        self.run = Some(completed + 1);
    }

    fn drain(&mut self) {
        assert!(self.take("\n").is_none());
        if !self.pending.is_empty() {
            let bytes = std::mem::take(&mut self.pending);
            let fragment = String::from_utf8_lossy(&bytes);
            println!("CUT run={} {fragment:?}", self.run.unwrap_or_default());
            self.cuts += 1;
            self.inspect(&fragment);
        }
    }

    pub fn finish(&mut self) {
        self.drain();
        println!("CONSOLE kernel={} cuts={}", self.kernel, self.cuts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_output_belongs_to_the_next_sequence() {
        let mut reader = Reader::default();
        reader.feed(b"TOUCHED seq=95 pages=0\n");
        reader.job_boundary(95);
        reader.feed(b"TOUCHED seq=96 pages=0\n");
        reader.finish();
        assert_eq!(reader.kernel, 2);
        assert_eq!(reader.run, Some(96));
    }

    const REAL: &str = "[    3.898302] init (81) used greateBOTH 3325934478 2 71";
    const STACK: &str = "[    3.898302] init (81) used greatest stack depth: 14320 bytes left\n";
    const ANSWER: &str = "BOTH 3325934478 2 71\n";
    const NONCE: u32 = 3325934478;

    fn outcome(reader: &mut Reader) -> Option<Reply> {
        reader.take("BOTH ").map(|line| reply(&line, NONCE))
    }

    #[test]
    fn the_reply_on_line_1825_survives_either_boundary() {
        let (prefix, answer) = REAL.split_at(REAL.find("BOTH").expect("nonce record"));
        assert!(!REAL.starts_with("BOTH "));
        for (cut, separator) in [(true, ""), (false, "\n"), (true, "\n")] {
            let mut reader = Reader::default();
            reader.mark();
            reader.feed(prefix.as_bytes());
            if cut {
                reader.cut(453);
            }
            reader.feed(format!("{separator}{answer}\n").as_bytes());
            assert_eq!(outcome(&mut reader), Some(Reply::Right));
        }
    }

    #[test]
    fn a_rewind_can_cut_the_stack_message_at_any_byte() {
        for i in 0..=STACK.len() {
            let mut reader = Reader::default();
            reader.feed(&STACK.as_bytes()[..i]);
            reader.cut(453);
            for byte in ANSWER.bytes() {
                reader.feed(&[byte]);
            }
            assert_eq!(outcome(&mut reader), Some(Reply::Right));
        }
    }

    #[test]
    fn an_interruption_never_manufactures_a_wrong_nonce() {
        for i in 0..=ANSWER.len() {
            let mut reader = Reader::default();
            reader.mark();
            reader.feed(format!("{}{STACK}{}", &ANSWER[..i], &ANSWER[i..]).as_bytes());
            let result = outcome(&mut reader).expect("complete input");
            assert!(matches!(result, Reply::Damaged | Reply::Right));
            if i > 0 && i < ANSWER.len() {
                assert_eq!(result, Reply::Damaged);
            }
        }
    }

    #[test]
    fn only_a_complete_decimal_reply_can_be_wrong() {
        let mut reader = Reader::default();
        reader.feed(b"\nBOTH 42 2 71\r\n");
        assert_eq!(outcome(&mut reader), Some(Reply::Wrong));
        for broken in ["42", "42 2", "42 2 7a", "+42 2 71", "42 2 71 0", "42 2 71 "] {
            assert_eq!(reply(broken, NONCE), Reply::Damaged);
        }
    }

    #[test]
    fn an_unterminated_reply_is_not_an_answer() {
        let mut reader = Reader::default();
        reader.feed(b"BOTH 33259");
        assert_eq!(outcome(&mut reader), None);
        reader.cut(1);
        assert_eq!(outcome(&mut reader), None);
    }

    #[test]
    fn errors_in_fragments_and_after_a_cut_are_fatal() {
        for error in ["Kernel panic", "COUNTER ERROR", "BUG:", "detected stalls"] {
            for before in [false, true] {
                assert!(
                    std::panic::catch_unwind(|| {
                        let mut reader = Reader::default();
                        reader.feed(b"partial");
                        if before {
                            reader.cut(1);
                        }
                        reader.feed(error.as_bytes());
                        reader.finish();
                    })
                    .is_err()
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "EXT4-fs error")]
    fn a_restored_root_cannot_report_damage() {
        let mut r = Reader {
            replacing_root: true,
            ..Reader::default()
        };
        r.feed(b"[    1.1] EXT4-fs error\n");
        r.cut(1);
        r.replacing_root = false;
        r.feed(b"[    1.2] EXT4-fs error\n");
        r.finish();
    }

    #[test]
    fn only_a_kernel_warning_stops_the_guest() {
        let mut reader = Reader::default();
        reader.feed(b"2026-12-28 UTC [12] WARNING:  database\nWARNING:  client\n");
        reader.cut(1);
        for line in [
            "[    1.230000] WARNING: CPU: 0",
            "[123456.123456] x: WARNING:\n",
        ] {
            assert!(
                std::panic::catch_unwind(|| {
                    let mut r = Reader::default();
                    r.cut(2);
                    r.feed(line.as_bytes());
                    r.finish();
                })
                .is_err()
            );
        }
    }

    #[test]
    fn the_timeout_keeps_the_last_four_kib_including_cuts() {
        let mut reader = Reader::default();
        reader.feed(&[b'x'; 4100]);
        reader.cut(1);
        reader.feed(b"\n\xff");
        assert_eq!(reader.tail(), [&[b'x'; 4094][..], b"\n\xff"].concat());
    }
}
