//! Combat state within a single continuous playback segment.
use super::*;

#[derive(Default)]
pub(super) struct CombatTracker {
    pub(super) segment: EventSegment,
    pawn_keys: Option<PawnKeys>,
    ctrl_keys: Option<CtrlKeys>,
    site_key: Option<Option<u64>>,
    flash_key: Option<Option<u64>>,
    shot_keys: Option<ShotKeys>,
    weapon_keys: HashMap<i32, (Option<u64>, Option<u64>)>,
    damage_weapons: Option<(WeaponResolver, Option<u64>)>,
    detonations: Vec<Detonation>,
}

impl CombatTracker {
    pub(super) fn observe(
        &mut self,
        ctx: &Context,
        events: &[GameEvent],
        selection: EventDatasetSelection,
        full_shots: bool,
        has_prior_segment: bool,
    ) {
        let Self {
            segment,
            pawn_keys,
            ctrl_keys,
            site_key,
            flash_key,
            shot_keys,
            weapon_keys,
            damage_weapons,
            detonations,
        } = self;
        segment.first_tick.get_or_insert(ctx.tick());
        let EventSegment {
            events:
                EventDatasets {
                    kills,
                    damages,
                    bomb,
                    blinds,
                    shots,
                },
            last_flash: prev_flash,
            last_weapon,
            pending_damage_weapons,
            ..
        } = segment;
        let pk = pawn_keys.get_or_insert_with(|| PawnKeys::resolve(ctx));
        let ck = ctrl_keys.get_or_insert_with(|| CtrlKeys::resolve(ctx));

        // Only simultaneous flashes compete to explain a rising edge.
        detonations.clear();
        for event in events {
            if selection.damages && event.name == "weapon_fire" {
                let keys = Keys(&event.keys);
                if let Some(fired) = keys.get("weapon")
                    && let Some(name) = variant_name(fired.strip_prefix("weapon_").unwrap_or(fired))
                    && let Some(pawn) = keys.pawn_handle("userid", "userid_pawn")
                {
                    last_weapon.insert(pawn, name);
                }
            }
            match event.name.as_str() {
                "player_death" if selection.kills => {
                    let mut kill = kill_event_fields(event);
                    fill_kill(&mut kill, event, ctx, pk, ck);
                    kills.push(kill);
                }
                "player_hurt" if selection.damages => {
                    let mut damage = damage_event_fields(event);
                    fill_damage(&mut damage, event, ctx, pk, ck);
                    let keys = Keys(&event.keys);
                    if let Some(attacker) = keys.pawn_handle("attacker", "attacker_pawn") {
                        let (resolver, handle_key) = damage_weapons.get_or_insert_with(|| {
                            let key = class_keys(ctx, PLAYER_PAWN_CLASS);
                            let handle = key("m_pWeaponServices.m_hActiveWeapon");
                            (WeaponResolver::new(ctx), handle)
                        });
                        let active = ctx
                            .entities()
                            .get_by_handle(attacker)
                            .and_then(|pawn| pawn.get_handle(*handle_key))
                            .and_then(|h| ctx.entities().get_by_handle(h))
                            .and_then(|weapon| resolver.info(weapon))
                            .map(|info| info.name);
                        if let Some(name) = active {
                            last_weapon.insert(attacker, name);
                        }
                        if let Some(&name) = last_weapon.get(&attacker) {
                            refine_damage_weapon(&mut damage.weapon, name);
                        } else if has_prior_segment
                            && damage_weapon_variant(&damage.weapon).is_some()
                        {
                            pending_damage_weapons.push((damages.len(), attacker));
                        }
                    }
                    damages.push(damage);
                }
                "flashbang_detonate" if selection.blinds => {
                    let keys = Keys(&event.keys);
                    detonations.push(Detonation {
                        thrower_user_id: keys.i32("userid"),
                        thrower_pawn: keys.i64("userid_pawn"),
                        x: keys.f32("x"),
                        y: keys.f32("y"),
                        z: keys.f32("z"),
                    });
                }
                "weapon_fire" if selection.shots => {
                    let mut shot = Shot {
                        tick: event.tick,
                        weapon: Keys(&event.keys).string("weapon"),
                        ..Default::default()
                    };
                    if full_shots {
                        let sk = shot_keys.get_or_insert_with(|| ShotKeys::resolve(ctx));
                        fill_shot(&mut shot, event, ctx, pk, ck, sk, weapon_keys);
                    } else {
                        fill_stats_shot(&mut shot, event, ctx, pk, ck);
                    }
                    shots.push(shot);
                }
                _ => {
                    if selection.bomb
                        && let Some((_, label)) =
                            BOMB_EVENTS.iter().find(|(name, _)| *name == event.name)
                    {
                        let sk = *site_key.get_or_insert_with(|| {
                            class_keys(ctx, PLANTED_C4_CLASS)("m_nBombSite")
                        });
                        let mut row = BombEvent {
                            tick: event.tick,
                            event: (*label).to_string(),
                            ..Default::default()
                        };
                        fill_bomb(&mut row, event, ctx, pk, ck, bomb_site(ctx, sk));
                        bomb.push(row);
                    }
                }
            }
        }

        if selection.blinds {
            // Blinds are found from a per-tick rising edge, so this runs every tick.
            let fk = *flash_key
                .get_or_insert_with(|| class_keys(ctx, PLAYER_PAWN_CLASS)("m_flFlashDuration"));
            detect_blinds(ctx, detonations, prev_flash, fk, pk, ck, blinds);
        }
    }
}
