use std::collections::HashMap;

use bees_sim::geometry::Vec2;

/// Index the exact live and fading sight circles in world coordinates.
/// The camera and source roster are owned by the caller.
#[derive(Default)]
pub(crate) struct FogVisibility {
    sources: Vec<(Vec2, f32)>,
    largest_radius: f32,
    indexed: bool,
    grid: Option<HashMap<(i64, i64), Vec<usize>>>,
}

#[derive(Default)]
pub(crate) struct FogProbe {
    pub covered: bool,
    pub candidates: u64,
    pub used_grid: bool,
}

impl FogVisibility {
    fn cell(point: Vec2, radius: f32) -> Option<(i64, i64)> {
        if !point.is_finite() || !radius.is_finite() || radius <= 0.0 { return None; }
        let x = (f64::from(point.x) / f64::from(radius)).floor();
        let y = (f64::from(point.y) / f64::from(radius)).floor();
        let limit = (i64::MAX / 4) as f64;
        (x.abs() < limit && y.abs() < limit).then_some((x as i64, y as i64))
    }

    pub fn new(mut sources: Vec<(Vec2, f32)>) -> Self {
        sources.retain(|(point, _)| point.is_finite());
        let largest_radius = sources.iter().fold(0.0_f32, |radius, source| radius.max(source.1));
        // An extreme authored radius can overflow the squared predicate.
        // Keep its direct-scan behavior instead of pruning those circles.
        let indexed = sources.len() > 8 && (largest_radius * largest_radius).is_finite();
        if indexed { sources.sort_unstable_by(|left, right| left.0.x.total_cmp(&right.0.x)); }
        let grid = if indexed && sources.len() > 24 {
            let mut buckets = HashMap::<(i64, i64), Vec<usize>>::new();
            let mut valid = true;
            for (index, (position, _)) in sources.iter().enumerate() {
                let Some(cell) = Self::cell(*position, largest_radius) else { valid = false; break; };
                buckets.entry(cell).or_default().push(index);
            }
            valid.then_some(buckets)
        } else { None };
        Self { sources, largest_radius, indexed, grid }
    }

    pub fn indexed_sources(&self) -> u64 {
        if self.indexed { self.sources.len() as u64 } else { 0 }
    }

    pub fn circles(&self) -> &[(Vec2, f32)] { &self.sources }

    pub fn probe(&self, target: Vec2) -> FogProbe {
        let mut probe = FogProbe::default();
        if !target.is_finite() { return probe; }
        if let Some((grid, (x, y))) = self.grid.as_ref().and_then(|grid|
            Self::cell(target, self.largest_radius).map(|cell| (grid, cell)))
        {
            probe.used_grid = true;
            // A covering source center is at most one cell away on either axis.
            for dy in -1..=1 {
                for dx in -1..=1 {
                    if let Some(indices) = grid.get(&(x + dx, y + dy)) {
                        for &index in indices {
                            let (center, radius) = self.sources[index];
                            probe.candidates += 1;
                            if (target - center).length_squared() <= radius * radius {
                                probe.covered = true;
                                return probe;
                            }
                        }
                    }
                }
            }
            return probe;
        }
        let candidates = if self.indexed {
            let lower = target.x - self.largest_radius;
            let upper = target.x + self.largest_radius;
            let first = self.sources.partition_point(|(center, _)| center.x < lower);
            let last = self.sources.partition_point(|(center, _)| center.x <= upper);
            &self.sources[first..last]
        } else { &self.sources };
        for &(center, radius) in candidates {
            probe.candidates += 1;
            if (target - center).length_squared() <= radius * radius {
                probe.covered = true;
                break;
            }
        }
        probe
    }
}
