//! A pod-init retry can happen within a single console drain. Keep only the
//! current and immediately preceding attempts, even when a marker straddles
//! two drains or follows an unterminated line.
use super::*;

#[derive(Default)]
pub(super) struct Output {
    lines: Vec<(i64, String)>,
    previous: Option<Vec<(i64, String)>>,
    pending: usize,
    ended: bool,
}

fn marker(line: &[u8]) -> Option<usize> {
    let at = line.iter().rposition(|b| *b == 0x1e)?;
    let number = line[at..]
        .strip_prefix(b"\x1eisb-pod-restart:")?
        .strip_suffix(b"\x1f")?;
    let count = std::str::from_utf8(number).ok()?.parse::<u32>().ok()?;
    (count > 0).then_some(at)
}

impl Output {
    pub(super) fn read(chunks: Vec<(i64, Vec<u8>)>, following: bool, continuation: bool) -> Self {
        let mut out = Self::default();
        let mut partial = Vec::new();
        let mut at = 0;
        for (time, data) in chunks {
            for part in data.split_inclusive(|b| *b == b'\n') {
                if partial.is_empty() {
                    at = time;
                }
                partial.extend_from_slice(part);
                let Some(line) = partial.strip_suffix(b"\n") else {
                    continue;
                };
                let line = line.strip_suffix(b"\r").unwrap_or(line);
                if let Some(i) = marker(line) {
                    if i != 0 {
                        out.push(at, &line[..i]);
                    }
                    if continuation {
                        out.ended = true;
                        return out;
                    }
                    out.previous = Some(std::mem::take(&mut out.lines));
                } else {
                    out.push(at, line);
                }
                partial.clear();
            }
        }
        if following {
            out.pending = partial.len();
        } else if !partial.is_empty() {
            out.push(at, &partial);
        }
        out
    }
    fn push(&mut self, at: i64, line: &[u8]) {
        self.lines
            .push((at, String::from_utf8_lossy(line).into_owned()));
    }
    pub(super) fn previous(&mut self) -> bool {
        let Some(lines) = self.previous.take() else {
            return false;
        };
        self.lines = lines;
        true
    }
    pub(super) fn page(
        self,
        a: &Logs,
        run: String,
        end: u64,
        done: bool,
        cutoff: Option<i64>,
    ) -> Value {
        let tail = if a.cursor.is_some() {
            usize::MAX
        } else {
            a.tail.unwrap_or(5000).min(5000)
        };
        let skip = self.lines.len().saturating_sub(tail);
        let lines = self
            .lines
            .into_iter()
            .skip(skip)
            .filter(|(t, _)| cutoff.is_none_or(|c| *t * 1000 >= c))
            .map(|(t, text)| {
                if a.timestamps {
                    format!("{} {text}", crate::cron::rfc3339(t))
                } else {
                    text
                }
            })
            .collect::<Vec<_>>();
        let mut out = json!({"lines":lines});
        if a.follow {
            out["cursor"] = json!(end.saturating_sub(self.pending as u64));
            out["run"] = json!(run);
            out["done"] = json!(done || self.ended);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retry_in_a_console_chunk() {
        let chunks = vec![
            (
                1,
                b"old\n\x1eisb-pod-restart:1\x1f\r\nsecond\x1eisb-".to_vec(),
            ),
            (2, b"pod-restart:2\x1f\nthird\n".to_vec()),
        ];
        let mut output = Output::read(chunks.clone(), false, false);
        assert_eq!(output.lines, [(2, "third".to_owned())]);
        assert!(output.previous());
        assert_eq!(output.lines, [(1, "second".to_owned())]);
        let output = Output::read(chunks, true, true);
        assert!(output.ended);
        assert_eq!(output.lines, [(1, "old".to_owned())]);
    }
    #[test]
    fn plain_console_and_partial_line() {
        let mut output = Output::read(
            vec![(1, b"a\n".to_vec()), (2, b"b\nc\npending".to_vec())],
            true,
            false,
        );
        assert!(!output.previous());
        let opts: Logs = serde_json::from_value(
            json!({"name":"pod-x","follow":true,"tail":1,"timestamps":true}),
        )
        .unwrap();
        let page = output.page(&opts, "run".to_owned(), 13, false, Some(2000));
        assert_eq!(
            page,
            json!({"lines":["1970-01-01T00:00:02Z c"],"cursor":6,"run":"run","done":false})
        );
    }
}
