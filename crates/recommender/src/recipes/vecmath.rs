//! The embedding dot products of the ranker's hot loops.
//!
//! One definition, several speeds: a dot product is eight f64 accumulators
//! over the f32 lanes plus a scalar tail, summed in a fixed order. The AVX2 +
//! FMA kernel runs those same eight accumulators in vector registers. It
//! cannot change a result: the product of two f32s is exact in f64 (24 + 24
//! significant bits), so the one rounding a fused multiply-add skips never
//! happened. The kernel is picked at run time, so the binary still runs on a
//! CPU without AVX2.

const LANES: usize = 8;

/// The scalar tail and the fixed-order sum every kernel shares.
#[inline(always)]
fn finish(acc: [f64; LANES], a_tail: &[f32], b_tail: &[f32]) -> f32 {
    let tail: f64 = a_tail
        .iter()
        .zip(b_tail)
        .map(|(x, y)| f64::from(*x) * f64::from(*y))
        .sum();
    (acc.iter().sum::<f64>() + tail) as f32
}

fn dot_portable(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f64; LANES];
    let ((a8, a_tail), (b8, b_tail)) = (a.as_chunks::<LANES>(), b.as_chunks::<LANES>());
    for (x, y) in a8.iter().zip(b8) {
        for i in 0..LANES {
            acc[i] += f64::from(x[i]) * f64::from(y[i]);
        }
    }
    finish(acc, a_tail, b_tail)
}

/// A float32 dot product, accumulated wide (BLAS-grade rounding).
pub(super) fn dot(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86_64")]
    if a.len() == b.len() && avx2::available() {
        // SAFETY: the CPU has AVX2 and FMA.
        return unsafe { avx2::dots([a], b) }[0];
    }
    dot_portable(a, b)
}

/// `dot(row, q)` for each row of `rows` (flattened, `q.len()` wide) into `out`.
pub(super) fn dots(rows: &[f32], q: &[f32], out: &mut [f32]) {
    let dim = q.len();
    assert_eq!(rows.len(), out.len() * dim);
    let row = |j: usize| &rows[j * dim..(j + 1) * dim];
    #[cfg(target_arch = "x86_64")]
    if avx2::available() {
        let (fours, rest) = out.as_chunks_mut::<4>();
        let done = fours.len() * 4;
        for (j, o) in fours.iter_mut().enumerate() {
            // SAFETY: the CPU has AVX2 and FMA.
            *o = unsafe { avx2::dots(std::array::from_fn(|k| row(4 * j + k)), q) };
        }
        for (j, o) in rest.iter_mut().enumerate() {
            *o = dot(row(done + j), q);
        }
        return;
    }
    for (j, o) in out.iter_mut().enumerate() {
        *o = dot_portable(row(j), q);
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    use super::{LANES, finish};

    pub fn available() -> bool {
        #[cfg(test)]
        if super::tests::portable_only() {
            return false;
        }
        is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma")
    }

    /// `R` rows against one `q`, sharing its widening.
    #[target_feature(enable = "avx2,fma")]
    pub fn dots<const R: usize>(rows: [&[f32]; R], q: &[f32]) -> [f32; R] {
        let (q8, q_tail) = q.as_chunks::<LANES>();
        let rows = rows.map(|r| {
            assert_eq!(r.len(), q.len());
            r.as_chunks::<LANES>()
        });
        let mut lo = [_mm256_setzero_pd(); R];
        let mut hi = lo;
        for (i, y) in q8.iter().enumerate() {
            let (y0, y1) = widen(y);
            for r in 0..R {
                let (x0, x1) = widen(&rows[r].0[i]);
                lo[r] = _mm256_fmadd_pd(x0, y0, lo[r]);
                hi[r] = _mm256_fmadd_pd(x1, y1, hi[r]);
            }
        }
        std::array::from_fn(|r| {
            let mut acc = [0f64; LANES];
            // SAFETY: `acc` holds the two 4-lane stores.
            unsafe {
                _mm256_storeu_pd(acc.as_mut_ptr(), lo[r]);
                _mm256_storeu_pd(acc.as_mut_ptr().add(4), hi[r]);
            }
            finish(acc, rows[r].1, q_tail)
        })
    }

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    fn widen(x: &[f32; LANES]) -> (__m256d, __m256d) {
        // SAFETY: two unaligned 4-lane loads inside the 8-element array.
        unsafe {
            (
                _mm256_cvtps_pd(_mm_loadu_ps(x.as_ptr())),
                _mm256_cvtps_pd(_mm_loadu_ps(x.as_ptr().add(4))),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prior::movielens::splitmix64;

    /// `SPEED_PORTABLE=1` runs the tests and timings as on a CPU without
    /// AVX2.
    pub fn portable_only() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("SPEED_PORTABLE").is_some())
    }

    #[test]
    fn every_kernel_gives_the_same_bits() {
        // Raw bit patterns of every ordinary magnitude, signs and zeros
        // included, at lengths with and without a tail.
        let mut k = 0u64;
        let mut draw = |n: usize| -> Vec<f32> {
            (0..n)
                .map(|_| {
                    k += 1;
                    let h = splitmix64(k);
                    match h % 11 {
                        0 => 0.0,
                        1 => -0.0,
                        _ => {
                            let exp = 87 + (h >> 40) % 70;
                            let bits = (h as u32 & 0x807F_FFFF) | ((exp as u32) << 23);
                            f32::from_bits(bits)
                        }
                    }
                })
                .collect()
        };
        for dim in [1, 7, 8, 13, 64, 383, 384, 385] {
            for n in [0, 1, 3, 4, 5, 11] {
                let (rows, q) = (draw(n * dim), draw(dim));
                let mut out = vec![f32::NAN; n];
                dots(&rows, &q, &mut out);
                for (row, got) in rows.chunks_exact(dim).zip(&out) {
                    let want = dot_portable(row, &q).to_bits();
                    assert_eq!(got.to_bits(), want, "dots, {n} x {dim}");
                    assert_eq!(dot(row, &q).to_bits(), want, "dot, dim {dim}");
                }
            }
        }
    }
}
