//! 16-bit sequence-number reorder queue used for video AV packets.
//!
//! UDP delivers packets out of order and occasionally loses them. The queue
//! buffers a window of upcoming packets and releases them in sequence order.
//! If the packet at the head is missing, the caller waits a short timeout
//! (see the stream thread) and then skips the gap via [`ReorderQueue::skip`].
//!
//! Ported from chiaki-ng's `lib/src/reorderqueue.c` (AGPL-3.0-only-OpenSSL).

use kairo_core::seq;

/// Bounded out-of-order buffer over wrapping 16-bit sequence numbers.
#[derive(Debug)]
pub struct ReorderQueue<T> {
    size_exp: u32,
    begin: u16,
    count: usize,
    slots: Vec<Option<T>>,
}

impl<T> ReorderQueue<T> {
    /// Create a queue expecting `seq_start` as the first sequence number.
    ///
    /// The capacity is `2^size_exp` entries.
    pub fn new(size_exp: u32, seq_start: u16) -> Self {
        let size = 1usize << size_exp;
        Self {
            size_exp,
            begin: seq_start,
            count: 0,
            slots: (0..size).map(|_| None).collect(),
        }
    }

    #[inline]
    fn mask(&self) -> usize {
        (1usize << self.size_exp) - 1
    }

    #[inline]
    fn capacity(&self) -> usize {
        1usize << self.size_exp
    }

    /// Sequence number of the next packet to be pulled.
    pub fn begin(&self) -> u16 {
        self.begin
    }

    /// Number of slots in the window (including missing packets).
    pub fn count(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Push a packet.
    ///
    /// Returns any packets that were dropped as a result (the new packet
    /// itself if it was rejected as duplicate/too old, and/or the oldest
    /// packets evicted to make room).
    pub fn push(&mut self, seq_num: u16, value: T) -> Vec<(u16, T)> {
        let mut dropped = Vec::new();
        let end = self.begin.wrapping_add(self.count as u16);

        if seq::seq16_ge(seq_num, self.begin) && seq::seq16_lt(seq_num, end) {
            let idx = seq_num as usize & self.mask();
            if self.slots[idx].is_some() {
                dropped.push((seq_num, value));
            } else {
                self.slots[idx] = Some(value);
            }
            return dropped;
        }
        if seq::seq16_lt(seq_num, self.begin) {
            dropped.push((seq_num, value));
            return dropped;
        }

        // seq_num >= end from here on.
        let end = self.begin.wrapping_add(self.count as u16);
        if !seq::seq16_ge(seq_num, end) {
            // Ambiguous half-space comparison: only recover when the queue
            // is empty by rebasing to the new packet.
            if self.count == 0 {
                self.begin = seq_num;
            } else {
                dropped.push((seq_num, value));
                return dropped;
            }
        } else {
            // Make room: evict from the beginning until the new packet fits
            // into the window [begin, begin + capacity).
            let mut evicted = false;
            while self.count > 0 && (seq_num.wrapping_sub(self.begin) as usize) >= self.capacity() {
                let idx = self.begin as usize & self.mask();
                if let Some(v) = self.slots[idx].take() {
                    dropped.push((self.begin, v));
                }
                self.begin = self.begin.wrapping_add(1);
                self.count -= 1;
                evicted = true;
            }
            if evicted && self.count == 0 {
                // Everything was evicted: the new packet becomes the start.
                self.begin = seq_num;
            }
        }

        // Extend the window up to seq_num, clearing any stale slots.
        let mut end = self.begin.wrapping_add(self.count as u16);
        let new_end = seq_num.wrapping_add(1);
        while seq::seq16_lt(end, new_end) {
            self.count += 1;
            let idx = end as usize & self.mask();
            self.slots[idx] = None;
            end = self.begin.wrapping_add(self.count as u16);
        }

        let idx = seq_num as usize & self.mask();
        self.slots[idx] = Some(value);
        dropped
    }

    /// Pull the next in-order packet, if present.
    pub fn pull(&mut self) -> Option<(u16, T)> {
        if self.count == 0 {
            return None;
        }
        let idx = self.begin as usize & self.mask();
        let value = self.slots[idx].take()?;
        let seq_num = self.begin;
        self.begin = self.begin.wrapping_add(1);
        self.count -= 1;
        Some((seq_num, value))
    }

    /// Peek at the packet `index` slots after `begin`.
    pub fn peek(&self, index: usize) -> Option<&T> {
        if index >= self.count {
            return None;
        }
        let seq_num = self.begin.wrapping_add(index as u16);
        self.slots[seq_num as usize & self.mask()].as_ref()
    }

    /// Remove the packet `index` slots after `begin`, shrinking the window
    /// if the tail becomes empty.
    pub fn drop_at(&mut self, index: usize) -> Option<T> {
        if index >= self.count {
            return None;
        }
        let seq_num = self.begin.wrapping_add(index as u16);
        let idx = seq_num as usize & self.mask();
        let value = self.slots[idx].take()?;
        if index == self.count - 1 {
            while self.count > 0 {
                let last_seq = self.begin.wrapping_add(self.count as u16 - 1);
                if self.slots[last_seq as usize & self.mask()].is_some() {
                    break;
                }
                self.count -= 1;
            }
        }
        Some(value)
    }

    /// Advance the window by `n` slots, discarding any packets in them.
    pub fn skip(&mut self, n: usize) {
        let n = n.min(self.count);
        for _ in 0..n {
            let idx = self.begin as usize & self.mask();
            self.slots[idx] = None;
            self.begin = self.begin.wrapping_add(1);
            self.count -= 1;
        }
    }

    /// Index of the first buffered packet at or after `begin`, if any.
    pub fn first_buffered_index(&self) -> Option<usize> {
        (0..self.count).find(|&i| self.peek(i).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_order_and_out_of_order() {
        let mut q: ReorderQueue<u32> = ReorderQueue::new(4, 10);
        assert!(q.push(12, 12).is_empty());
        assert!(q.push(10, 10).is_empty());
        assert!(q.push(11, 11).is_empty());
        assert_eq!(q.count(), 3);
        assert_eq!(q.pull(), Some((10, 10)));
        assert_eq!(q.pull(), Some((11, 11)));
        assert_eq!(q.pull(), Some((12, 12)));
        assert_eq!(q.pull(), None);
        assert!(q.is_empty());
    }

    #[test]
    fn gap_blocks_until_skipped() {
        let mut q: ReorderQueue<u32> = ReorderQueue::new(4, 0);
        q.push(1, 1);
        assert_eq!(q.pull(), None); // 0 missing
        assert_eq!(q.first_buffered_index(), Some(1));
        q.skip(1); // give up on 0
        assert_eq!(q.pull(), Some((1, 1)));
    }

    #[test]
    fn duplicates_and_old_packets_are_dropped() {
        let mut q: ReorderQueue<u32> = ReorderQueue::new(4, 5);
        assert!(q.push(5, 50).is_empty());
        assert_eq!(q.push(5, 51), vec![(5, 51)]);
        q.pull();
        // 5 is now old.
        assert_eq!(q.push(5, 52), vec![(5, 52)]);
    }

    #[test]
    fn evicts_oldest_when_full() {
        let mut q: ReorderQueue<u32> = ReorderQueue::new(2, 0); // capacity 4
        assert!(q.push(1, 1).is_empty());
        // Pushing 10 jumps beyond the window: evict everything.
        let dropped = q.push(10, 10);
        assert_eq!(dropped, vec![(1, 1)]);
        assert_eq!(q.begin(), 10);
        assert_eq!(q.count(), 1);
        assert_eq!(q.pull(), Some((10, 10)));
    }

    #[test]
    fn wrapping_sequence_numbers() {
        let mut q: ReorderQueue<u32> = ReorderQueue::new(4, 0xfffe);
        q.push(0xffff, 1);
        q.push(0x0000, 2);
        q.push(0xfffe, 0);
        assert_eq!(q.pull(), Some((0xfffe, 0)));
        assert_eq!(q.pull(), Some((0xffff, 1)));
        assert_eq!(q.pull(), Some((0x0000, 2)));
    }

    #[test]
    fn drop_at_shrinks_tail() {
        let mut q: ReorderQueue<u32> = ReorderQueue::new(4, 0);
        q.push(0, 0);
        q.push(1, 1);
        q.push(2, 2);
        assert_eq!(q.drop_at(2), Some(2));
        assert_eq!(q.count(), 2);
        assert_eq!(q.drop_at(0), Some(0));
        assert_eq!(q.count(), 2); // hole in the middle keeps the window
        assert_eq!(q.pull(), None);
        q.skip(1);
        assert_eq!(q.pull(), Some((1, 1)));
        assert_eq!(q.count(), 0);
    }
}
