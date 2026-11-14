//! Shared bounded range ranking for history recency and contextual suggestions.
use std::collections::BinaryHeap;

pub(crate) struct MaxTree<S: Ord + Copy> {
    scores: Vec<S>,
    /// Internal nodes only (`1..base`); a leaf is its own index, so storing
    /// leaves would just repeat `0..len`. `NONE` marks an empty range.
    nodes: Vec<u32>,
    base: usize,
}
const NONE: u32 = u32::MAX;
#[derive(Eq, PartialEq, Ord, PartialOrd)]
struct Range<S: Ord> {
    score: S,
    index: usize,
    start: usize,
    end: usize,
}

impl<S: Ord + Copy> MaxTree<S> {
    pub fn new(scores: Vec<S>) -> Self {
        assert!(scores.len() < NONE as usize, "catalog exceeds u32 indices");
        let base = scores.len().max(1).next_power_of_two();
        let mut tree = Self {
            scores,
            nodes: vec![NONE; base],
            base,
        };
        for i in (1..base).rev() {
            tree.nodes[i] = tree
                .newer(tree.node(i * 2), tree.node(i * 2 + 1))
                .map_or(NONE, |index| index as u32);
        }
        tree
    }
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.scores.capacity() * std::mem::size_of::<S>()
            + self.nodes.capacity() * std::mem::size_of::<u32>()
    }
    fn node(&self, position: usize) -> Option<usize> {
        if position >= self.base {
            let index = position - self.base;
            return (index < self.scores.len()).then_some(index);
        }
        let node = self.nodes[position];
        (node != NONE).then_some(node as usize)
    }
    pub fn best(&self, mut start: usize, mut end: usize) -> Option<usize> {
        if start >= end || end > self.scores.len() {
            return None;
        }
        start += self.base;
        end += self.base;
        let mut best = None;
        while start < end {
            if start % 2 == 1 {
                best = self.newer(best, self.node(start));
                start += 1;
            }
            if end % 2 == 1 {
                end -= 1;
                best = self.newer(best, self.node(end));
            }
            start /= 2;
            end /= 2;
        }
        best
    }
    /// At most 64 candidates, without scanning a large matching-prefix range.
    pub fn top(&self, start: usize, end: usize, limit: usize) -> Vec<usize> {
        let mut heap = BinaryHeap::new();
        let mut result = Vec::new();
        self.push_range(&mut heap, start, end);
        while result.len() < limit.min(64) {
            let Some(range) = heap.pop() else {
                break;
            };
            result.push(range.index);
            self.push_range(&mut heap, range.start, range.index);
            self.push_range(&mut heap, range.index + 1, range.end);
        }
        result
    }
    fn push_range(&self, heap: &mut BinaryHeap<Range<S>>, start: usize, end: usize) {
        if let Some(index) = self.best(start, end) {
            heap.push(Range {
                score: self.scores[index],
                index,
                start,
                end,
            });
        }
    }
    fn newer(&self, a: Option<usize>, b: Option<usize>) -> Option<usize> {
        match (a, b) {
            (Some(a), Some(b)) => Some(if self.scores[a] >= self.scores[b] {
                a
            } else {
                b
            }),
            (a, None) => a,
            (None, b) => b,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ranked_subranges_are_bounded_and_complete() {
        let tree = MaxTree::new(vec![1, 9, 4, 8, 2]);
        assert_eq!(tree.top(0, 5, 64), vec![1, 3, 2, 4, 0]);
        assert_eq!(tree.top(2, 4, 1), vec![3]);
        assert_eq!(tree.best(0, 0), None);
    }
}
