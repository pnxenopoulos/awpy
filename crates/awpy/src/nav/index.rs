//! Candidate lookup for repeated point-in-polygon queries.
use std::borrow::Borrow;
use std::ops::Deref;

use super::{Nav, Vec3, containing_area};

/// Read-only navigation mesh with a reusable XY grid. Create a borrowed
/// index with [Nav::indexed] or own the mesh with [Nav::into_indexed].
/// Keeping the mesh read-only prevents stale bounds after geometry edits.
pub struct IndexedNav<N = Nav> {
    nav: N,
    grid: Option<Grid>,
}

impl Nav {
    /// Index the current geometry for repeated queries without copying it.
    pub fn indexed(&self) -> IndexedNav<&Self> {
        IndexedNav::new(self)
    }

    /// Move the mesh into a read-only spatial index.
    pub fn into_indexed(self) -> IndexedNav {
        IndexedNav::new(self)
    }
}

impl<N: Borrow<Nav>> Deref for IndexedNav<N> {
    type Target = Nav;

    fn deref(&self) -> &Nav {
        self.nav.borrow()
    }
}

impl<N: Borrow<Nav>> IndexedNav<N> {
    fn new(nav: N) -> Self {
        let grid = Grid::build(nav.borrow());
        Self { nav, grid }
    }

    /// Same polygon, height and file-order tie breaking as [Nav::find_area].
    pub fn find_area(&self, point: Vec3) -> Option<u32> {
        let Some(grid) = &self.grid else {
            return self.nav.borrow().find_area(point);
        };
        let [x, y] = grid.cell(point);
        let candidates = &grid.cells[y * grid.width + x];
        containing_area(candidates.iter().map(|&i| &self.areas[i]), point)
    }

    /// Return one area ID or missing value for each point, in input order.
    pub fn find_areas(&self, points: &[Vec3]) -> Vec<Option<u32>> {
        points.iter().map(|&p| self.find_area(p)).collect()
    }
}

struct Grid {
    origin: [f32; 2],
    scale: [f32; 2],
    width: usize,
    cells: Vec<Vec<usize>>,
}

impl Grid {
    fn cell(&self, p: Vec3) -> [usize; 2] {
        std::array::from_fn(|i| {
            // Saturating conversion also handles points outside the mesh.
            (((p[i] - self.origin[i]) * self.scale[i]) as usize).min(self.width - 1)
        })
    }

    fn build(nav: &Nav) -> Option<Self> {
        let width = match nav.areas.len() {
            0..=16 => return None,
            17..=256 => 16,
            257..=1024 => 32,
            _ => 64,
        };
        let mut origin = [f32::INFINITY; 2];
        let mut max = [f32::NEG_INFINITY; 2];
        for p in nav.areas.iter().flat_map(|area| &area.corners) {
            for i in 0..2 {
                if !p[i].is_finite() {
                    return None;
                }
                origin[i] = origin[i].min(p[i]);
                max[i] = max[i].max(p[i]);
            }
        }
        let scale = std::array::from_fn(|i| width as f32 / (max[i] - origin[i]).max(1.0));
        let mut grid = Self {
            origin,
            scale,
            width,
            cells: vec![Vec::new(); width * width],
        };
        // Overlapping polygons can cover the entire grid. Fall back to the
        // original scan if their references would exceed a linear budget.
        let mut remaining = nav.areas.len().saturating_mul(16);
        for (index, area) in nav.areas.iter().enumerate() {
            if area.corners.len() < 3 {
                continue;
            }
            let mut lo = [width; 2];
            let mut hi = [0; 2];
            for &p in &area.corners {
                let cell = grid.cell(p);
                for i in 0..2 {
                    lo[i] = lo[i].min(cell[i]);
                    hi[i] = hi[i].max(cell[i]);
                }
            }
            remaining = remaining.checked_sub((hi[0] - lo[0] + 1) * (hi[1] - lo[1] + 1))?;
            for y in lo[1]..=hi[1] {
                for x in lo[0]..=hi[0] {
                    grid.cells[y * width + x].push(index);
                }
            }
        }
        Some(grid)
    }
}
