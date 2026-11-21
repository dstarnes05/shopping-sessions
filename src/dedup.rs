use crate::Candidate;

#[derive(Default)]
pub struct DedupState {
    seen: Vec<u64>,
    repeated: Vec<u64>,
    unresolved: Vec<Candidate>,
}

impl DedupState {
    pub fn winners(&mut self, records: &[Candidate], mut emit: impl FnMut(&Candidate)) {
        if records.is_empty() {
            return;
        }
        let words = records.len().div_ceil(4).next_power_of_two();
        let shift = 58 - words.trailing_zeros();
        let slot = |id: u64| {
            let hash = id.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(8);
            let index = (hash >> shift) as usize;
            (index >> 6, 1u64 << (index & 63))
        };
        self.seen.clear();
        self.seen.resize(words, 0);
        self.repeated.clear();
        self.repeated.resize(words, 0);
        for record in records {
            let (word, bit) = slot(record.id);
            self.repeated[word] |= self.seen[word] & bit;
            self.seen[word] |= bit;
        }

        self.unresolved.clear();
        for record in records {
            let (word, bit) = slot(record.id);
            if self.repeated[word] & bit == 0 {
                emit(record);
            } else {
                self.unresolved.push(*record);
            }
        }
        self.unresolved.sort_unstable_by_key(|record| record.id);
        for copies in self.unresolved.chunk_by(|a, b| a.id == b.id) {
            emit(copies.iter().min_by_key(|record| record.ingest).unwrap());
        }
    }
}

#[allow(dead_code)]
pub fn winners(records: &[Candidate], emit: impl FnMut(&Candidate)) {
    DedupState::default().winners(records, emit);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Event;

    #[test]
    fn colliding_slots_and_duplicates_across_chunks_keep_exact_winners() {
        // For this six-record input, the slot is the next six hash bits.
        let slot = |id: u64| id.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(8) >> 58;
        let first = 1u64;
        let collision = (2..).find(|&id| slot(id) == slot(first)).unwrap();
        let other = (2..).find(|&id| slot(id) != slot(first)).unwrap();
        let row = |id, ingest, time| Candidate {
            id,
            ingest,
            user: id,
            event: Event {
                time,
                revenue: 0,
                category: 0,
            },
        };
        let records = vec![
            row(first, 5, 10),
            row(collision, 8, 20),
            row(other, 2, 30),
            row(first, 1, i64::MIN),
            row(collision, 7, 25),
            row(first, 4, 15),
        ];
        let mut got = Vec::new();
        winners(&records, |r| got.push((r.id, r.ingest, r.event.time)));
        let mut expected = vec![(first, 1, i64::MIN), (collision, 7, 25), (other, 2, 30)];
        got.sort_unstable();
        expected.sort_unstable();
        assert_eq!(got, expected);
    }
}
