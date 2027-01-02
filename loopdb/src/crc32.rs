//! CRC-32 (IEEE 802.3 polynomial, reflected 0xEDB88320), the same checksum
//! used by zlib, gzip and PNG. Slicing-by-8: eight table lookups per eight
//! bytes instead of one per byte, so the loop carries no dependency from
//! one byte to the next (Intel's "slicing-by-8", also in zlib and Linux).
//! On x86-64 CPUs with PCLMULQDQ (every one since 2010), inputs of 64 bytes
//! or more are folded with carry-less multiplication instead (`clmul`),
//! about 20 times faster than the tables. `LOOPDB_CRC_PORTABLE` in the
//! environment forces the tables, to compare.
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
        #[cfg(target_arch = "x86_64")]
        if bytes.len() >= clmul::MIN_LEN && clmul::available() {
            let n = bytes.len() & !15;
            // SAFETY: the CPU has the instructions (checked just above).
            self.state = unsafe { clmul::update(self.state, &bytes[..n]) };
            return self.update_portable(&bytes[n..]);
        }
        self.update_portable(bytes)
    }

    /// Slicing-by-8, on any CPU.
    fn update_portable(&mut self, bytes: &[u8]) {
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

/// CRC32 by folding with carry-less multiplication (PCLMULQDQ), after
/// Intel's "Fast CRC Computation for Generic Polynomials Using PCLMULQDQ
/// Instruction" (Gopal et al., 2009); the constants are those of Linux
/// `arch/x86/crypto/crc32-pclmul_asm.S` and zlib-ng.
///
/// The idea: the CRC is the remainder of the message, as a polynomial over
/// GF(2), modulo P. Keep 64 bytes of the message in four 128-bit registers.
/// Moving a 128-bit block forward by 512 bits is multiplying it by x^512
/// mod P; split the block into two 64-bit halves, multiply each by a
/// precomputed constant (x^(512+64) mod P, x^512 mod P, each 33 bits) with
/// one PCLMULQDQ, and XOR both products into the block 64 bytes later. The
/// carries that make ordinary multiplication slow do not exist in GF(2),
/// so a fold is two multiplications and two XORs per 16 bytes, with four
/// independent chains in flight. At the end the four registers are folded
/// into one, then to 64 and 32 bits, and a Barrett reduction gives the
/// remainder. The "reflected" bit order of zlib's CRC (least significant
/// bit first) is why the constants look bit-reversed and shifted by one.
#[cfg(target_arch = "x86_64")]
mod clmul {
    use std::arch::x86_64::*;
    use std::sync::atomic::{AtomicU8, Ordering};

    /// Below this a table is as fast, and the folding needs 64 bytes.
    pub const MIN_LEN: usize = 64;

    /// 0 unknown, 1 no, 2 yes. Cached: `is_x86_feature_detected!` is cheap
    /// but not free, and `update` is called for 16-byte WAL headers too.
    static HAVE: AtomicU8 = AtomicU8::new(0);

    pub fn available() -> bool {
        match HAVE.load(Ordering::Relaxed) {
            2 => true,
            1 => false,
            _ => {
                let yes = is_x86_feature_detected!("pclmulqdq")
                    && is_x86_feature_detected!("sse4.1")
                    && std::env::var_os("LOOPDB_CRC_PORTABLE").is_none();
                HAVE.store(if yes { 2 } else { 1 }, Ordering::Relaxed);
                yes
            }
        }
    }

    // (x^(4*128+32) mod P)' << 1, (x^(4*128-32) mod P)' << 1: fold by 64 bytes.
    const K1K2: (u64, u64) = (0x0000_0001_5444_2bd4, 0x0000_0001_c6e4_1596);
    // The same for 16 bytes.
    const K3K4: (u64, u64) = (0x0000_0001_7519_97d0, 0x0000_0000_ccaa_009e);
    // x^64 mod P, for the 64 -> 32 bit fold.
    const K5: u64 = 0x0000_0001_63cd_6124;
    // P' and mu = floor(x^64 / P)', for the Barrett reduction.
    const POLY_MU: (u64, u64) = (0x0000_0001_db71_0641, 0x0000_0001_f701_1641);

    #[inline(always)]
    unsafe fn pair(lo: u64, hi: u64) -> __m128i {
        _mm_set_epi64x(hi as i64, lo as i64)
    }

    #[inline(always)]
    unsafe fn load(b: &[u8]) -> __m128i {
        debug_assert!(b.len() >= 16);
        _mm_loadu_si128(b.as_ptr() as *const __m128i)
    }

    /// `x` moved forward by the distance `k` stands for, XORed into `next`.
    #[inline(always)]
    unsafe fn fold(x: __m128i, k: __m128i, next: __m128i) -> __m128i {
        let lo = _mm_clmulepi64_si128(x, k, 0x00);
        let hi = _mm_clmulepi64_si128(x, k, 0x11);
        _mm_xor_si128(_mm_xor_si128(lo, hi), next)
    }

    /// The CRC register after `bytes`, from `crc` before them (no pre- or
    /// post-inversion, like `Hasher::state`).
    ///
    /// # Safety
    /// The CPU must support PCLMULQDQ and SSE4.1 (`available`).
    /// `bytes.len()` must be a multiple of 16 and at least 64.
    #[target_feature(enable = "pclmulqdq,sse2,sse4.1")]
    pub unsafe fn update(crc: u32, bytes: &[u8]) -> u32 {
        assert!(bytes.len() >= MIN_LEN && bytes.len() % 16 == 0);
        let mut x1 = _mm_xor_si128(load(bytes), _mm_cvtsi32_si128(crc as i32));
        let mut x2 = load(&bytes[16..]);
        let mut x3 = load(&bytes[32..]);
        let mut x4 = load(&bytes[48..]);
        let mut rest = &bytes[64..];

        let k = pair(K1K2.0, K1K2.1);
        while rest.len() >= 64 {
            x1 = fold(x1, k, load(rest));
            x2 = fold(x2, k, load(&rest[16..]));
            x3 = fold(x3, k, load(&rest[32..]));
            x4 = fold(x4, k, load(&rest[48..]));
            rest = &rest[64..];
        }

        let k = pair(K3K4.0, K3K4.1);
        let mut x = fold(x1, k, x2);
        x = fold(x, k, x3);
        x = fold(x, k, x4);
        while rest.len() >= 16 {
            x = fold(x, k, load(rest));
            rest = &rest[16..];
        }

        // 128 -> 64 bits (and 32 zero bits appended to the message).
        let t = _mm_clmulepi64_si128(x, k, 0x10); // x.low * K4
        x = _mm_xor_si128(_mm_srli_si128(x, 8), t);
        // 64 -> 32.
        let mask32 = pair(0xFFFF_FFFF, 0);
        let t = _mm_clmulepi64_si128(_mm_and_si128(x, mask32), pair(K5, 0), 0x00);
        x = _mm_xor_si128(_mm_srli_si128(x, 4), t);
        // Barrett: q = floor(x * mu), remainder = x - q * P.
        let pm = pair(POLY_MU.0, POLY_MU.1);
        let q = _mm_clmulepi64_si128(_mm_and_si128(x, mask32), pm, 0x10);
        let qp = _mm_clmulepi64_si128(_mm_and_si128(q, mask32), pm, 0x00);
        x = _mm_xor_si128(x, qp);
        _mm_extract_epi32(x, 1) as u32
    }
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
                let s = &b[start..start + n];
                // The table path on its own: `hash` takes PCLMULQDQ for
                // long inputs where the CPU has it.
                let mut h = Hasher::new();
                h.update_portable(s);
                assert_eq!(h.finalize(), reference(s), "n={n}");
                assert_eq!(hash(s), reference(s), "n={n}");
            }
        }
    }

    /// PCLMULQDQ against the definition, for every length the folding
    /// treats differently: the 64-byte loop, the 16-byte tail, the bytes
    /// left to the table. Skipped on CPUs without it.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn clmul_matches_the_definition() {
        if !clmul::available() {
            eprintln!("no PCLMULQDQ: skipped");
            return;
        }
        for n in (64..400).chain([1000, 4096, 8192, 8208, 65536 + 7]) {
            let b = bytes(n as u64 * 3 + 1, n + 3);
            for start in 0..3 {
                let s = &b[start..start + n];
                assert_eq!(hash(s), reference(s), "n={n} start={start}");
                let m = n & !15;
                // SAFETY: checked `available`; m is a multiple of 16, >= 64.
                let direct = unsafe { clmul::update(0xFFFF_FFFF, &s[..m]) } ^ 0xFFFF_FFFF;
                assert_eq!(direct, reference(&s[..m]), "n={m}");
            }
        }
        // A state that is not the initial one.
        let mut h = Hasher::new();
        h.update(b"abc");
        h.update(&bytes(5, 8192));
        assert_eq!(
            h.finalize(),
            reference(&[b"abc".as_slice(), &bytes(5, 8192)].concat())
        );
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
