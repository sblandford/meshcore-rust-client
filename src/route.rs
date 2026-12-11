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
    refine(&cands, &mut pick, sender, me, hashes);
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

/// Within this distance, two relays several hops apart on one route would have heard each other.
const SHORTCUT_KM: f64 = 25.0;
/// Cost (in km of route) of two relays many hops apart being right next to each other.
const SHORTCUT_COST: f64 = 60.0;

/// Places involved in a route, numbered, with the distances between them worked out once:
/// every candidate of every hop, then the sender and us (where known).
struct Geo {
    /// index[i][j]: place number of candidate j of hop i, if it has a location.
    index: Vec<Vec<Option<usize>>>,
    sender: Option<usize>,
    me: Option<usize>,
    n: usize,
    dist: Vec<f64>,
}

impl Geo {
    fn new(cands: &[Vec<Candidate>], sender: Option<(f64, f64)>, me: Option<(f64, f64)>) -> Geo {
        let mut pts: Vec<(f64, f64)> = Vec::new();
        let mut add = |p: Option<(f64, f64)>| {
            p.map(|p| {
                pts.push(p);
                pts.len() - 1
            })
        };
        let index = cands.iter().map(|v| v.iter().map(|c| add(located(c))).collect()).collect();
        let (sender, me) = (add(sender), add(me));
        let n = pts.len();
        let mut dist = vec![0.0; n * n];
        for a in 0..n {
            for b in a + 1..n {
                let d = distance_km(pts[a].0, pts[a].1, pts[b].0, pts[b].1);
                dist[a * n + b] = d;
                dist[b * n + a] = d;
            }
        }
        Geo { index, sender, me, n, dist }
    }

    fn d(&self, a: usize, b: usize) -> f64 {
        self.dist[a * self.n + b]
    }

    /// As [`span`]: getting from `a` to `b` over `links` links.
    fn span(&self, a: usize, b: usize, links: u32) -> f64 {
        let n = links.max(1) as f64;
        let d = self.d(a, b) / n;
        n * (d + (d - LONG_LINK_KM).max(0.0) * 3.0)
    }

    /// Score of a whole route (lower is better): its length, as in the chain search, plus a
    /// penalty for doubling back. A flood packet is passed on by each repeater once, the first
    /// time it hears it, so the copy we receive took (about) the quickest way: if two relays
    /// several hops apart were within radio range of each other, the hops in between would have
    /// been skipped. Relays near the sender count too: they would have heard the sender directly.
    fn score(&self, pick: &[Option<usize>], placed: &mut Vec<(isize, usize)>) -> f64 {
        placed.clear();
        if let Some(s) = self.sender {
            placed.push((-1, s));
        }
        let (mut cost, mut anchor, mut gap) = (0.0, self.sender, 0u32);
        for (i, p) in pick.iter().enumerate() {
            match p.and_then(|j| self.index[i][j]) {
                Some(here) => {
                    cost += anchor.map(|a| self.span(a, here, gap + 1)).unwrap_or(0.0);
                    (anchor, gap) = (Some(here), 0);
                    placed.push((i as isize, here));
                }
                None => {
                    cost += UNKNOWN_LINK_KM;
                    gap += 1;
                }
            }
        }
        if let (Some(a), Some(m)) = (anchor, self.me) {
            cost += self.span(a, m, gap + 1);
        }
        // Doubling back (we, the receiver, may have heard other copies too, so we don't count).
        for (x, &(i, a)) in placed.iter().enumerate() {
            for &(j, b) in &placed[x + 1..] {
                if j - i < 2 {
                    continue;
                }
                let d = self.d(a, b);
                if d < SHORTCUT_KM {
                    // Two hops apart happens (hills, buildings); many hops apart is implausible.
                    let skipped = ((j - i - 1) as f64).min(4.0) / 4.0;
                    cost += SHORTCUT_COST * (1.0 - d / SHORTCUT_KM) * skipped;
                }
            }
        }
        cost
    }
}

/// Improve the chain search's answer against the whole-route score, which it can't see:
/// a deterministic local search (simulated annealing) from it and from a few fresh starts.
fn refine(cands: &[Vec<Candidate>], pick: &mut [Option<usize>], sender: Option<(f64, f64)>, me: Option<(f64, f64)>, hashes: &[Vec<u8>]) {
    let free: Vec<usize> = (0..cands.len()).filter(|&i| cands[i].len() > 1).collect();
    if free.is_empty() {
        return;
    }
    let geo = Geo::new(cands, sender, me);
    let mut placed = Vec::with_capacity(cands.len() + 1);
    // Same route, same answer: seed the generator from the hashes.
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    for h in hashes.iter().flatten() {
        seed = (seed ^ *h as u64).wrapping_mul(0x100_0000_01B3);
    }
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut best = pick.to_vec();
    let mut best_score = geo.score(&best, &mut placed);
    let iters = (free.len() * 400).clamp(500, 20_000);
    for start in 0..4 {
        let mut cur: Vec<Option<usize>> = if start == 0 {
            best.clone()
        } else {
            pick.iter().enumerate().map(|(i, p)| p.map(|_| rnd() as usize % cands[i].len())).collect()
        };
        let mut cur_score = geo.score(&cur, &mut placed);
        for k in 0..iters {
            // Temperature (km) falls from 60 to near 0.
            let t = 60.0 * (1.0 - k as f64 / iters as f64).powi(2) + 0.01;
            let i = free[rnd() as usize % free.len()];
            let old = cur[i];
            cur[i] = Some(rnd() as usize % cands[i].len());
            let s = geo.score(&cur, &mut placed);
            let accept = s <= cur_score || ((cur_score - s) / t).exp() > (rnd() % 1_000_000) as f64 / 1_000_000.0;
            if accept {
                cur_score = s;
                if s < best_score - 1e-9 {
                    best_score = s;
                    best.copy_from_slice(&cur);
                }
            } else {
                cur[i] = old;
            }
        }
    }
    pick.copy_from_slice(&best);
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

    #[test]
    fn a_route_does_not_double_back() {
        // Sender's relay, two middle relays, then us. Each middle hop could be near the start
        // (a short loop that comes back past it) or on the way north; going out and back past
        // the start is what a flood can't do, so the northern chain wins although it is longer.
        let hashes = vec![vec![1], vec![2], vec![3], vec![4], vec![5]];
        let cands = vec![
            vec![c("Start", 51.50, -0.10)],
            vec![c("Loop A", 51.52, -0.05), c("North A", 51.75, -0.10)],
            vec![c("Loop B", 51.49, -0.02), c("North B", 52.00, -0.10)],
            vec![c("Loop C", 51.47, -0.08), c("North C", 52.25, -0.10)],
            vec![c("End", 52.45, -0.10)],
        ];
        let hops = solve(&hashes, cands, None, Some((52.47, -0.10)));
        let names: Vec<&str> = hops.iter().map(|h| h.chosen.as_ref().unwrap().name.as_str()).collect();
        assert_eq!(names, ["Start", "North A", "North B", "North C", "End"]);
    }
}
