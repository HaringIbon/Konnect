//! Review G-M4: how far apart two pieces of copper are *through copper*.
//!
//! A pour joins a pad to a via or another pad only along its own copper: a
//! slot, a neck or thermal-relief spokes make that way longer than the
//! straight line between them. The fill polygons KiCad stores already hold
//! the spokes and the clearance gaps (`filled_polygon`, fractured outlines),
//! so the length is measured inside them: a grid over the region around the
//! source, 16-neighbour steps (the 8 neighbours and the 8 knight moves, a
//! knight move only across copper), Dijkstra from the source's own copper.
//! A straight run in any direction comes out at most 2.7 % long (review
//! M-1: the 8-neighbour grid was up to 8 % long); the ends add up to about
//! 1.5 grid steps. That uncertainty is returned with every grid length as
//! `band_mm`, so a verdict near a limit can say "unverified" instead of
//! "fail". When the straight line is all copper the length is exact (band 0).

type Pt = (f64, f64);

/// How much longer than the true way a 16-neighbour grid path can be (the
/// worst direction, atan(1/2) off the stencil's).
const GRID_LONG: f64 = 0.027;

/// A length through copper: `mm`, and how much shorter the true way may be
/// (`band_mm`; 0 when the straight line is all copper and `mm` is exact).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Through {
    pub(crate) mm: f64,
    pub(crate) band_mm: f64,
}

/// The largest grid side, in cells.
const MAX_CELLS: f64 = 400.0;
/// The finest grid step (mm).
const MIN_STEP: f64 = 0.05;
/// The widest search margin around the source (mm).
const MAX_REACH: f64 = 15.0;

/// Distances through copper from one source over a window around it.
pub(crate) struct CopperField {
    x0: f64,
    y0: f64,
    step: f64,
    w: usize,
    h: usize,
    dist: Vec<f64>,
    copper: Vec<bool>,
    source: Vec<Pt>,
}

impl CopperField {
    /// Distances from `source` (a pad outline, its own copper) through the
    /// polygons `copper`, up to `reach` mm around the source's box.
    pub(crate) fn from_source(copper: &[&[Pt]], source: &[Pt], reach: f64) -> Self {
        let reach = reach.clamp(0.0, MAX_REACH);
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for &(x, y) in source {
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
        if source.is_empty() || !(x0.is_finite() && y0.is_finite()) {
            return CopperField { x0: 0.0, y0: 0.0, step: MIN_STEP, w: 0, h: 0, dist: Vec::new(), copper: Vec::new(), source: Vec::new() };
        }
        (x0, y0, x1, y1) = (x0 - reach, y0 - reach, x1 + reach, y1 + reach);
        let step = ((x1 - x0).max(y1 - y0) / MAX_CELLS).max(MIN_STEP);
        let (w, h) = (((x1 - x0) / step).ceil() as usize + 1, ((y1 - y0) / step).ceil() as usize + 1);
        // Copper cells, row by row (even-odd crossings of each polygon).
        // Edges are bucketed by the rows they cross, so a board-wide fill
        // with many vertices costs its edges once, not once per row.
        let mut copper_cell = vec![false; w * h];
        let mut source_cell = vec![false; w * h];
        let row_of = |y: f64| (y - y0) / step - 0.5;
        for (is_source, poly) in copper.iter().map(|p| (false, *p)).chain([(true, source)]) {
            let mut rows: Vec<Vec<f64>> = vec![Vec::new(); h];
            for k in 0..poly.len() {
                let (a, b) = (poly[k], poly[(k + 1) % poly.len()]);
                if a.1 == b.1 {
                    continue;
                }
                let (lo, hi) = (a.1.min(b.1), a.1.max(b.1));
                // Rows whose centre y is in [lo, hi).
                let first = row_of(lo).ceil().max(0.0) as usize;
                let last = row_of(hi).ceil() as isize - 1;
                if last < 0 {
                    continue;
                }
                for j in first..=(last as usize).min(h.saturating_sub(1)) {
                    let y = y0 + (j as f64 + 0.5) * step;
                    if y >= lo && y < hi {
                        rows[j].push(a.0 + (y - a.1) / (b.1 - a.1) * (b.0 - a.0));
                    }
                }
            }
            for (j, xs) in rows.iter_mut().enumerate() {
                xs.sort_by(f64::total_cmp);
                for pair in xs.chunks(2) {
                    let [l, r] = pair else { continue };
                    let from = (((l - x0) / step) - 0.5).ceil().max(0.0) as usize;
                    let to = (((r - x0) / step) - 0.5).floor();
                    if to < 0.0 {
                        continue;
                    }
                    for i in from..=(to as usize).min(w - 1) {
                        copper_cell[j * w + i] = true;
                        if is_source {
                            source_cell[j * w + i] = true;
                        }
                    }
                }
            }
        }

        // A pad narrower than a cell still has one source cell.
        if !source_cell.iter().any(|&s| s) {
            let c = source.iter().fold((0.0, 0.0), |a, p| (a.0 + p.0, a.1 + p.1));
            let c = (c.0 / source.len() as f64, c.1 / source.len() as f64);
            let (i, j) = (((c.0 - x0) / step) as usize, ((c.1 - y0) / step) as usize);
            if i < w && j < h {
                source_cell[j * w + i] = true;
                copper_cell[j * w + i] = true;
            }
        }
        // Dijkstra over copper cells.
        let mut dist = vec![f64::INFINITY; w * h];
        let mut heap = std::collections::BinaryHeap::new();
        for (k, &s) in source_cell.iter().enumerate() {
            if s {
                dist[k] = 0.0;
                heap.push(Entry(0.0, k));
            }
        }
        let diag = step * std::f64::consts::SQRT_2;
        let knight = step * 5f64.sqrt();
        while let Some(Entry(d, k)) = heap.pop() {
            if d > dist[k] {
                continue;
            }
            let (i, j) = ((k % w) as isize, (k / w) as isize);
            let cell = |a: isize, b: isize| a >= 0 && b >= 0 && (a as usize) < w && (b as usize) < h && copper_cell[b as usize * w + a as usize];
            for (di, dj, c) in [
                (1, 0, step), (-1, 0, step), (0, 1, step), (0, -1, step),
                (1, 1, diag), (1, -1, diag), (-1, 1, diag), (-1, -1, diag),
                (1, 2, knight), (-1, 2, knight), (1, -2, knight), (-1, -2, knight),
                (2, 1, knight), (-2, 1, knight), (2, -1, knight), (-2, -1, knight),
            ] {
                let (ni, nj) = (i + di, j + dj);
                if ni < 0 || nj < 0 || ni as usize >= w || nj as usize >= h {
                    continue;
                }
                // A knight move crosses two cells; both must be copper.
                if (di.abs() == 2 && !(cell(i + di / 2, j) && cell(i + di / 2, j + dj))) || (dj.abs() == 2 && !(cell(i, j + dj / 2) && cell(i + di, j + dj / 2))) {
                    continue;
                }
                let n = nj as usize * w + ni as usize;
                if copper_cell[n] && d + c < dist[n] {
                    dist[n] = d + c;
                    heap.push(Entry(d + c, n));
                }
            }
        }
        CopperField { x0, y0, step, w, h, dist, copper: copper_cell, source: source.to_vec() }
    }

    /// The grid step (mm): the result's resolution.
    pub(crate) fn step(&self) -> f64 {
        self.step
    }

    /// The length through copper from the source to a target: the polygon
    /// `target` grown by `radius` (a via: its centre three times and its
    /// pad radius). `None` when no copper in the window joins them.
    pub(crate) fn distance_to(&self, target: &[Pt], radius: f64) -> Option<f64> {
        self.measure_to(target, radius).map(|m| m.mm)
    }

    /// As [`Self::distance_to`], with the measure's uncertainty.
    pub(crate) fn measure_to(&self, target: &[Pt], radius: f64) -> Option<Through> {
        if self.w == 0 {
            return None;
        }
        // The straight gap, when copper covers all of it: exact, no grid
        // error (the common case: a via beside the pad in a solid pour).
        let (a, b) = closest_points(&self.source, target);
        let gap = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
        // A target inside or over the source (a via in the pad) is at 0.
        let straight = if crate::tools::fanout::polygon_distance(&self.source, target) <= radius { 0.0 } else { (gap - radius).max(0.0) };
        let b = if gap > 1e-12 { (b.0 + (a.0 - b.0) * radius / gap, b.1 + (a.1 - b.1) * radius / gap) } else { b };
        if straight == 0.0 || self.clear_line(a, b) {
            return Some(Through { mm: straight, band_mm: 0.0 });
        }
        let near = |p: Pt| crate::tools::fanout::point_in_polygon(p, target) || crate::tools::fanout::polygon_distance(&[p, p, p], target) <= radius + self.step * 0.5;
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for &(x, y) in target {
            (x0, y0, x1, y1) = (x0.min(x - radius), y0.min(y - radius), x1.max(x + radius), y1.max(y + radius));
        }
        let cell = |v: f64, o: f64| ((v - o) / self.step).floor() as isize;
        let (i0, j0, i1, j1) = (cell(x0, self.x0) - 1, cell(y0, self.y0) - 1, cell(x1, self.x0) + 1, cell(y1, self.y0) + 1);
        let mut best = f64::INFINITY;
        for j in j0.max(0)..=j1.min(self.h as isize - 1) {
            for i in i0.max(0)..=i1.min(self.w as isize - 1) {
                let p = (self.x0 + (i as f64 + 0.5) * self.step, self.y0 + (j as f64 + 0.5) * self.step);
                if !near(p) {
                    continue;
                }
                // The target's own copper need not be in the fill (a pad sits
                // in its clearance gap): step in from a reached neighbour.
                for dj in -1..=1isize {
                    for di in -1..=1isize {
                        let (ni, nj) = (i + di, j + dj);
                        if ni < 0 || nj < 0 || ni as usize >= self.w || nj as usize >= self.h {
                            continue;
                        }
                        let d = self.dist[nj as usize * self.w + ni as usize];
                        let hop = if di == 0 && dj == 0 { 0.0 } else { self.step * ((di * di + dj * dj) as f64).sqrt() };
                        best = best.min(d + hop);
                    }
                }
            }
        }
        // Never shorter than the straight gap.
        best.is_finite().then(|| {
            let mm = best.max(straight);
            Through { mm, band_mm: (GRID_LONG * mm + 1.5 * self.step).min(mm - straight) }
        })
    }

    /// Every point of the segment `a`-`b` lies in a copper cell.
    fn clear_line(&self, a: Pt, b: Pt) -> bool {
        let len = ((b.0 - a.0).powi(2) + (b.1 - a.1).powi(2)).sqrt();
        let n = (len / (self.step * 0.5)).ceil().max(1.0) as usize;
        (0..=n).all(|k| {
            let t = k as f64 / n as f64;
            let (x, y) = (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
            let (i, j) = (((x - self.x0) / self.step).floor(), ((y - self.y0) / self.step).floor());
            i >= 0.0 && j >= 0.0 && (i as usize) < self.w && (j as usize) < self.h && self.copper[j as usize * self.w + i as usize]
        })
    }
}

/// The closest pair of points between two outlines (`a` on the first, `b`
/// on the second); a polygon of one repeated point is that point.
fn closest_points(a: &[Pt], b: &[Pt]) -> (Pt, Pt) {
    fn on_segment(p: Pt, s: Pt, e: Pt) -> Pt {
        let (dx, dy) = (e.0 - s.0, e.1 - s.1);
        let l2 = dx * dx + dy * dy;
        if l2 == 0.0 {
            return s;
        }
        let t = (((p.0 - s.0) * dx + (p.1 - s.1) * dy) / l2).clamp(0.0, 1.0);
        (s.0 + t * dx, s.1 + t * dy)
    }
    let d2 = |p: Pt, q: Pt| (p.0 - q.0).powi(2) + (p.1 - q.1).powi(2);
    let mut best = (f64::INFINITY, (0.0, 0.0), (0.0, 0.0));
    for (from, to, flip) in [(a, b, false), (b, a, true)] {
        for &p in from {
            for k in 0..to.len() {
                let q = on_segment(p, to[k], to[(k + 1) % to.len()]);
                let d = d2(p, q);
                if d < best.0 {
                    best = if flip { (d, q, p) } else { (d, p, q) };
                }
            }
        }
    }
    (best.1, best.2)
}

#[derive(PartialEq)]
struct Entry(f64, usize);

impl Eq for Entry {}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Entry {
    // Min-heap on the distance.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.0.total_cmp(&self.0).then(other.1.cmp(&self.1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<Pt> {
        vec![(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
    }

    /// A solid pour between two pads: about the straight gap.
    #[test]
    fn a_solid_pour_gives_about_the_straight_gap() {
        let pour = rect(0.0, 0.0, 10.0, 4.0);
        let a = rect(1.0, 1.5, 2.0, 2.5);
        let b = rect(6.0, 1.5, 7.0, 2.5);
        let d = CopperField::from_source(&[&pour], &a, 6.0).distance_to(&b, 0.0).unwrap();
        assert!((d - 4.0).abs() < 0.2, "{d}");
    }

    /// A slot between them: the way goes round it (the straight line
    /// would say 4 mm).
    #[test]
    fn a_slot_makes_the_way_round_it() {
        // A U-shaped piece: two arms joined at the bottom, a slot between.
        let u = vec![(0.0, 0.0), (4.0, 0.0), (4.0, 8.0), (6.0, 8.0), (6.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)];
        let a = rect(1.0, 1.0, 2.0, 2.0);
        let b = rect(8.0, 1.0, 9.0, 2.0);
        let field = CopperField::from_source(&[&u], &a, 12.0);
        let d = field.distance_to(&b, 0.0).unwrap();
        assert!(d > 14.0 && d < 17.0, "round the slot: {d}");
        // A via in the other arm, by its centre and radius.
        let v = field.distance_to(&[(8.5, 4.0); 3], 0.3).unwrap();
        assert!(v > 12.0, "{v}");
    }

    /// Thermal relief: a pad in a clearance ring with one spoke on its far
    /// side; the way runs out the spoke and back round.
    #[test]
    fn a_thermal_spoke_is_the_only_way_out_of_the_pad() {
        // Fill: a frame round the pad's 0.5 mm gap, with one spoke to the
        // pad's right edge (fractured outline: the ring plus the spoke).
        let fill = vec![
            (0.0, 0.0), (20.0, 0.0), (20.0, 10.0), (0.0, 10.0), (0.0, 0.0),
            (4.5, 3.5), (4.5, 6.5), (7.5, 6.5), (7.5, 5.2), (7.0, 5.2), (7.0, 4.8), (7.5, 4.8), (7.5, 3.5), (4.5, 3.5), (0.0, 0.0),
        ];
        let pad = rect(5.0, 4.0, 7.0, 6.0);
        let via = [(3.0, 5.0); 3];
        let field = CopperField::from_source(&[&fill], &pad, 10.0);
        let d = field.distance_to(&via, 0.3).unwrap();
        // Straight: 2.0 - 0.3 = 1.7 mm. Through the spoke: out east, round.
        assert!(d > 5.0, "{d}");
    }

    /// Review M-1: a way that must bend (round a slot end) at an angle the
    /// 8-neighbour grid measured up to 8 % long is now within 2.7 % + the
    /// ends, and the band says how much shorter it may be.
    #[test]
    fn a_bent_way_is_close_to_true_and_carries_its_band() {
        // Slot from (4, 0) to (4, 8); way from a pad at (1, 1) round (4, 8)
        // to a pad at (7, 1): two legs of hypot(3, 7) each, true 15.23 mm
        // between the pad edges (centres; pads 0.2 mm).
        let u = vec![(0.0, 0.0), (3.9, 0.0), (3.9, 8.0), (4.1, 8.0), (4.1, 0.0), (8.0, 0.0), (8.0, 10.0), (0.0, 10.0)];
        let a = rect(0.9, 0.9, 1.1, 1.1);
        let b = rect(6.9, 0.9, 7.1, 1.1);
        let m = CopperField::from_source(&[&u], &a, 12.0).measure_to(&b, 0.0).unwrap();
        let truth = 2.0 * 2.8f64.hypot(6.9) + 0.2;
        assert!(m.mm >= truth - 0.1 && m.mm <= truth * 1.035 + 0.1, "{m:?} vs {truth}");
        assert!(m.band_mm > 0.0 && m.mm - m.band_mm <= truth + 1e-9, "{m:?} vs {truth}");
        // The straight line, all copper: exact, no band.
        let solid = rect(0.0, 0.0, 10.0, 4.0);
        let m = CopperField::from_source(&[&solid], &rect(1.0, 1.5, 2.0, 2.5), 6.0).measure_to(&rect(6.0, 1.5, 7.0, 2.5), 0.0).unwrap();
        assert_eq!(m, Through { mm: 4.0, band_mm: 0.0 });
    }

    /// Review 2b2 L-5 (kills R-M12): the target pad sits in its own thin
    /// clearance gap (the fill does not cover it), so the straight line is
    /// not all copper and the grid way ends with a hop from a cell centre
    /// beside the gap: it can come out shorter than the straight gap. The
    /// length is never shorter than the straight gap.
    #[test]
    fn the_way_through_copper_is_never_shorter_than_the_straight_gap() {
        let a = rect(1.0, 1.5, 1.64, 2.5);
        let mut capped = 0;
        for k in 0..25 {
            let dx = 0.002 * k as f64;
            let b = rect(6.0 + dx, 1.5, 6.6 + dx, 2.5);
            // The fill round a 0.03 mm clearance gap about b.
            let (g0, g1) = (5.97 + dx, 6.63 + dx);
            let pieces = [rect(0.0, 0.0, 10.0, 1.47), rect(0.0, 2.53, 10.0, 4.0), rect(0.0, 0.0, g0, 4.0), rect(g1, 0.0, 10.0, 4.0)];
            let refs: Vec<&[Pt]> = pieces.iter().map(Vec::as_slice).collect();
            let field = CopperField::from_source(&refs, &a, 8.0);
            let straight = 4.36 + dx;
            let m = field.measure_to(&b, 0.0).unwrap();
            assert!(m.mm >= straight - 1e-9, "k {k}: {m:?} < straight {straight}");
            assert!(m.mm < straight + 0.2, "k {k}: {m:?}, straight {straight}");
            capped += usize::from((m.mm - straight).abs() < 1e-9);
        }
        assert!(capped > 0, "some grid way came out at or under the straight gap");
    }

    #[test]
    fn copper_that_does_not_join_gives_none() {
        let left = rect(0.0, 0.0, 4.0, 4.0);
        let right = rect(6.0, 0.0, 10.0, 4.0);
        let a = rect(1.0, 1.0, 2.0, 2.0);
        let b = rect(8.0, 1.0, 9.0, 2.0);
        assert_eq!(CopperField::from_source(&[&left, &right], &a, 10.0).distance_to(&b, 0.0), None);
    }
}
