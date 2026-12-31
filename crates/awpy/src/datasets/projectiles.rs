//! Projectile trajectories and active smoke/fire windows.
use super::*;

#[derive(Default)]
pub(super) struct ProjectileTracker {
    slots: EntitySlots,
    kinds_by_class: HashMap<&'static str, Vec<ProjectileKind>>,
    frames: Vec<Frame>,
    // One contiguous buffer per worker, including stationary effects.
    points: Vec<Point>,
    pawn_keys: Option<PawnKeys>,
    ctrl_keys: Option<CtrlKeys>,
    pos_keys: HashMap<i32, PositionKeys>,
    thrower_keys: HashMap<i32, [Option<u64>; 2]>,
    resolved: HashSet<EntityId>,
}

// Keep source order and the first empty tick after an observation. An
// interruption in visibility must end the trajectory even across keyframes.
struct Frame {
    tick: i32,
    windows: Vec<(WindowKind, i32, bool)>,
    count: usize,
}

struct Point {
    entity: EntityId,
    class: &'static str,
    position: (f32, f32, f32),
    // Only the first successful lookup per entity needs to travel with a point.
    thrower: Option<Box<ResolvedPlayer>>,
}

#[derive(Default)]
struct History {
    rows: Vec<(ProjectileKind, TrackedRow)>,
    throwers: HashMap<EntityId, ResolvedPlayer>,
    trajectories: TrajectoryTracker,
    active_windows: HashMap<(WindowKind, i32), i32>,
    window_ends: HashMap<WindowKey, i32>,
    effect_rows: HashMap<WindowKey, usize>,
}

impl ProjectileTracker {
    pub(super) fn new(selection: ProjectileSelection) -> Self {
        // Every grenade projectile class is a grenade trajectory; CInferno is a
        // fire; CSmokeGrenadeProjectile is *also* a smoke (its cloud), so that
        // class carries two trackers.
        let mut kinds_by_class: HashMap<&str, Vec<ProjectileKind>> = HashMap::new();
        if selection.grenades {
            kinds_by_class.extend(
                grenade_projectile_classes().map(|class| (class, vec![ProjectileKind::Grenade])),
            );
        }
        if selection.fires {
            kinds_by_class
                .entry(INFERNO_CLASS)
                .or_default()
                .push(ProjectileKind::Effect(WindowKind::Fire));
        }
        if selection.smokes {
            kinds_by_class
                .entry(SMOKE_CLASS)
                .or_default()
                .push(ProjectileKind::Effect(WindowKind::Smoke));
        }

        Self {
            kinds_by_class,
            ..Default::default()
        }
    }

    pub(super) fn classes(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.kinds_by_class.keys().copied()
    }

    pub(super) fn event_names(&self) -> HashSet<&'static str> {
        let mut window_events = HashSet::new();
        for kind in self.kinds_by_class.values().flatten() {
            match kind {
                ProjectileKind::Effect(WindowKind::Fire) => {
                    window_events.extend(["inferno_startburn", "inferno_expire"]);
                }
                ProjectileKind::Effect(WindowKind::Smoke) => {
                    window_events.extend(["smokegrenade_detonate", "smokegrenade_expired"]);
                }
                ProjectileKind::Grenade => {}
            }
        }

        window_events
    }

    pub(super) fn observe(&mut self, ctx: &Context, events: &[GameEvent]) {
        let Self {
            slots,
            kinds_by_class,
            frames,
            points,
            pawn_keys,
            ctrl_keys,
            pos_keys,
            thrower_keys,
            resolved,
        } = self;
        let mut windows = Vec::new();
        for event in events {
            let (kind, is_start) = match event.name.as_str() {
                "inferno_startburn" => (WindowKind::Fire, true),
                "inferno_expire" => (WindowKind::Fire, false),
                "smokegrenade_detonate" => (WindowKind::Smoke, true),
                "smokegrenade_expired" => (WindowKind::Smoke, false),
                _ => continue,
            };
            let id = Keys(&event.keys).i32("entityid");
            windows.push((kind, id, is_start));
        }
        let first = points.len();
        let pk = pawn_keys.get_or_insert_with(|| PawnKeys::resolve(ctx));
        let ck = ctrl_keys.get_or_insert_with(|| CtrlKeys::resolve(ctx));

        for e in slots.matching(ctx, |name| kinds_by_class.contains_key(name)) {
            if !e.active {
                continue;
            }
            let Some((&class, _)) = kinds_by_class.get_key_value(e.class_name.as_ref()) else {
                continue;
            };
            let Some(ser) = ctx.serializers().get(&e.class_name) else {
                continue;
            };
            let posk = pos_keys
                .entry(e.class_id)
                .or_insert_with(|| PositionKeys::resolve(|name| ser.resolve_field_key(name)));
            let Some((x, y, z)) = posk.world(e) else {
                continue;
            };

            let fields = *thrower_keys.entry(e.class_id).or_insert_with(|| {
                [
                    ser.resolve_field_key("m_hThrower"),
                    ser.resolve_field_key("m_hOwnerEntity"),
                ]
            });
            let entity = e.id();
            let thrower = if !resolved.contains(&entity)
                && let Some(pawn) = projectile_thrower_pawn(e, ctx.entities(), fields)
            {
                let actor = resolve_from_pawn(ctx, pawn, pk, ck);
                if actor.steamid.is_some() || actor.name.is_some() {
                    resolved.insert(entity);
                }
                Some(Box::new(actor))
            } else {
                None
            };
            points.push(Point {
                entity,
                class,
                position: (x, y, z),
                thrower,
            });
        }
        let count = points.len() - first;
        if count != 0 || !windows.is_empty() || frames.last().is_none_or(|last| last.count != 0) {
            frames.push(Frame {
                tick: ctx.tick(),
                windows,
                count,
            });
        }
    }

    pub(super) fn merge(parts: impl Iterator<Item = Self>) -> Projectiles {
        let mut history = History::default();
        for part in parts {
            let mut points = part.points.into_iter();
            for frame in part.frames {
                let batch = points.by_ref().take(frame.count);
                history.advance(frame, batch, &part.kinds_by_class);
            }
        }
        history.finish()
    }
}

impl History {
    fn advance(
        &mut self,
        frame: Frame,
        points: impl Iterator<Item = Point>,
        kinds_by_class: &HashMap<&str, Vec<ProjectileKind>>,
    ) {
        let Self {
            rows,
            throwers,
            trajectories,
            active_windows,
            window_ends,
            effect_rows,
        } = self;
        let Frame { tick, windows, .. } = frame;
        let mut closing = Vec::new();
        for (kind, id, is_start) in windows {
            if is_start {
                active_windows.insert((kind, id), tick);
            } else if let Some(&start_tick) = active_windows.get(&(kind, id)) {
                let key = WindowKey {
                    kind,
                    index: id,
                    start_tick,
                };
                window_ends.insert(key, tick);
                closing.push(key);
            }
        }
        for point in points {
            let Point {
                entity,
                class,
                position: (x, y, z),
                thrower: candidate,
            } = point;
            let kinds = &kinds_by_class[class];
            let thrower = throwers.entry(entity).or_default();
            if thrower.steamid.is_none() && thrower.name.is_none() {
                *thrower = candidate.map(|p| *p).unwrap_or_default();
            }
            for &kind in kinds {
                let start_tick = match kind {
                    ProjectileKind::Grenade => {
                        let Some(start) = trajectories.observe(entity, tick, (x, y, z)) else {
                            continue;
                        };
                        start
                    }
                    ProjectileKind::Effect(window_kind) => {
                        let slot = (window_kind, entity.index);
                        let Some(&start_tick) = active_windows.get(&slot) else {
                            continue;
                        };
                        let key = WindowKey {
                            kind: window_kind,
                            index: entity.index,
                            start_tick,
                        };
                        match effect_rows.entry(key) {
                            Entry::Occupied(entry) => {
                                let (_, row) = &mut rows[*entry.get()];
                                if row.entity != entity {
                                    // A reused slot cannot extend the old effect.
                                    active_windows.remove(&slot);
                                    continue;
                                }
                                row.end_tick = tick;
                                if row.thrower.steamid.is_none() && thrower.steamid.is_some() {
                                    row.thrower = thrower.clone();
                                }
                                continue;
                            }
                            Entry::Vacant(entry) => {
                                entry.insert(rows.len());
                            }
                        }
                        start_tick
                    }
                };

                rows.push((
                    kind,
                    TrackedRow {
                        tick,
                        entity,
                        projectile_type: grenade_type(class).unwrap_or("grenade"),
                        x,
                        y,
                        z,
                        thrower: thrower.clone(),
                        start_tick,
                        end_tick: tick,
                    },
                ));
            }
        }
        for window in closing {
            let slot = (window.kind, window.index);
            if active_windows.get(&slot) == Some(&window.start_tick) {
                active_windows.remove(&slot);
            }
        }
        trajectories.finish_tick(tick);
    }

    fn finish(self) -> Projectiles {
        let Self {
            mut rows,
            trajectories,
            window_ends,
            ..
        } = self;
        for (kind, row) in &mut rows {
            match *kind {
                ProjectileKind::Grenade => {
                    row.end_tick = trajectories.end_tick(row.entity, row.start_tick);
                }
                ProjectileKind::Effect(kind) => {
                    let key = WindowKey {
                        kind,
                        index: row.entity.index,
                        start_tick: row.start_tick,
                    };
                    if let Some(&end_tick) = window_ends.get(&key) {
                        row.end_tick = end_tick;
                    }
                }
            }
        }

        let mut out = Projectiles::default();
        for (kind, r) in rows {
            let (entity_id, entity_serial) = (r.entity.index, r.entity.serial);
            let ResolvedPlayer {
                name: thrower_name,
                steamid: thrower_steamid,
                side: thrower_side,
                ..
            } = r.thrower;
            match kind {
                ProjectileKind::Grenade => out.grenades.push(Grenade {
                    tick: r.tick,
                    thrower_name,
                    thrower_steamid,
                    thrower_side,
                    grenade_type: r.projectile_type.to_string(),
                    entity_id,
                    entity_serial,
                    x: r.x,
                    y: r.y,
                    z: r.z,
                    start_tick: r.start_tick,
                    end_tick: r.end_tick,
                }),
                ProjectileKind::Effect(WindowKind::Fire) => out.fires.push(Fire {
                    start_tick: r.start_tick,
                    end_tick: r.end_tick,
                    thrower_name,
                    thrower_steamid,
                    thrower_side,
                    fire_type: "inferno".to_string(),
                    entity_id,
                    entity_serial,
                    x: r.x,
                    y: r.y,
                    z: r.z,
                }),
                ProjectileKind::Effect(WindowKind::Smoke) => out.smokes.push(Smoke {
                    start_tick: r.start_tick,
                    end_tick: r.end_tick,
                    thrower_name,
                    thrower_steamid,
                    thrower_side,
                    entity_id,
                    entity_serial,
                    x: r.x,
                    y: r.y,
                    z: r.z,
                }),
            }
        }

        out
    }
}
