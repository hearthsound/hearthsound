//! LRC and plain-text lyrics parsing.
//!
//! Every text source is parsed here into one structure of timed lines and
//! optional word cues. LRC files carry line time tags (`[mm:ss.xx]`), optional
//! word time tags (`<mm:ss.xx>`), an `[offset:]` adjustment and a `[la:]`
//! language. Text that has no line time tags is plain text: one line per text
//! line, with blank lines separating verses.

use serde::{Deserialize, Serialize};

/// One word cue inside a timed line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cue {
    /// When the cue starts, in milliseconds from the start of the track.
    pub start_ms: u32,
    /// The cue's text, which is a slice of the line's text.
    pub text: String,
    /// The 0-based byte offset of the cue's first byte in the line's text.
    pub byte_start: u32,
    /// The 0-based byte offset of the cue's last byte in the line's text.
    pub byte_end: u32,
}

/// One lyric line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    /// When the line starts, in milliseconds, or `None` for plain text.
    pub start_ms: Option<u32>,
    /// The line's text without time tags.
    pub text: String,
    /// The word cues with explicit times, in order.
    pub cues: Vec<Cue>,
}

/// A parsed lyrics document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Parsed {
    /// Whether the lines carry start times.
    pub synced: bool,
    /// The `[offset:]` adjustment in milliseconds; zero when absent.
    pub offset_ms: i32,
    /// The `[la:]` or `[lang:]` language code, when the text names one.
    pub language: Option<String>,
    /// The lines in playback order.
    pub lines: Vec<Line>,
}

/// Parses LRC text, falling back to plain text when no line carries a time tag.
///
/// # Parameters
///
/// - `text`: the document's text.
///
/// # Returns
///
/// The parsed document, or `None` when no line has non-empty text.
///
/// # Examples
///
/// ```
/// use hearthsound_lyrics::lrc::parse_lrc;
///
/// let parsed = parse_lrc("[00:01.00]Hello\n[00:03.50]World\n").unwrap();
/// assert!(parsed.synced);
/// assert_eq!(parsed.lines.len(), 2);
/// assert_eq!(parsed.lines[1].start_ms, Some(3_500));
/// ```
pub fn parse_lrc(text: &str) -> Option<Parsed> {
    let normalized = normalize(text);
    let mut offset_ms = 0i32;
    let mut language: Option<String> = None;
    let mut timed: Vec<Line> = Vec::new();
    let mut untimed: Vec<String> = Vec::new();

    for raw_line in normalized.split('\n') {
        let mut rest = raw_line;
        let mut times: Vec<u32> = Vec::new();
        let mut had_metadata = false;
        while let Some(inner_start) = rest.strip_prefix('[') {
            let Some(close) = inner_start.find(']') else {
                break;
            };
            let inner = &inner_start[..close];
            let after = &inner_start[close + 1..];
            if let Some(ms) = parse_time(inner) {
                times.push(ms);
                rest = after;
                continue;
            }
            if let Some((key, value)) = split_metadata(inner) {
                match key {
                    "offset" => {
                        if let Ok(parsed) = value.trim().parse::<i32>() {
                            offset_ms = parsed;
                        }
                    }
                    "la" | "lang" => {
                        let code = value.trim();
                        if !code.is_empty() {
                            language = Some(code.to_owned());
                        }
                    }
                    _ => {}
                }
                had_metadata = true;
                rest = after;
                continue;
            }
            break;
        }

        let trimmed = rest.trim_end();
        if times.is_empty() {
            if !(had_metadata && trimmed.trim().is_empty()) {
                untimed.push(rest.to_owned());
            }
            continue;
        }
        let (line_text, cues) = parse_word_cues(trimmed);
        for time in times {
            timed.push(Line {
                start_ms: Some(time),
                text: line_text.clone(),
                cues: cues.clone(),
            });
        }
    }

    if !timed.is_empty() {
        timed.sort_by_key(|line| line.start_ms);
        if timed.iter().all(|line| line.text.is_empty()) {
            return None;
        }
        return Some(Parsed {
            synced: true,
            offset_ms,
            language,
            lines: timed,
        });
    }

    let joined = untimed.join("\n");
    let mut parsed = parse_plain_inner(&joined)?;
    parsed.offset_ms = offset_ms;
    parsed.language = language;
    Some(parsed)
}

/// Parses plain lyrics text.
///
/// Trailing whitespace is trimmed from every line, leading and trailing blank
/// lines are removed, and a run of blank lines becomes one blank line.
///
/// # Parameters
///
/// - `text`: the document's text.
///
/// # Returns
///
/// The parsed document, or `None` when no line has non-empty text.
///
/// # Examples
///
/// ```
/// use hearthsound_lyrics::lrc::parse_plain;
///
/// let parsed = parse_plain("\nFirst line\n\n\nSecond line\n").unwrap();
/// assert!(!parsed.synced);
/// assert_eq!(parsed.lines.len(), 3);
/// assert!(parsed.lines[1].text.is_empty());
/// ```
pub fn parse_plain(text: &str) -> Option<Parsed> {
    let normalized = normalize(text);
    parse_plain_inner(&normalized)
}

/// Parses synchronized entries read from a file's tags.
///
/// # Parameters
///
/// - `entries`: `(start milliseconds, text)` pairs, in playback order.
///
/// # Returns
///
/// The parsed document, or `None` when every entry's text is empty.
pub fn from_synced(entries: &[(u32, String)]) -> Option<Parsed> {
    let lines: Vec<Line> = entries
        .iter()
        .map(|(start_ms, text)| Line {
            start_ms: Some(*start_ms),
            text: text.trim_end().to_owned(),
            cues: Vec::new(),
        })
        .collect();
    if lines.iter().all(|line| line.text.is_empty()) {
        return None;
    }
    Some(Parsed {
        synced: true,
        offset_ms: 0,
        language: None,
        lines,
    })
}

/// Strips a byte order mark and normalizes line endings to `\n`.
///
/// # Parameters
///
/// - `text`: the text to normalize.
///
/// # Returns
///
/// The normalized text.
fn normalize(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Parses plain text whose line endings are already normalized.
///
/// # Parameters
///
/// - `text`: the normalized text.
///
/// # Returns
///
/// The parsed document, or `None` when no line has non-empty text.
fn parse_plain_inner(text: &str) -> Option<Parsed> {
    let mut lines: Vec<Line> = Vec::new();
    for raw in text.split('\n') {
        let trimmed = raw.trim_end();
        if trimmed.is_empty() {
            if lines.is_empty() || lines.last().is_some_and(|line| line.text.is_empty()) {
                continue;
            }
            lines.push(Line {
                start_ms: None,
                text: String::new(),
                cues: Vec::new(),
            });
        } else {
            lines.push(Line {
                start_ms: None,
                text: trimmed.to_owned(),
                cues: Vec::new(),
            });
        }
    }
    while lines.last().is_some_and(|line| line.text.is_empty()) {
        lines.pop();
    }
    if lines.is_empty() {
        return None;
    }
    Some(Parsed {
        synced: false,
        offset_ms: 0,
        language: None,
        lines,
    })
}

/// Splits a metadata tag's inner text into its key and value.
///
/// # Parameters
///
/// - `inner`: the text between the tag's brackets.
///
/// # Returns
///
/// The key and value when the text is `key:value` with an alphabetic key.
fn split_metadata(inner: &str) -> Option<(&str, &str)> {
    let (key, value) = inner.split_once(':')?;
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return None;
    }
    Some((key, value))
}

/// Parses one LRC time value, without its brackets or angle brackets.
///
/// Accepted forms are `m:ss`, `m:ss.x`, `m:ss.xx`, `m:ss.xxx` and
/// `m:ss:xx`, with one to three minute digits. A fraction of one, two or three
/// digits is tenths, hundredths or milliseconds.
///
/// # Parameters
///
/// - `value`: the time text.
///
/// # Returns
///
/// The time in milliseconds, or `None` when the text is not a time.
fn parse_time(value: &str) -> Option<u32> {
    let (minutes, rest) = value.split_once(':')?;
    if minutes.is_empty() || minutes.len() > 3 || !minutes.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let (seconds, fraction) = match rest.split_once(['.', ':']) {
        Some((seconds, fraction)) => (seconds, Some(fraction)),
        None => (rest, None),
    };
    if seconds.len() != 2 || !seconds.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds: u32 = seconds.parse().ok()?;
    if seconds > 59 {
        return None;
    }
    let fraction_ms = match fraction {
        None => 0,
        Some(digits) => {
            if digits.is_empty()
                || digits.len() > 3
                || !digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            let value: u32 = digits.parse().ok()?;
            match digits.len() {
                1 => value * 100,
                2 => value * 10,
                _ => value,
            }
        }
    };
    let minutes: u32 = minutes.parse().ok()?;
    Some(minutes * 60_000 + seconds * 1_000 + fraction_ms)
}

/// Extracts word cues from a timed line's text.
///
/// A word tag is `<mm:ss.xx>`; the text before the first tag stays in the line
/// without a cue, and each tag's cue text runs to the next tag or the end of
/// the line.
///
/// # Parameters
///
/// - `raw`: the line's text after the leading time tags, already trimmed of
///   trailing whitespace.
///
/// # Returns
///
/// The line text without word tags and the cues with their byte offsets.
fn parse_word_cues(raw: &str) -> (String, Vec<Cue>) {
    let mut text = String::with_capacity(raw.len());
    let mut marks: Vec<(u32, usize)> = Vec::new();
    let mut chars = raw.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        if ch == '<'
            && let Some(relative) = raw[index + 1..].find('>')
            && let Some(ms) = parse_time(&raw[index + 1..index + 1 + relative])
        {
            marks.push((ms, text.len()));
            let end_byte = index + 1 + relative + 1;
            while let Some(&(next_index, _)) = chars.peek() {
                if next_index < end_byte {
                    chars.next();
                } else {
                    break;
                }
            }
            continue;
        }
        text.push(ch);
    }

    let mut cues = Vec::new();
    for (position, (start_ms, start)) in marks.iter().enumerate() {
        let end = marks
            .get(position + 1)
            .map_or(text.len(), |(_, next_start)| *next_start);
        if end > *start {
            let cue_text = &text[*start..end];
            if !cue_text.is_empty() {
                cues.push(Cue {
                    start_ms: *start_ms,
                    text: cue_text.to_owned(),
                    byte_start: *start as u32,
                    byte_end: (end - 1) as u32,
                });
            }
        }
    }
    (text, cues)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn parses_timed_lines_with_every_time_spelling() {
        let text = "\u{feff}[00:01]one\r\n[00:02.5]two\r\n[00:03.25]three\r\n[00:04.125]four\r\n[00:05:50]five\r\n";
        let parsed = parse_lrc(text).unwrap();
        assert!(parsed.synced);
        let times: Vec<Option<u32>> = parsed.lines.iter().map(|line| line.start_ms).collect();
        assert_eq!(
            times,
            vec![
                Some(1_000),
                Some(2_500),
                Some(3_250),
                Some(4_125),
                Some(5_500),
            ]
        );
        let texts: Vec<&str> = parsed.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, vec!["one", "two", "three", "four", "five"]);
    }

    #[test]
    fn parses_metadata_tags() {
        let text = "[ar:Artist]\n[ti:Title]\n[offset:-250]\n[la:kor]\n[00:01.00]First\n";
        let parsed = parse_lrc(text).unwrap();
        assert_eq!(parsed.offset_ms, -250);
        assert_eq!(parsed.language.as_deref(), Some("kor"));
        assert_eq!(parsed.lines.len(), 1);
        assert_eq!(parsed.lines[0].text, "First");
    }

    #[test]
    fn several_line_times_repeat_the_text() {
        let parsed = parse_lrc("[00:10.00][00:20.00]Chorus\n").unwrap();
        assert_eq!(parsed.lines.len(), 2);
        assert_eq!(parsed.lines[0].text, "Chorus");
        assert_eq!(parsed.lines[1].start_ms, Some(20_000));
    }

    #[test]
    fn sorts_lines_stably_by_start_time() {
        let parsed = parse_lrc("[00:05.00]later\n[00:01.00]first\n[00:01.00]second\n").unwrap();
        let texts: Vec<&str> = parsed.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, vec!["first", "second", "later"]);
    }

    #[test]
    fn parses_word_cues_with_byte_offsets() {
        let parsed = parse_lrc("[00:01.00]<00:01.00>Fixture <00:01.50>line\n").unwrap();
        let line = &parsed.lines[0];
        assert_eq!(line.text, "Fixture line");
        assert_eq!(line.cues.len(), 2);
        assert_eq!(
            line.cues[0],
            Cue {
                start_ms: 1_000,
                text: "Fixture ".to_owned(),
                byte_start: 0,
                byte_end: 7,
            }
        );
        assert_eq!(
            line.cues[1],
            Cue {
                start_ms: 1_500,
                text: "line".to_owned(),
                byte_start: 8,
                byte_end: 11,
            }
        );
    }

    #[test]
    fn text_before_the_first_word_tag_has_no_cue() {
        let parsed = parse_lrc("[00:01.00]Lead <00:02.00>word\n").unwrap();
        let line = &parsed.lines[0];
        assert_eq!(line.text, "Lead word");
        assert_eq!(line.cues.len(), 1);
        assert_eq!(line.cues[0].text, "word");
        assert_eq!((line.cues[0].byte_start, line.cues[0].byte_end), (5, 8));
    }

    #[test]
    fn empty_cues_are_dropped() {
        let parsed = parse_lrc("[00:01.00]<00:01.00><00:02.00>word\n").unwrap();
        let line = &parsed.lines[0];
        assert_eq!(line.cues.len(), 1);
        assert_eq!(line.cues[0].text, "word");
        assert_eq!(line.cues[0].start_ms, 2_000);
    }

    #[test]
    fn multibyte_cue_offsets_are_in_bytes() {
        // "안녕 " is 3 + 3 + 1 = 7 bytes, "세상" is 6 bytes.
        let parsed = parse_lrc("[00:01.00]<00:01.00>안녕 <00:02.00>세상\n").unwrap();
        let line = &parsed.lines[0];
        assert_eq!(line.text, "안녕 세상");
        assert_eq!((line.cues[0].byte_start, line.cues[0].byte_end), (0, 6));
        assert_eq!((line.cues[1].byte_start, line.cues[1].byte_end), (7, 12));
    }

    #[test]
    fn a_timed_empty_line_is_kept() {
        let parsed = parse_lrc("[00:01.00]First\n[00:05.00]\n[00:09.00]Second\n").unwrap();
        let texts: Vec<&str> = parsed.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, vec!["First", "", "Second"]);
    }

    #[test]
    fn lines_without_times_fall_back_to_plain_text() {
        let parsed = parse_lrc("[ar:Artist]\nPlain line\n\n\nSecond verse\n").unwrap();
        assert!(!parsed.synced);
        assert_eq!(parsed.lines.len(), 3);
        assert_eq!(parsed.lines[0].text, "Plain line");
        assert!(parsed.lines[1].text.is_empty());
        assert_eq!(parsed.lines[2].text, "Second verse");
    }

    #[test]
    fn an_empty_document_is_none() {
        assert!(parse_lrc("").is_none());
        assert!(parse_lrc("\n\n").is_none());
        assert!(parse_lrc("[ar:Artist]\n").is_none());
        assert!(parse_lrc("[00:01.00]\n").is_none());
        assert!(parse_plain("   \n\n").is_none());
        assert!(from_synced(&[(0, String::new())]).is_none());
    }

    #[test]
    fn plain_text_trims_trailing_whitespace_and_collapses_blank_lines() {
        let parsed = parse_plain("\n  First  \n\n\n\nSecond  \n\n").unwrap();
        assert!(!parsed.synced);
        let texts: Vec<&str> = parsed.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(texts, vec!["  First", "", "Second"]);
    }

    #[test]
    fn synced_entries_become_lines() {
        let parsed =
            from_synced(&[(1_000, "First".to_owned()), (3_000, "Second".to_owned())]).unwrap();
        assert!(parsed.synced);
        assert_eq!(parsed.lines.len(), 2);
        assert_eq!(parsed.lines[0].start_ms, Some(1_000));
        assert_eq!(parsed.lines[1].text, "Second");
    }
}
