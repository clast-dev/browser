//! The cursor's silhouette: the design's path, flattened, and its signed
//! distance field baked for the shader.
//!
//! Field domain, in cursor units (the path's 26x26 box): texel `i` holds the
//! field at `ORIGIN + (i + 0.5) * SPAN / N` on both axes. `SDF_*` in
//! `glass.wgsl` must match.

pub(crate) const ORIGIN: f32 = -10.0;
pub(crate) const SPAN: f32 = 46.0;
pub(crate) const N: usize = 512;

type P = (f32, f32);

/// `M4.2 2.6 C3 2.1 1.9 3.2 2.4 4.4 L9.3 22.3 C9.8 23.6 11.6 23.6 12.1 22.4
/// L14.4 16.2 C14.8 15.3 15.5 14.6 16.4 14.2 L22.4 11.8 C23.6 11.3 23.6 9.6
/// 22.3 9.1 Z`. The hotspot is the tip, at the top left.
enum Seg {
    Line(P),
    Cubic(P, P, P),
}
const START: P = (4.2, 2.6);
const SEGS: [Seg; 7] = [
    Seg::Cubic((3.0, 2.1), (1.9, 3.2), (2.4, 4.4)),
    Seg::Line((9.3, 22.3)),
    Seg::Cubic((9.8, 23.6), (11.6, 23.6), (12.1, 22.4)),
    Seg::Line((14.4, 16.2)),
    Seg::Cubic((14.8, 15.3), (15.5, 14.6), (16.4, 14.2)),
    Seg::Line((22.4, 11.8)),
    Seg::Cubic((23.6, 11.3), (23.6, 9.6), (22.3, 9.1)),
];

/// The closed outline. Each cubic (about 2 units long) is split into 64
/// pieces, a chord error below 3e-4 units.
fn polyline() -> Vec<P> {
    let mut points = vec![START];
    let mut current = START;
    for segment in &SEGS {
        match *segment {
            Seg::Line(p) => {
                points.push(p);
                current = p;
            }
            Seg::Cubic(a, b, c) => {
                for k in 1..=64 {
                    let t = k as f32 / 64.0;
                    let u = 1.0 - t;
                    let (w0, w1, w2, w3) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
                    points.push((
                        w0 * current.0 + w1 * a.0 + w2 * b.0 + w3 * c.0,
                        w0 * current.1 + w1 * a.1 + w2 * b.1 + w3 * c.1,
                    ));
                }
                current = c;
            }
        }
    }
    points
}

/// Distance to the outline, negative inside.
fn signed_distance(outline: &[P], q: P) -> f32 {
    let mut best = f32::MAX;
    let mut inside = false;
    for (i, &a) in outline.iter().enumerate() {
        let b = outline[(i + 1) % outline.len()];
        let (ex, ey) = (b.0 - a.0, b.1 - a.1);
        let (wx, wy) = (q.0 - a.0, q.1 - a.1);
        let t = ((wx * ex + wy * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
        let (dx, dy) = (wx - ex * t, wy - ey * t);
        best = best.min(dx * dx + dy * dy);
        // Even-odd crossing test.
        if (a.1 > q.1) != (b.1 > q.1) && q.0 < a.0 + (q.1 - a.1) / (b.1 - a.1) * ex {
            inside = !inside;
        }
    }
    if inside { -best.sqrt() } else { best.sqrt() }
}

/// Fills `n * n` row-major values from `value(x, y)`, on every core.
fn grid(n: usize, value: impl Fn(usize, usize) -> f32 + Sync) -> Vec<f32> {
    let mut out = vec![0.0; n * n];
    let threads = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    let rows = n.div_ceil(threads);
    std::thread::scope(|scope| {
        for (chunk_index, chunk) in out.chunks_mut(rows * n).enumerate() {
            let value = &value;
            scope.spawn(move || {
                for (k, texel) in chunk.iter_mut().enumerate() {
                    *texel = value(k % n, chunk_index * rows + k / n);
                }
            });
        }
    });
    out
}

/// A Gaussian of `sigma` texels along x. With `clamp` the edge texel
/// repeats and the weights sum to one; without, texels past the edge add
/// nothing and the sum is left for the caller to normalise.
fn blur_x(source: &[f32], n: usize, sigma: f32, clamp: bool) -> Vec<f32> {
    let radius = (sigma * 3.0).ceil() as isize;
    let kernel: Vec<f32> = (-radius..=radius)
        .map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp())
        .collect();
    let total: f32 = kernel.iter().sum();
    grid(n, |x, y| {
        let row = &source[y * n..(y + 1) * n];
        let mut sum = 0.0;
        for (j, weight) in kernel.iter().enumerate() {
            let at = x as isize + j as isize - radius;
            if clamp {
                sum += row[at.clamp(0, n as isize - 1) as usize] * weight;
            } else if (0..n as isize).contains(&at) {
                sum += row[at as usize] * weight;
            }
        }
        if clamp { sum / total } else { sum }
    })
}

fn transpose(source: &[f32], n: usize) -> Vec<f32> {
    grid(n, |x, y| source[x * n + y])
}

fn blur(source: &[f32], n: usize, sigma: f32, clamp: bool) -> Vec<f32> {
    let rows = blur_x(source, n, sigma, clamp);
    transpose(&blur_x(&transpose(&rows, n), n, sigma, clamp), n)
}

/// Blur of the field the refraction normal is taken from (units). It rounds
/// the ridge along the arrow's spine, so the gradient passes smoothly
/// through zero there; across the rim the field is linear and stays as is.
const SOFT_SIGMA: f32 = 1.0;

/// Local half-width: for each point, the radius of the largest inscribed
/// disc that contains it. Computed on a coarse grid, smoothed with a
/// mask-normalised Gaussian (which also extends it a little past the rim),
/// then sampled bilinearly at `N * N`.
fn half_width(exact: &[f32]) -> Vec<f32> {
    const M: usize = 256;
    let cell = SPAN / M as f32;
    let step = N / M;
    let radius_at = |i: usize, j: usize| -exact[(j * step + step / 2) * N + i * step + step / 2];
    let mut thick = vec![0.0_f32; M * M];
    let mut mask = vec![0.0_f32; M * M];
    for j in 0..M {
        for i in 0..M {
            let r = radius_at(i, j);
            if r <= 0.0 {
                continue;
            }
            mask[j * M + i] = 1.0;
            let reach = (r / cell).ceil() as isize;
            for dj in -reach..=reach {
                for di in -reach..=reach {
                    let (x, y) = (i as isize + di, j as isize + dj);
                    let inside = (0..M as isize).contains(&x) && (0..M as isize).contains(&y);
                    if inside && ((di * di + dj * dj) as f32).sqrt() * cell <= r {
                        let k = y as usize * M + x as usize;
                        thick[k] = thick[k].max(r);
                    }
                }
            }
        }
    }
    let sigma = 0.8 / cell;
    let masked: Vec<f32> = thick.iter().zip(&mask).map(|(t, m)| t * m).collect();
    let (sum, weight) = (blur(&masked, M, sigma, false), blur(&mask, M, sigma, false));
    let coarse: Vec<f32> = sum
        .iter()
        .zip(&weight)
        .map(|(s, w)| if *w > 1e-4 { s / w } else { 0.0 })
        .collect();
    let scale = M as f32 / N as f32;
    grid(N, |x, y| {
        let fx = ((x as f32 + 0.5) * scale - 0.5).clamp(0.0, (M - 1) as f32);
        let fy = ((y as f32 + 0.5) * scale - 0.5).clamp(0.0, (M - 1) as f32);
        let (x0, y0) = (fx as usize, fy as usize);
        let (x1, y1) = ((x0 + 1).min(M - 1), (y0 + 1).min(M - 1));
        let (tx, ty) = (fx.fract(), fy.fract());
        let top = coarse[y0 * M + x0] * (1.0 - tx) + coarse[y0 * M + x1] * tx;
        let bottom = coarse[y1 * M + x0] * (1.0 - tx) + coarse[y1 * M + x1] * tx;
        top * (1.0 - ty) + bottom * ty
    })
}

/// `N * N` row-major texels of (exact distance, softened distance, local
/// half-width, 0), all in units.
pub(crate) fn bake() -> Vec<[f32; 4]> {
    let outline = polyline();
    let at = |i: usize| ORIGIN + (i as f32 + 0.5) * SPAN / N as f32;
    let exact = grid(N, |x, y| signed_distance(&outline, (at(x), at(y))));
    let soft = blur(&exact, N, SOFT_SIGMA / SPAN * N as f32, true);
    let width = half_width(&exact);
    (0..N * N)
        .map(|k| [exact[k], soft[k], width[k], 0.0])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texel(field: &[[f32; 4]], x: f32, y: f32) -> [f32; 4] {
        let index = |v: f32| ((v - ORIGIN) / SPAN * N as f32) as usize;
        field[index(y) * N + index(x)]
    }

    #[test]
    fn the_field_is_the_designs_arrow() {
        let field = bake();
        // The tip is on the outline; the head's middle is deep inside, at
        // the largest inscribed disc; far corners are far outside.
        assert!(texel(&field, 2.66, 2.86)[0].abs() < 0.15);
        let middle = texel(&field, 11.4, 11.4);
        assert!(middle[0] < -4.0, "{middle:?}");
        assert!((5.0..6.0).contains(&middle[2]), "{middle:?}");
        assert!(texel(&field, -9.0, -9.0)[0] > 14.0);
        // The notch between the tail and the wing is outside the body.
        assert!(texel(&field, 20.0, 20.0)[0] > 3.0);
        assert!(field.iter().flatten().all(|v| v.is_finite()));
    }
}
