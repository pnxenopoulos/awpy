//! Travel times and optional standing jumps on static CS2 world geometry.

use std::collections::HashMap;
use std::path::Path;

use super::{Nav, NavArea};
use crate::error::Result;
use crate::geometry::{Mesh, Vec3, VisibilityMesh};

const RUN: f64 = 250.;
const GRAVITY: f32 = 800.;
const IMPULSE: f32 = 301.993;
const MAX_DROP: f32 = 128.;
const STEP: f32 = 18.;
const RADIUS: f32 = 16.;
const HEIGHT: f32 = 72.;
// Numerical tolerance where the feet touch the floor.
const SKIN: f32 = 0.03125;
// Wider than the longest horizontal flight at RUN speed and MAX_DROP.
const CELL: f32 = 288.;
const LOW_CLEARANCE: i64 = 0x10000 | 0x40000;
const NO_JUMP: i64 = 0x8;
const WALK: i64 = 0x40;

pub(super) fn distance(a: Vec3, b: Vec3) -> f64 {
    (0..3)
        .map(|i| (f64::from(a[i]) - f64::from(b[i])).powi(2))
        .sum::<f64>()
        .sqrt()
}

pub(super) fn ground_speed(version: u32, area: &NavArea) -> f64 {
    let flags = if version >= 35 {
        area.dynamic_attribute_flags
    } else {
        0
    };
    if flags & LOW_CLEARANCE != 0 {
        85.
    } else if flags & WALK != 0 {
        130.
    } else {
        RUN
    }
}

/// A directed standing jump between two navigation areas.
#[derive(Clone, Debug)]
pub struct JumpConnection {
    /// Landing area ID.
    pub target: u32,
    /// Position of the feet at takeoff, in Hammer units.
    pub takeoff: Vec3,
    /// Position of the feet at landing, in Hammer units.
    pub landing: Vec3,
    /// Time in the air, in seconds.
    pub airtime: f32,
    /// Estimated seconds between area centers, including the ground legs.
    pub seconds: f64,
}

#[derive(Copy, Clone)]
struct Anchor {
    point: Vec3,
    area: usize,
    approach: f64,
}

fn cell(p: Vec3) -> (i32, i32) {
    ((p[0] / CELL).floor() as i32, (p[1] / CELL).floor() as i32)
}

/// Sample inside the polygon, near each edge and at its center. Require floor
/// support under the center and the inner part of the player's footprint.
fn anchors(area: &NavArea, index: usize, world: &VisibilityMesh) -> Vec<Anchor> {
    let center = area.centroid();
    let mut anchors = Vec::new();
    let n = area.corners.len();
    for mut p in std::iter::once(center).chain((0..n).map(|i| {
        let (a, b) = (area.corners[i], area.corners[(i + 1) % n]);
        std::array::from_fn(|j| 0.45 * (a[j] + b[j]) + 0.1 * center[j])
    })) {
        let Some(z) = world.floor(p[0], p[1], p[2] - 12., p[2] + 12.) else {
            continue;
        };
        p[2] = z;
        if [(-8., -8.), (-8., 8.), (8., -8.), (8., 8.)]
            .iter()
            .all(|(x, y)| world.floor(p[0] + x, p[1] + y, z - 2., z + 2.).is_some())
            && !world.intersects_box(
                [p[0] - RADIUS, p[1] - RADIUS, z + SKIN],
                [p[0] + RADIUS, p[1] + RADIUS, z + HEIGHT],
            )
        {
            anchors.push(Anchor {
                point: p,
                area: index,
                approach: distance(center, p),
            });
        }
    }
    anchors
}

fn flight_time(a: Vec3, b: Vec3, speed: f64) -> Option<f32> {
    let dz = b[2] - a[2];
    let discriminant = IMPULSE * IMPULSE - 2. * GRAVITY * dz;
    if discriminant < 0. || dz < -MAX_DROP {
        return None;
    }
    let time = (IMPULSE + discriminant.sqrt()) / GRAVITY;
    let horizontal = (b[0] - a[0]).hypot(b[1] - a[1]);
    (horizontal > RADIUS && f64::from(horizontal) <= speed * f64::from(time)).then_some(time)
}

/// Reject shortcuts over continuous walkable ground, including ramps and stairs.
fn needs_jump(a: Vec3, b: Vec3, world: &VisibilityMesh) -> bool {
    let steps = ((a[0] - b[0]).hypot(a[1] - b[1]) / 12.).ceil() as usize;
    let mut z = a[2];
    for i in 1..=steps {
        let f = i as f32 / steps as f32;
        let (x, y) = (a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f);
        let Some(floor) = world.floor(x, y, z - STEP, z + STEP) else {
            return true;
        };
        if world.intersects_box(
            [x - RADIUS, y - RADIUS, floor + STEP + SKIN],
            [x + RADIUS, y + RADIUS, floor + HEIGHT],
        ) {
            return true;
        }
        z = floor;
    }
    (z - b[2]).abs() > STEP
}

/// Each box encloses the entire moving hull during its time interval.
/// Include the ballistic apex even when it falls between sample times.
fn clear_arc(a: Vec3, b: Vec3, time: f32, world: &VisibilityMesh) -> bool {
    let steps = (time * 32.).ceil() as usize;
    let height = |t: f32| a[2] + t * (IMPULSE - 0.5 * GRAVITY * t);
    let mut prev = a;
    for i in 1..=steps {
        let f = i as f32 / steps as f32;
        let t = f * time;
        let next = [
            a[0] + (b[0] - a[0]) * f,
            a[1] + (b[1] - a[1]) * f,
            height(t),
        ];
        let peak = (IMPULSE / GRAVITY).clamp((i - 1) as f32 / steps as f32 * time, t);
        if world.intersects_box(
            [
                prev[0].min(next[0]) - RADIUS,
                prev[1].min(next[1]) - RADIUS,
                prev[2].min(next[2]) + SKIN,
            ],
            [
                prev[0].max(next[0]) + RADIUS,
                prev[1].max(next[1]) + RADIUS,
                height(peak) + HEIGHT,
            ],
        ) {
            return false;
        }
        prev = next;
    }
    true
}

impl Nav {
    /// Load full-resolution player collision and replace the inferred jump links.
    /// Supply the movement file for the same map and build as the nav.
    ///
    /// # Errors
    ///
    /// Return an error if the file cannot be read or has an invalid movement mesh.
    pub fn infer_jumps(&mut self, path: &Path) -> Result<()> {
        let world = VisibilityMesh::build(Mesh::parse_mesh(&std::fs::read(path)?, b"AWMV")?);
        let mut all = Vec::new();
        let mut grid: HashMap<_, Vec<Anchor>> = HashMap::new();
        for (i, area) in self.areas.iter().enumerate() {
            if area.corners.len() < 3
                || (self.version >= 35 && area.dynamic_attribute_flags & LOW_CLEARANCE != 0)
            {
                continue;
            }
            for anchor in anchors(area, i, &world) {
                grid.entry(cell(anchor.point)).or_default().push(anchor);
                all.push(anchor);
            }
        }
        self.jumps.clear();
        let authored: Vec<_> = self
            .areas
            .iter()
            .map(|a| self.neighbors(a.area_id))
            .collect();
        let mut jumps = HashMap::<(u32, u32), JumpConnection>::new();
        for a in all {
            let src = &self.areas[a.area];
            if self.version >= 35 && src.dynamic_attribute_flags & NO_JUMP != 0 {
                continue;
            }
            let speed = ground_speed(self.version, src);
            let (x, y) = cell(a.point);
            for key in (x - 1..=x + 1).flat_map(|i| (y - 1..=y + 1).map(move |j| (i, j))) {
                let Some(targets) = grid.get(&key) else {
                    continue;
                };
                for b in targets {
                    let dst = &self.areas[b.area];
                    if a.area == b.area
                        || src.hull_index != dst.hull_index
                        || authored[a.area].contains(&dst.area_id)
                    {
                        continue;
                    }
                    let Some(airtime) = flight_time(a.point, b.point, speed) else {
                        continue;
                    };
                    let pair = (src.area_id, dst.area_id);
                    let seconds = a.approach / speed
                        + f64::from(airtime)
                        + b.approach / ground_speed(self.version, dst);
                    if jumps.get(&pair).is_some_and(|old| old.seconds <= seconds) {
                        continue;
                    }
                    if needs_jump(a.point, b.point, &world)
                        && clear_arc(a.point, b.point, airtime, &world)
                    {
                        jumps.insert(
                            pair,
                            JumpConnection {
                                target: dst.area_id,
                                takeoff: a.point,
                                landing: b.point,
                                airtime,
                                seconds,
                            },
                        );
                    }
                }
            }
        }
        for ((src, _), jump) in jumps {
            self.jumps.entry(src).or_default().push(jump);
        }
        for links in self.jumps.values_mut() {
            links.sort_by_key(|j| j.target);
        }
        Ok(())
    }

    /// Inferred outgoing jumps from this area, in landing area ID order.
    pub fn jump_connections(&self, area: u32) -> &[JumpConnection] {
        self.jumps.get(&area).map_or(&[], Vec::as_slice)
    }
}
