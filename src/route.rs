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
    /// Several match; this one fits the route best geographically, but not by a wide margin.
    BestFit(usize),
    /// Several match, but every other one would put the route far out of its way.
    ClearBest(usize),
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
    /// The other nodes sharing the hash, with how much longer the route would be through each
    /// instead (km; `None` where that can't be told, e.g. a node with no location).
    pub alternatives: Vec<Alternative>,
}

#[derive(Clone, Debug)]
pub struct Alternative {
    pub cand: Candidate,
    pub extra_km: Option<f64>,
}

/// A choice counts as clear when every alternative would lengthen the route by at least this.
pub const CLEAR_MARGIN_KM: f64 = 100.0;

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

/// Cost of getting from `a` to `b` over `links` links (spread evenly between them).
fn span(a: (f64, f64), b: (f64, f64), links: u32) -> f64 {
    let n = links.max(1) as f64;
    let d = distance_km(a.0, a.1, b.0, b.1) / n;
    n * (d + (d - LONG_LINK_KM).max(0.0) * 3.0)
}

/// Links longer than this (per link) are beyond what LoRa repeaters normally manage, so a leg
/// that needs one suggests a wrongly identified hop.
pub const IMPLAUSIBLE_LINK_KM: f64 = 80.0;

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
    // A hop with no known node is treated like one unplaced candidate, so the chain carries on
    // through it (and through nodes with no location) without losing track of where it was.
    let placeholder = [Candidate { name: String::new(), pubkey: [0; 32], pos: None, from_directory: false }];
    let states = |i: usize| -> &[Candidate] { if cands[i].is_empty() { &placeholder } else { &cands[i] } };
    // Per state: cheapest cost of a chain ending there, its predecessor, and the chain's last
    // known position with how many links have been made since it ("anchor", "gap").
    struct St {
        cost: f64,
        back: usize,
        anchor: Option<(f64, f64)>,
        gap: u32,
    }
    let step = |cost: f64, anchor: Option<(f64, f64)>, gap: u32, pos: Option<(f64, f64)>| -> (f64, Option<(f64, f64)>, u32) {
        match pos {
            // A placed node must be reachable from the last placed one over the links between.
            Some(p) => (cost + anchor.map(|a| span(a, p, gap + 1)).unwrap_or(0.0), Some(p), 0),
            // An unplaced one sits somewhere in between: a modest fixed cost, and the next placed
            // node is then measured from the anchor over one more link.
            None => (cost + UNKNOWN_LINK_KM, anchor, gap + 1),
        }
    };
    let mut table: Vec<Vec<St>> = Vec::with_capacity(n);
    for i in 0..n {
        let row: Vec<St> = states(i)
            .iter()
            .map(|cand| {
                let pos = located(cand);
                let mut best = St { cost: f64::INFINITY, back: 0, anchor: None, gap: 0 };
                let preds: Vec<(f64, Option<(f64, f64)>, u32)> =
                    if i == 0 { vec![(0.0, sender, 0)] } else { table[i - 1].iter().map(|p| (p.cost, p.anchor, p.gap)).collect() };
                for (k, (c0, anchor, gap)) in preds.into_iter().enumerate() {
                    let (mut c, a, g) = step(c0, anchor, gap, pos);
                    if i == n - 1 {
                        if let (Some(m), Some(a)) = (me, a) {
                            c += span(a, m, g + 1);
                        }
                    }
                    if c < best.cost {
                        best = St { cost: c, back: k, anchor: a, gap: g };
                    }
                }
                best
            })
            .collect();
        table.push(row);
    }
    // Trace back the best chain.
    let mut pick = vec![None; n];
    if n > 0 {
        let mut j = (0..table[n - 1].len()).min_by(|a, b| table[n - 1][*a].cost.total_cmp(&table[n - 1][*b].cost)).unwrap_or(0);
        for i in (0..n).rev() {
            if !cands[i].is_empty() {
                pick[i] = Some(j);
            }
            j = table[i][j].back;
        }
    }
    let anything_located = sender.is_some() || me.is_some() || cands.iter().flatten().any(|c| located(c).is_some());
    let chosen_pos = |i: usize| pick[i].and_then(|j| located(&cands[i][j]));
    (0..n)
        .map(|i| {
            let k = cands[i].len();
            // The nearest located points either side of this hop on the chosen route.
            let before = (0..i).rev().find_map(chosen_pos).or(sender);
            let after = (i + 1..n).find_map(chosen_pos).or(me);
            let detour = |p: Option<(f64, f64)>| -> Option<f64> {
                let p = p?;
                if before.is_none() && after.is_none() {
                    return None;
                }
                let d = |q: Option<(f64, f64)>| q.map(|q| distance_km(p.0, p.1, q.0, q.1)).unwrap_or(0.0);
                Some(d(before) + d(after))
            };
            let base = pick[i].and_then(|j| detour(located(&cands[i][j])));
            let alternatives: Vec<Alternative> = (0..k)
                .filter(|j| Some(*j) != pick[i])
                .map(|j| {
                    let extra_km = match (base, detour(located(&cands[i][j]))) {
                        (Some(b), Some(a)) => Some((a - b).max(0.0)),
                        _ => None,
                    };
                    Alternative { cand: cands[i][j].clone(), extra_km }
                })
                .collect();
            let clear = !alternatives.is_empty() && alternatives.iter().all(|a| a.extra_km.is_some_and(|e| e >= CLEAR_MARGIN_KM));
            let confidence = match k {
                0 => Confidence::Unknown,
                1 => Confidence::Unique,
                _ if clear => Confidence::ClearBest(k),
                // 1-byte hashes are shared by so many nodes that a close fit proves little.
                _ if hashes[i].len() < 2 => Confidence::Guess(k),
                _ if anything_located && cands[i].iter().any(|c| located(c).is_some()) => Confidence::BestFit(k),
                _ => Confidence::Guess(k),
            };
            Hop { hash: hashes[i].clone(), chosen: pick[i].map(|j| cands[i][j].clone()), confidence, alternatives }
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
        assert_eq!(hops[0].confidence, Confidence::ClearBest(2));
        assert!(hops[0].alternatives[0].extra_km.unwrap() > 500.0);
    }

    #[test]
    fn a_close_call_is_only_a_best_fit() {
        // Two candidates a few km apart: both plausible, so not a clear choice.
        let hashes = vec![vec![1, 1], vec![2, 2]];
        let cands = vec![vec![c("Acton", 51.50, -0.27), c("Chiswick", 51.49, -0.25)], vec![c("Ealing", 51.51, -0.30)]];
        let hops = solve(&hashes, cands, None, Some((51.52, -0.25)));
        assert_eq!(hops[0].confidence, Confidence::BestFit(2));
        assert_eq!(hops[0].alternatives.len(), 1);
        assert!(hops[0].alternatives[0].extra_km.unwrap() < CLEAR_MARGIN_KM);
    }

    #[test]
    fn an_alternative_without_a_location_is_never_clearly_ruled_out() {
        let mut nowhere = c("Nowhere", 0.0, 0.0);
        nowhere.pos = None;
        let hops = solve(&[vec![1, 1]], vec![vec![c("Acton", 51.50, -0.27), nowhere]], None, Some((51.52, -0.25)));
        assert_eq!(hops[0].chosen.as_ref().unwrap().name, "Acton");
        assert_eq!(hops[0].confidence, Confidence::BestFit(2));
        assert_eq!(hops[0].alternatives[0].extra_km, None);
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
        assert_eq!(hops[1].confidence, Confidence::ClearBest(2));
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
    fn a_node_without_a_location_is_no_shortcut() {
        // London -> (unplaced) -> X -> London. X is either Croydon or Manchester; the unplaced
        // hop used to let the chain jump anywhere for a flat cost, making them look alike.
        let mut unplaced = c("Unplaced", 0.0, 0.0);
        unplaced.pos = None;
        let hashes = vec![vec![1, 1], vec![2, 2], vec![3, 3]];
        let cands = vec![vec![c("Brixton", 51.46, -0.11)], vec![unplaced], vec![c("Manchester", 53.48, -2.24), c("Croydon", 51.37, -0.10)]];
        // Without our own location, only the chain itself can rule Manchester out.
        let hops = solve(&hashes, cands, None, None);
        assert_eq!(hops[2].chosen.as_ref().unwrap().name, "Croydon");
        assert_eq!(hops[2].confidence, Confidence::ClearBest(2));
    }

    #[test]
    fn unknown_hops_keep_the_chain_together() {
        // An unknown middle hop: the hop after it should still be near the hop before it.
        let hashes = vec![vec![1, 1], vec![9, 9], vec![3, 3]];
        let cands = vec![vec![c("Brixton", 51.46, -0.11)], vec![], vec![c("Leeds", 53.8, -1.55), c("Lewisham", 51.46, -0.01)]];
        let hops = solve(&hashes, cands, None, None);
        assert!(hops[1].chosen.is_none());
        assert_eq!(hops[2].chosen.as_ref().unwrap().name, "Lewisham");
    }

    #[test]
    fn one_byte_hashes_are_guesses_unless_clear() {
        let hashes = vec![vec![1], vec![2]];
        let cands = vec![vec![c("Acton", 51.50, -0.27), c("Chiswick", 51.49, -0.25)], vec![c("Ealing", 51.51, -0.30)]];
        let hops = solve(&hashes, cands, None, Some((51.52, -0.25)));
        assert_eq!(hops[0].confidence, Confidence::Guess(2));
    }

    #[test]
    fn without_any_locations_it_is_only_a_guess() {
        let mut a = c("X", 0.0, 0.0);
        a.pos = None;
        let hops = solve(&[vec![1]], vec![vec![a.clone(), a]], None, None);
        assert_eq!(hops[0].confidence, Confidence::Guess(2));
    }
}
