//! K-way merge iterator over sorted sources.
//!
//! Sources are ordered by priority (index 0 = highest priority / newest).
//! When multiple sources have the same key, the highest-priority source wins
//! and duplicates from lower-priority sources are skipped. Tombstones are
//! included in the output — the caller decides whether to filter them.
//!
//! DB-77: the merge is lazy. It pulls one entry at a time from each source,
//! so a source that reads from disk (an SSTable run in `scan.rs`) reads only
//! as far as the consumer goes. Compaction still collects the whole merge.

use super::Entry;
use crate::common::error::Result;

/// An in-memory source, given the item type of a fallible source.
type VecSource = std::iter::Map<std::vec::IntoIter<Entry>, fn(Entry) -> Result<Entry>>;

/// K-way merge iterator. Sources must each yield entries in strictly
/// increasing key order (no key twice within one source).
///
/// Priority: source at index 0 has highest priority (newest data). When two
/// sources have the same key, the entry from the higher-priority source is
/// emitted and the lower-priority duplicate is discarded.
pub struct MergeIterator<S> {
    sources: Vec<S>,
    /// The next entry of each source, pulled on demand; `None` once the
    /// source is exhausted or its head was consumed.
    heads: Vec<Option<Entry>>,
    /// A source returned an error, which was yielded; the merge is over.
    failed: bool,
}

impl MergeIterator<VecSource> {
    /// Create a merge iterator from a list of sorted entry vectors.
    ///
    /// `sources[0]` has highest priority (newest data).
    pub fn new(sources: Vec<Vec<Entry>>) -> Self {
        let wrap: fn(Entry) -> Result<Entry> = Ok;
        Self::from_sources(
            sources
                .into_iter()
                .map(|entries| entries.into_iter().map(wrap))
                .collect(),
        )
    }

    /// Collect all merged entries into a Vec.
    ///
    /// Deduplicates keys across sources, keeping the entry from the
    /// highest-priority source. Tombstones are included in the output.
    pub fn collect_all(self) -> Result<Vec<Entry>> {
        self.collect()
    }
}

impl<S: Iterator<Item = Result<Entry>>> MergeIterator<S> {
    /// Merge lazy sources; `sources[0]` has highest priority (newest data).
    pub fn from_sources(sources: Vec<S>) -> Self {
        let heads = sources.iter().map(|_| None).collect();
        Self {
            sources,
            heads,
            failed: false,
        }
    }

    /// The sources, for per-source counters (the scan's block reads).
    pub fn sources(&self) -> &[S] {
        &self.sources
    }
}

impl<S: Iterator<Item = Result<Entry>>> Iterator for MergeIterator<S> {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Result<Entry>> {
        if self.failed {
            return None;
        }
        // Pull the next entry of every source whose head was consumed.
        for (source, head) in self.sources.iter_mut().zip(self.heads.iter_mut()) {
            if head.is_some() {
                continue;
            }
            match source.next() {
                Some(Ok(entry)) => *head = Some(entry),
                Some(Err(e)) => {
                    self.failed = true;
                    return Some(Err(e));
                }
                None => {}
            }
        }

        // The smallest head wins; on a tie the lower index (newer) wins.
        let mut winner: Option<usize> = None;
        for (index, head) in self.heads.iter().enumerate() {
            if let Some((key, _)) = head {
                if winner.is_none_or(|w| *key < self.heads[w].as_ref().unwrap().0) {
                    winner = Some(index);
                }
            }
        }
        let entry = self.heads[winner?].take().unwrap();

        // Drop the older duplicates of the winning key.
        for head in &mut self.heads {
            if head.as_ref().is_some_and(|(key, _)| *key == entry.0) {
                *head = None;
            }
        }
        Some(Ok(entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_sources() {
        let iter = MergeIterator::new(vec![]);
        let result = iter.collect_all().unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn single_source() {
        let source = vec![
            (b"a".to_vec(), Some(b"1".to_vec())),
            (b"b".to_vec(), Some(b"2".to_vec())),
        ];
        let iter = MergeIterator::new(vec![source]);
        let result = iter.collect_all().unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].0, b"a");
        assert_eq!(result[1].0, b"b");
    }

    #[test]
    fn merge_two_disjoint() {
        let s1 = vec![
            (b"a".to_vec(), Some(b"1".to_vec())),
            (b"c".to_vec(), Some(b"3".to_vec())),
        ];
        let s2 = vec![
            (b"b".to_vec(), Some(b"2".to_vec())),
            (b"d".to_vec(), Some(b"4".to_vec())),
        ];
        let iter = MergeIterator::new(vec![s1, s2]);
        let result = iter.collect_all().unwrap();
        let keys: Vec<&[u8]> = result.iter().map(|(k, _)| k.as_slice()).collect();
        assert_eq!(keys, vec![b"a".as_slice(), b"b", b"c", b"d"]);
    }

    #[test]
    fn dedup_higher_priority_wins() {
        // Source 0 (newer) has key "b" = "new".
        // Source 1 (older) has key "b" = "old".
        let s0 = vec![(b"b".to_vec(), Some(b"new".to_vec()))];
        let s1 = vec![
            (b"a".to_vec(), Some(b"1".to_vec())),
            (b"b".to_vec(), Some(b"old".to_vec())),
            (b"c".to_vec(), Some(b"3".to_vec())),
        ];
        let iter = MergeIterator::new(vec![s0, s1]);
        let result = iter.collect_all().unwrap();

        assert_eq!(result.len(), 3);
        // Key "b" should have the value from s0 (newer).
        assert_eq!(result[1].0, b"b");
        assert_eq!(result[1].1.as_ref().unwrap(), b"new");
    }

    #[test]
    fn tombstone_preserved() {
        let s0 = vec![(b"a".to_vec(), None)]; // Tombstone.
        let s1 = vec![(b"a".to_vec(), Some(b"alive".to_vec()))];
        let iter = MergeIterator::new(vec![s0, s1]);
        let result = iter.collect_all().unwrap();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].0, b"a");
        assert!(result[0].1.is_none(), "tombstone should win");
    }

    #[test]
    fn three_sources() {
        let s0 = vec![(b"c".to_vec(), Some(b"C0".to_vec()))];
        let s1 = vec![
            (b"a".to_vec(), Some(b"A1".to_vec())),
            (b"c".to_vec(), Some(b"C1".to_vec())),
        ];
        let s2 = vec![
            (b"b".to_vec(), Some(b"B2".to_vec())),
            (b"c".to_vec(), Some(b"C2".to_vec())),
            (b"d".to_vec(), Some(b"D2".to_vec())),
        ];
        let iter = MergeIterator::new(vec![s0, s1, s2]);
        let result = iter.collect_all().unwrap();

        assert_eq!(result.len(), 4); // a, b, c, d
        assert_eq!(result[2].1.as_ref().unwrap(), b"C0"); // c from s0 wins.
    }
}
