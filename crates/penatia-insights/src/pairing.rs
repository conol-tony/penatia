//! The pairing behind [`crate::rules::plan_duplicates`], for rows that share an
//! account, a merchant key and an amount.
//!
//! Rows of one day are alike except for their rank, so each day keeps its rows
//! in a tree that finds the first one willing to change partner. No pair is ever
//! listed: the work follows the number of rows, not the number of possible pairs.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};

use crate::dates::Day;

pub(crate) const MANUAL: usize = 0;
pub(crate) const BANK: usize = 1;

/// How good a row's current partner is: `(days apart, partner's rank)`, smaller
/// is better. A row without a partner accepts anyone.
type Held = (u64, usize);
const FREE: Held = (u64::MAX, usize::MAX);
/// Accepts nobody.
const CLOSED: Held = (0, 0);

/// Values in fixed positions, with a search for the first one above a limit.
struct MaxTree {
    size: usize,
    nodes: Vec<Held>,
}

impl MaxTree {
    fn new(len: usize) -> Self {
        let size = len.next_power_of_two();
        Self {
            size,
            nodes: vec![CLOSED; 2 * size],
        }
    }

    fn set(&mut self, at: usize, value: Held) {
        let mut i = self.size + at;
        self.nodes[i] = value;
        while i > 1 {
            i /= 2;
            self.nodes[i] = self.nodes[2 * i].max(self.nodes[2 * i + 1]);
        }
    }

    /// The first position from `from` on whose value is above `limit`.
    fn first_above(&self, from: usize, limit: Held) -> Option<usize> {
        if from >= self.size {
            return None;
        }
        let mut i = self.size + from;
        while self.nodes[i] <= limit {
            // Go on to the next subtree on the right, if there is one.
            while i % 2 == 1 {
                i /= 2;
            }
            if i == 0 {
                return None;
            }
            i += 1;
        }
        while i < self.size {
            i *= 2;
            if self.nodes[i] <= limit {
                i += 1;
            }
        }
        Some(i - self.size)
    }
}

struct Row {
    day: usize,
    slot: usize,
    held: Option<usize>,
    /// Ranks this row must not be paired with.
    excluded: HashSet<usize>,
    /// Its partner is unknown, so it takes no part.
    closed: bool,
}

struct DayRows {
    day: Day,
    /// Ascending ranks.
    ranks: Vec<usize>,
    willing: MaxTree,
    /// Rows to reconsider that have no exclusions.
    open: BTreeSet<usize>,
}

struct Side {
    rows: Vec<Row>,
    days: Vec<DayRows>,
    by_day: HashMap<Day, usize>,
}

impl Side {
    fn new(rows: Vec<PairRow>) -> Self {
        let mut side = Self {
            rows: Vec::with_capacity(rows.len()),
            days: Vec::new(),
            by_day: HashMap::new(),
        };
        for (rank, row) in rows.into_iter().enumerate() {
            let day = *side.by_day.entry(row.day).or_insert_with(|| {
                side.days.push(DayRows {
                    day: row.day,
                    ranks: Vec::new(),
                    willing: MaxTree::new(1),
                    open: BTreeSet::new(),
                });
                side.days.len() - 1
            });
            side.days[day].ranks.push(rank);
            side.rows.push(Row {
                day,
                slot: side.days[day].ranks.len() - 1,
                held: row.held,
                excluded: row.excluded,
                closed: row.closed,
            });
        }
        for day in &mut side.days {
            day.willing = MaxTree::new(day.ranks.len());
        }
        side
    }

    fn day_of(&self, rank: usize) -> Day {
        self.days[self.rows[rank].day].day
    }
}

/// One row, given in rank order: the rank decides between equal distances.
pub(crate) struct PairRow {
    pub day: Day,
    /// Rank of the partner on the other side.
    pub held: Option<usize>,
    pub excluded: HashSet<usize>,
    pub closed: bool,
}

/// `(days apart, bank rank, manual rank)`: smaller is better.
type Weight = (u64, usize, usize);

/// Open rows that share one entry in the queue. Of the open rows of one day the
/// lowest rank always has the best pair, if it has one, so only that one waits.
/// This does not hold for a row with exclusions, which waits on its own.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Waiting {
    Day { side: usize, day: usize },
    Row { side: usize, rank: usize },
}

pub(crate) struct Pairing {
    sides: [Side; 2],
    max_days: u64,
    lone_open: HashSet<(usize, usize)>,
    queue: BinaryHeap<Reverse<(Weight, Waiting)>>,
    /// The one entry of `queue` that counts for these rows; others are outdated.
    queued: HashMap<Waiting, Weight>,
    reached: BTreeSet<Day>,
}

impl Pairing {
    /// Both sides' `held` ranks must agree with each other.
    pub(crate) fn new(manuals: Vec<PairRow>, banks: Vec<PairRow>, max_days: u64) -> Self {
        let mut pairing = Self {
            sides: [Side::new(manuals), Side::new(banks)],
            max_days,
            lone_open: HashSet::new(),
            queue: BinaryHeap::new(),
            queued: HashMap::new(),
            reached: BTreeSet::new(),
        };
        for side in [MANUAL, BANK] {
            for rank in 0..pairing.sides[side].rows.len() {
                pairing.refresh(side, rank);
            }
        }
        pairing
    }

    fn distance(&self, side: usize, rank: usize, other: usize) -> u64 {
        let day = self.sides[side].day_of(rank);
        let other_day = self.sides[1 - side].day_of(other);
        day.days_since(other_day).unsigned_abs()
    }

    pub(crate) fn held(&self, side: usize, rank: usize) -> Option<usize> {
        self.sides[side].rows[rank].held
    }

    pub(crate) fn is_possible(&self, side: usize, rank: usize, other: usize) -> bool {
        let row = &self.sides[side].rows[rank];
        self.distance(side, rank, other) <= self.max_days && !row.excluded.contains(&other)
    }

    fn held_value(&self, side: usize, rank: usize) -> Held {
        let row = &self.sides[side].rows[rank];
        match row.held {
            _ if row.closed => CLOSED,
            None => FREE,
            Some(other) if self.is_possible(side, rank, other) => {
                (self.distance(side, rank, other), other)
            }
            // A recorded pair that is no longer possible still holds its rows
            // until one of them is released; any possible pair is better.
            Some(other) => (u64::MAX, other),
        }
    }

    fn refresh(&mut self, side: usize, rank: usize) {
        let value = self.held_value(side, rank);
        let (day, slot) = {
            let row = &self.sides[side].rows[rank];
            (row.day, row.slot)
        };
        self.sides[side].days[day].willing.set(slot, value);
    }

    /// The best partner that this row and the partner both prefer to what they have.
    fn best_partner(&self, side: usize, rank: usize) -> Option<Held> {
        let own = self.held_value(side, rank);
        let day = self.sides[side].day_of(rank);
        let excluded = &self.sides[side].rows[rank].excluded;
        let others = &self.sides[1 - side];
        for distance in 0..=self.max_days {
            if (distance, 0) >= own {
                return None;
            }
            let mut best: Option<usize> = None;
            for near in [day.sub_days(distance as i64), day.add_days(distance as i64)] {
                // At the ends of the calendar this may be a closer day.
                if near.days_since(day).unsigned_abs() != distance {
                    continue;
                }
                let Some(rows) = others.by_day.get(&near).map(|&d| &others.days[d]) else {
                    continue;
                };
                let mut from = 0;
                while let Some(slot) = rows.willing.first_above(from, (distance, rank)) {
                    let other = rows.ranks[slot];
                    if !excluded.contains(&other) {
                        best = Some(best.map_or(other, |b| b.min(other)));
                        break;
                    }
                    from = slot + 1;
                }
            }
            if let Some(other) = best {
                return ((distance, other) < own).then_some((distance, other));
            }
        }
        None
    }

    /// Reconsider this row.
    pub(crate) fn open(&mut self, side: usize, rank: usize) {
        let row = &self.sides[side].rows[rank];
        if row.closed {
            return;
        }
        let (day, lone) = (row.day, !row.excluded.is_empty());
        self.reached.insert(self.sides[side].days[day].day);
        let waiting = if lone {
            self.lone_open.insert((side, rank));
            Waiting::Row { side, rank }
        } else {
            self.sides[side].days[day].open.insert(rank);
            Waiting::Day { side, day }
        };
        self.enqueue(waiting);
    }

    /// Free this row and its partner, and return the partner.
    pub(crate) fn release(&mut self, side: usize, rank: usize) -> Option<usize> {
        let other = self.sides[side].rows[rank].held.take()?;
        self.sides[1 - side].rows[other].held = None;
        self.refresh(side, rank);
        self.refresh(1 - side, other);
        Some(other)
    }

    fn close(&mut self, side: usize, rank: usize) {
        let day = self.sides[side].rows[rank].day;
        self.sides[side].days[day].open.remove(&rank);
        self.lone_open.remove(&(side, rank));
    }

    /// The best pair of these open rows. Rows that want nothing are closed.
    fn best_waiting(&mut self, waiting: Waiting) -> Option<Weight> {
        loop {
            let (side, rank) = match waiting {
                Waiting::Day { side, day } => (side, *self.sides[side].days[day].open.first()?),
                Waiting::Row { side, rank } if self.lone_open.contains(&(side, rank)) => {
                    (side, rank)
                }
                Waiting::Row { .. } => return None,
            };
            match self.best_partner(side, rank) {
                Some((distance, other)) if side == BANK => return Some((distance, rank, other)),
                Some((distance, other)) => return Some((distance, other, rank)),
                None => self.close(side, rank),
            }
        }
    }

    fn enqueue(&mut self, waiting: Waiting) {
        let Some(weight) = self.best_waiting(waiting) else {
            self.queued.remove(&waiting);
            return;
        };
        if self.queued.insert(waiting, weight) != Some(weight) {
            self.queue.push(Reverse((weight, waiting)));
        }
    }

    /// Make the best open pair until no open row can improve. A pair is made
    /// only when both rows prefer it, so every step improves and this ends.
    pub(crate) fn settle(&mut self) {
        while let Some(Reverse((weight, waiting))) = self.queue.pop() {
            if self.queued.get(&waiting) != Some(&weight) {
                continue;
            }
            self.queued.remove(&waiting);
            // Another pair may have changed what these rows can get.
            if self.best_waiting(waiting) != Some(weight) {
                self.enqueue(waiting);
                continue;
            }
            let (_, bank, manual) = weight;
            let released = self.release(MANUAL, manual);
            let displaced = self.release(BANK, bank);
            self.sides[MANUAL].rows[manual].held = Some(bank);
            self.sides[BANK].rows[bank].held = Some(manual);
            self.refresh(MANUAL, manual);
            self.refresh(BANK, bank);
            if let Some(old_bank) = released {
                self.open(BANK, old_bank);
            }
            if let Some(old_manual) = displaced {
                self.open(MANUAL, old_manual);
            }
            self.enqueue(waiting);
        }
    }

    /// The days of every row that was reconsidered.
    pub(crate) fn reached(&self) -> &BTreeSet<Day> {
        &self.reached
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_tree_finds_the_first_position_above_a_limit() {
        for len in 1..=9 {
            let values: Vec<Held> = (0..len).map(|i| ((i * 7 % 5) as u64 + 1, i)).collect();
            let mut tree = MaxTree::new(len);
            for (i, v) in values.iter().enumerate() {
                tree.set(i, *v);
            }
            for from in 0..=len + 1 {
                for limit in 0..7 {
                    let limit = (limit, 3);
                    let expected = (from..len).find(|&i| values[i] > limit);
                    assert_eq!(
                        tree.first_above(from, limit),
                        expected,
                        "{len} {from} {limit:?}"
                    );
                }
            }
        }
    }
}
