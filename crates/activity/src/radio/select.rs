//! Pure candidate selection with the artist spacing rule.
//!
//! The pool is ordered by score, but selection prefers an open candidate whose
//! credited artists do not collide with the last `spacing` served songs. When
//! every open candidate collides, the one whose most recent conflict is farthest
//! back serves next, so a station with one artist left still makes progress.

use crate::radio::pool::{Candidate, CandidateState};

/// Returns whether two artist-key sets intersect.
///
/// # Parameters
///
/// - `left`, `right`: normalized artist key lists.
fn conflicts(left: &[String], right: &[String]) -> bool {
    left.iter()
        .any(|key| right.iter().any(|other| other == key))
}

/// Picks the next candidate to serve.
///
/// A candidate qualifies when none of its artist keys appears in the last
/// `spacing` history entries. Among qualifying open candidates the highest
/// score wins. When none qualifies, the open candidate whose most recent
/// conflicting history entry is farthest back wins, ties broken by higher score.
///
/// # Parameters
///
/// - `pool`: the candidate pool.
/// - `history`: normalized artist keys of served tracks, oldest first.
/// - `spacing`: how many songs must play before an artist returns.
///
/// # Returns
///
/// The index into `pool` of the next candidate, or `None` when none is open.
pub(crate) fn pick(pool: &[Candidate], history: &[Vec<String>], spacing: u32) -> Option<usize> {
    let start = history.len().saturating_sub(spacing as usize);
    let mut qualified: Option<(usize, f32)> = None;
    let mut fallback: Option<(usize, i64, f32)> = None;

    for (index, candidate) in pool.iter().enumerate() {
        if candidate.state != CandidateState::Open {
            continue;
        }
        let mut last_conflict: Option<usize> = None;
        for (position, keys) in history.iter().enumerate().skip(start) {
            if conflicts(&candidate.artist_keys, keys) {
                last_conflict = Some(position);
            }
        }
        match last_conflict {
            None => {
                if qualified.is_none_or(|(_, score)| candidate.score > score) {
                    qualified = Some((index, candidate.score));
                }
            }
            Some(position) => {
                let position = position as i64;
                if fallback.is_none_or(|(_, best_position, score)| {
                    position < best_position
                        || (position == best_position && candidate.score > score)
                }) {
                    fallback = Some((index, position, candidate.score));
                }
            }
        }
    }

    qualified
        .map(|(index, _)| index)
        .or_else(|| fallback.map(|(index, _, _)| index))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a pool candidate with one artist key and a score.
    fn candidate(key: &str, artist: &str, score: f32) -> Candidate {
        Candidate {
            key: key.to_owned(),
            title: key.to_owned(),
            artists: vec![artist.to_owned()],
            album: None,
            duration_ms: None,
            ids: Vec::new(),
            artist_keys: vec![artist.to_owned()],
            score,
            state: CandidateState::Open,
            track: None,
        }
    }

    #[test]
    fn spacing_prevents_a_recent_artist_from_returning() {
        let pool = vec![candidate("a2", "a", 10.0), candidate("b1", "b", 5.0)];
        let history = vec![vec!["a".to_owned()]];

        assert_eq!(pick(&pool, &history, 4), Some(1));
    }

    #[test]
    fn spacing_relaxes_to_the_farthest_conflict() {
        let pool = vec![candidate("a2", "a", 10.0), candidate("b2", "b", 5.0)];
        let history = vec![
            vec!["a".to_owned()],
            vec!["b".to_owned()],
            vec!["a".to_owned()],
            vec!["b".to_owned()],
        ];

        // Both conflict within the last four; a conflicted at position 2, b
        // at position 3, so a is farther back.
        assert_eq!(pick(&pool, &history, 4), Some(0));
    }

    #[test]
    fn served_and_dropped_candidates_are_skipped() {
        let mut served = candidate("a", "a", 10.0);
        served.state = CandidateState::Served;
        let mut dropped = candidate("b", "b", 9.0);
        dropped.state = CandidateState::Dropped;
        let open = candidate("c", "c", 1.0);
        let pool = vec![served, dropped, open];

        assert_eq!(pick(&pool, &[], 4), Some(2));
    }

    #[test]
    fn spacing_zero_lets_the_highest_score_win() {
        let pool = vec![candidate("a", "a", 1.0), candidate("b", "b", 2.0)];
        assert_eq!(pick(&pool, &[vec!["b".to_owned()]], 0), Some(1));
    }
}
