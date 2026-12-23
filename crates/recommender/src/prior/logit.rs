//! Small dense numerics shared by the prior: NaN-aware standardization,
//! class-balanced logistic regression of any width, Cholesky solves.

/// Per-column mean and standard deviation over the finite values (a NaN is a
/// missing value); a constant or empty column gets (its mean or 0, 1).
pub fn standardize<const K: usize>(rows: &[[f64; K]]) -> ([f64; K], [f64; K]) {
    let mut mean = [0f64; K];
    let mut std = [1f64; K];
    for c in 0..K {
        let vals = || rows.iter().map(|r| r[c]).filter(|v| v.is_finite());
        let n = vals().count() as f64;
        if n == 0.0 {
            continue;
        }
        mean[c] = vals().sum::<f64>() / n;
        let var = vals().map(|v| (v - mean[c]).powi(2)).sum::<f64>() / n;
        if var.sqrt() >= 1e-9 {
            std[c] = var.sqrt();
        }
    }
    (mean, std)
}

/// (x - mean) / std, a missing value landing on the mean (0), so it adds
/// nothing by itself: the missing-indicator column carries what it means.
pub fn zscore(x: f64, mean: f64, std: f64) -> f64 {
    if x.is_finite() { (x - mean) / std } else { 0.0 }
}

/// Class-balanced logistic regression by Newton's method, each weight
/// L2-shrunk by `reg[c]` toward `target[c]`. `x` rows have `target.len() - 1`
/// columns; the last weight is the bias.
pub fn fit_logistic(x: &[Vec<f64>], y: &[f64], reg: &[f64], target: &[f64]) -> Vec<f64> {
    let f = target.len();
    let n = x.len() as f64;
    let pos: f64 = y.iter().sum();
    let (sw_p, sw_n) = (n / (2.0 * pos.max(1.0)), n / (2.0 * (n - pos).max(1.0)));
    let mut w = target.to_vec();
    let mut xr = vec![1f64; f];
    for _ in 0..50 {
        let mut grad = vec![0f64; f];
        let mut hess = vec![0f64; f * f];
        for (row, &yi) in x.iter().zip(y) {
            xr[..f - 1].copy_from_slice(row);
            let t: f64 = xr.iter().zip(&w).map(|(a, b)| a * b).sum();
            let p = 1.0 / (1.0 + (-t.clamp(-30.0, 30.0)).exp());
            let sw = if yi == 1.0 { sw_p } else { sw_n };
            let (g, h) = (sw * (p - yi), sw * p * (1.0 - p));
            for a in 0..f {
                grad[a] += xr[a] * g;
                let xa = xr[a] * h;
                for (hv, xv) in hess[a * f..(a + 1) * f].iter_mut().zip(&xr) {
                    *hv += xa * xv;
                }
            }
        }
        for a in 0..f {
            grad[a] += reg[a] * (w[a] - target[a]);
            hess[a * f + a] += reg[a];
        }
        if !cholesky(&mut hess, f) {
            break;
        }
        cholesky_solve(&hess, f, &mut grad);
        let mut big = 0f64;
        for a in 0..f {
            w[a] -= grad[a];
            big = big.max(grad[a].abs());
        }
        if big < 1e-7 {
            break;
        }
    }
    w
}

/// In-place lower Cholesky factor of the symmetric `a` (d x d, row-major;
/// only the lower triangle is read or written). False if not positive definite.
pub fn cholesky(a: &mut [f64], d: usize) -> bool {
    for j in 0..d {
        let mut s = a[j * d + j];
        for k in 0..j {
            s -= a[j * d + k] * a[j * d + k];
        }
        if s <= 0.0 || !s.is_finite() {
            return false;
        }
        let diag = s.sqrt();
        a[j * d + j] = diag;
        for i in j + 1..d {
            let mut s = a[i * d + j];
            for k in 0..j {
                s -= a[i * d + k] * a[j * d + k];
            }
            a[i * d + j] = s / diag;
        }
    }
    true
}

/// Solve L z = b in place.
pub fn forward(l: &[f64], d: usize, b: &mut [f64]) {
    for i in 0..d {
        let mut s = b[i];
        for k in 0..i {
            s -= l[i * d + k] * b[k];
        }
        b[i] = s / l[i * d + i];
    }
}

/// Solve (L L^T) x = b in place.
pub fn cholesky_solve(l: &[f64], d: usize, b: &mut [f64]) {
    forward(l, d, b);
    for i in (0..d).rev() {
        let mut s = b[i];
        for k in i + 1..d {
            s -= l[k * d + i] * b[k];
        }
        b[i] = s / l[i * d + i];
    }
}

/// Mann-Whitney AUC with tie-averaged ranks; None without both classes.
pub fn auc(pos: &[f64], neg: &[f64]) -> Option<f64> {
    if pos.is_empty() || neg.is_empty() {
        return None;
    }
    let mut all: Vec<(f64, bool)> = pos
        .iter()
        .map(|s| (*s, true))
        .chain(neg.iter().map(|s| (*s, false)))
        .collect();
    all.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut rank_sum = 0f64;
    let mut i = 0;
    while i < all.len() {
        let mut j = i;
        while j < all.len() && all[j].0 == all[i].0 {
            j += 1;
        }
        let avg = (i + j + 1) as f64 / 2.0;
        rank_sum += avg * all[i..j].iter().filter(|e| e.1).count() as f64;
        i = j;
    }
    let (n1, n0) = (pos.len() as f64, neg.len() as f64);
    Some((rank_sum - n1 * (n1 + 1.0) / 2.0) / (n1 * n0))
}
