//! Working out which repeaters a received message passed through.
//!
//! A flood packet carries the hashes (1–3 leading key bytes) of the relays it passed, in order
//! from the sender's side. Short hashes are ambiguous, so the most plausible chain is chosen:
//! among the candidates for every hop, the combination with the shortest total distance from the
//! sender (if located) through each relay to us — repeaters only hear each other within radio
//! range, so geographically compact chains are the likely ones. Solved exactly by dynamic
//! programming over the whole route (Viterbi).

use crate::directory::distance_km;

/// A node that might own a hop's hash.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub name: String,
    pub pubkey: [u8; 32],
    /// Location, if known (0,0 counts as unknown).
    pub pos: Option<(f64, f64)>,
    pub from_directory: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Confidence {
    /// Only one node matches the hash.
    Unique,
    /// Several match; this one fits the route best geographically.
    BestFit(usize),
    /// Several match and there was nothing to choose between them by.
    Guess(usize),
    /// No known node matches.
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Hop {
    pub hash: Vec<u8>,
    pub chosen: Option<Candidate>,
    pub confidence: Confidence,
}

/// Typical range from a companion radio to the first repeater, for the sender-area estimate.
pub const SENDER_RANGE_KM: f64 = 20.0;
/// Cost of a link where one end has no known location (neither favoured nor ruled out).
const UNKNOWN_LINK_KM: f64 = 25.0;
/// Most candidates kept per hop (nearest to us first), to bound the work.
const MAX_CANDIDATES: usize = 80;

fn located(c: &Candidate) -> Option<(f64, f64)> {
    c.pos.filter(|(la, lo)| *la != 0.0 || *lo != 0.0)
}

/// Typical longest LoRa link between repeaters; longer links are penalised increasingly.
const LONG_LINK_KM: f64 = 50.0;

/// Cost of one link: its length, with links beyond typical LoRa range strongly discouraged.
fn link(a: Option<(f64, f64)>, b: Option<(f64, f64)>) -> f64 {
    match (a, b) {
        (Some(a), Some(b)) => {
            let d = distance_km(a.0, a.1, b.0, b.1);
            d + (d - LONG_LINK_KM).max(0.0) * 3.0
        }
        _ => UNKNOWN_LINK_KM,
    }
}

/// Choose one candidate per hop. `cands[i]` are the candidates for hop i (sender side first);
/// `sender` and `me` are the known end points, if any.
pub fn solve(hashes: &[Vec<u8>], cands: Vec<Vec<Candidate>>, sender: Option<(f64, f64)>, me: Option<(f64, f64)>) -> Vec<Hop> {
    let n = hashes.len();
    // Bound the candidate lists, keeping those nearest to us.
    let cands: Vec<Vec<Candidate>> = cands
        .into_iter()
        .map(|mut v| {
            if v.len() > MAX_CANDIDATES {
                if let Some(m) = me {
                    v.sort_by(|a, b| link(located(a), Some(m)).total_cmp(&link(located(b), Some(m))));
                }
                v.truncate(MAX_CANDIDATES);
            }
            v
        })
        .collect();
    // cost[i][j]: cheapest chain ending with candidate j at hop i; back[i][j]: predecessor.
    let mut cost: Vec<Vec<f64>> = Vec::with_capacity(n);
    let mut back: Vec<Vec<usize>> = Vec::with_capacity(n);
    for i in 0..n {
        let here = &cands[i];
        if here.is_empty() {
            // An unknown hop: carry the previous costs through unchanged.
            let prev = if i == 0 { vec![0.0] } else { vec![cost[i - 1].iter().cloned().fold(f64::INFINITY, f64::min)] };
            cost.push(prev);
            back.push(vec![0]);
            continue;
        }
        let mut c = vec![f64::INFINITY; here.len()];
        let mut b = vec![0usize; here.len()];
        for (j, cand) in here.iter().enumerate() {
            let pos = located(cand);
            if i == 0 || cands[i - 1].is_empty() {
                let base = if i == 0 { sender.map(|s| link(Some(s), pos)).unwrap_or(0.0) } else { cost[i - 1][0] };
                c[j] = base;
            } else {
                for (k, prev) in cands[i - 1].iter().enumerate() {
                    let v = cost[i - 1][k] + link(located(prev), pos);
                    if v < c[j] {
                        c[j] = v;
                        b[j] = k;
                    }
                }
            }
            if i == n - 1 {
                c[j] += me.map(|m| link(pos, Some(m))).unwrap_or(0.0);
            }
        }
        cost.push(c);
        back.push(b);
    }
    // Trace back the best chain.
    let mut pick = vec![None; n];
    if n > 0 {
        let mut j = (0..cost[n - 1].len()).min_by(|a, b| cost[n - 1][*a].total_cmp(&cost[n - 1][*b])).unwrap_or(0);
        for i in (0..n).rev() {
            if !cands[i].is_empty() {
                pick[i] = Some(j);
                j = back[i][j];
            } else if i > 0 && !cands[i - 1].is_empty() {
                j = (0..cost[i - 1].len()).min_by(|a, b| cost[i - 1][*a].total_cmp(&cost[i - 1][*b])).unwrap_or(0);
            }
        }
    }
    let anything_located = sender.is_some() || me.is_some() || cands.iter().flatten().any(|c| located(c).is_some());
    (0..n)
        .map(|i| {
            let k = cands[i].len();
            let confidence = match k {
                0 => Confidence::Unknown,
                1 => Confidence::Unique,
                _ if anything_located && cands[i].iter().any(|c| located(c).is_some()) => Confidence::BestFit(k),
                _ => Confidence::Guess(k),
            };
            Hop { hash: hashes[i].clone(), chosen: pick[i].map(|j| cands[i][j].clone()), confidence }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(name: &str, lat: f64, lon: f64) -> Candidate {
        Candidate { name: name.into(), pubkey: [0; 32], pos: Some((lat, lon)), from_directory: true }
    }

    #[test]
    fn picks_the_geographically_compact_chain() {
        // Route 5a -> 7c heard in London. "5a" matches a London and a Munich repeater; "7c"
        // matches a London and a New York one. The London pair is the compact chain.
        let hashes = vec![vec![0x5a], vec![0x7c]];
        let cands = vec![
            vec![c("Munich 5a", 48.1, 11.6), c("Acton 5a", 51.50, -0.27)],
            vec![c("New York 7c", 40.7, -74.0), c("Ealing 7c", 51.51, -0.30)],
        ];
        let me = Some((51.52, -0.25));
        let hops = solve(&hashes, cands, None, me);
        assert_eq!(hops[0].chosen.as_ref().unwrap().name, "Acton 5a");
        assert_eq!(hops[1].chosen.as_ref().unwrap().name, "Ealing 7c");
        assert_eq!(hops[0].confidence, Confidence::BestFit(2));
    }

    #[test]
    fn neighbours_of_a_hop_decide_it_even_without_our_location() {
        // Middle hop ambiguous between Leeds and Brighton; its neighbours are both near Brighton.
        let hashes = vec![vec![1], vec![2], vec![3]];
        let cands = vec![
            vec![c("Hove", 50.83, -0.17)],
            vec![c("Leeds 2", 53.8, -1.55), c("Brighton 2", 50.82, -0.14)],
            vec![c("Lewes", 50.87, 0.01)],
        ];
        let hops = solve(&hashes, cands, None, None);
        assert_eq!(hops[1].chosen.as_ref().unwrap().name, "Brighton 2");
        assert_eq!((hops[0].confidence, hops[2].confidence), (Confidence::Unique, Confidence::Unique));
    }

    #[test]
    fn unknown_hops_are_skipped_over() {
        let hashes = vec![vec![1], vec![9], vec![3]];
        let cands = vec![vec![c("A", 51.5, -0.1)], vec![], vec![c("B far", 55.9, -3.2), c("B near", 51.6, -0.1)]];
        let hops = solve(&hashes, cands, None, Some((51.5, -0.1)));
        assert_eq!(hops[1].confidence, Confidence::Unknown);
        assert!(hops[1].chosen.is_none());
        assert_eq!(hops[2].chosen.as_ref().unwrap().name, "B near");
    }

    #[test]
    fn without_any_locations_it_is_only_a_guess() {
        let mut a = c("X", 0.0, 0.0);
        a.pos = None;
        let hops = solve(&[vec![1]], vec![vec![a.clone(), a]], None, None);
        assert_eq!(hops[0].confidence, Confidence::Guess(2));
    }
}
