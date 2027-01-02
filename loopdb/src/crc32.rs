//! CRC-32 (IEEE 802.3 polynomial, reflected 0xEDB88320), the same checksum
//! used by zlib, gzip and PNG. Slicing-by-8: eight table lookups per eight
//! bytes instead of one per byte, so the loop carries no dependency from
//! one byte to the next (Intel's "slicing-by-8", also in zlib and Linux).
//! `Combiner` joins the CRCs of two pieces without reading them again.
//!
//! A CRC detects every burst error up to 32 bits long and all but ~1 in 2^32
//! random corruptions, which is what we need to catch torn writes and bit rot.
//! It is not a cryptographic hash and does not protect against tampering.

const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

/// `TABLES[k][i]`: the CRC of byte `i` followed by `k` zero bytes. Then
/// eight bytes at once are eight independent lookups, XORed together.
const fn make_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    t[0] = make_table();
    let mut k = 1;
    while k < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[k - 1][i];
            t[k][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        k += 1;
    }
    t
}

static TABLES: [[u32; 256]; 8] = make_tables();

#[derive(Clone, Copy)]
pub struct Hasher {
    state: u32,
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Hasher {
    pub fn new() -> Self {
        Hasher { state: 0xFFFF_FFFF }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        let t = &TABLES;
        let mut c = self.state;
        let mut chunks = bytes.chunks_exact(8);
        for b in &mut chunks {
            let lo = c ^ u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            let hi = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
            c = t[7][(lo & 0xFF) as usize]
                ^ t[6][((lo >> 8) & 0xFF) as usize]
                ^ t[5][((lo >> 16) & 0xFF) as usize]
                ^ t[4][(lo >> 24) as usize]
                ^ t[3][(hi & 0xFF) as usize]
                ^ t[2][((hi >> 8) & 0xFF) as usize]
                ^ t[1][((hi >> 16) & 0xFF) as usize]
                ^ t[0][(hi >> 24) as usize];
        }
        for &b in chunks.remainder() {
            c = t[0][((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
        }
        self.state = c;
    }

    pub fn finalize(self) -> u32 {
        self.state ^ 0xFFFF_FFFF
    }
}

pub fn hash(bytes: &[u8]) -> u32 {
    let mut h = Hasher::new();
    h.update(bytes);
    h.finalize()
}

/// Multiply the 32x32 GF(2) matrix `mat` (one column per bit) by `vec`.
fn gf2_times(mat: &[u32; 32], mut vec: u32) -> u32 {
    let mut sum = 0;
    let mut i = 0;
    while vec != 0 {
        if vec & 1 != 0 {
            sum ^= mat[i];
        }
        vec >>= 1;
        i += 1;
    }
    sum
}

fn gf2_square(mat: &[u32; 32]) -> [u32; 32] {
    let mut sq = [0u32; 32];
    for (n, col) in sq.iter_mut().enumerate() {
        *col = gf2_times(mat, mat[n]);
    }
    sq
}

/// `crc` as if `len` zero bytes followed (without pre/post conditioning:
/// those cancel out in `Combiner::combine`). Feeding zero bytes into the
/// CRC register is linear over GF(2): a 32x32 bit matrix, raised to the
/// power `8 * len` by repeated squaring (zlib's `crc32_combine`).
fn shift(mut crc: u32, mut len: u64) -> u32 {
    if len == 0 {
        return crc;
    }
    // The operator for one zero bit, then two, then four.
    let mut odd = [0u32; 32];
    odd[0] = 0xEDB8_8320;
    for (n, col) in odd.iter_mut().enumerate().skip(1) {
        *col = 1 << (n - 1);
    }
    let mut even = gf2_square(&odd); // two zero bits
    odd = gf2_square(&even); // four zero bits
                             // Apply len * 8 zero bits, one bit of len at a time, starting with the
                             // operator for 8 bits (one byte).
    loop {
        even = gf2_square(&odd);
        if len & 1 != 0 {
            crc = gf2_times(&even, crc);
        }
        len >>= 1;
        if len == 0 {
            break;
        }
        odd = gf2_square(&even);
        if len & 1 != 0 {
            crc = gf2_times(&odd, crc);
        }
        len >>= 1;
        if len == 0 {
            break;
        }
    }
    crc
}

/// The CRC of `a ++ b` from `hash(a)` and `hash(b)`, for a fixed
/// `b.len()`: the matrix is computed once, then a join is 32 XORs at most.
pub struct Combiner {
    op: [u32; 32],
}

impl Combiner {
    pub fn new(len_b: u64) -> Combiner {
        let mut op = [0u32; 32];
        for (i, col) in op.iter_mut().enumerate() {
            *col = shift(1 << i, len_b);
        }
        Combiner { op }
    }

    pub fn combine(&self, crc_a: u32, crc_b: u32) -> u32 {
        gf2_times(&self.op, crc_a) ^ crc_b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The byte-at-a-time definition, to check the fast paths against.
    fn reference(bytes: &[u8]) -> u32 {
        let t = make_table();
        let mut c = 0xFFFF_FFFFu32;
        for &b in bytes {
            c = t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
        }
        c ^ 0xFFFF_FFFF
    }

    fn bytes(seed: u64, n: usize) -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn slicing_by_8_matches_the_definition() {
        for n in (0..64).chain([255, 1000, 4096, 8191, 8192, 8193]) {
            let b = bytes(n as u64 + 7, n + 3);
            // Every alignment of the start, every length modulo 8.
            for start in 0..3 {
                assert_eq!(
                    hash(&b[start..start + n]),
                    reference(&b[start..start + n]),
                    "n={n}"
                );
            }
        }
    }

    #[test]
    fn combine_joins_two_crcs() {
        for (la, lb) in [
            (0, 0),
            (0, 5),
            (5, 0),
            (1, 1),
            (16, 8192),
            (3, 1000),
            (100, 7),
        ] {
            let a = bytes(la as u64 + 1, la);
            let b = bytes(lb as u64 + 99, lb);
            let whole = hash(&[a.clone(), b.clone()].concat());
            let c = Combiner::new(lb as u64);
            assert_eq!(c.combine(hash(&a), hash(&b)), whole, "{la}+{lb}");
        }
    }

    #[test]
    fn known_vectors() {
        // Standard check value for CRC-32/ISO-HDLC.
        assert_eq!(hash(b"123456789"), 0xCBF4_3926);
        assert_eq!(hash(b""), 0);
        let mut h = Hasher::new();
        h.update(b"1234");
        h.update(b"56789");
        assert_eq!(h.finalize(), 0xCBF4_3926);
    }
}
