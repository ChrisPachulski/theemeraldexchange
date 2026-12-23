//! Team-draft interleaving: two rankers share one strip so their picks are
//! judged by the same household in the same moment. Arm "a" is the active
//! model_config, arm "b" the challenger; with no challenger configured /score
//! never comes here.
//!
//! The draft: whichever arm has fewer picks goes next (a seeded coin breaks
//! the tie), and takes its best title not already on the strip. A title is
//! credited to the arm that drafted it, even when both rankers listed it.

use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Arm {
    A,
    B,
}

impl Arm {
    pub fn as_str(self) -> &'static str {
        match self {
            Arm::A => "a",
            Arm::B => "b",
        }
    }
}

/// splitmix64: the draft's only randomness, so a seed fixes the whole strip.
struct Coin(u64);

impl Coin {
    fn flip(&mut self) -> bool {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) & 1 == 1
    }
}

/// The draft seed of an impression: its id's leading 64 bits.
pub fn seed_of(impression_id: &str) -> u64 {
    impression_id
        .get(..16)
        .and_then(|h| u64::from_str_radix(h, 16).ok())
        .unwrap_or(0)
}

/// Interleave two best-first rankings into at most `n` picks, each tagged
/// with the arm that drafted it. While both arms still have an undrafted
/// title their counts never differ by more than one; once one runs dry the
/// other fills the rest. `key` is the title's identity across the two lists.
pub fn team_draft<T>(
    a: Vec<T>,
    b: Vec<T>,
    key: impl Fn(&T) -> i64,
    n: usize,
    seed: u64,
) -> Vec<(Arm, T)> {
    let mut coin = Coin(seed);
    let mut taken: HashSet<i64> = HashSet::new();
    let (mut a, mut b) = (a.into_iter().peekable(), b.into_iter().peekable());
    let (mut picks_a, mut picks_b) = (0usize, 0usize);
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        // Skip what the other arm already drafted (or a list's own repeat).
        while a.peek().is_some_and(|t| taken.contains(&key(t))) {
            a.next();
        }
        while b.peek().is_some_and(|t| taken.contains(&key(t))) {
            b.next();
        }
        let arm = match (a.peek().is_some(), b.peek().is_some()) {
            (false, false) => break,
            (true, false) => Arm::A,
            (false, true) => Arm::B,
            (true, true) if picks_a < picks_b => Arm::A,
            (true, true) if picks_b < picks_a => Arm::B,
            (true, true) => {
                if coin.flip() {
                    Arm::A
                } else {
                    Arm::B
                }
            }
        };
        let pick = match arm {
            Arm::A => {
                picks_a += 1;
                a.next()
            }
            Arm::B => {
                picks_b += 1;
                b.next()
            }
        }
        .expect("peeked");
        taken.insert(key(&pick));
        out.push((arm, pick));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(a: &[i64], b: &[i64], n: usize, seed: u64) -> Vec<(Arm, i64)> {
        team_draft(a.to_vec(), b.to_vec(), |t| *t, n, seed)
    }

    fn count(d: &[(Arm, i64)], arm: Arm) -> usize {
        d.iter().filter(|(x, _)| *x == arm).count()
    }

    #[test]
    fn same_seed_same_strip() {
        let a: Vec<i64> = (1..=30).collect();
        let b: Vec<i64> = (20..=50).rev().collect();
        assert_eq!(draft(&a, &b, 20, 7), draft(&a, &b, 20, 7));
        // Some seed drafts differently, or the coin would be decoration.
        assert!((0..32).any(|s| draft(&a, &b, 20, s) != draft(&a, &b, 20, 7)));
    }

    #[test]
    fn every_prefix_is_balanced() {
        let a: Vec<i64> = (1..=40).collect();
        let b: Vec<i64> = (15..=60).rev().collect();
        for seed in 0..200 {
            let d = draft(&a, &b, 25, seed);
            assert_eq!(d.len(), 25);
            for end in 1..=d.len() {
                let (ca, cb) = (count(&d[..end], Arm::A), count(&d[..end], Arm::B));
                assert!(
                    ca.abs_diff(cb) <= 1,
                    "seed {seed} prefix {end}: {ca} vs {cb}"
                );
            }
        }
    }

    #[test]
    fn neither_arm_leads_first_more_than_chance() {
        let a: Vec<i64> = (1..=10).collect();
        let b: Vec<i64> = (101..=110).collect();
        let a_first = (0..1000)
            .filter(|s| draft(&a, &b, 2, *s)[0].0 == Arm::A)
            .count();
        assert!((400..=600).contains(&a_first), "{a_first}");
    }

    #[test]
    fn credit_goes_to_the_arm_that_drafted() {
        // 3 and 4 are on both lists.
        let (a, b) = ([1, 2, 3, 4, 5], [4, 3, 9, 8, 7]);
        for seed in 0..100 {
            let d = draft(&a, &b, 8, seed);
            let mut taken: HashSet<i64> = HashSet::new();
            for (arm, id) in &d {
                let own: &[i64] = if *arm == Arm::A { &a } else { &b };
                // The pick is that arm's best title not yet on the strip.
                let best = own.iter().find(|t| !taken.contains(t)).unwrap();
                assert_eq!(id, best, "seed {seed}");
                assert!(taken.insert(*id), "seed {seed}: {id} drafted twice");
            }
        }
    }

    #[test]
    fn a_dry_arm_lets_the_other_fill() {
        let d = draft(&[1, 2, 3, 4, 5, 6], &[2], 6, 3);
        assert_eq!(d.len(), 6);
        assert!(count(&d, Arm::B) <= 1);
        let ids: HashSet<i64> = d.iter().map(|(_, id)| *id).collect();
        assert_eq!(ids, (1..=6).collect());
        assert!(draft(&[], &[], 5, 1).is_empty());
        assert_eq!(draft(&[], &[9, 8], 5, 1), vec![(Arm::B, 9), (Arm::B, 8)]);
    }

    #[test]
    fn seed_comes_from_the_impression_id() {
        assert_eq!(seed_of("00000000000000ff0123456789abcdef"), 255);
        assert_eq!(seed_of("short"), 0);
    }
}
