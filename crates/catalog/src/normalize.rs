//! Text folding for identity comparisons.
//!
//! Two spellings of one title, one artist name or one album must compare equal
//! when the differences are punctuation, case, accents or an edition suffix. The
//! functions here are the only place that folding happens, so the resolver, the
//! discography grouping and the search deduplication all agree on when two texts
//! name the same thing.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// How far a catalog duration may differ from a local one and still count as the
/// same recording.
///
/// Three seconds, in milliseconds.
pub const DURATION_TOLERANCE_MS: i64 = 3_000;

/// The words that name an edition of a release rather than a title.
///
/// A scanned album and the provider's album of it often differ by the edition
/// in a bracket or after a dash: "Abbey Road" against "Abbey Road (Remastered
/// 2009)". A bracket or a trailing segment that contains one of these words is
/// edition information, and [`base_title`] drops it to compare the titles.
///
/// The list is deliberately short: a word that appears in real titles would
/// fold two different releases together. "Live", "Acoustic" and "Version"
/// therefore stay out, because "Live at Leeds" and "Live at Wembley" are two
/// albums.
pub const EDITION_WORDS: [&str; 8] = [
    "remaster",
    "deluxe",
    "edition",
    "anniversary",
    "mono",
    "stereo",
    "expanded",
    "bonus",
];

/// Folds a title down to the part that names the work rather than its edition.
///
/// The edition suffixes a provider and a scanner disagree about are dropped
/// before the text is folded: a trailing bracket group whose content contains
/// one of [`EDITION_WORDS`], and a trailing ` - ` segment whose remainder does
/// so. The rest of the folded text is returned, normalized by [`normalize`].
///
/// # Parameters
///
/// - `text`: the display title.
///
/// # Returns
///
/// The normalized title without its edition suffixes, which is what
/// [`normalize`] returns when the title carries none.
///
/// # Examples
///
/// ```
/// use hearthsound_catalog::normalize::base_title;
///
/// assert_eq!(base_title("Abbey Road (Remastered 2009)"), "abbey road");
/// assert_eq!(base_title("Come Together - Remastered 2009"), "come together");
/// assert_eq!(base_title("Song (Live)"), "song live");
/// ```
pub fn base_title(text: &str) -> String {
    let mut current = text.to_owned();
    loop {
        let trimmed = current.trim_end().to_owned();
        let mut shortened: Option<String> = None;
        if let Some(last) = trimmed.chars().last() {
            let opener = match last {
                ')' => Some('('),
                ']' => Some('['),
                _ => None,
            };
            if let Some(open) = opener
                && let Some(position) = trimmed.rfind(open)
            {
                let content = &trimmed[position + open.len_utf8()..trimmed.len() - last.len_utf8()];
                if carries_edition_word(content) {
                    shortened = Some(trimmed[..position].to_owned());
                }
            }
        }
        if shortened.is_none()
            && let Some(position) = trimmed.rfind(" - ")
            && carries_edition_word(&trimmed[position + 3..])
        {
            shortened = Some(trimmed[..position].to_owned());
        }
        match shortened {
            Some(candidate) => current = candidate,
            None => return normalize(&trimmed),
        }
    }
}

/// Reports whether a piece of text names an edition.
///
/// # Parameters
///
/// - `text`: the bracket content or the trailing segment of a title.
///
/// # Returns
///
/// `true` when the lowercased text contains one of [`EDITION_WORDS`].
fn carries_edition_word(text: &str) -> bool {
    let folded = text.to_lowercase();
    EDITION_WORDS.iter().any(|word| folded.contains(word))
}

/// Strips featured-artist credits from a title before folding it.
///
/// A bracket group whose content names featured artists (`(feat. ...)`,
/// `[ft. ...]`, `(with ...)`) and a trailing ` feat. ...`, ` ft. ...` or
/// ` featuring ...` are dropped, and what remains is folded by [`base_title`].
/// Featured credits are not part of the work's title, so two providers that
/// spell the same song with and without its guest credits must agree.
///
/// # Parameters
///
/// - `text`: the display title.
///
/// # Returns
///
/// The folded title without featured-artist credits or edition suffixes.
///
/// # Examples
///
/// ```
/// use hearthsound_catalog::normalize::song_title;
///
/// assert_eq!(song_title("Money Trees (feat. Jay Rock)"), "money trees");
/// assert_eq!(song_title("Money Trees feat. Jay Rock"), "money trees");
/// assert_eq!(song_title("Song (Live)"), "song live");
/// ```
pub fn song_title(text: &str) -> String {
    base_title(&without_feature_credit(text))
}

/// Reports whether one title and its artists name the same song as another.
///
/// Two texts name the same song when their [`song_title`] values are equal and
/// non-empty and at least one credited artist matches: the folded names are
/// equal, or one contains the other as a whole-word sequence. A featured
/// credit folded into the artist name therefore still matches the primary
/// artist, while two different artists who share an initial word do not.
///
/// # Parameters
///
/// - `title_a`, `artists_a`: one song's title and credited artists.
/// - `title_b`, `artists_b`: the other song's title and credited artists.
///
/// # Returns
///
/// `true` when both name the same song by the same artist.
///
/// # Examples
///
/// ```
/// use hearthsound_catalog::normalize::same_song;
///
/// let a = vec!["Kendrick Lamar".to_owned()];
/// let b = vec!["Kendrick Lamar feat. Jay Rock".to_owned()];
/// assert!(same_song("Money Trees (feat. Jay Rock)", &a, "Money Trees", &b));
/// assert!(!same_song(
///     "Maps",
///     &["Yeah Yeah Yeahs".to_owned()],
///     "Maps",
///     &["Maroon 5".to_owned()],
/// ));
/// ```
pub fn same_song(title_a: &str, artists_a: &[String], title_b: &str, artists_b: &[String]) -> bool {
    let left = song_title(title_a);
    if left.is_empty() || left != song_title(title_b) {
        return false;
    }
    artists_a.iter().any(|artist_a| {
        artists_b
            .iter()
            .any(|artist_b| artist_names_match(artist_a, artist_b))
    })
}

/// Reports whether two artist names name the same artist.
///
/// # Parameters
///
/// - `a`, `b`: the display artist names.
///
/// # Returns
///
/// `true` when the folded names are equal or one contains the other as a
/// whole-word sequence.
fn artist_names_match(a: &str, b: &str) -> bool {
    let a = normalize(a);
    let b = normalize(b);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let padded_a = format!(" {a} ");
    let padded_b = format!(" {b} ");
    padded_a.contains(&padded_b) || padded_b.contains(&padded_a)
}

/// Removes featured-artist credits from a title.
///
/// # Parameters
///
/// - `text`: the display title.
///
/// # Returns
///
/// The title without bracket groups or a trailing suffix that credits featured
/// artists.
fn without_feature_credit(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    while let Some((_, ch)) = chars.next() {
        let close = match ch {
            '(' => Some(')'),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(close) = close {
            let content_start = chars.peek().map_or(text.len(), |(index, _)| *index);
            let end = text[content_start..]
                .find(close)
                .map(|offset| content_start + offset);
            if let Some(end) = end
                && starts_with_feature_credit(&text[content_start..end])
            {
                while let Some(&(_, next)) = chars.peek() {
                    chars.next();
                    if next == close {
                        break;
                    }
                }
                continue;
            }
        }
        stripped.push(ch);
    }
    match trailing_feature_credit(&stripped) {
        Some(cut) => stripped[..cut].trim_end().to_owned(),
        None => stripped,
    }
}

/// Reports whether bracket content names featured artists.
///
/// # Parameters
///
/// - `content`: the text inside the brackets.
///
/// # Returns
///
/// `true` when the trimmed, lowercased content starts with `feat`, `ft`,
/// `featuring` or `with`.
fn starts_with_feature_credit(content: &str) -> bool {
    let lower = content.trim().to_ascii_lowercase();
    for word in ["featuring", "feat", "ft", "with"] {
        if let Some(rest) = lower.strip_prefix(word)
            && (rest.is_empty() || rest.starts_with([' ', '.', ',', ':', ';', '-', '(', '[']))
        {
            return true;
        }
    }
    false
}

/// Finds the position where a trailing featured-artist credit starts.
///
/// # Parameters
///
/// - `text`: the title.
///
/// # Returns
///
/// The byte offset of the whitespace before `feat`, `ft` or `featuring`, when
/// the title carries one at word boundaries.
fn trailing_feature_credit(text: &str) -> Option<usize> {
    for (index, ch) in text.char_indices() {
        if ch != ' ' && ch != '\t' {
            continue;
        }
        if trailing_credit_word(&text[index + 1..]) {
            return Some(index);
        }
    }
    None
}

/// Reports whether text starts with a featured-artist keyword at a word
/// boundary.
///
/// # Parameters
///
/// - `rest`: the text after the whitespace.
///
/// # Returns
///
/// `true` when `rest` starts with `featuring`, `feat` or `ft`, alone or
/// followed by whitespace or punctuation.
fn trailing_credit_word(rest: &str) -> bool {
    let rest_lower = rest.to_ascii_lowercase();
    for word in ["featuring", "feat", "ft"] {
        if let Some(after) = rest_lower.strip_prefix(word) {
            return after.is_empty()
                || after
                    .chars()
                    .next()
                    .is_some_and(|ch| matches!(ch, ' ' | '\t' | '.' | ':' | ','));
        }
    }
    false
}

/// Folds a title or an artist name into the form deduplication compares.
///
/// The pipeline is: lowercase, NFKD compatibility decomposition with combining
/// marks dropped, every character that is not alphanumeric turned into a space,
/// and runs of spaces collapsed. `Beyonce` therefore matches an accented
/// `Beyonce`, and `Rock'n'Roll` matches `Rock n Roll`.
///
/// # Parameters
///
/// - `text`: the display text.
///
/// # Returns
///
/// The folded text, which is empty when the text holds no alphanumeric
/// character.
///
/// # Examples
///
/// ```
/// use hearthsound_catalog::normalize::normalize;
///
/// assert_eq!(normalize("Rock'n'Roll"), "rock n roll");
/// assert_eq!(normalize("  Caf\u{e9}   del Mar "), "cafe del mar");
/// ```
pub fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for folded in text.nfkd().flat_map(char::to_lowercase) {
        if is_combining_mark(folded) {
            continue;
        }
        if folded.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(folded);
        } else {
            pending_space = true;
        }
    }
    out
}

/// Folds an ISRC into the form deduplication compares.
///
/// # Parameters
///
/// - `isrc`: the ISRC a provider or a row carries, or `None`.
///
/// # Returns
///
/// The trimmed, uppercased ISRC, or `None` when there was none or it was blank.
///
/// # Examples
///
/// ```
/// use hearthsound_catalog::normalize::normalize_isrc;
///
/// assert_eq!(normalize_isrc(Some(" usrc17607839 ")).as_deref(), Some("USRC17607839"));
/// assert_eq!(normalize_isrc(Some("   ")), None);
/// ```
pub fn normalize_isrc(isrc: Option<&str>) -> Option<String> {
    let isrc = isrc?.trim();
    if isrc.is_empty() {
        return None;
    }
    Some(isrc.to_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_folds_case_accents_and_punctuation() {
        assert_eq!(normalize("Cafe del Mar"), "cafe del mar");
        assert_eq!(normalize("  Caf\u{e9}   Del   MAR  "), "cafe del mar");
        assert_eq!(normalize("Rock'n'Roll"), "rock n roll");
        assert_eq!(normalize("AC/DC"), "ac dc");
        assert_eq!(normalize("!!!"), "");
        assert_eq!(normalize(""), "");
    }

    #[test]
    fn isrc_normalization_trims_case_and_blanks() {
        assert_eq!(
            normalize_isrc(Some(" usrc17607839 ")).as_deref(),
            Some("USRC17607839")
        );
        assert_eq!(normalize_isrc(Some("   ")), None);
        assert_eq!(normalize_isrc(None), None);
    }

    #[test]
    fn base_titles_drop_edition_suffixes() {
        assert_eq!(base_title("Abbey Road (Remastered 2009)"), "abbey road");
        assert_eq!(
            base_title("Come Together - Remastered 2009"),
            "come together"
        );
        assert_eq!(base_title("Song (Live)"), "song live");
        assert_eq!(base_title("Song (Deluxe Edition)"), "song");
        assert_eq!(base_title("Song (Live) (Deluxe)"), "song live");
    }

    #[test]
    fn song_titles_drop_featured_credits_and_editions() {
        assert_eq!(song_title("Money Trees (feat. Jay Rock)"), "money trees");
        assert_eq!(song_title("Money Trees [ft. Jay Rock]"), "money trees");
        assert_eq!(song_title("Money Trees feat. Jay Rock"), "money trees");
        assert_eq!(song_title("Money Trees ft. Jay Rock"), "money trees");
        assert_eq!(song_title("Money Trees featuring Jay Rock"), "money trees");
        assert_eq!(
            song_title("Money Trees (feat. Jay Rock) (Remastered 2012)"),
            "money trees"
        );
        assert_eq!(song_title("Song (Live)"), "song live");
        assert_eq!(song_title("Numb (Remastered)"), "numb");
    }

    #[test]
    fn same_song_requires_matching_title_and_artist() {
        let kendrick = vec!["Kendrick Lamar".to_owned()];
        let kendrick_credit = vec!["Kendrick Lamar feat. Jay Rock".to_owned()];
        let yyy = vec!["Yeah Yeah Yeahs".to_owned()];
        let maroon = vec!["Maroon 5".to_owned()];
        let adam_ant = vec!["Adam Ant".to_owned()];
        let adam_ants = vec!["Adam & The Ants".to_owned()];

        assert!(same_song(
            "Money Trees (feat. Jay Rock)",
            &kendrick,
            "Money Trees",
            &kendrick_credit
        ));
        assert!(same_song("Maps", &yyy, "Maps", &yyy));
        assert!(!same_song("Maps", &yyy, "Maps", &maroon));
        assert!(!same_song("Maps", &yyy, "Maps", &[]));
        assert!(!same_song("", &yyy, "", &yyy));
        assert!(same_song("Maps", &yyy, "Maps (Remastered)", &yyy));
        assert!(!same_song("Song", &adam_ant, "Song", &adam_ants));
    }
}
