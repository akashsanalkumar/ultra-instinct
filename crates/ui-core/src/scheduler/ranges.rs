//! Sorted, merged set of half-open byte ranges `[start, end)`.

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RangeSet(Vec<(u64, u64)>);

impl RangeSet {
    pub fn from_vec(v: Vec<(u64, u64)>) -> Self {
        let mut s = Self::default();
        for (a, b) in v {
            s.insert(a, b);
        }
        s
    }

    pub fn to_vec(&self) -> Vec<(u64, u64)> {
        self.0.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Total bytes covered.
    pub fn len(&self) -> u64 {
        self.0.iter().map(|(a, b)| b - a).sum()
    }

    pub fn insert(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        // Find insertion point, then merge with any overlapping/adjacent neighbours.
        let i = self.0.partition_point(|&(_, e)| e < start);
        let mut s = start;
        let mut e = end;
        let mut j = i;
        while j < self.0.len() && self.0[j].0 <= e {
            s = s.min(self.0[j].0);
            e = e.max(self.0[j].1);
            j += 1;
        }
        self.0.splice(i..j, [(s, e)]);
    }

    /// Ranges in `[0, total)` not covered by the set.
    pub fn gaps(&self, total: u64) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        let mut at = 0;
        for &(a, b) in &self.0 {
            if a > at {
                out.push((at, a.min(total)));
            }
            at = at.max(b);
            if at >= total {
                break;
            }
        }
        if at < total {
            out.push((at, total));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_and_finds_gaps() {
        let mut r = RangeSet::default();
        r.insert(10, 20);
        r.insert(30, 40);
        r.insert(20, 25); // adjacent -> merges
        r.insert(5, 12);
        assert_eq!(r.to_vec(), vec![(5, 25), (30, 40)]);
        assert_eq!(r.len(), 30);
        assert_eq!(r.gaps(50), vec![(0, 5), (25, 30), (40, 50)]);
        r.insert(0, 100);
        assert_eq!(r.to_vec(), vec![(0, 100)]);
        assert!(r.gaps(100).is_empty());
    }
}
