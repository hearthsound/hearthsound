//! Pure candidate selection with the artist spacing rule.
//!
//! The pool is ordered by score, but selection prefers an open candidate whose
//! credited artists do not collide with the last `spacing` served songs and
//! whose strongest origin has not been used repeatedly: each served candidate
//! with the same strongest origin multiplies an open candidate's score by
//! `0.7`. When every open candidate collides, the one whose most recent
//! conflict is farthest back serves next, so a station with one artist left
//! still makes progress.

use std::collections::{HashMap, HashSet};

use crate::radio::ORIGIN_DECAY;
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

/// Reports whether any of the last `spacing` history entries conflicts with
/// the candidate's artist keys.
///
/// # Parameters
///
/// - `keys`: the candidate's normalized artist keys.
/// - `history`: normalized artist keys of served tracks, oldest first.
/// - `spacing`: how many songs must play before an artist returns.
///
/// # Returns
///
/// `true` when a recent history entry shares an artist key.
pub(crate) fn conflicts_recent(keys: &[String], history: &[Vec<String>], spacing: u32) -> bool {
    let start = history.len().saturating_sub(spacing as usize);
    history[start..].iter().any(|entry| conflicts(keys, entry))
}

/// Returns the origin that contributes most to one candidate.
///
/// Ties keep the lexicographically first origin, so the result is
/// deterministic.
///
/// # Parameters
///
/// - `candidate`: the candidate to inspect.
///
/// # Returns
///
/// The strongest origin key, or `None` when the candidate has no origin.
fn strongest_origin(candidate: &Candidate) -> Option<&str> {
    let mut best: Option<(&String, f32)> = None;
    for (key, value) in &candidate.origins {
        if best.is_none_or(|(_, strongest)| *value > strongest) {
            best = Some((key, *value));
        }
    }
    best.map(|(key, _)| key.as_str())
}

/// Picks the next candidate to serve.
///
/// A candidate qualifies when none of its artist keys appears in the last
/// `spacing` history entries. Among qualifying open candidates the highest
/// decayed score wins, where each served candidate with the same strongest
/// origin multiplies an open candidate's score by `0.7`. When none qualifies,
/// the open candidate whose most recent conflicting history entry is farthest
/// back wins, ties broken by higher decayed score.
///
/// # Parameters
///
/// - `pool`: the candidate pool.
/// - `history`: normalized artist keys of served tracks, oldest first.
/// - `spacing`: how many songs must play before an artist returns.
/// - `skip`: indexes that must not be picked in this call.
///
/// # Returns
///
/// The index into `pool` of the next candidate and whether the spacing rule
/// had to be relaxed, or `None` when no eligible candidate is open.
pub(crate) fn pick(
    pool: &[Candidate],
    history: &[Vec<String>],
    spacing: u32,
    skip: &HashSet<usize>,
) -> Option<(usize, bool)> {
    let mut origin_uses: HashMap<&str, usize> = HashMap::new();
    for candidate in pool
        .iter()
        .filter(|candidate| candidate.state == CandidateState::Served)
    {
        if let Some(origin) = strongest_origin(candidate) {
            *origin_uses.entry(origin).or_insert(0) += 1;
        }
    }

    let start = history.len().saturating_sub(spacing as usize);
    let mut qualified: Option<(usize, f32)> = None;
    let mut fallback: Option<(usize, usize, f32)> = None;

    for (index, candidate) in pool.iter().enumerate() {
        if candidate.state != CandidateState::Open || skip.contains(&index) {
            continue;
        }
        let uses = strongest_origin(candidate)
            .map_or(0, |origin| origin_uses.get(origin).copied().unwrap_or(0));
        let effective = candidate.score * ORIGIN_DECAY.powf(uses as f32);
        let mut last_conflict: Option<usize> = None;
        for (position, keys) in history.iter().enumerate().skip(start) {
            if conflicts(&candidate.artist_keys, keys) {
                last_conflict = Some(position);
            }
        }
        match last_conflict {
            None => {
                if qualified.is_none_or(|(_, score)| effective > score) {
                    qualified = Some((index, effective));
                }
            }
            Some(position) => {
                if fallback.is_none_or(|(_, best_position, best_score)| {
                    position < best_position
                        || (position == best_position && effective > best_score)
                }) {
                    fallback = Some((index, position, effective));
                }
            }
        }
    }

    qualified
        .map(|(index, _)| (index, false))
        .or_else(|| fallback.map(|(index, _, _)| (index, true)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Builds a pool candidate with one artist key, one origin and a score.
    fn candidate(key: &str, artist: &str, score: f32, origin: &str) -> Candidate {
        let mut origins = BTreeMap::new();
        origins.insert(origin.to_owned(), score);
        Candidate {
            key: key.to_owned(),
            title: key.to_owned(),
            artists: vec![artist.to_owned()],
            album: None,
            duration_ms: None,
            ids: Vec::new(),
            artist_keys: vec![artist.to_owned()],
            score,
            origins,
            state: CandidateState::Open,
            track: None,
        }
    }

    #[test]
    fn spacing_prevents_a_recent_artist_from_returning() {
        let pool = vec![
            candidate("a2", "a", 10.0, "seed"),
            candidate("b1", "b", 5.0, "seed"),
        ];
        let history = vec![vec!["a".to_owned()]];

        assert_eq!(pick(&pool, &history, 4, &HashSet::new()), Some((1, false)));
    }

    #[test]
    fn spacing_relaxes_to_the_farthest_conflict() {
        let pool = vec![
            candidate("a2", "a", 10.0, "seed"),
            candidate("b2", "b", 5.0, "seed"),
        ];
        let history = vec![
            vec!["a".to_owned()],
            vec!["b".to_owned()],
            vec!["a".to_owned()],
            vec!["b".to_owned()],
        ];

        // Both conflict within the last four; a conflicted at position 2, b
        // at position 3, so a is farther back.
        assert_eq!(pick(&pool, &history, 4, &HashSet::new()), Some((0, true)));
    }

    #[test]
    fn served_and_dropped_candidates_are_skipped() {
        let mut served = candidate("a", "a", 10.0, "seed");
        served.state = CandidateState::Served;
        let mut dropped = candidate("b", "b", 9.0, "seed");
        dropped.state = CandidateState::Dropped;
        let open = candidate("c", "c", 1.0, "seed");
        let pool = vec![served, dropped, open];

        assert_eq!(pick(&pool, &[], 4, &HashSet::new()), Some((2, false)));
    }

    #[test]
    fn spacing_zero_lets_the_highest_score_win() {
        let pool = vec![
            candidate("a", "a", 1.0, "seed"),
            candidate("b", "b", 2.0, "seed"),
        ];
        assert_eq!(
            pick(&pool, &[vec!["b".to_owned()]], 0, &HashSet::new()),
            Some((1, false))
        );
    }

    #[test]
    fn skipped_candidates_are_not_picked() {
        let pool = vec![
            candidate("a", "a", 10.0, "seed"),
            candidate("b", "b", 5.0, "seed"),
        ];
        let mut skip = HashSet::new();
        skip.insert(0);
        assert_eq!(pick(&pool, &[], 4, &skip), Some((1, false)));
    }

    #[test]
    fn repeated_origin_uses_decay_the_score() {
        let mut used_one = candidate("used-one", "a", 10.0, "origin-one");
        used_one.state = CandidateState::Served;
        let mut used_two = candidate("used-two", "d", 10.0, "origin-one");
        used_two.state = CandidateState::Served;
        let open_one = candidate("open-one", "b", 10.0, "origin-one");
        let open_two = candidate("open-two", "c", 6.0, "origin-two");
        // Two served uses of origin-one decay 10.0 to 4.9, below 6.0.
        let pool = vec![used_one, used_two, open_one, open_two];
        assert_eq!(pick(&pool, &[], 4, &HashSet::new()), Some((3, false)));
    }
}
