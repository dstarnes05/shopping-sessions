//! A reversible encoding for short prefixed IDs, plus an exact dictionary
//! for all other byte strings. Each column has its own namespace.
use std::{collections::HashMap, sync::Mutex};

const INTERNED: u64 = 1 << 63;

pub struct Ids {
    prefix: u8,
    other: Mutex<(HashMap<Box<[u8]>, u64>, Vec<Box<[u8]>>)>,
}

impl Ids {
    pub fn new(prefix: u8) -> Self {
        Self {
            prefix,
            other: Default::default(),
        }
    }

    #[inline(always)]
    pub fn encode(&self, bytes: &[u8]) -> u64 {
        let len = bytes.len();
        if len >= 2 && len <= 9 && bytes[0] == self.prefix && bytes[1] < 128 && bytes[len - 1] != 0
        {
            let mut packed = [0u8; 8];
            packed[..len - 1].copy_from_slice(&bytes[1..]);
            return u64::from_be_bytes(packed);
        }
        self.encode_slow(bytes)
    }

    #[cold]
    fn encode_slow(&self, bytes: &[u8]) -> u64 {
        let mut dictionary = self.other.lock().unwrap();
        let (keys, names) = &mut *dictionary;
        if let Some(&key) = keys.get(bytes) {
            return key;
        }
        let key = INTERNED | names.len() as u64;
        keys.insert(bytes.into(), key);
        names.push(bytes.into());
        key
    }

    pub fn compare(&self, left: u64, right: u64) -> std::cmp::Ordering {
        if (left | right) & INTERNED == 0 {
            left.cmp(&right)
        } else {
            self.decode(left).cmp(&self.decode(right))
        }
    }

    pub fn decode(&self, key: u64) -> Box<[u8]> {
        if key & INTERNED != 0 {
            return self.other.lock().unwrap().1[(key ^ INTERNED) as usize].clone();
        }
        let mut name = [self.prefix; 9];
        name[1..].copy_from_slice(&key.to_be_bytes());
        let len = 1 + name.iter().rposition(|&b| b != 0).unwrap();
        name[..len].into()
    }

    pub fn decode_byte_array(&self, key: u64) -> parquet::data_type::ByteArray {
        if key & INTERNED != 0 {
            return parquet::data_type::ByteArray::from(
                &*self.other.lock().unwrap().1[(key ^ INTERNED) as usize],
            );
        }
        let mut name = [self.prefix; 9];
        name[1..].copy_from_slice(&key.to_be_bytes());
        let len = 1 + name.iter().rposition(|&b| b != 0).unwrap();
        parquet::data_type::ByteArray::from(&name[..len])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_and_interned_ids_preserve_bytes_and_order() {
        let ids = Ids::new(b'u');
        let names: &[&[u8]] = &[
            b"u1",
            b"u10",
            b"u1\0",
            b"u1\0x",
            b"u1234567",
            b"u12345678",
            b"U12345678",
            b"u",
            b"u123456789",
            b"u00000000",
            b"u\x801234567",
            b" u",
            b"u\0\0\0\0\0\0\0\0",
        ];
        for &left in names {
            let key = ids.encode(left);
            assert_eq!(&*ids.decode(key), left);
            for &right in names {
                assert_eq!(ids.compare(key, ids.encode(right)), left.cmp(right));
            }
        }
    }
}
