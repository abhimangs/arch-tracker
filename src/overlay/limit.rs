//! The usage limit a session's turn ran into. Claude Code notes it at the end of the session's
//! transcript as an API error, `"apiError":"usage_limit_reached"`, with the time the limit
//! resets (`apiErrorParams.rate_limit_info.resetsAt`). Only the end of the file is read, when a
//! turn ends, and only those two fields of its last answer: never the conversation.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// How much of the transcript's end is read: its last answer and what follows it.
const TAIL: u64 = 128 << 10;

/// When the usage limit the session's last answer ran into resets (ms), if it did and that is
/// still to come.
pub fn resets_at(transcript: &Path, now_ms: i64) -> Option<i64> {
    let mut f = crate::sources::claude::open_read_only(transcript).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    f.take(TAIL).read_to_end(&mut buf).ok()?;
    last_limit(&buf, start > 0).filter(|at| *at > now_ms)
}

/// The reset time (ms) in the last answer of a transcript's end, if that answer is the usage
/// limit's error. `cut`: the first line may be the end of a longer one.
fn last_limit(buf: &[u8], cut: bool) -> Option<i64> {
    let mut lines: Vec<&[u8]> = buf.split(|b| *b == b'\n').collect();
    if cut && !lines.is_empty() {
        lines.remove(0);
    }
    for line in lines.iter().rev() {
        // Only the main conversation's answers (not a subagent's) count.
        if !contains(line, br#""type":"assistant""#) || contains(line, br#""isSidechain":true"#) {
            continue;
        }
        let v: serde_json::Value = serde_json::from_slice(line).ok()?;
        if v.get("apiError").and_then(|e| e.as_str()) != Some("usage_limit_reached") {
            return None;
        }
        let secs = v
            .pointer("/apiErrorParams/rate_limit_info/resetsAt")
            .or_else(|| v.pointer("/quotaLimits/resetsAt"))
            .and_then(serde_json::Value::as_i64)?;
        return Some(secs.saturating_mul(1000));
    }
    None
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: &str = r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"You've hit your limit"}]},"apiError":"usage_limit_reached","apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":1795940400,"rateLimitType":"five_hour"}},"isApiErrorMessage":true}"#;
    const NOTE: &str = r#"{"type":"system","subtype":"informational","content":"Usage limit reached · set to continue automatically at 1:50pm"}"#;
    const ANSWER: &str = r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}"#;
    const AGENT: &str =
        r#"{"type":"assistant","isSidechain":true,"message":{"role":"assistant","content":[]}}"#;

    #[test]
    fn finds_the_limit_a_turn_ran_into() {
        let t = format!("{ANSWER}\n{LIMIT}\n{NOTE}\n");
        assert_eq!(last_limit(t.as_bytes(), false), Some(1_795_940_400_000));
        // A subagent's answer after it doesn't matter.
        let t = format!("{LIMIT}\n{AGENT}\n{NOTE}\n");
        assert_eq!(last_limit(t.as_bytes(), false), Some(1_795_940_400_000));
    }

    #[test]
    fn a_later_answer_means_the_limit_is_past() {
        let t = format!("{LIMIT}\n{NOTE}\n{ANSWER}\n");
        assert_eq!(last_limit(t.as_bytes(), false), None);
        assert_eq!(last_limit(b"", false), None);
        // The cut first line is never read.
        let t = format!("{}\n{ANSWER}\n", &LIMIT[20..]);
        assert_eq!(last_limit(t.as_bytes(), true), None);
    }

    #[test]
    fn reads_only_the_end_of_the_file() {
        let dir = std::env::temp_dir().join(format!("at-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("s.jsonl");
        let filler = format!("{ANSWER}\n").repeat(3000);
        std::fs::write(&p, format!("{filler}{LIMIT}\n{NOTE}\n")).unwrap();
        assert_eq!(resets_at(&p, 0), Some(1_795_940_400_000));
        // Once the reset time has passed there is nothing to wait for.
        assert_eq!(resets_at(&p, 1_795_940_400_001), None);
        std::fs::remove_dir_all(&dir).ok();
    }
}
