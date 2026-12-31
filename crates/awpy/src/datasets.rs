//! Higher-level, structured datasets built on top of the raw parser.
//!
//! These turn the low-level event and entity streams into the tables analysts
//! usually want:
//!
//! - [`Parser::rounds`] — one row per round, reconstructed from the
//!   `CCSGameRules` entity state (start / freeze-end / end ticks, winning side,
//!   and end reason). This is robust to demos that do not emit `round_start` /
//!   `round_end` game events (many competitive CS2 demos don't).
//! - [`Parser::kills`] / [`Parser::damages`] — one row per `player_death` /
//!   `player_hurt` event, with each participant resolved to a Steam id, name,
//!   side, and world position.
//! - [`Parser::bomb`] — bomb actions (pickup / drop / plant / defuse).
//! - [`Parser::grenades`] — thrown-grenade trajectories.
//! - [`Parser::fires`] / [`Parser::smokes`] — active infernos / smoke clouds.
//! - [`Parser::shots`] — `weapon_fire` events with shooter and weapon state.
//! - [`Parser::players`] — the roster (Steam id, name, last observed side).
//! - [`Parser::snapshot`] / [`Parser::snapshots_query`] — per-player game state
//!   (position, velocity, eye angles, health, armor, and economy: equipment value,
//!   primary / secondary weapon, grenade counts, and inventory) at a tick or
//!   over a tick range.
//! - [`Parser::blinds`] — flash events (who was blinded, by whom, for how long),
//!   reconstructed from pawn flash state and `flashbang_detonate`.
//! - [`Parser::chat`] — chat messages, decoded from `SayText` user messages.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};

use crate::demo::{Context, GameEvent, Parser};
use crate::entity::{
    ENTITY_HANDLE_INDEX_MASK, Entity, EntityChangeKind, EntityContainer, EntityId, StringTable,
};
use crate::error::Result;
use crate::hitgroups::hitgroup_name;
use crate::position::cell_to_world;
use crate::round_end_reasons::round_end_reason_name;
use crate::teams::{sides_flipped, team_name};
use crate::weapons::{
    VARIANT_CLASSES, VARIANT_FIELDS, WeaponResolver, WeaponSlot, damage_weapon_variant,
    grenade_projectile_classes, grenade_type, refine_damage_weapon, variant_name, weapon_classes,
};

// Resolve optional network fields once per serializer. Mixed groups also carry
// explicitly computed values such as position keys or inventory slots.
macro_rules! field_keys {
    (@paths [] $list:tt) => {};
    (@paths [$name:ident] $list:tt) => {pub(super) const $name: &[&str] = &$list;};
    ($(#[$attr:meta])* $name:ident($($arg:ident: $arg_ty:ty),+) {
        $(paths $paths:ident;)?
        let $key:ident = $lookup:expr;
        $($field:ident => $path:literal,)+
    } $(with { $($(#[$doc:meta])* $extra:ident: $ty:ty = $value:expr,)+ })?) => {
        $(#[$attr])*
        struct $name {
            $($field: Option<u64>,)+
            $($($(#[$doc])* $extra: $ty,)+)?
        }

        field_keys!(@paths [$($paths)?] [$($path,)+]);
        impl $name {
            fn resolve($($arg: $arg_ty),+) -> Self {
                let $key = $lookup;
                Self {
                    $($field: $key($path),)+
                    $($($extra: $value,)+)?
                }
            }
        }
    };
}

mod batch;
mod combat;
mod items;
mod projectiles;

use batch::EconomyPlayer;
pub use batch::{DatasetSelection, Datasets, MatchEconomy};
use combat::CombatTracker;

/// User-id sentinel meaning "no such player" (e.g. no assister).
const NO_USER_ID: i32 = 65535;

/// Maximum player health / armor, used to clamp reconstructed pre-hit values.
const MAX_HEALTH: i32 = 100;
const MAX_ARMOR: i32 = 100;

/// The game-rules entity whose state drives [`Parser::rounds`].
const GAME_RULES_CLASS: &str = "CCSGameRulesProxy";

/// Upper bound on inventory slots read from a pawn's loadout vector, capping the
/// networked element count defensively. A real loadout never approaches this.
const MAX_INVENTORY: usize = 64;

/// `m_fFlags` bit set while the player is standing on the ground (Source
/// `FL_ONGROUND`); cleared when airborne.
const FL_ONGROUND: u32 = 1;

/// Team round-start equipment value below which the team is playing an "eco".
const BUY_ECO_MAX: i32 = 5_000;
/// Team round-start equipment value at or above which it is a "full" buy.
const BUY_FULL_MIN: i32 = 20_000;

/// Classify a team's total round-start equipment value into a buy type:
/// `"eco"` (saving), `"force"` (partial buy), or `"full"`. Pistol rounds are
/// labelled `"pistol"` by the caller, ahead of any value classification.
fn buy_type(team_equipment: i32) -> &'static str {
    if team_equipment < BUY_ECO_MAX {
        "eco"
    } else if team_equipment < BUY_FULL_MIN {
        "force"
    } else {
        "full"
    }
}

/// Upper bound on a single purchase's money cost. A larger drop is a money
/// reset (match start / halftime), not a buy — no single loadout costs this much.
const MAX_PURCHASE_COST: i32 = 6500;

/// Free default-loadout items that can never be purchased (the side pistols and
/// the bomb). Their round-start grant coincides with a money reset, so without
/// this they would masquerade as buys.
const FREE_DEFAULT_ITEMS: &[&str] = &["glock", "usp_silencer", "hkp2000", "c4"];

/// A pawn's `m_flFlashDuration` must exceed this (in seconds) to count as a
/// blind — filters out negligible flashes and float noise near zero.
const FLASH_MIN_DURATION: f32 = 0.1;
/// A rising edge of at least this many seconds marks a *new* blind, so a
/// re-flash mid-blind is caught while the (non-increasing) decay of an existing
/// flash is not.
const FLASH_EDGE_MARGIN: f32 = 0.05;

/// Player pawn entity — carries position, side, and a handle to the controller.
const PLAYER_PAWN_CLASS: &str = "CCSPlayerPawn";
/// Player controller entity — carries the persistent Steam id and name.
const PLAYER_CONTROLLER_CLASS: &str = "CCSPlayerController";
/// Team entity — one per team number, carrying the organization ("clan") name.
const TEAM_CLASS: &str = "CCSTeam";
/// Planted-bomb entity — carries the bomb-site index while the bomb is down.
const PLANTED_C4_CLASS: &str = "CPlantedC4";

/// Burning-inferno entity (molotov / incendiary), tracked by [`Parser::fires`].
const INFERNO_CLASS: &str = "CInferno";
/// Smoke-cloud projectile entity, tracked by [`Parser::smokes`].
const SMOKE_CLASS: &str = "CSmokeGrenadeProjectile";

/// `(game event, dataset label)` for the [`Parser::bomb`] dataset.
const BOMB_EVENTS: &[(&str, &str)] = &[
    ("bomb_pickup", "pickup"),
    ("bomb_dropped", "drop"),
    ("bomb_beginplant", "start_plant"),
    ("bomb_abortplant", "interrupt_plant"),
    ("bomb_planted", "finish_plant"),
    ("bomb_defused", "defuse"),
];

/// Dotted field-path prefix for a pawn's networked world position.
const ORIGIN_PATH: &str = "CBodyComponent.m_skeletonInstance.m_vecOrigin";
const VELOCITY_PATHS: [&str; 3] = [
    "m_vecVelocity.m_vecX",
    "m_vecVelocity.m_vecY",
    "m_vecVelocity.m_vecZ",
];

/// A small view over a game event's `(key, value)` pairs with typed getters.
///
/// Values arrive as strings from the Source 1 legacy game-event decoding;
/// missing keys and unparseable values fall back to the type's default.
struct Keys<'a>(&'a [(String, String)]);

/// Convert a legacy event handle to the networked `CHandle` layout.
///
/// Events use 15 index bits and 10 serial bits; the upper seven bits are not
/// part of the serial. Values can arrive as signed 32-bit integers.
fn event_entity_handle(value: i64) -> Option<u32> {
    let raw = u32::try_from(value).ok().or_else(|| {
        i32::try_from(value)
            .ok()
            .map(|signed| u32::from_ne_bytes(signed.to_ne_bytes()))
    })?;
    let index = raw & 0x7fff;
    if index > ENTITY_HANDLE_INDEX_MASK {
        return None;
    }
    let serial = (raw >> 15) & 0x3ff;
    Some(index | (serial << ENTITY_HANDLE_INDEX_MASK.count_ones()))
}

impl<'a> Keys<'a> {
    fn get(&self, key: &str) -> Option<&'a str> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn pawn_handle(&self, user_key: &str, pawn_key: &str) -> Option<u32> {
        if self.i32(user_key) == NO_USER_ID {
            return None;
        }
        event_entity_handle(self.get(pawn_key)?.parse().ok()?)
    }

    fn i32(&self, key: &str) -> i32 {
        self.get(key).and_then(|s| s.parse().ok()).unwrap_or(0)
    }

    fn i64(&self, key: &str) -> i64 {
        self.get(key).and_then(|s| s.parse().ok()).unwrap_or(0)
    }

    fn f32(&self, key: &str) -> Option<f32> {
        self.get(key).and_then(|s| s.parse().ok())
    }

    fn bool(&self, key: &str) -> bool {
        self.get(key) == Some("true")
    }

    fn string(&self, key: &str) -> String {
        self.get(key).unwrap_or_default().to_string()
    }
}

/// A single round, reconstructed from `CCSGameRules` state transitions.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Round {
    /// 1-indexed round number (the value of `m_totalRoundsPlayed` at round end).
    pub round_num: i32,
    /// Tick the round's freeze time began (`None` if not observed, e.g. a demo
    /// that starts mid-round).
    pub start_tick: Option<i32>,
    /// Tick freeze time ended and play began (`None` if not observed).
    pub freeze_end_tick: Option<i32>,
    /// Tick the round was decided (a winner was set).
    pub end_tick: i32,
    /// Tick the round *officially* ended — the post-round period after the
    /// winner is decided, taken as the start of the next round's freeze time.
    /// `None` for the final round (no next round follows).
    pub official_end_tick: Option<i32>,
    /// Winning team number (2 = terrorist, 3 = counter-terrorist).
    pub winner: i32,
    /// Winning side name (see [`team_name`]).
    pub winner_side: String,
    /// Raw round-end reason code (`RoundEndReason_t`).
    pub reason: i32,
    /// Human-readable round-end reason (see [`round_end_reason_name`]).
    pub reason_name: String,
    /// Whether this is a knife round — a side-decider round in which every kill
    /// is a melee (knife) kill, with no firearm or grenade kills. These do not
    /// count toward the score and are excluded from [`Parser::player_stats`] by
    /// default.
    pub is_knife_round: bool,
}

impl Round {
    /// The round's first known tick: freeze start, else freeze end, else end.
    pub(crate) fn live_start(&self) -> i32 {
        self.start_tick
            .or(self.freeze_end_tick)
            .unwrap_or(self.end_tick)
    }
}

/// Flag knife rounds in place: a round with at least one kill, all of them
/// melee (knife / bayonet), and none from a firearm or grenade. `kills` yields
/// `(tick, weapon)`; kills before the first round are warmup and ignored.
fn mark_knife_rounds<'a>(rounds: &mut [Round], kills: impl IntoIterator<Item = (i32, &'a str)>) {
    let starts: Vec<i32> = rounds.iter().map(Round::live_start).collect();
    // Per round: (knife kills, firearm/grenade kills).
    let mut tally = vec![(0u32, 0u32); rounds.len()];
    for (tick, weapon) in kills {
        let Some(round) = starts
            .partition_point(|&start| start <= tick)
            .checked_sub(1)
        else {
            continue;
        };
        if weapon.contains("knife") || weapon.contains("bayonet") {
            tally[round].0 += 1;
        } else if weapon != "world" && !weapon.is_empty() {
            tally[round].1 += 1;
        }
    }
    for (round, (knife, firearm)) in rounds.iter_mut().zip(tally) {
        round.is_knife_round = knife > 0 && firearm == 0;
    }
}

/// A single kill, from a `player_death` game event, enriched with each resolved
/// participant — Steam id, name, side, and world position `(x, y, z)` at the
/// kill tick — for the attacker, victim, and assister.
///
/// A participant's fields are all `None` when that participant is absent (no
/// assister) or could not be resolved from entity state (e.g. a world kill).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Kill {
    pub tick: i32,

    pub attacker_entity_id: Option<i32>,
    pub attacker_entity_serial: Option<u32>,
    pub attacker_steamid: Option<u64>,
    pub attacker_name: Option<String>,
    pub attacker_side: Option<String>,
    pub attacker_x: Option<f32>,
    pub attacker_y: Option<f32>,
    pub attacker_z: Option<f32>,

    pub victim_entity_id: Option<i32>,
    pub victim_entity_serial: Option<u32>,
    pub victim_steamid: Option<u64>,
    pub victim_name: Option<String>,
    pub victim_side: Option<String>,
    pub victim_x: Option<f32>,
    pub victim_y: Option<f32>,
    pub victim_z: Option<f32>,

    pub assister_entity_id: Option<i32>,
    pub assister_entity_serial: Option<u32>,
    pub assister_steamid: Option<u64>,
    pub assister_name: Option<String>,
    pub assister_side: Option<String>,
    pub assister_x: Option<f32>,
    pub assister_y: Option<f32>,
    pub assister_z: Option<f32>,

    pub weapon: String,
    pub headshot: bool,
    /// True if the game recorded a flash assist on this kill.
    pub assist_flash: bool,
    pub dominated: i32,
    pub noscope: bool,
    pub penetrated: i32,
    pub revenge: i32,
    pub thrusmoke: bool,
    pub hitgroup: i32,
    pub hitgroup_name: String,

    /// True if [`trade_flags`] matches this revenge kill to a teammate's death.
    pub is_trade: bool,
    /// Tick of the teammate's death that this kill trades.
    pub traded_death_tick: Option<i32>,
    /// Steam ID of the teammate who died in the matched kill.
    pub traded_steamid: Option<u64>,
    /// True if a teammate traded this victim. See
    /// [`PlayerStats::traded_deaths`](crate::stats::PlayerStats::traded_deaths).
    pub victim_traded: bool,
}

/// Default trade window in seconds — how long after a death a teammate's
/// revenge kill still counts as a trade.
pub const TRADE_SECONDS: f32 = 5.25;

/// The [`TRADE_SECONDS`] window in ticks at `tickrate`.
pub(crate) fn trade_ticks(tickrate: f32) -> i32 {
    (TRADE_SECONDS * tickrate).round() as i32
}

/// Return `(is_trade, victim_traded)` for each kill in input order.
///
/// A revenge kill matches the earliest eligible teammate death on an earlier
/// tick within `trade_ticks`. Each death can have one match. Input order
/// determines priority for deaths on the same tick. A kill can have both flags.
pub fn trade_flags(kills: &[Kill], trade_ticks: i32) -> Vec<(bool, bool)> {
    let mut flags = vec![(false, false); kills.len()];
    for (death, revenge) in trade_pairs(kills, trade_ticks) {
        flags[death].1 = true;
        flags[revenge].0 = true;
    }
    flags
}

/// Return matched (death, revenge) indices in the original kill slice.
fn trade_pairs(kills: &[Kill], trade_ticks: i32) -> Vec<(usize, usize)> {
    let mut pairs = Vec::new();
    let mut used = vec![false; kills.len()];
    // Indices in tick order, so the window scan can stop at the first kill past
    // the window instead of walking the whole match.
    let mut order: Vec<usize> = (0..kills.len()).collect();
    order.sort_by_key(|&i| kills[i].tick);

    for (pos, &i) in order.iter().enumerate() {
        let death = &kills[i];
        // The killer, who a teammate of the victim must kill for this to trade.
        let Some(killer) = death.attacker_steamid else {
            continue;
        };
        let Some(victim_side) = &death.victim_side else {
            continue;
        };
        for &j in &order[pos + 1..] {
            let revenge = &kills[j];
            if revenge.tick - death.tick > trade_ticks {
                break;
            }
            // Deaths are visited oldest first; do not reuse their revenge kill.
            if !used[j]
                && revenge.tick > death.tick
                && revenge.victim_steamid == Some(killer)
                && revenge.attacker_side.as_ref() == Some(victim_side)
            {
                used[j] = true;
                pairs.push((i, j));
                break;
            }
        }
    }
    pairs
}

/// A single damage instance, from a `player_hurt` game event, enriched with the
/// resolved attacker and victim (Steam id, name, side, world position) and the
/// victim's health/armor before and after the hit.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Damage {
    pub tick: i32,

    pub attacker_entity_id: Option<i32>,
    pub attacker_entity_serial: Option<u32>,
    pub attacker_steamid: Option<u64>,
    pub attacker_name: Option<String>,
    pub attacker_side: Option<String>,
    pub attacker_x: Option<f32>,
    pub attacker_y: Option<f32>,
    pub attacker_z: Option<f32>,

    pub victim_entity_id: Option<i32>,
    pub victim_entity_serial: Option<u32>,
    pub victim_steamid: Option<u64>,
    pub victim_name: Option<String>,
    pub victim_side: Option<String>,
    pub victim_x: Option<f32>,
    pub victim_y: Option<f32>,
    pub victim_z: Option<f32>,

    pub weapon: String,
    pub dmg_health: i32,
    pub dmg_armor: i32,
    pub hitgroup: i32,
    pub hitgroup_name: String,
    /// Estimated pre-hit health (`health_post + dmg_health`, capped at 100).
    /// This is not recorded pre-hit health; do not use it to cap successive hits.
    pub health_pre: i32,
    /// Victim health after the hit (the event's `health`).
    pub health_post: i32,
    /// Victim armor before the hit (`armor_post + dmg_armor`).
    pub armor_pre: i32,
    /// Victim armor after the hit (the event's `armor`).
    pub armor_post: i32,
}

/// Build a [`Damage`] from a `player_hurt` event's own fields, leaving the
/// resolved-player fields at their defaults (filled in later from entities).
fn damage_event_fields(e: &GameEvent) -> Damage {
    let k = Keys(&e.keys);
    let hitgroup = k.i32("hitgroup");
    let dmg_health = k.i32("dmg_health");
    let dmg_armor = k.i32("dmg_armor");
    let health_post = k.i32("health");
    let armor_post = k.i32("armor");
    Damage {
        tick: e.tick,
        weapon: k.string("weapon"),
        dmg_health,
        dmg_armor,
        hitgroup,
        hitgroup_name: hitgroup_name(i64::from(hitgroup)).to_string(),
        health_post,
        // `dmg_health` is the raw, uncapped damage and can exceed the victim's
        // health (a lethal overkill hit), so clamp the reconstructed pre-health
        // to the 100 HP / armor maximum.
        health_pre: (health_post + dmg_health).min(MAX_HEALTH),
        armor_post,
        armor_pre: (armor_post + dmg_armor).min(MAX_ARMOR),
        ..Default::default()
    }
}

/// A single bomb action (pickup / drop / plant / defuse), with the acting
/// player and their position. See [`Parser::bomb`].
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct BombEvent {
    pub tick: i32,
    /// One of `pickup`, `drop`, `start_plant`, `interrupt_plant`,
    /// `finish_plant`, `defuse`.
    pub event: String,
    pub entity_id: Option<i32>,
    pub entity_serial: Option<u32>,
    pub steamid: Option<u64>,
    pub name: Option<String>,
    /// `A` / `B` while a bomb is planted (from `CPlantedC4.m_nBombSite`); `None`
    /// for pre-plant actions.
    pub bombsite: Option<String>,
    pub x: Option<f32>,
    pub y: Option<f32>,
    pub z: Option<f32>,
}

/// One position sample of a thrown grenade. See [`Parser::grenades`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct Grenade {
    pub tick: i32,
    pub thrower_name: Option<String>,
    pub thrower_steamid: Option<u64>,
    pub thrower_side: Option<String>,
    #[serde(rename = "type")]
    pub grenade_type: String,
    pub entity_id: i32,
    pub entity_serial: u32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
    /// First tick of this observed trajectory.
    pub start_tick: i32,
    /// Last observed tick of this trajectory, including stationary ticks.
    pub end_tick: i32,
}

/// A single burning inferno (molotov / incendiary): one row per fire, with its
/// landing position, thrower, and burn window `[start_tick, end_tick]`. See
/// [`Parser::fires`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct Fire {
    pub start_tick: i32,
    pub end_tick: i32,
    pub thrower_name: Option<String>,
    pub thrower_steamid: Option<u64>,
    pub thrower_side: Option<String>,
    #[serde(rename = "type")]
    pub fire_type: String,
    pub entity_id: i32,
    pub entity_serial: u32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

/// A single deployed smoke cloud: one row per smoke, with its position, thrower,
/// and active window `[start_tick, end_tick]`. See [`Parser::smokes`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct Smoke {
    pub start_tick: i32,
    pub end_tick: i32,
    pub thrower_name: Option<String>,
    pub thrower_steamid: Option<u64>,
    pub thrower_side: Option<String>,
    pub entity_id: i32,
    pub entity_serial: u32,
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

/// One legacy game event with participants resolved from completed-tick state.
/// See [`Parser::events_with_players`].
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PlayerEvent {
    pub tick: i32,
    pub name: String,
    /// Raw key/value pairs in descriptor order, as in [`GameEvent::keys`].
    pub keys: Vec<(String, String)>,
    /// Resolved participants, in [`EVENT_PLAYER_ROLES`] order. Roles the event
    /// does not carry, or that name nobody, are left out.
    pub players: Vec<EventPlayer>,
}

/// A [`PlayerEvent`] participant's identity, position, and view angles at the
/// end of the event tick. Unavailable fields are `None`.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct EventPlayer {
    /// The event key this participant came from (see [`EVENT_PLAYER_ROLES`]).
    pub role: &'static str,
    pub steamid: Option<u64>,
    pub name: Option<String>,
    pub side: Option<String>,
    pub x: Option<f32>,
    pub y: Option<f32>,
    pub z: Option<f32>,
    pub pitch: Option<f32>,
    pub yaw: Option<f32>,
}

/// Event keys that name a player and are resolved by
/// [`Parser::events_with_players`].
pub const EVENT_PLAYER_ROLES: [&str; 3] = ["userid", "attacker", "assister"];

/// A single shot fired (`weapon_fire` game event), with the shooter's state and
/// active-weapon state at the shot tick. See [`Parser::shots`].
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Shot {
    pub tick: i32,
    pub entity_id: Option<i32>,
    pub entity_serial: Option<u32>,
    pub steamid: Option<u64>,
    pub name: Option<String>,
    pub side: Option<String>,
    pub x: Option<f32>,
    pub y: Option<f32>,
    pub z: Option<f32>,
    pub pitch: Option<f32>,
    pub yaw: Option<f32>,
    pub weapon: String,
    pub scoped: Option<bool>,
    /// Networked accuracy penalty of the active weapon (a proxy for inaccuracy;
    /// CS2 does not network the fully-computed inaccuracy).
    pub inaccuracy: Option<f32>,
    pub num_bullets_remaining: Option<i32>,
}

/// Internal per-tick sample used by the projectile-tracking datasets.
struct TrackedRow {
    tick: i32,
    entity: EntityId,
    projectile_type: &'static str,
    x: f32,
    y: f32,
    z: f32,
    thrower: ResolvedPlayer,
    start_tick: i32,
    end_tick: i32,
}

/// Identifies an effect opened by a detonation or burn event.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct WindowKey {
    kind: WindowKind,
    index: i32,
    start_tick: i32,
}

#[derive(Clone, Copy)]
enum ProjectileKind {
    Grenade,
    Effect(WindowKind),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum WindowKind {
    Fire,
    Smoke,
}

/// Define a dataset selection and its operations from the same field list.
macro_rules! dataset_selection {
    ($(#[$attr:meta])* $name:ident { $($field:ident),+ $(,)? }) => {
        $(#[$attr])*
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
        pub struct $name { $(pub $field: bool,)+ }

        impl $name {
            pub const ALL: Self = Self { $($field: true,)+ };

            $(
                fn $field() -> Self {
                    Self { $field: true, ..Self::default() }
                }
            )+

            #[must_use]
            pub const fn union(self, other: Self) -> Self {
                Self { $($field: self.$field || other.$field,)+ }
            }

            const fn any(self) -> bool {
                false $(|| self.$field)+
            }
        }
    };
}

dataset_selection! {
    /// Select which projectile datasets a parser pass should collect.
    ProjectileSelection { grenades, fires, smokes }
}

/// The selected projectile datasets collected by [`Parser::projectiles_selected`].
#[derive(Default)]
pub struct Projectiles {
    pub grenades: Vec<Grenade>,
    pub fires: Vec<Fire>,
    pub smokes: Vec<Smoke>,
}

/// Track each stretch of observed grenade positions separately.
#[derive(Default)]
struct TrajectoryTracker {
    active: HashMap<EntityId, ActiveTrajectory>,
    ends: HashMap<(EntityId, i32), i32>,
}

struct ActiveTrajectory {
    start_tick: i32,
    position: Option<(f32, f32, f32)>,
}

impl TrajectoryTracker {
    /// Return the start tick when this observation needs a new position sample.
    fn observe(&mut self, entity: EntityId, tick: i32, position: (f32, f32, f32)) -> Option<i32> {
        let active = self.active.entry(entity).or_insert(ActiveTrajectory {
            start_tick: tick,
            position: None,
        });
        self.ends.insert((entity, active.start_tick), tick);
        (active.position.replace(position) != Some(position)).then_some(active.start_tick)
    }

    fn finish_tick(&mut self, tick: i32) {
        // An entity can leave view and later return with the same serial.
        self.active
            .retain(|&entity, trajectory| self.ends[&(entity, trajectory.start_tick)] == tick);
    }

    fn end_tick(&self, entity: EntityId, start_tick: i32) -> i32 {
        self.ends[&(entity, start_tick)]
    }
}

/// A player resolved from entity state at a given tick. All fields are `None`
/// when the participant is absent or could not be resolved.
#[derive(Default, Clone)]
struct ResolvedPlayer {
    steamid: Option<u64>,
    name: Option<String>,
    side: Option<String>,
    x: Option<f32>,
    y: Option<f32>,
    z: Option<f32>,
}

/// Move one participant into the flat fields shared by kills, damage, and blinds.
macro_rules! assign_player {
    ($row:expr, attacker, $id:expr, $player:expr) => {
        assign_player!(@fields $row, $id, $player;
            attacker_entity_id, attacker_entity_serial, attacker_steamid,
            attacker_name, attacker_side, attacker_x, attacker_y, attacker_z)
    };
    ($row:expr, victim, $id:expr, $player:expr) => {
        assign_player!(@fields $row, $id, $player;
            victim_entity_id, victim_entity_serial, victim_steamid,
            victim_name, victim_side, victim_x, victim_y, victim_z)
    };
    ($row:expr, assister, $id:expr, $player:expr) => {
        assign_player!(@fields $row, $id, $player;
            assister_entity_id, assister_entity_serial, assister_steamid,
            assister_name, assister_side, assister_x, assister_y, assister_z)
    };
    (@fields $row:expr, $id:expr, $player:expr;
        $index:ident, $serial:ident, $steamid:ident, $name:ident, $side:ident,
        $x:ident, $y:ident, $z:ident) => {{
        let row = &mut *$row;
        let player = $player;
        assign_entity_id($id, &mut row.$index, &mut row.$serial);
        row.$steamid = player.steamid;
        row.$name = player.name;
        row.$side = player.side;
        row.$x = player.x;
        row.$y = player.y;
        row.$z = player.z;
    }};
}

/// Build a [`Kill`] from a `player_death` event's own fields, leaving the
/// resolved-player fields at their defaults (filled in later from entities).
fn kill_event_fields(e: &GameEvent) -> Kill {
    let k = Keys(&e.keys);
    let hitgroup = k.i32("hitgroup");
    Kill {
        tick: e.tick,
        weapon: k.string("weapon"),
        headshot: k.bool("headshot"),
        assist_flash: k.bool("assistedflash"),
        dominated: k.i32("dominated"),
        noscope: k.bool("noscope"),
        penetrated: k.i32("penetrated"),
        revenge: k.i32("revenge"),
        thrusmoke: k.bool("thrusmoke"),
        hitgroup,
        hitgroup_name: hitgroup_name(i64::from(hitgroup)).to_string(),
        ..Default::default()
    }
}

/// Resolve field keys on one class's serializer. Every key is `None` when the
/// class is absent.
fn class_keys<'a>(ctx: &'a Context, class: &str) -> impl Fn(&str) -> Option<u64> + 'a {
    let ser = ctx.serializers().get(class);
    move |name| ser.and_then(|s| s.resolve_field_key(name))
}

/// Cell + in-cell-offset field keys for an entity's networked world position
/// (any entity with the standard body-component scene node — pawns, grenade
/// projectiles, infernos). Resolved once per serializer.
#[derive(Default)]
struct PositionKeys {
    cell: [Option<u64>; 3],
    offset: [Option<u64>; 3],
}

impl PositionKeys {
    fn resolve(key: impl Fn(&str) -> Option<u64>) -> Self {
        let axes = |names: [&str; 3]| names.map(|axis| key(&format!("{ORIGIN_PATH}.{axis}")));
        Self {
            cell: axes(["m_cellX", "m_cellY", "m_cellZ"]),
            offset: axes(["m_vecX", "m_vecY", "m_vecZ"]),
        }
    }

    /// World position `(x, y, z)`, or `None` if the entity has no origin set.
    fn world(&self, e: &Entity) -> Option<(f32, f32, f32)> {
        if !self.offset[0].is_some_and(|k| e.fields.contains_key(&k)) {
            return None;
        }
        let coord = |axis: usize| {
            let cell = i32::try_from(e.get_i64(self.cell[axis])).ok()?;
            Some(cell_to_world(cell, e.get_f32(self.offset[axis])))
        };
        Some((coord(0)?, coord(1)?, coord(2)?))
    }
}

field_keys! {
    /// Field keys on the `CCSPlayerPawn` serializer, resolved once.
    #[derive(Default)]
    PawnKeys(ctx: &Context) {
        paths PAWN_FIELDS;
        let key = class_keys(ctx, PLAYER_PAWN_CLASS);
        team => "m_iTeamNum",
        controller => "m_hController",
        original_controller => "m_hOriginalController",
    } with {
        position: PositionKeys = PositionKeys::resolve(&key),
    }
}

impl PawnKeys {
    fn controller<'a>(&self, pawn: &Entity, entities: &'a EntityContainer) -> Option<&'a Entity> {
        // Dead pawns can lose m_hController while events still refer to them.
        // Preserve serial validation and prefer the current controller.
        [self.controller, self.original_controller]
            .into_iter()
            .filter_map(|key| pawn.get_handle(key))
            .filter_map(|handle| entities.get_by_handle(handle))
            .find(|entity| entity.class_name.as_ref() == PLAYER_CONTROLLER_CLASS)
    }
}

field_keys! {
    /// Field keys on the `CCSPlayerController` serializer, resolved once.
    #[derive(Default)]
    CtrlKeys(ctx: &Context) {
        paths CTRL_FIELDS;
        let key = class_keys(ctx, PLAYER_CONTROLLER_CLASS);
        steamid => "m_steamID",
        name => "m_iszPlayerName",
        money => "m_pInGameMoneyServices.m_iAccount",
        player_pawn => "m_hPlayerPawn",
        team => "m_iTeamNum",
    }
}

/// Fill the snapshot identity from the current controller or the pawn's owner.
fn fill_snapshot_identity<'a>(
    state: &mut PlayerState,
    pawn: &Entity,
    entities: &'a EntityContainer,
    pk: &PawnKeys,
    ck: &CtrlKeys,
    owners: &mut Option<HashMap<EntityId, &'a Entity>>,
) {
    let controller = |key| {
        pawn.get_handle(key)
            .and_then(|handle| entities.get_by_handle(handle))
            .filter(|entity| entity.class_name.as_ref() == PLAYER_CONTROLLER_CLASS)
    };
    let owned_pawn = |controller: &Entity| {
        controller
            .get_handle(ck.player_pawn)
            .and_then(|handle| entities.get_by_handle(handle))
    };
    let controller = controller(pk.controller)
        .or_else(|| {
            // Dead pawns can lose their current handle. An original controller
            // is only a match if it still points back to this pawn.
            controller(pk.original_controller).filter(|controller| {
                controller.active && owned_pawn(controller).is_some_and(|e| e.id() == pawn.id())
            })
        })
        .or_else(|| {
            // Build the reverse index once per tick, only if both handles fail.
            owners
                .get_or_insert_with(|| {
                    entities
                        .iter()
                        .filter(|(_, e)| {
                            e.active && e.class_name.as_ref() == PLAYER_CONTROLLER_CLASS
                        })
                        .filter_map(|(_, controller)| {
                            Some((owned_pawn(controller)?.id(), controller))
                        })
                        .collect()
                })
                .get(&pawn.id())
                .copied()
        });
    if let Some(controller) = controller {
        let team = controller.get_i64(ck.team);
        if team > 0 {
            state.side = Some(team_name(team));
        }
        state.steamid = controller.get_u64(ck.steamid);
        state.name = controller.get_string(ck.name);
        state.money = i32::try_from(controller.get_i64(ck.money)).unwrap_or_default();
    }
}

/// Walk a pawn's `m_hMyWeapons` handles and fill the loadout fields of a
/// [`PlayerState`]: the primary / secondary weapon, per-type grenade counts,
/// and the full comma-separated inventory string (in slot order).
fn fill_loadout(
    ctx: &Context,
    pawn: &Entity,
    weapon_keys: &[Option<u64>],
    resolver: &WeaponResolver,
    state: &mut PlayerState,
) {
    // Build the comma-joined inventory directly, without an intermediate Vec.
    let mut inventory = String::new();
    for &wkey in weapon_keys {
        let Some(weapon) = pawn
            .get_handle(wkey)
            .and_then(|h| ctx.entities().get_by_handle(h))
        else {
            continue;
        };
        let Some(info) = resolver.info(weapon) else {
            continue;
        };
        if !inventory.is_empty() {
            inventory.push(',');
        }
        inventory.push_str(info.name);
        match info.slot {
            WeaponSlot::Primary => state.primary_weapon = Some(info.name),
            WeaponSlot::Secondary => state.secondary_weapon = Some(info.name),
            WeaponSlot::Grenade => match info.name {
                "hegrenade" => state.he_grenades += 1,
                "flashbang" => state.flashbangs += 1,
                "smokegrenade" => state.smoke_grenades += 1,
                "molotov" | "incendiary" => state.fire_grenades += 1,
                "decoy" => state.decoy_grenades += 1,
                _ => {}
            },
            WeaponSlot::C4 => state.has_bomb = true,
            WeaponSlot::Melee | WeaponSlot::Equipment => {}
        }
    }
    state.inventory = inventory;
}

field_keys! {
    /// Reload field keys for one weapon class.
    ReloadKeys(serializer: &crate::entity::Serializer) {
        paths RELOAD_FIELDS;
        let key = |name: &str| serializer.resolve_field_key(name);
        reloading => "m_bInReload",
        stealthy => "m_bStealthy",
    }
}

impl ReloadKeys {
    fn read(&self, weapon: &Entity) -> (Option<bool>, Option<bool>) {
        if !weapon.active {
            return (Some(false), Some(false));
        }
        // Keyframes can omit a field at its default value. A missing schema
        // field is unknown; an omitted Boolean value defaults to false.
        let read = |key: Option<u64>| {
            key.and_then(|key| {
                weapon
                    .try_get::<bool>(Some(key))
                    .ok()
                    .map(|value| value.unwrap_or(false))
            })
        };
        let reloading = read(self.reloading);
        let stealthy = read(self.stealthy);
        let silent = reloading
            .zip(stealthy)
            .map(|(reload, stealth)| reload && stealth);
        (reloading, silent)
    }
}

field_keys! {
    /// Field keys read for every [`PlayerState`], resolved once per pass. Resolving
    /// them per tick — especially the up-to-64 inventory-slot handles, each built
    /// with `format!` — costs far more than reading them, and a snapshot pass reads
    /// them on every tick.
    SnapshotKeys(ctx: &Context) {
        paths SNAPSHOT_FIELDS;
        let key = class_keys(ctx, PLAYER_PAWN_CLASS);
        health => "m_iHealth",
        armor => "m_ArmorValue",
        angles => "m_angEyeAngles",
        equip => "m_unCurrentEquipmentValue",
        equip_round_start => "m_unRoundStartEquipmentValue",
        flags => "m_fFlags",
        crouched => "m_pMovementServices.m_bDucked",
        walking => "m_bIsWalking",
        scoped => "m_bIsScoped",
        defusing => "m_bIsDefusing",
        flash => "m_flFlashDuration",
        flashing => "m_bFlashing",
        in_bomb_zone => "m_bInBombZone",
        has_helmet => "m_pItemServices.m_bHasHelmet",
        has_defuser => "m_pItemServices.m_bHasDefuser",
        active_weapon => "m_pWeaponServices.m_hActiveWeapon",
        weapon_count => "m_pWeaponServices.m_hMyWeapons",
    } with {
        /// Numeric class id for the per-entity check, or -1 when absent.
        pawn_class: i32 = ctx.class_info().id_of(PLAYER_PAWN_CLASS).unwrap_or(-1),
        pawn: PawnKeys = PawnKeys::resolve(ctx),
        ctrl: CtrlKeys = CtrlKeys::resolve(ctx),
        velocity: [Option<u64>; 3] = VELOCITY_PATHS.map(&key),
        // The vector count is in its base field, and its indexed fields are handles.
        weapons: Vec<Option<u64>> = (0..MAX_INVENTORY)
            .map(|i| key(&format!("m_pWeaponServices.m_hMyWeapons.{i}"))).collect(),
        grenade_ammo: [Option<u64>; GRENADE_AMMO_SLOTS.len()] = GRENADE_AMMO_SLOTS
            .map(|slot| key(&format!("m_pWeaponServices.m_iAmmo.{slot}"))),
        weapon_resolver: WeaponResolver = WeaponResolver::new(ctx),
        weapon_reload: HashMap<i32, ReloadKeys> = weapon_classes().filter_map(|name| {
            let id = ctx.class_info().id_of(name)?;
            Some((id, ReloadKeys::resolve(ctx.serializers().get(name)?)))
        }).collect(),
    }
}

/// `m_pWeaponServices.m_iAmmo` slots that count held grenades, in the order
/// HE, flashbang, smoke, fire (molotov or incendiary), decoy. CS2 keeps one
/// weapon entity per grenade type and counts extra grenades here, so two
/// flashbangs are one entity with ammo 2.
const GRENADE_AMMO_SLOTS: [i16; 5] = [13, 14, 15, 16, 17];

/// The entity filter for a snapshot pass: player pawns and controllers, plus
/// every weapon class so held loadouts can be resolved from the filtered decode.
fn snapshot_filter() -> HashSet<&'static str> {
    let mut filter: HashSet<&'static str> =
        HashSet::from([PLAYER_PAWN_CLASS, PLAYER_CONTROLLER_CLASS]);
    filter.extend(weapon_classes());
    filter
}

/// Try the projectile's networked thrower handle, then its owner handle.
/// These handles use the entity-system layout expected by `get_by_handle`.
fn projectile_thrower_pawn<'a>(
    projectile: &Entity,
    entities: &'a EntityContainer,
    keys: [Option<u64>; 2],
) -> Option<&'a Entity> {
    keys.into_iter()
        .filter_map(|key| projectile.get_handle(key))
        .filter_map(|handle| entities.get_by_handle(handle))
        .find(|entity| entity.class_name.contains("PlayerPawn"))
}

/// Resolve a participant from a player-pawn entity already in hand.
///
/// Reads side and world position off the pawn, then follows its current or
/// original controller handle for the persistent Steam id and name.
fn resolve_from_pawn(ctx: &Context, pawn: &Entity, pk: &PawnKeys, ck: &CtrlKeys) -> ResolvedPlayer {
    let mut player = ResolvedPlayer {
        side: Some(team_name(pawn.get_i64(pk.team)).to_string()),
        ..Default::default()
    };

    if let Some((x, y, z)) = pk.position.world(pawn) {
        (player.x, player.y, player.z) = (Some(x), Some(y), Some(z));
    }

    // Follow the controller handle for the persistent Steam id and name.
    if let Some(controller) = pk.controller(pawn, ctx.entities()) {
        player.steamid = controller.get_u64(ck.steamid);
        player.name = controller.get_string(ck.name);
    }

    player
}

/// Resolve one logical event participant and preserve its wire identity.
///
/// The sentinel user id means that the event has no player in this role.
/// In that case, ignore the pawn handle. CS2 user id zero is valid and can
/// identify a participant.
fn resolve_event_player(
    ctx: &Context,
    user_id: i32,
    pawn_handle: i64,
    pk: &PawnKeys,
    ck: &CtrlKeys,
) -> (Option<EntityId>, ResolvedPlayer) {
    if user_id == NO_USER_ID {
        return (None, ResolvedPlayer::default());
    }
    let pawn = event_entity_handle(pawn_handle)
        .and_then(|handle| ctx.entities().get_by_handle(handle))
        .filter(|entity| entity.class_name.contains("PlayerPawn"));
    let Some(pawn) = pawn else {
        return (None, ResolvedPlayer::default());
    };
    (Some(pawn.id()), resolve_from_pawn(ctx, pawn, pk, ck))
}

field_keys! {
    /// Field keys read by [`Parser::events_with_players`], resolved once per pass.
    EventPlayerKeys(ctx: &Context) {
        let key = class_keys(ctx, PLAYER_PAWN_CLASS);
        angles => "m_angEyeAngles",
    } with {
        pawn: PawnKeys = PawnKeys::resolve(ctx),
        controller: CtrlKeys = CtrlKeys::resolve(ctx),
    }
}

/// Use the slot only after confirming the complete user ID in `userinfo`.
fn event_slot_controller<'a>(
    entities: &'a EntityContainer,
    userinfo: &StringTable,
    user_id: i32,
    steamid_key: Option<u64>,
) -> Option<&'a Entity> {
    use awpy_proto::proto::CMsgPlayerInfo;
    use prost::Message as _;

    // The low byte locates the slot. The complete ID identifies its occupant.
    let slot = usize::try_from(user_id).ok()? & 0xff;
    let info = CMsgPlayerInfo::decode(userinfo.get(slot)?.user_data.as_deref()?).ok()?;
    if info.userid != Some(user_id) {
        return None;
    }
    let controller = entities
        .get(slot as i32 + 1)
        .filter(|entity| entity.active && entity.class_name.as_ref() == PLAYER_CONTROLLER_CLASS)?;
    let steamid = info
        .steamid
        .filter(|&id| id != 0)
        .or(info.xuid.filter(|&id| id != 0));
    if steamid.is_some_and(|id| controller.get_u64(steamid_key) != Some(id)) {
        return None;
    }
    Some(controller)
}

/// Resolve one legacy event participant from the state at the end of its tick.
fn event_player(
    ctx: &Context,
    keys: &Keys,
    role: &'static str,
    pawn_key: &str,
    k: &EventPlayerKeys,
) -> Option<EventPlayer> {
    let user_id = keys.get(role).and_then(|value| value.parse::<i32>().ok());
    if user_id == Some(NO_USER_ID) || (user_id.is_none() && keys.get(pawn_key).is_none()) {
        return None;
    }
    let is_pawn = |entity: &&Entity| entity.class_name.contains("PlayerPawn");
    let event_pawn = keys
        .get(pawn_key)
        .and_then(|value| value.parse::<i64>().ok())
        .and_then(event_entity_handle)
        .and_then(|handle| ctx.entities().get_by_handle(handle))
        .filter(is_pawn);
    let controller = if event_pawn.is_none() {
        user_id.and_then(|id| {
            event_slot_controller(
                ctx.entities(),
                ctx.string_tables().find_table("userinfo")?,
                id,
                k.controller.steamid,
            )
        })
    } else {
        None
    };
    let pawn = event_pawn.or_else(|| {
        controller?
            .get_handle(k.controller.player_pawn)
            .and_then(|handle| ctx.entities().get_by_handle(handle))
            .filter(is_pawn)
    });

    let mut player = EventPlayer {
        role,
        ..Default::default()
    };
    if let Some(pawn) = pawn {
        let resolved = resolve_from_pawn(ctx, pawn, &k.pawn, &k.controller);
        player.steamid = resolved.steamid;
        player.name = resolved.name;
        player.side = resolved.side;
        player.x = resolved.x;
        player.y = resolved.y;
        player.z = resolved.z;
        if k.angles.is_some_and(|key| pawn.fields.contains_key(&key)) {
            let angles = pawn.get_qangle(k.angles);
            player.pitch = Some(angles[0]);
            player.yaw = Some(angles[1]);
        }
    }
    if let Some(controller) = controller {
        player.steamid = controller.get_u64(k.controller.steamid);
        player.name = controller.get_string(k.controller.name);
    }
    Some(player)
}

fn assign_entity_id(id: Option<EntityId>, index: &mut Option<i32>, serial: &mut Option<u32>) {
    *index = id.map(|value| value.index);
    *serial = id.map(|value| value.serial);
}

field_keys! {
    /// Field keys on the `CCSGameRulesProxy` serializer, resolved once.
    GameRulesKeys(ser: &crate::entity::Serializer) {
        paths GAMERULES_FIELDS;
        let key = |name: &str| ser.resolve_field_key(name);
        warmup => "m_pGameRules.m_bWarmupPeriod",
        freeze => "m_pGameRules.m_bFreezePeriod",
        total_rounds => "m_pGameRules.m_totalRoundsPlayed",
        win_status => "m_pGameRules.m_iRoundWinStatus",
        win_reason => "m_pGameRules.m_eRoundWinReason",
    }
}

/// Slots in entity iteration order. The first callback can inherit signon
/// entities without a creation record. Afterwards only lifecycle changes
/// affect membership. Keep dormant slots and check visibility when reading.
#[derive(Default)]
struct EntitySlots {
    initialized: bool,
    indices: Vec<i32>,
}

impl EntitySlots {
    fn matching<'a>(
        &'a mut self,
        ctx: &'a Context,
        wanted: impl Fn(&str) -> bool,
    ) -> impl Iterator<Item = &'a Entity> {
        let entities = ctx.entities();
        if self.initialized {
            for change in entities.entity_changes() {
                if change.kind == EntityChangeKind::Updated || !wanted(&change.class_name) {
                    continue;
                }
                match (change.kind, self.indices.binary_search(&change.index)) {
                    (EntityChangeKind::Deleted, Ok(i)) => {
                        self.indices.remove(i);
                    }
                    (EntityChangeKind::Created | EntityChangeKind::Reactivated, Err(i)) => {
                        self.indices.insert(i, change.index)
                    }
                    _ => {}
                }
            }
        } else {
            self.initialized = true;
            self.indices.extend(
                entities
                    .iter()
                    .filter(|(_, e)| wanted(&e.class_name))
                    .map(|(i, _)| i),
            );
        }
        self.indices.iter().filter_map(|&i| entities.get(i))
    }
}

/// Only changes to these values can affect the round state machine.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RuleState {
    warmup: bool,
    freeze: bool,
    total: i32,
    win_status: i64,
    reason: i64,
}

/// First and last evidence of a non-live state. Unknown boundaries stay unknown.
pub type RoundCoverage = (Option<bool>, Option<bool>);

#[derive(Default)]
struct RuleReader {
    coverage: RoundCoverage,
    slots: EntitySlots,
    keys: Option<GameRulesKeys>,
}

impl RuleReader {
    fn read(&mut self, ctx: &Context) -> Option<RuleState> {
        let entity = self
            .slots
            .matching(ctx, |name| name == GAME_RULES_CLASS)
            .next()?;
        let keys = match &self.keys {
            Some(keys) => keys,
            None => self.keys.insert(GameRulesKeys::resolve(
                ctx.serializers().get(GAME_RULES_CLASS)?,
            )),
        };
        let warmup = entity.get_bool(keys.warmup);
        let freeze = entity.get_bool(keys.freeze);
        let win_status = entity.get_i64(keys.win_status);
        if keys.freeze.is_some() && keys.warmup.is_some() && keys.win_status.is_some() {
            let outside_live = warmup || freeze || win_status != 0;
            self.coverage.0.get_or_insert(outside_live);
            self.coverage.1 = Some(outside_live);
        }
        Some(RuleState {
            warmup,
            freeze,
            total: i32::try_from(entity.get_i64(keys.total_rounds)).ok()?,
            win_status,
            reason: entity.get_i64(keys.win_reason),
        })
    }
}

/// Incremental round reconstruction shared by the standalone rounds dataset and
/// the fused player-stats pass.
#[derive(Default)]
struct RoundTracker {
    rounds: Vec<Round>,
    start_tick: Option<i32>,
    freeze_end_tick: Option<i32>,
    prev_freeze: bool,
    prev_total: i32,
}

impl RoundTracker {
    fn roll_back_to(&mut self, completed_rounds: i32) {
        // A backup restore can rewind a single round. A full restart rewinds to zero.
        self.rounds
            .retain(|round| round.round_num <= completed_rounds);
        self.start_tick = None;
        self.freeze_end_tick = None;
        // A restore can start a new freeze while the discarded round was already frozen.
        self.prev_freeze = false;
    }

    fn advance(&mut self, tick: i32, rules: RuleState) {
        let RuleState {
            warmup,
            freeze,
            total,
            win_status,
            reason,
        } = rules;
        // Emit before processing this tick's freeze transition: the deciding
        // round and post-game freeze can begin on the same tick.
        if total < self.prev_total {
            self.roll_back_to(total);
        } else if !warmup && total == self.prev_total + 1 {
            let (Ok(winner), Ok(reason)) = (i32::try_from(win_status), i32::try_from(reason))
            else {
                return;
            };
            self.rounds.push(Round {
                round_num: total,
                start_tick: self.start_tick,
                freeze_end_tick: self.freeze_end_tick,
                end_tick: tick,
                official_end_tick: None,
                winner,
                winner_side: team_name(win_status).to_string(),
                reason,
                reason_name: round_end_reason_name(i64::from(reason)).to_string(),
                is_knife_round: false,
            });
            self.start_tick = None;
            self.freeze_end_tick = None;
        }

        if !warmup {
            if freeze && !self.prev_freeze {
                if let Some(last) = self.rounds.last_mut()
                    && last.official_end_tick.is_none()
                {
                    last.official_end_tick = Some(tick);
                }
                self.start_tick = Some(tick);
                self.freeze_end_tick = None;
            } else if !freeze && self.prev_freeze {
                self.freeze_end_tick = Some(tick);
            }
        }

        self.prev_freeze = freeze;
        self.prev_total = total;
    }
}

dataset_selection! {
    /// Select which player-enriched event datasets a parser pass should collect.
    EventDatasetSelection { kills, damages, bomb, blinds, shots }
}

impl EventDatasetSelection {
    /// Event inputs consumed by the player-stat aggregation.
    pub const PLAYER_STATS: Self = Self {
        kills: true,
        damages: true,
        bomb: false,
        blinds: true,
        shots: true,
    };

    pub(crate) fn legacy_event_names(self) -> HashSet<&'static str> {
        let mut names = HashSet::new();
        if self.kills {
            names.insert("player_death");
        }
        if self.damages {
            names.insert("player_hurt");
        }
        if self.shots || self.damages {
            // Damages read the variant the attacker last fired when the
            // attacker died on the hit tick and has no active weapon left.
            names.insert("weapon_fire");
        }
        if self.blinds {
            names.insert("flashbang_detonate");
        }
        if self.bomb {
            names.extend(BOMB_EVENTS.iter().map(|(name, _)| *name));
        }
        names
    }
}

/// The selected player-enriched event datasets collected by
/// [`Parser::event_datasets_selected`].
#[derive(Default)]
pub struct EventDatasets {
    pub kills: Vec<Kill>,
    pub damages: Vec<Damage>,
    pub bomb: Vec<BombEvent>,
    pub blinds: Vec<Blind>,
    pub shots: Vec<Shot>,
}

/// The entity-derived inputs used to compute player statistics in one pass.
///
/// The event rows contain everything the stats aggregator consumes, but shots
/// intentionally omit position, angles, scope, accuracy, and clip state. The
/// same pass also reconstructs rounds and the player roster so Python callers
/// can reuse those results without decoding the demo again.
pub struct PlayerStatsInputs {
    events: EventDatasets,
    rounds: Vec<Round>,
    players: Vec<Player>,
    full_datasets: EventDatasetSelection,
}

impl PlayerStatsInputs {
    /// The combat-event rows consumed by the stats aggregator.
    #[must_use]
    pub fn event_datasets(&self) -> &EventDatasets {
        &self.events
    }

    /// Rounds reconstructed during the same entity pass.
    #[must_use]
    pub fn rounds(&self) -> &[Round] {
        &self.rounds
    }

    /// Player roster reconstructed during the same entity pass.
    #[must_use]
    pub fn players(&self) -> &[Player] {
        &self.players
    }

    /// Datasets whose rows are fully enriched and can be exposed directly.
    #[must_use]
    pub fn full_datasets(&self) -> EventDatasetSelection {
        self.full_datasets
    }
}

/// A flashbang detonation: the thrower's pawn handle and the blast site, used
/// to attribute a [`Blind`] to its thrower.
struct Detonation {
    thrower_user_id: i32,
    thrower_pawn: i64,
    x: Option<f32>,
    y: Option<f32>,
    z: Option<f32>,
}

/// Squared distance from a detonation to a point; a detonation missing
/// coordinates sorts last.
fn det_dist2(d: &Detonation, x: f32, y: f32, z: f32) -> f32 {
    match (d.x, d.y, d.z) {
        (Some(dx), Some(dy), Some(dz)) => (dx - x).powi(2) + (dy - y).powi(2) + (dz - z).powi(2),
        _ => f32::INFINITY,
    }
}

/// Stateful observations needed when joining independently decoded event segments.
#[derive(Default)]
struct EventSegment {
    events: EventDatasets,
    // Filled once, in playback order, after combat segments have been joined.
    rounds: Vec<Round>,
    players: Vec<Player>,
    first_tick: Option<i32>,
    last_flash: HashMap<EntityId, f32>,
    last_weapon: HashMap<u32, &'static str>,
    // Damage rows before the first local weapon observation for their pawn.
    pending_damage_weapons: Vec<(usize, u32)>,
}

fn merge_event_segments(parts: impl IntoIterator<Item = EventSegment>) -> EventSegment {
    let mut parts = parts.into_iter();
    // The first segment has no preceding boundary. Reuse its buffers directly.
    let mut merged = parts.next().unwrap_or_default();
    for mut part in parts {
        // A cold keyframe has no previous flash observation. Check its candidate
        // rising edges against the preceding segment, using full pawn identities.
        part.events.blinds.retain(|blind| {
            if Some(blind.tick) != part.first_tick {
                return true;
            }
            let previous = blind
                .victim_entity_id
                .zip(blind.victim_entity_serial)
                .and_then(|(index, serial)| merged.last_flash.get(&EntityId::new(index, serial)))
                .copied()
                .unwrap_or(0.0);
            matches!(
                blind.duration.partial_cmp(&(previous + FLASH_EDGE_MARGIN)),
                None | Some(std::cmp::Ordering::Greater)
            )
        });
        merged.events.kills.append(&mut part.events.kills);
        for (row, pawn) in part.pending_damage_weapons {
            if let Some(&weapon) = merged.last_weapon.get(&pawn) {
                refine_damage_weapon(&mut part.events.damages[row].weapon, weapon);
            }
        }
        merged.events.damages.append(&mut part.events.damages);
        merged.last_weapon.extend(part.last_weapon);
        merged.events.bomb.append(&mut part.events.bomb);
        merged.events.blinds.append(&mut part.events.blinds);
        merged.events.shots.append(&mut part.events.shots);
        merged.last_flash.extend(part.last_flash);
    }
    merged
}

/// Fill a [`Kill`] row from the player-death event and entity state at its tick.
fn fill_kill(kill: &mut Kill, e: &GameEvent, ctx: &Context, pk: &PawnKeys, ck: &CtrlKeys) {
    let k = Keys(&e.keys);
    // The `*_pawn` keys are CHandles to each participant's pawn; a `65535` user
    // id means "no participant" (e.g. no assister).
    let (attacker_id, attacker) =
        resolve_event_player(ctx, k.i32("attacker"), k.i64("attacker_pawn"), pk, ck);
    let (victim_id, victim) =
        resolve_event_player(ctx, k.i32("userid"), k.i64("userid_pawn"), pk, ck);
    let (assister_id, assister) =
        resolve_event_player(ctx, k.i32("assister"), k.i64("assister_pawn"), pk, ck);
    assign_player!(kill, attacker, attacker_id, attacker);
    assign_player!(kill, victim, victim_id, victim);
    assign_player!(kill, assister, assister_id, assister);
}

/// Fill a [`Damage`] row from the player-hurt event and entity state.
fn fill_damage(dmg: &mut Damage, e: &GameEvent, ctx: &Context, pk: &PawnKeys, ck: &CtrlKeys) {
    let k = Keys(&e.keys);
    let (attacker_id, attacker) =
        resolve_event_player(ctx, k.i32("attacker"), k.i64("attacker_pawn"), pk, ck);
    let (victim_id, victim) =
        resolve_event_player(ctx, k.i32("userid"), k.i64("userid_pawn"), pk, ck);
    assign_player!(dmg, attacker, attacker_id, attacker);
    assign_player!(dmg, victim, victim_id, victim);
}

/// The active planted-C4's bomb site (0 = A, 1 = B), or `None` when no bomb is
/// currently planted.
fn bomb_site(ctx: &Context, site_key: Option<u64>) -> Option<&'static str> {
    ctx.entities()
        .iter()
        .find(|(_, e)| e.class_name.as_ref() == PLANTED_C4_CLASS)
        .filter(|(_, e)| site_key.is_some_and(|k| e.fields.contains_key(&k)))
        .and_then(|(_, e)| match e.get_i64(site_key) {
            0 => Some("A"),
            1 => Some("B"),
            _ => None,
        })
}

/// Fill a [`BombEvent`] row from the bomb event, the acting player, and the
/// (already-resolved) bomb site.
fn fill_bomb(
    row: &mut BombEvent,
    e: &GameEvent,
    ctx: &Context,
    pk: &PawnKeys,
    ck: &CtrlKeys,
    bombsite: Option<&str>,
) {
    let k = Keys(&e.keys);
    let (entity_id, player) =
        resolve_event_player(ctx, k.i32("userid"), k.i64("userid_pawn"), pk, ck);
    assign_entity_id(entity_id, &mut row.entity_id, &mut row.entity_serial);
    row.steamid = player.steamid;
    row.name = player.name;
    row.x = player.x;
    row.y = player.y;
    row.z = player.z;
    row.bombsite = bombsite.map(String::from);
}

field_keys! {
    /// Pawn field keys read for every [`Shot`], resolved once per pass: the shooter's
    /// view angles, scoped flag, and active-weapon handle.
    ShotKeys(ctx: &Context) {
        paths SHOT_FIELDS;
        let key = class_keys(ctx, PLAYER_PAWN_CLASS);
        angles => "m_angEyeAngles",
        scoped => "m_bIsScoped",
        weapon_handle => "m_pWeaponServices.m_hActiveWeapon",
    }
}

/// Fill a [`Shot`] row from the `weapon_fire` event and entity state: the
/// shooter (resolved from the pawn handle), the pawn's angles/scoped flag, and
/// the active weapon's clip and accuracy penalty (followed through the weapon
/// handle). `weapon_keys` caches each weapon class's clip/accuracy field keys
/// across ticks.
fn fill_shot(
    shot: &mut Shot,
    e: &GameEvent,
    ctx: &Context,
    pk: &PawnKeys,
    ck: &CtrlKeys,
    sk: &ShotKeys,
    weapon_keys: &mut HashMap<i32, (Option<u64>, Option<u64>)>,
) {
    let k = Keys(&e.keys);
    let (entity_id, player) =
        resolve_event_player(ctx, k.i32("userid"), k.i64("userid_pawn"), pk, ck);
    assign_entity_id(entity_id, &mut shot.entity_id, &mut shot.entity_serial);
    shot.steamid = player.steamid;
    shot.name = player.name;
    shot.side = player.side;
    shot.x = player.x;
    shot.y = player.y;
    shot.z = player.z;

    let Some(pawn_handle) = event_entity_handle(k.i64("userid_pawn")) else {
        return;
    };
    let Some(pawn) = ctx.entities().get_by_handle(pawn_handle) else {
        return;
    };
    let angles = pawn.get_qangle(sk.angles);
    shot.pitch = Some(angles[0]);
    shot.yaw = Some(angles[1]);
    shot.scoped = Some(pawn.get_bool(sk.scoped));

    // Follow the active-weapon handle to the weapon entity for clip / accuracy.
    if let Some(weapon) = pawn
        .get_handle(sk.weapon_handle)
        .and_then(|handle| ctx.entities().get_by_handle(handle))
        && let Some(wser) = ctx.serializers().get(&weapon.class_name)
    {
        let (clip_k, acc_k) = *weapon_keys.entry(weapon.class_id).or_insert_with(|| {
            (
                wser.resolve_field_key("m_iClip1"),
                wser.resolve_field_key("m_fAccuracyPenalty"),
            )
        });
        shot.num_bullets_remaining = i32::try_from(weapon.get_i64(clip_k)).ok();
        shot.inaccuracy = Some(weapon.get_f32(acc_k));
    }
}

/// Fill only the shot fields consumed by player-stat aggregation.
///
/// Keeping every weapon-fire row preserves per-round side observations used by
/// clutch reconstruction, while avoiding weapon entity classes and their
/// position/accuracy/clip enrichment.
fn fill_stats_shot(
    shot: &mut Shot,
    event: &GameEvent,
    ctx: &Context,
    pawn_keys: &PawnKeys,
    ctrl_keys: &CtrlKeys,
) {
    let keys = Keys(&event.keys);
    let (entity_id, player) = resolve_event_player(
        ctx,
        keys.i32("userid"),
        keys.i64("userid_pawn"),
        pawn_keys,
        ctrl_keys,
    );
    assign_entity_id(entity_id, &mut shot.entity_id, &mut shot.entity_serial);
    shot.steamid = player.steamid;
    shot.name = player.name;
    shot.side = player.side;
}

/// Detect new blinds on this tick: a rising edge of each player pawn's flash
/// duration, attributed to a detonation on the same tick. `prev_flash` carries
/// the previous tick's duration per pawn identity across calls.
fn detect_blinds(
    ctx: &Context,
    dets: &[Detonation],
    prev_flash: &mut HashMap<EntityId, f32>,
    flash_key: Option<u64>,
    pk: &PawnKeys,
    ck: &CtrlKeys,
    out: &mut Vec<Blind>,
) {
    for &idx in ctx.entities().updated_indices() {
        let Some(pawn) = ctx.entities().get(idx) else {
            continue;
        };
        if !pawn.active || pawn.class_name.as_ref() != PLAYER_PAWN_CLASS {
            continue;
        }
        let cur = pawn.get_f32(flash_key);
        let prev = prev_flash.insert(pawn.id(), cur).unwrap_or(0.0);
        // A new blind is a rising edge above the noise floor. Requiring a
        // detonation on this tick both supplies the thrower and rejects spurious
        // edges (e.g. from recycled entity indices).
        if cur <= FLASH_MIN_DURATION || cur <= prev + FLASH_EDGE_MARGIN {
            continue;
        }
        if dets.is_empty() {
            continue;
        }
        let victim = resolve_from_pawn(ctx, pawn, pk, ck);
        // Attribute to the nearest detonation (by victim position); with a single
        // detonation this is unambiguous.
        let det = match (victim.x, victim.y, victim.z) {
            (Some(vx), Some(vy), Some(vz)) if dets.len() > 1 => dets
                .iter()
                .min_by(|a, b| det_dist2(a, vx, vy, vz).total_cmp(&det_dist2(b, vx, vy, vz)))
                .expect("dets is non-empty"),
            _ => &dets[0],
        };
        let (attacker_id, attacker) =
            resolve_event_player(ctx, det.thrower_user_id, det.thrower_pawn, pk, ck);
        let mut blind = Blind {
            tick: ctx.tick(),
            duration: cur,
            ..Default::default()
        };
        assign_player!(&mut blind, attacker, attacker_id, attacker);
        assign_player!(&mut blind, victim, Some(pawn.id()), victim);
        out.push(blind);
    }
}

impl Parser {
    /// Reconstruct per-round information from `CCSGameRules` entity state.
    ///
    /// Rounds are delimited by transitions of the game-rules entity rather than
    /// game events, so this works even on demos that omit `round_start` /
    /// `round_end` events. A round is emitted each time `m_totalRoundsPlayed`
    /// increments (the canonical "a round was completed" signal — including the
    /// match-deciding round, which coincides with `game_over`); the winner and
    /// reason are read from `m_iRoundWinStatus` / `m_eRoundWinReason` at that
    /// tick, and `start_tick` / `freeze_end_tick` from the surrounding
    /// `m_bFreezePeriod` transitions. Warmup freeze periods are ignored.
    ///
    /// Playback follows the game-rules entity continuously, including across
    /// full packets and server round restores.
    pub fn rounds(&self) -> Result<Vec<Round>> {
        Ok(self.rounds_with_coverage()?.0)
    }

    /// Whether the first and last recorded game states are outside live play.
    /// Missing boundary keys provide no evidence. Use [Self::rounds_with_coverage]
    /// when the round rows are also needed.
    pub fn round_coverage(&self) -> Result<RoundCoverage> {
        let mut reader = RuleReader::default();
        self.run_to_end_filtered(&HashSet::from([GAME_RULES_CLASS]), |ctx| {
            reader.read(ctx);
        })?;
        Ok(reader.coverage)
    }

    /// Build [`kills`](Self::kills), [`damages`](Self::damages),
    /// [`bomb`](Self::bomb), [`blinds`](Self::blinds) and [`shots`](Self::shots)
    /// in a **single** entity decode pass instead of one pass each.
    ///
    /// All five enrich player pawn / controller state (bomb additionally reads
    /// the planted C4; shots additionally follows the active-weapon handle to a
    /// weapon entity), so a single `run_to_end_filtered` over the union of their
    /// classes — dispatched per tick to the datasets with an event on that tick,
    /// plus the per-tick flash-edge scan blinds needs — yields all five for
    /// roughly the cost of one. Adding the weapon classes for `shots` also makes
    /// `shots` itself far cheaper than its old *unfiltered* pass, which decoded
    /// every entity in the demo.
    pub fn event_datasets(&self) -> Result<EventDatasets> {
        self.event_datasets_selected(EventDatasetSelection::ALL)
    }

    /// Collect only the requested enriched event datasets in one parser pass.
    pub fn event_datasets_selected(
        &self,
        selection: EventDatasetSelection,
    ) -> Result<EventDatasets> {
        Ok(self
            .collect_datasets(DatasetSelection {
                events: selection,
                ..Default::default()
            })?
            .events)
    }

    fn mark_trades(&self, kills: &mut [Kill]) {
        if kills.is_empty() {
            return;
        }
        // A trade can cross a segment boundary. Classify the ordered union once.
        for (death, revenge) in trade_pairs(kills, trade_ticks(self.tickrate())) {
            kills[death].victim_traded = true;
            kills[revenge].is_trade = true;
            kills[revenge].traded_death_tick = Some(kills[death].tick);
            kills[revenge].traded_steamid = kills[death].victim_steamid;
        }
    }

    /// Collect the event, round, and roster inputs needed for player stats.
    ///
    /// If rounds have already been decoded, pass them here and this skips game
    /// rules entirely. Otherwise rounds are reconstructed during the same
    /// filtered pass as combat events. Weapon-fire rows retain identity and side
    /// for clutch rosters but skip expensive active-weapon enrichment.
    pub fn player_stats_inputs(
        &self,
        existing_rounds: Option<&[Round]>,
    ) -> Result<PlayerStatsInputs> {
        self.player_stats_inputs_selected(existing_rounds, EventDatasetSelection::default())
    }

    /// Collect stats inputs plus any additional fully enriched event datasets.
    /// Requested extras share the stats pass instead of forcing another decode.
    pub fn player_stats_inputs_selected(
        &self,
        existing_rounds: Option<&[Round]>,
        extra_full: EventDatasetSelection,
    ) -> Result<PlayerStatsInputs> {
        let collect_rounds = existing_rounds.is_none();
        let selection = EventDatasetSelection::PLAYER_STATS.union(extra_full);
        let Datasets {
            events,
            players,
            rounds: collected_rounds,
            ..
        } = self.collect_selected(
            DatasetSelection {
                events: selection,
                rounds: collect_rounds,
                players: true,
                ..Default::default()
            },
            extra_full.shots,
        )?;
        let rounds = existing_rounds.map_or(collected_rounds, <[Round]>::to_vec);
        Ok(PlayerStatsInputs {
            events,
            rounds,
            players,
            full_datasets: EventDatasetSelection {
                kills: true,
                damages: true,
                bomb: extra_full.bomb,
                blinds: true,
                shots: extra_full.shots,
            },
        })
    }

    /// Collect every kill (`player_death` game event), enriched with each
    /// participant's Steam id, name, side, and world position at the kill tick.
    ///
    /// The `player_death` events resolve their own names and carry the
    /// participants' pawn handles; a filtered decode of the player pawn and
    /// controller entities then resolves the attacker / victim / assister by
    /// following each pawn handle to the pawn (position, side) and on to its
    /// controller (Steam id, name). Slower than a raw event scan.
    pub fn kills(&self) -> Result<Vec<Kill>> {
        Ok(self
            .event_datasets_selected(EventDatasetSelection::kills())?
            .kills)
    }

    /// Collect every damage instance (`player_hurt` game event), enriched with
    /// the resolved attacker and victim and the victim's health/armor before and
    /// after the hit. Like [`Parser::kills`], this performs an entity decode.
    ///
    /// Use [`Parser::event_datasets`] or [`Parser::event_datasets_selected`] to
    /// collect several enriched event datasets in one pass.
    pub fn damages(&self) -> Result<Vec<Damage>> {
        Ok(self
            .event_datasets_selected(EventDatasetSelection::damages())?
            .damages)
    }

    /// Collect bomb actions (pickup / drop / plant / defuse) with the acting
    /// player (Steam id, name, world position) and, while planted, the bomb
    /// site. Note that some demos don't emit the begin/abort-plant events, so
    /// `start_plant` / `interrupt_plant` rows may be absent.
    ///
    /// Use [`Parser::event_datasets`] or [`Parser::event_datasets_selected`] to
    /// collect several enriched event datasets in one pass.
    pub fn bomb(&self) -> Result<Vec<BombEvent>> {
        Ok(self
            .event_datasets_selected(EventDatasetSelection::bomb())?
            .bomb)
    }

    /// Build the three projectile datasets — [`grenades`](Self::grenades),
    /// [`fires`](Self::fires), [`smokes`](Self::smokes) — in a **single** entity
    /// decode pass instead of one each.
    ///
    /// They all track projectile entities against player pawn / controller
    /// state, so one pass over the union of their classes yields all three.
    pub fn projectiles(&self) -> Result<Projectiles> {
        self.projectiles_selected(ProjectileSelection::ALL)
    }

    /// Collect only the requested projectile datasets in one parser pass.
    pub fn projectiles_selected(&self, selection: ProjectileSelection) -> Result<Projectiles> {
        Ok(self
            .collect_datasets(DatasetSelection {
                projectiles: selection,
                ..Default::default()
            })?
            .projectiles)
    }

    /// Position samples and observed bounds for thrown grenade trajectories.
    /// The first observation and each position change emit a sample. A grenade
    /// that returns to view starts a new trajectory, even with the same handle.
    ///
    /// Use [`Parser::projectiles`] or [`Parser::projectiles_selected`] to
    /// collect several projectile datasets in one pass.
    pub fn grenades(&self) -> Result<Vec<Grenade>> {
        Ok(self
            .projectiles_selected(ProjectileSelection::grenades())?
            .grenades)
    }

    /// Burning infernos (molotov / incendiary): one row per fire, with its
    /// landing position, thrower, and burn window `[start_tick, end_tick]`. The
    /// window comes from the `inferno_startburn` / `inferno_expire` events (the
    /// ~7 s fire), not the longer entity lifetime.
    ///
    /// Use [`Parser::projectiles`] or [`Parser::projectiles_selected`] to
    /// collect several projectile datasets in one pass.
    pub fn fires(&self) -> Result<Vec<Fire>> {
        Ok(self
            .projectiles_selected(ProjectileSelection::fires())?
            .fires)
    }

    /// Deployed smoke clouds: one row per smoke, with its position, thrower, and
    /// active window `[start_tick, end_tick]`. The window comes from the
    /// `smokegrenade_detonate` / `smokegrenade_expired` events (the deployed
    /// cloud), so the pre-detonation throw is excluded.
    ///
    /// Use [`Parser::projectiles`] or [`Parser::projectiles_selected`] to
    /// collect several projectile datasets in one pass.
    pub fn smokes(&self) -> Result<Vec<Smoke>> {
        Ok(self
            .projectiles_selected(ProjectileSelection::smokes())?
            .smokes)
    }

    /// Every shot fired (`weapon_fire` game event), enriched with the shooter's
    /// Steam id, name, side, position, and view angles, plus the active weapon's
    /// scoped state, accuracy penalty, and remaining clip.
    ///
    /// Group this with other enriched event datasets through
    /// [`Parser::event_datasets`] — reading the active weapon requires decoding
    /// weapon entities, which the shared pass now includes.
    pub fn shots(&self) -> Result<Vec<Shot>> {
        Ok(self
            .event_datasets_selected(EventDatasetSelection::shots())?
            .shots)
    }
}

/// A player seen in the demo, from `CCSPlayerController` state.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Player {
    /// Steam id (0 for bots).
    pub steamid: Option<u64>,
    pub name: Option<String>,
    /// Last observed side (players swap at halftime).
    pub side: Option<String>,
    /// The organization the player's team was playing under when they were last
    /// observed (`CCSTeam::m_szClanTeamname`, e.g. `"Imperial"`).
    ///
    /// Set by tournament servers and by anything that names its teams; empty in
    /// casual matchmaking, where it is `None`. Because it is captured alongside
    /// [`side`](Self::side) rather than at the end of the demo, a player who
    /// leaves mid-match keeps the clan they actually played for, not whoever
    /// held their side afterwards.
    pub team_clan_name: Option<String>,
}

/// Incrementally track the roster from controller and team entity changes.
#[derive(Default)]
struct PlayerTracker {
    keys: Option<(Option<u64>, Option<u64>, Option<u64>)>,
    team_keys: Option<(Option<u64>, Option<u64>)>,
    seen: BTreeMap<EntityId, Player>,
    clans: HashMap<i64, String>,
    initialized: bool,
}

impl PlayerTracker {
    fn observe(&mut self, ctx: &Context) {
        let full_scan = !std::mem::replace(&mut self.initialized, true);
        let (team_num_key, clan_key) = *self.team_keys.get_or_insert_with(|| {
            let key = class_keys(ctx, TEAM_CLASS);
            (key("m_iTeamNum"), key("m_szClanTeamname"))
        });
        let (steamid_key, name_key, team_key) = *self.keys.get_or_insert_with(|| {
            let key = class_keys(ctx, PLAYER_CONTROLLER_CLASS);
            (key("m_steamID"), key("m_iszPlayerName"), key("m_iTeamNum"))
        });
        // Active entities of `class`: all of them, or only those updated this tick.
        let visit = |class: &str, all: bool| -> Vec<&Entity> {
            let entities = ctx.entities();
            let wanted = |e: &&Entity| e.active && e.class_name.as_ref() == class;
            if all {
                entities.iter().map(|(_, e)| e).filter(wanted).collect()
            } else {
                let updated = entities.updated_indices().iter();
                updated
                    .filter_map(|&i| entities.get(i))
                    .filter(wanted)
                    .collect()
            }
        };

        // Team entities must be applied before controllers on the same tick so
        // a player's side and clan always describe the same moment. A team
        // update refreshes every active controller because the clan can change
        // without the controller itself receiving an entity delta.
        let teams = visit(TEAM_CLASS, full_scan);
        let team_changed = full_scan || !teams.is_empty();
        for team in teams {
            Self::observe_team(&mut self.clans, team, team_num_key, clan_key);
        }
        for controller in visit(PLAYER_CONTROLLER_CLASS, team_changed) {
            self.observe_controller(controller, steamid_key, name_key, team_key);
        }
    }

    fn observe_team(
        clans: &mut HashMap<i64, String>,
        entity: &Entity,
        team_num_key: Option<u64>,
        clan_key: Option<u64>,
    ) {
        let team = entity.get_i64(team_num_key);
        if team > 1
            && let Some(clan) = entity.get_string(clan_key)
            && !clan.is_empty()
        {
            clans.insert(team, clan);
        }
    }

    fn observe_controller(
        &mut self,
        entity: &Entity,
        steamid_key: Option<u64>,
        name_key: Option<u64>,
        team_key: Option<u64>,
    ) {
        let entry = self.seen.entry(entity.id()).or_default();
        if let Some(steamid) = entity.get_u64(steamid_key) {
            entry.steamid = Some(steamid);
        }
        if let Some(name) = entity.get_string(name_key) {
            entry.name = Some(name);
        }
        let team = entity.get_i64(team_key);
        if team > 0 {
            entry.side = Some(team_name(team).to_string());
            if let Some(clan) = self.clans.get(&team) {
                entry.team_clan_name = Some(clan.clone());
            }
        }
    }

    fn into_players(self) -> Vec<Player> {
        let mut players = Vec::new();
        let mut by_key: HashMap<(u64, Option<String>), usize> = HashMap::new();
        for player in self.seen.into_values() {
            let key = match player.steamid {
                Some(steamid) if steamid != 0 => (steamid, None),
                _ => (0, player.name.clone()),
            };
            if let Some(&index) = by_key.get(&key) {
                players[index] = player;
            } else {
                by_key.insert(key, players.len());
                players.push(player);
            }
        }
        players
    }
}

/// Provide the ordered snapshot fields to the core row and the binding's column builder.
#[doc(hidden)]
#[macro_export]
macro_rules! with_player_state_fields {
    ($visit:ident) => {
        $visit! {
            tick: i32,
            steamid: Option<u64>,
            name: Option<String>,
            /// `"terrorist"` / `"counter-terrorist"` — a static string, so borrowed (no
            /// per-tick allocation).
            side: Option<&'static str>,
            x: Option<f32>,
            y: Option<f32>,
            z: Option<f32>,
            /// Networked velocity components in Hammer units per second.
            velocity_x: Option<f32>,
            velocity_y: Option<f32>,
            velocity_z: Option<f32>,
            /// Three-dimensional speed derived from the networked velocity vector.
            velocity: Option<f32>,
            pitch: f32,
            yaw: f32,
            health: i32,
            armor: i32,
            /// Whether the player has kevlar + helmet.
            has_helmet: bool,
            /// Whether the player has a defuse kit.
            has_defuser: bool,
            /// Whether the player is carrying the bomb (a `CC4` in their loadout).
            has_bomb: bool,
            // ── Weapons ──
            /// Short name of the weapon the player is actively holding, if any (follows
            /// `m_hActiveWeapon`). A static weapon name, so borrowed. (Per-shot clip and
            /// accuracy live on [`Parser::shots`], which reads the weapon's own state.)
            active_weapon: Option<&'static str>,
            /// Short name of the primary-slot weapon (rifle / SMG / shotgun / sniper /
            /// LMG) held, if any. A static weapon name, so borrowed (no allocation).
            primary_weapon: Option<&'static str>,
            /// Short name of the secondary-slot weapon (pistol) held, if any.
            secondary_weapon: Option<&'static str>,
            /// Number of fire grenades held (molotov and incendiary combined).
            fire_grenades: i32,
            /// Number of smoke grenades held.
            smoke_grenades: i32,
            /// Number of HE grenades held.
            he_grenades: i32,
            /// Number of flashbangs held.
            flashbangs: i32,
            /// Number of decoy grenades held.
            decoy_grenades: i32,
            // ── Economy ──
            /// Value of the player's current equipment (`m_unCurrentEquipmentValue`).
            equipment_value: i32,
            /// Equipment value at the start of the round (`m_unRoundStartEquipmentValue`).
            equipment_value_round_start: i32,
            /// The player's cash (`m_pInGameMoneyServices.m_iAccount`).
            money: i32,
            // ── Status ──
            /// Whether the player is fully crouched (`m_pMovementServices.m_bDucked`).
            is_crouched: bool,
            /// Whether the player is walking (moving quietly).
            is_walking: bool,
            /// Whether the player is off the ground (airborne — `m_fFlags` `FL_ONGROUND`
            /// clear), i.e. mid-jump or falling.
            is_jumping: bool,
            /// Whether the player is currently in a bomb (plant) zone.
            is_in_bomb_zone: bool,
            /// Whether the player is scoped in.
            is_scoped: bool,
            /// Active weapon reload state (`m_bInReload`).
            /// `Some(false)` means no reload or no active weapon.
            /// `None` means the schema field is unavailable.
            is_reloading: Option<bool>,
            /// Whether the active weapon is reloading in stealth mode.
            ///
            /// This is `m_bInReload && m_bStealthy`, not an audio measurement.
            /// `Some(false)` means no silent reload or no active weapon.
            /// `None` means a required schema field is unavailable.
            /// The mapping has not yet been checked against a quiet-reload demo.
            is_silent_reloading: Option<bool>,
            /// Whether the player is defusing the bomb.
            is_defusing: bool,
            /// Whether the player is currently blinded (`m_bFlashing`).
            is_blinded: bool,
            /// The replicated flash duration (`m_flFlashDuration`).
            ///
            /// This is the duration set when the flash starts. It is not a reliable
            /// remaining-time counter. Use [`Self::is_blinded`] for the current state.
            flash_duration: f32,
            /// Comma-separated short names of every weapon in the loadout, in slot
            /// order (e.g. `ak47,deagle,knife,hegrenade,flashbang,flashbang`).
            inventory: String,
        }
    };
}

macro_rules! player_state {
    ($($(#[$attr:meta])* $field:ident: $ty:ty,)+) => {
        /// One player's state at a tick (see [`Parser::snapshot`]).
        #[derive(Debug, Clone, Default, serde::Serialize)]
        pub struct PlayerState { $($(#[$attr])* pub $field: $ty,)+ }
    };
}

with_player_state_fields!(player_state);

/// A team's economy at the start of one round (see [`Parser::round_economy`]).
#[derive(Debug, Clone, serde::Serialize)]
pub struct RoundEconomy {
    pub round_num: i32,
    /// `"terrorist"` / `"counter-terrorist"`.
    pub side: &'static str,
    /// Total equipment value across the team once the buy is locked (freeze end).
    pub equipment_value: i32,
    /// `"eco"` / `"force"` / `"full"` (see `buy_type`).
    pub buy_type: &'static str,
    /// Number of players counted for the team.
    pub n_players: i32,
}

/// A chat message (`SayText` / `SayText2` user message).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ChatMessage {
    pub tick: i32,
    /// Sender's controller entity index, when the message carries one.
    pub entity_index: Option<i32>,
    pub name: Option<String>,
    pub message: String,
    /// Chat channel, e.g. ``Cstrike_Chat_All`` / ``Cstrike_Chat_T``.
    pub channel: Option<String>,
}

use awpy_proto::proto::{EBaseUserMessages, ECstrike15UserMessages};

const SAY_TEXT: [u32; 2] = [
    EBaseUserMessages::UmSayText as u32,
    ECstrike15UserMessages::CsUmSayTextCsgoLegacy as u32,
];
const SAY_TEXT2: [u32; 2] = [
    EBaseUserMessages::UmSayText2 as u32,
    ECstrike15UserMessages::CsUmSayText2CsgoLegacy as u32,
];

pub(crate) fn is_chat_message(kind: u32) -> bool {
    SAY_TEXT.contains(&kind)
        || SAY_TEXT2.contains(&kind)
        || kind == EBaseUserMessages::UmSayTextChannel as u32
}

fn decode_chat_message(event: &GameEvent) -> Option<ChatMessage> {
    use awpy_proto::proto::{
        CUserMessageSayText, CUserMessageSayText2, CUserMessageSayTextChannel,
    };
    use prost::Message as _;

    if SAY_TEXT2.contains(&event.msg_type) {
        let message = CUserMessageSayText2::decode(&event.payload[..]).ok()?;
        return Some(ChatMessage {
            tick: event.tick,
            entity_index: message.entityindex.filter(|&index| index >= 0),
            name: message.param1.filter(|name| !name.is_empty()),
            message: message.param2.unwrap_or_default(),
            channel: message.messagename.filter(|channel| !channel.is_empty()),
        });
    }
    if SAY_TEXT.contains(&event.msg_type) {
        let message = CUserMessageSayText::decode(&event.payload[..]).ok()?;
        return Some(ChatMessage {
            tick: event.tick,
            entity_index: message.playerindex.filter(|&index| index >= 0),
            name: None,
            message: message.text.unwrap_or_default(),
            channel: None,
        });
    }
    if event.msg_type == EBaseUserMessages::UmSayTextChannel as u32 {
        let message = CUserMessageSayTextChannel::decode(&event.payload[..]).ok()?;
        return Some(ChatMessage {
            tick: event.tick,
            entity_index: message.player.filter(|&index| index >= 0),
            name: None,
            message: message.text.unwrap_or_default(),
            channel: message.channel.map(|channel| channel.to_string()),
        });
    }
    None
}

/// A flash event: one player blinded by a thrown flashbang (see
/// [`Parser::blinds`]). The attacker is the flash's thrower — which may be a
/// teammate (a team-flash) or the victim themselves (a self-flash).
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Blind {
    /// Tick the flash detonated and the blind began.
    pub tick: i32,
    pub attacker_entity_id: Option<i32>,
    pub attacker_entity_serial: Option<u32>,
    pub attacker_steamid: Option<u64>,
    pub attacker_name: Option<String>,
    pub attacker_side: Option<String>,
    pub attacker_x: Option<f32>,
    pub attacker_y: Option<f32>,
    pub attacker_z: Option<f32>,
    pub victim_entity_id: Option<i32>,
    pub victim_entity_serial: Option<u32>,
    pub victim_steamid: Option<u64>,
    pub victim_name: Option<String>,
    pub victim_side: Option<String>,
    pub victim_x: Option<f32>,
    pub victim_y: Option<f32>,
    pub victim_z: Option<f32>,
    /// Blind duration in seconds (`m_flFlashDuration` at onset).
    pub duration: f32,
}

/// A weapon-item transaction (see [`Parser::item_events`]): a purchase, a
/// pickup, or a drop, with the acting player resolved.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ItemEvent {
    pub tick: i32,
    pub entity_id: Option<i32>,
    pub entity_serial: Option<u32>,
    /// `purchase`, `pickup`, or `drop`.
    pub action: String,
    pub steamid: Option<u64>,
    pub name: Option<String>,
    pub side: Option<String>,
    /// Short weapon name (e.g. `ak47`, `deagle`, `hegrenade`).
    pub item: String,
    pub x: Option<f32>,
    pub y: Option<f32>,
    pub z: Option<f32>,
    /// Steam id of the weapon's original owner (`m_OriginalOwnerXuid*`) — for a
    /// pickup, whose weapon it originally was; equals `steamid` for a purchase.
    pub original_owner_steamid: Option<u64>,
    /// Money spent, for a `purchase` (the actor's account drop that tick). May
    /// bundle other buys made on the same tick.
    pub cost: Option<i32>,
    /// For a `drop`, whether it was dropped near a buy zone (`m_bDroppedNearBuyZone`).
    pub near_buy_zone: Option<bool>,
}

impl Parser {
    /// Every player seen in the demo — Steam id, name, last observed side, and
    /// the team ("clan") name they were playing under.
    ///
    /// Derived from `CCSPlayerController` entities, so bots appear too (with
    /// `steamid` 0). A reconnecting player gets a fresh controller slot; rows
    /// are deduplicated by Steam id, keeping the freshest state.
    ///
    /// Clan names come from the `CCSTeam` entities, which are keyed by team
    /// number — and team numbers swap sides at halftime. They are therefore read
    /// at the same time as each player's side, so both describe the same moment.
    pub fn players(&self) -> Result<Vec<Player>> {
        Ok(self
            .collect_datasets(DatasetSelection {
                players: true,
                ..Default::default()
            })?
            .players)
    }

    /// Every player's state at a single tick.
    ///
    /// Seeks to `tick` (via the nearest preceding full packet) and reads each
    /// active player pawn: position, velocity, eye angles, health, armor, side, and the
    /// controller's Steam id and name.
    pub fn snapshot(&self, tick: i32) -> Result<Vec<PlayerState>> {
        let ctx = self.parse_to_tick(tick)?;
        let keys = SnapshotKeys::resolve(&ctx);
        Ok(Self::player_states(&ctx, &keys))
    }

    /// Every player's state at a queried set of ticks, in one decode pass.
    ///
    /// The sampled ticks are the union of a periodic stride (`every`, gap-robust
    /// — fires once the tick has advanced at least `every` since the last sample,
    /// so demos that skip tick numbers still yield ~one row per `every`) and the
    /// explicit `ticks` set — all restricted to `[start_tick, end_tick]`. When no
    /// stride and no explicit ticks are given, **every** tick in the window is
    /// emitted (a contiguous range). Rows come out in tick order.
    pub fn snapshots_query(
        &self,
        every: Option<i32>,
        ticks: &HashSet<i32>,
        start_tick: i32,
        end_tick: i32,
    ) -> Result<Vec<PlayerState>> {
        let mut chunks =
            self.snapshots_query_chunks::<Vec<PlayerState>>(every, ticks, start_tick, end_tick)?;
        if chunks.len() == 1 {
            return Ok(chunks.pop().unwrap_or_default());
        }
        Ok(chunks.into_iter().flatten().collect())
    }

    /// Collect the same rows as [`Self::snapshots_query`] into per-segment
    /// accumulators, returned in tick order.
    ///
    /// Each segment starts with `C::default()` and extends it with that
    /// segment's player states. Custom column builders can consume owned rows
    /// as callbacks produce them, without retaining a full `Vec<PlayerState>`.
    /// The number of chunks depends on the segment budget and demo keyframes.
    pub fn snapshots_query_chunks<C>(
        &self,
        every: Option<i32>,
        ticks: &HashSet<i32>,
        start_tick: i32,
        end_tick: i32,
    ) -> Result<Vec<C>>
    where
        C: Default + Extend<PlayerState> + Send,
    {
        let filter = snapshot_filter();
        let in_window = move |t: i32| t >= start_tick && t <= end_tick;

        // No sampler: every tick in the window (contiguous range).
        if every.is_none() && ticks.is_empty() {
            return self.collect_state_chunks(
                &filter,
                self.sparse_snapshots(start_tick, end_tick, None)?,
                in_window,
            );
        }

        // Resolve the sampled tick set once, up front, so it does not depend on
        // how the demo is split into parallel segments.
        let mut sampled = every
            .map(|step| self.periodic_ticks(step))
            .transpose()?
            .unwrap_or_default();
        sampled.extend(ticks);
        self.collect_state_chunks(
            &filter,
            self.sparse_snapshots(start_tick, end_tick, Some(sampled.len()))?,
            move |t| sampled.contains(&t) && in_window(t),
        )
    }

    fn periodic_ticks(&self, step: i32) -> Result<HashSet<i32>> {
        let mut sampled = HashSet::new();
        let mut last: Option<i32> = None;
        for t in self.distinct_ticks()? {
            if last.is_none_or(|l| i64::from(t) - i64::from(l) >= i64::from(step)) {
                sampled.insert(t);
                last = Some(t);
            }
        }
        Ok(sampled)
    }

    /// Collect player-state snapshots for every tick matching `predicate`, in one
    /// pass. Parallel segments restore the preceding string tables before
    /// decoding the full packet so weapons inherit their class baselines.
    fn collect_state_chunks<C>(
        &self,
        filter: &HashSet<&str>,
        sparse: bool,
        predicate: impl Fn(i32) -> bool + Sync,
    ) -> Result<Vec<C>>
    where
        C: Default + Extend<PlayerState> + Send,
    {
        let properties = self.tick_property_filter(batch::player_fields(
            DatasetSelection {
                snapshot_every: Some(1),
                ..Default::default()
            },
            false,
        ))?;
        let parallel = properties.is_some() && self.can_segment()?;
        if parallel {
            self.prepare_snapshot_keyframes(sparse)?;
        }
        self.map_segments(parallel, |segment| {
            let collect = |projection: Option<&pbdems2::PropertyFilter>| -> Result<C> {
                let mut out = C::default();
                let mut keys: Option<SnapshotKeys> = None;
                let mut on_tick = |ctx: &Context| {
                    if predicate(ctx.tick()) {
                        let keys = keys.get_or_insert_with(|| SnapshotKeys::resolve(ctx));
                        out.extend(Self::player_states(ctx, keys));
                    }
                };
                match segment {
                    Some(range) if sparse => {
                        for (start, end) in self.snapshot_ranges(range, &predicate)? {
                            self.decode_segment_with_properties(
                                start,
                                end,
                                filter,
                                projection,
                                &mut on_tick,
                            )?;
                        }
                    }
                    Some((start, end)) => self
                        .decode_segment_with_properties(start, end, filter, projection, on_tick)?,
                    None => self.run_dataset_pass(
                        filter,
                        &HashSet::new(),
                        false,
                        projection,
                        |state, _| on_tick(state),
                    )?,
                }
                Ok(out)
            };
            match properties.as_ref() {
                Some(properties) => collect(Some(properties)).or_else(|_| collect(None)),
                None => collect(None),
            }
        })
    }

    /// Per-team economy and buy type for each round.
    ///
    /// One row per (round, side): the side's total equipment value once the buy
    /// is locked (read at freeze end) and its `buy_type` classification. Samples
    /// are retained at candidate round transitions. Knife rounds
    /// are excluded.
    pub fn round_economy(&self) -> Result<Vec<RoundEconomy>> {
        self.round_economy_with_pistols(None)
    }

    /// Read round economy with match-wide pistol round numbers for multipart demos.
    pub fn round_economy_with_pistols(
        &self,
        pistols: Option<&HashSet<i32>>,
    ) -> Result<Vec<RoundEconomy>> {
        let request = DatasetSelection {
            round_economy: true,
            ..Default::default()
        };
        Ok(self
            .collect_batch(request, false)?
            .finish(request, pistols)
            .round_economy)
    }

    fn economy_ticks(rounds: &[Round]) -> HashMap<i32, usize> {
        // Freeze-end tick per round → its index. Knife rounds are skipped: their
        // "buy" is meaningless, and CS2 often numbers the knife round the same as
        // the real first round.
        let mut tick_to_round: HashMap<i32, usize> = HashMap::new();
        for (i, r) in rounds.iter().enumerate() {
            if r.is_knife_round {
                continue;
            }
            let t = r.freeze_end_tick.or(r.start_tick).unwrap_or(r.end_tick);
            tick_to_round.insert(t, i);
        }
        tick_to_round
    }

    fn summarize_round_economy(
        rounds: &[Round],
        tick_to_round: &HashMap<i32, usize>,
        states: impl IntoIterator<Item = impl Into<EconomyPlayer>>,
        pistols: Option<&HashSet<i32>>,
    ) -> Vec<RoundEconomy> {
        // (round index, side) -> (equipment sum, player count), plus each round's
        // per-player side, for detecting the halftime side switch below.
        let mut agg: HashMap<(usize, &'static str), (i32, i32)> = HashMap::new();
        let mut round_sides: HashMap<usize, HashMap<u64, &'static str>> = HashMap::new();
        for player in states {
            let s = player.into();
            if let (Some(&round), Some(side @ ("terrorist" | "counter-terrorist"))) =
                (tick_to_round.get(&s.tick), s.side)
            {
                // Current equipment at freeze end is the finished buy (the
                // round-start field is the pre-buy carry-over).
                let e = agg.entry((round, side)).or_insert((0, 0));
                e.0 += s.equipment_value;
                e.1 += 1;
                if pistols.is_none()
                    && let Some(steamid) = s.steamid
                {
                    round_sides.entry(round).or_default().insert(steamid, side);
                }
            }
        }

        // Pistol rounds: the first round played, plus the first round whose sides
        // are flipped from the previous one (the halftime switch). Overtime's
        // later switches aren't pistols — their equipment classifies normally.
        let mut ordered: Vec<_> = round_sides.keys().copied().collect();
        ordered.sort_unstable();
        let first = ordered.first().copied();
        let switch = ordered.windows(2).find_map(|pair| {
            sides_flipped(&round_sides[&pair[0]], &round_sides[&pair[1]]).then_some(pair[1])
        });
        let pistol = |i: usize| match pistols {
            Some(numbers) => numbers.contains(&rounds[i].round_num),
            None => Some(i) == first || Some(i) == switch,
        };
        let mut out: Vec<RoundEconomy> = agg
            .into_iter()
            .map(
                |((round, side), (equipment_value, n_players))| RoundEconomy {
                    round_num: rounds[round].round_num,
                    side,
                    equipment_value,
                    buy_type: if pistol(round) {
                        "pistol"
                    } else {
                        buy_type(equipment_value)
                    },
                    n_players,
                },
            )
            .collect();
        out.sort_by_key(|r| (r.round_num, r.side));
        out
    }

    /// The ticks on which any of the named game events fired.
    ///
    /// Legacy events use a selective event-only pass. User messages use the
    /// complete event stream because their names come from protobuf messages.
    pub fn event_ticks(&self, names: &HashSet<&str>) -> Result<HashSet<i32>> {
        if names.iter().any(|name| {
            name.starts_with("CS_UM_")
                || name.starts_with("UM_")
                || name.starts_with("UserMessage_")
        }) {
            return Ok(self
                .events_ref()?
                .iter()
                .filter(|event| names.contains(event.name.as_str()))
                .map(|event| event.tick)
                .collect());
        }

        let mut ticks = HashSet::new();
        self.run_to_end_with_legacy_events_filtered(&HashSet::new(), names, |_, events| {
            ticks.extend(events.iter().map(|event| event.tick));
        })?;
        Ok(ticks)
    }

    /// Read every active player pawn's state out of a parsed context, using
    /// field keys resolved once (see [`SnapshotKeys`]) rather than per tick.
    fn player_states(ctx: &Context, keys: &SnapshotKeys) -> Vec<PlayerState> {
        let mut out = Vec::new();
        Self::visit_players(ctx, keys, true, |state| out.push(state));
        out
    }

    /// Economy samples need only identity, side and current equipment.
    fn visit_players(
        ctx: &Context,
        keys: &SnapshotKeys,
        full: bool,
        mut emit: impl FnMut(PlayerState),
    ) {
        let (pk, ck) = (&keys.pawn, &keys.ctrl);
        let mut owners = None;
        for (_, pawn) in ctx.entities().iter() {
            if !pawn.active || pawn.class_id != keys.pawn_class {
                continue;
            }
            let mut state = PlayerState {
                tick: ctx.tick(),
                ..Default::default()
            };
            // Skip reserve/uninitialized pawns: the engine keeps spare
            // `CCSPlayerPawn` entities that sit at the world origin with no team.
            // A pawn in play is always on T or CT — dead players keep their team
            // — so a real team assignment is the reliable signal. (Don't gate on
            // the controller: a live player's controller can momentarily fail to
            // resolve, leaving a real row with no Steam id or name.)
            let team = pawn.get_i64(pk.team);
            if team <= 0 {
                continue;
            }
            state.side = Some(team_name(team));
            fill_snapshot_identity(&mut state, pawn, ctx.entities(), pk, ck, &mut owners);
            state.equipment_value = i32::try_from(pawn.get_i64(keys.equip)).unwrap_or_default();
            if !full {
                emit(state);
                continue;
            }
            if let Some((x, y, z)) = pk.position.world(pawn) {
                (state.x, state.y, state.z) = (Some(x), Some(y), Some(z));
            }
            let velocity = keys.velocity.map(|key| {
                key.and_then(|key| {
                    pawn.fields
                        .contains_key(&key)
                        .then(|| pawn.get_f32(Some(key)))
                })
            });
            [state.velocity_x, state.velocity_y, state.velocity_z] = velocity;
            if let [Some(x), Some(y), Some(z)] = velocity {
                state.velocity = Some(x.mul_add(x, y.mul_add(y, z * z)).sqrt());
            }
            let angles = pawn.get_qangle(keys.angles);
            state.pitch = angles[0];
            state.yaw = angles[1];
            state.health = i32::try_from(pawn.get_i64(keys.health)).unwrap_or_default();
            state.armor = i32::try_from(pawn.get_i64(keys.armor)).unwrap_or_default();
            state.equipment_value_round_start =
                i32::try_from(pawn.get_i64(keys.equip_round_start)).unwrap_or_default();
            state.has_helmet = pawn.get_bool(keys.has_helmet);
            state.has_defuser = pawn.get_bool(keys.has_defuser);
            state.is_crouched = pawn.get_bool(keys.crouched);
            state.is_walking = pawn.get_bool(keys.walking);
            // `FL_ONGROUND` clear ⇒ airborne (mid-jump or falling).
            state.is_jumping = pawn
                .get_u64(keys.flags)
                .is_some_and(|flags| flags & u64::from(FL_ONGROUND) == 0);
            state.is_in_bomb_zone = pawn.get_bool(keys.in_bomb_zone);
            state.is_scoped = pawn.get_bool(keys.scoped);
            state.is_defusing = pawn.get_bool(keys.defusing);
            state.is_blinded = pawn.get_bool(keys.flashing);
            state.flash_duration = pawn.get_f32(keys.flash);
            if let Some(weapon) = pawn
                .get_handle(keys.active_weapon)
                .and_then(|h| ctx.entities().get_by_handle(h))
            {
                state.active_weapon = keys.weapon_resolver.info(weapon).map(|info| info.name);
                if let Some(reload) = keys.weapon_reload.get(&weapon.class_id) {
                    (state.is_reloading, state.is_silent_reloading) = reload.read(weapon);
                }
            } else {
                state.is_reloading = Some(false);
                state.is_silent_reloading = Some(false);
            }
            let count = usize::try_from(pawn.get_i64(keys.weapon_count))
                .unwrap_or_default()
                .min(keys.weapons.len());
            fill_loadout(
                ctx,
                pawn,
                &keys.weapons[..count],
                &keys.weapon_resolver,
                &mut state,
            );
            let grenades = [
                &mut state.he_grenades,
                &mut state.flashbangs,
                &mut state.smoke_grenades,
                &mut state.fire_grenades,
                &mut state.decoy_grenades,
            ];
            for (held, key) in grenades.into_iter().zip(keys.grenade_ammo) {
                if let Some(ammo) = pawn.get_u64(key) {
                    *held = i32::try_from(ammo).unwrap_or(i32::MAX);
                }
            }
            emit(state);
        }
    }

    /// Read the named legacy game events and resolve [`EVENT_PLAYER_ROLES`]
    /// from entity and `userinfo` state at the end of each event tick.
    ///
    /// Use the event's `<role>_pawn` handle first. If it does not resolve to a
    /// pawn, use the slot's controller only when the complete event user ID
    /// matches `userinfo` and any recorded Steam ID agrees with the controller.
    /// The result keeps the raw keys and leaves unavailable player fields empty.
    pub fn events_with_players(&self, names: &HashSet<&str>) -> Result<Vec<PlayerEvent>> {
        let filter: HashSet<&str> = [PLAYER_PAWN_CLASS, PLAYER_CONTROLLER_CLASS]
            .into_iter()
            .collect();
        let pawn_keys = EVENT_PLAYER_ROLES.map(|role| format!("{role}_pawn"));
        let mut keys: Option<EventPlayerKeys> = None;
        let mut rows = Vec::new();
        self.run_to_end_with_legacy_events_filtered(&filter, names, |ctx, events| {
            if events.is_empty() {
                return;
            }
            let k = keys.get_or_insert_with(|| EventPlayerKeys::resolve(ctx));
            for event in events {
                let raw = Keys(&event.keys);
                let players = EVENT_PLAYER_ROLES
                    .iter()
                    .zip(&pawn_keys)
                    .filter_map(|(&role, pawn_key)| event_player(ctx, &raw, role, pawn_key, k))
                    .collect();
                rows.push(PlayerEvent {
                    tick: event.tick,
                    name: event.name.clone(),
                    keys: event.keys.clone(),
                    players,
                });
            }
        })?;
        Ok(rows)
    }

    /// Return chat messages in tick order.
    ///
    /// Decode direct and wrapped `SayText`, `SayText2`, and `SayTextChannel`
    /// user messages.
    pub fn chat(&self) -> Result<Vec<ChatMessage>> {
        Ok(self
            .events_ref()?
            .iter()
            .filter_map(decode_chat_message)
            .collect())
    }

    /// Flash events: one row per player blinded, with the thrower, the victim,
    /// and the blind duration.
    ///
    /// CS2 GOTV demos generally omit the `player_blind` game event (as they omit
    /// chat and round events), so this reconstructs blinds from entity state
    /// instead, which works on every demo. A blind is a rising edge of a pawn's
    /// networked `m_flFlashDuration` — the value at the edge is the blind's
    /// duration in seconds and the pawn is the victim. The thrower is taken from
    /// the `flashbang_detonate` game event on the same tick (blind onsets and
    /// detonations are simultaneous); when several flashes pop on one tick, each
    /// victim is attributed to the nearest detonation by world position.
    ///
    /// Like [`Parser::kills`], this performs a filtered entity decode — built
    /// alongside kills / damages / bomb in [`Parser::event_datasets`].
    pub fn blinds(&self) -> Result<Vec<Blind>> {
        Ok(self
            .event_datasets_selected(EventDatasetSelection::blinds())?
            .blinds)
    }

    /// Weapon-item transactions — purchases, pickups, and drops — reconstructed
    /// from entity state, so they work on demos that omit the `item_purchase`
    /// game event (GOTV/broadcast demos strip it).
    ///
    /// Each player's `m_hMyWeapons` inventory is tracked across ticks: a weapon
    /// entering it is an acquisition, one leaving it is a release. An
    /// acquisition is a **purchase** when the actor's money drops on that tick,
    /// otherwise a **pickup** (a teammate's / enemy's weapon, or their own
    /// dropped one). A release is a **drop** when the weapon is left on the
    /// ground (still a live entity with no owner); a thrown grenade — whose held
    /// entity is consumed — is not a drop. Free default spawn equipment is not
    /// reported (and the knife is excluded entirely). The decode is filtered to
    /// player pawn/controller and known weapon classes.
    pub fn item_events(&self) -> Result<Vec<ItemEvent>> {
        Ok(self
            .collect_datasets(DatasetSelection {
                item_events: true,
                ..Default::default()
            })?
            .item_events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_rollback_preserves_completed_rounds_until_a_full_restart() {
        // A recording can begin mid-match, so round numbers need not start at one.
        let mut tracker = RoundTracker {
            rounds: (14..=16)
                .map(|round_num| Round {
                    round_num,
                    ..Round::default()
                })
                .collect(),
            start_tick: Some(100),
            freeze_end_tick: Some(200),
            prev_freeze: true,
            ..RoundTracker::default()
        };

        tracker.roll_back_to(15);
        let kept: Vec<_> = tracker.rounds.iter().map(|r| r.round_num).collect();
        assert_eq!(kept, [14, 15]);
        assert_eq!(tracker.start_tick, None);
        assert_eq!(tracker.freeze_end_tick, None);
        assert!(!tracker.prev_freeze);

        tracker.roll_back_to(0);
        assert!(tracker.rounds.is_empty());
    }

    /// An active entity with no fields.
    fn entity(index: i32, serial: u32, class: &str) -> Entity {
        Entity::from_fields(index, serial, 0, class, true, Default::default()).unwrap()
    }

    #[test]
    fn grenade_reappearance_starts_a_new_trajectory() {
        let mut tracker = TrajectoryTracker::default();
        let entity = EntityId::new(12, 5);
        let position = (1.0, 2.0, 3.0);

        assert_eq!(tracker.observe(entity, 10, position), Some(10));
        tracker.finish_tick(10);
        tracker.finish_tick(11); // The grenade is out of view.
        assert_eq!(tracker.observe(entity, 12, position), Some(12));
        tracker.finish_tick(12);

        assert_eq!(
            (tracker.end_tick(entity, 10), tracker.end_tick(entity, 12)),
            (10, 12)
        );
    }

    use awpy_proto::proto::{CUserMessageSayText, CUserMessageSayText2};
    use prost::Message as _;

    fn boundary_blind(index: i32, serial: u32, duration: f32) -> Blind {
        Blind {
            tick: 100,
            victim_entity_id: Some(index),
            victim_entity_serial: Some(serial),
            duration,
            ..Default::default()
        }
    }

    fn flash_segment(blind: Blind) -> EventSegment {
        EventSegment {
            first_tick: Some(100),
            events: EventDatasets {
                blinds: vec![blind],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn event_user_id_does_not_follow_a_reused_slot() {
        use crate::entity::{
            CreateStringTable, FieldValue, StringTableContainer, StringTableEntry,
        };
        use awpy_proto::proto::CMsgPlayerInfo;

        let mut entities = EntityContainer::new();
        let mut tables = StringTableContainer::new();
        tables
            .handle_create(CreateStringTable::new("userinfo", 0, Vec::new()))
            .unwrap();
        let write_userinfo = |tables: &mut StringTableContainer, userid, steamid| {
            let info = CMsgPlayerInfo {
                userid: Some(userid),
                steamid: Some(steamid),
                ..Default::default()
            };
            let entry = StringTableEntry::new(Some("0".into()), Some(info.encode_to_vec()));
            tables
                .do_full_update([("userinfo".into(), vec![entry])])
                .unwrap();
        };
        let write_controller = |entities: &mut EntityContainer, serial, steamid| {
            let mut controller = entity(1, serial, PLAYER_CONTROLLER_CLASS);
            controller.fields.insert(0, FieldValue::U64(steamid));
            entities.insert(controller).unwrap();
        };
        let resolve = |entities: &EntityContainer, tables: &StringTableContainer, userid| {
            event_slot_controller(
                entities,
                tables.find_table("userinfo").unwrap(),
                userid,
                Some(0),
            )
            .and_then(|controller| controller.get_u64(Some(0)))
        };

        // Both full user IDs map to slot zero.
        write_controller(&mut entities, 1, 42);
        write_userinfo(&mut tables, 0x100, 42);
        assert_eq!(resolve(&entities, &tables, 0x100), Some(42));

        write_controller(&mut entities, 2, 43);
        assert_eq!(resolve(&entities, &tables, 0x100), None);

        write_userinfo(&mut tables, 0x200, 43);
        assert_eq!(resolve(&entities, &tables, 0x100), None);
        assert_eq!(resolve(&entities, &tables, 0), None);
        assert_eq!(resolve(&entities, &tables, 0x200), Some(43));
    }

    /// Resolves pawn-backed event participants on a demo (set `AWPY_TEST_DEMO`).
    /// Ignored by default; run with `--ignored`.
    #[test]
    #[ignore = "requires AWPY_TEST_DEMO to point at a real .dem file"]
    fn events_with_players_resolves_participants() {
        let path = std::env::var("AWPY_TEST_DEMO").unwrap();
        let parser = Parser::from_file(std::path::Path::new(&path)).unwrap();
        let names = HashSet::from(["player_death", "bomb_pickup"]);
        let events = parser.events_with_players(&names).unwrap();
        let steamid = |event: &PlayerEvent, role: &str| {
            event
                .players
                .iter()
                .find(|player| player.role == role)
                .and_then(|player| player.steamid)
        };

        let deaths: Vec<&PlayerEvent> =
            events.iter().filter(|e| e.name == "player_death").collect();
        let kills = parser.kills().unwrap();
        assert_eq!(deaths.len(), kills.len());
        for (death, kill) in deaths.iter().zip(&kills) {
            assert_eq!(death.tick, kill.tick);
            assert_eq!(steamid(death, "userid"), kill.victim_steamid);
            assert_eq!(steamid(death, "attacker"), kill.attacker_steamid);
        }

        // bomb_pickup carries only `userid_pawn`, no `userid`.
        let pickups: Vec<&PlayerEvent> =
            events.iter().filter(|e| e.name == "bomb_pickup").collect();
        assert!(!pickups.is_empty());
        assert!(pickups.iter().all(|e| steamid(e, "userid").is_some()));
    }

    #[test]
    fn snapshot_identity_follows_controller_into_spectator() {
        use crate::entity::FieldValue;

        let pk = PawnKeys {
            controller: Some(0),
            ..Default::default()
        };
        let ck = CtrlKeys {
            steamid: Some(0),
            player_pawn: Some(1),
            team: Some(2),
            ..Default::default()
        };
        let mut entities = EntityContainer::new();
        let mut pawn = entity(7, 1, PLAYER_PAWN_CLASS);
        let mut controller = entity(2, 1, PLAYER_CONTROLLER_CLASS);
        let handle = |slot| FieldValue::U32((ENTITY_HANDLE_INDEX_MASK + 1) | slot);
        pawn.fields.insert(0, handle(2));
        controller.fields.insert(0, FieldValue::U64(42));
        controller.fields.insert(1, handle(7));
        controller.fields.insert(2, FieldValue::U32(2));
        entities.insert(pawn.clone()).unwrap();
        entities.insert(controller.clone()).unwrap();

        let mut state = PlayerState {
            side: Some("terrorist"),
            ..Default::default()
        };
        fill_snapshot_identity(&mut state, &pawn, &entities, &pk, &ck, &mut None);
        assert_eq!((state.steamid, state.side), (Some(42), Some("terrorist")));

        // The old pawn retains its team and loses its controller handle.
        pawn.fields.insert(0, FieldValue::U32(u32::MAX));
        controller.fields.insert(2, FieldValue::U32(1));
        entities.insert(pawn.clone()).unwrap();
        entities.insert(controller).unwrap();
        fill_snapshot_identity(&mut state, &pawn, &entities, &pk, &ck, &mut None);
        assert_eq!((state.steamid, state.side), (Some(42), Some("spectator")));
    }

    #[test]
    fn round_economy_ignores_spectator_snapshots() {
        let rounds = [Round {
            round_num: 1,
            start_tick: Some(0),
            freeze_end_tick: Some(10),
            end_tick: 100,
            official_end_tick: None,
            winner: 2,
            winner_side: "terrorist".into(),
            reason: 0,
            reason_name: String::new(),
            is_knife_round: false,
        }];
        let states = [
            PlayerState {
                tick: 10,
                side: Some("terrorist"),
                steamid: Some(42),
                equipment_value: 500,
                ..Default::default()
            },
            PlayerState {
                tick: 10,
                side: Some("spectator"),
                steamid: Some(43),
                equipment_value: 1_000,
                ..Default::default()
            },
        ];
        let rows =
            Parser::summarize_round_economy(&rounds, &HashMap::from([(10, 0)]), &states, None);
        let totals: Vec<_> = rows
            .iter()
            .map(|row| (row.side, row.n_players, row.equipment_value))
            .collect();
        assert_eq!(totals, [("terrorist", 1, 500)]);
    }

    #[test]
    fn segment_merge_checks_boundary_blinds_against_the_same_pawn_identity() {
        // (prior flash identity, prior duration, kept): an ongoing flash is not a
        // new blind, but a rising one or a reused pawn slot's is.
        for (serial, previous, kept) in [(2, 3.0, false), (2, 1.0, true), (1, 3.0, true)] {
            let before = EventSegment {
                last_flash: HashMap::from([(EntityId::new(1, serial), previous)]),
                ..Default::default()
            };
            let merged =
                merge_event_segments(vec![before, flash_segment(boundary_blind(1, 2, 3.0))]);
            assert_eq!(merged.events.blinds.len(), usize::from(kept));
        }
    }

    #[test]
    fn segment_merge_keeps_serially_reconstructed_rounds_and_players() {
        let serial = EventSegment {
            rounds: vec![Round::default()],
            players: vec![Player::default()],
            ..Default::default()
        };
        let merged = merge_event_segments(vec![serial]);
        assert_eq!((merged.rounds.len(), merged.players.len()), (1, 1));
    }

    #[test]
    fn segment_merge_uses_prior_damage_weapon_evidence() {
        let pawn = (ENTITY_HANDLE_INDEX_MASK + 1) | 7;
        let before = EventSegment {
            last_weapon: HashMap::from([(pawn, "revolver")]),
            ..Default::default()
        };
        let after = EventSegment {
            events: EventDatasets {
                damages: vec![Damage {
                    weapon: "deagle".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            last_weapon: HashMap::from([(pawn, "deagle")]),
            pending_damage_weapons: vec![(0, pawn)],
            ..Default::default()
        };
        let merged = merge_event_segments(vec![before, EventSegment::default(), after]);
        assert_eq!(merged.events.damages[0].weapon, "revolver");
    }

    #[test]
    fn segment_merge_preserves_event_order_within_a_tick() {
        let parts = ["first", "second"].map(|weapon| EventSegment {
            events: EventDatasets {
                damages: vec![Damage {
                    tick: 100,
                    weapon: weapon.into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        });
        let merged = merge_event_segments(Vec::from(parts));
        let weapons: Vec<_> = merged
            .events
            .damages
            .iter()
            .map(|row| row.weapon.as_str())
            .collect();
        assert_eq!(weapons, ["first", "second"]);
    }

    fn ev(name: &str, tick: i32, keys: &[(&str, &str)]) -> GameEvent {
        GameEvent {
            tick,
            name: name.to_string(),
            msg_type: 0,
            keys: keys
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            payload: Vec::new(),
        }
    }

    #[test]
    fn reload_flags_preserve_unknown_values() {
        use crate::entity::FieldValue;

        for (reload, stealth, expected_silent) in [
            (None, None, None),
            (None, Some(false), None),
            (None, Some(true), None),
            (Some(false), None, None),
            (Some(true), None, None),
            (Some(false), Some(false), Some(false)),
            (Some(false), Some(true), Some(false)),
            (Some(true), Some(false), Some(false)),
            (Some(true), Some(true), Some(true)),
        ] {
            let keys = ReloadKeys {
                reloading: reload.map(|_| 0),
                stealthy: stealth.map(|_| 1),
            };
            let mut weapon = entity(1, 0, "CAK47");
            for (key, value) in [(0, reload), (1, stealth)] {
                if let Some(value) = value {
                    weapon.fields.insert(key, FieldValue::Bool(value));
                }
            }
            assert_eq!(keys.read(&weapon), (reload, expected_silent));
        }
    }

    fn reload_schemas() -> crate::entity::SerializerContainer {
        use crate::entity::{
            BareCharEncoding, DecodeProfile, FlattenedField, FlattenedSerializer,
            FlattenedSerializerDefinition, PreciseQAngleMode, SerializerContainer,
        };

        // The two weapon classes use different field orders.
        SerializerContainer::parse(
            FlattenedSerializer::new(
                vec![
                    FlattenedSerializerDefinition::new(Some(0), vec![0, 1]),
                    FlattenedSerializerDefinition::new(Some(1), vec![1, 0]),
                    FlattenedSerializerDefinition::new(Some(2), vec![0]),
                ],
                [
                    "CAK47",
                    "CDEagle",
                    "CWeaponM4A1",
                    "bool",
                    "m_bInReload",
                    "m_bStealthy",
                ]
                .map(String::from)
                .to_vec(),
                vec![
                    FlattenedField::new(Some(3), Some(4)),
                    FlattenedField::new(Some(3), Some(5)),
                ],
            ),
            DecodeProfile::new(
                BareCharEncoding::NullTerminatedString,
                PreciseQAngleMode::Centered,
            ),
        )
        .unwrap()
    }

    fn reload_weapon(class: &str) -> (ReloadKeys, Entity) {
        let serializers = reload_schemas();
        (
            ReloadKeys::resolve(serializers.get(class).unwrap()),
            entity(1, 0, class),
        )
    }

    #[test]
    fn reload_keys_resolve_each_class_schema() {
        let serializers = reload_schemas();
        for class in ["CAK47", "CDEagle", "CWeaponM4A1"] {
            let schema = serializers.get(class).unwrap();
            let keys = ReloadKeys::resolve(schema);
            assert_eq!(keys.reloading, schema.resolve_field_key("m_bInReload"));
            assert_eq!(keys.stealthy, schema.resolve_field_key("m_bStealthy"));
        }
    }

    #[test]
    fn reload_fields_default_false_when_known_but_unstored() {
        for class in ["CAK47", "CDEagle", "CWeaponM4A1"] {
            let (keys, weapon) = reload_weapon(class);
            assert_eq!(
                keys.read(&weapon),
                (Some(false), keys.stealthy.map(|_| false))
            );
        }
    }

    #[test]
    fn silent_reload_follows_the_current_stealth_flag() {
        use crate::entity::FieldValue;
        for class in ["CAK47", "CDEagle"] {
            for stealthy in [false, true] {
                let (keys, mut weapon) = reload_weapon(class);
                weapon
                    .fields
                    .insert(keys.reloading.unwrap(), FieldValue::Bool(true));
                weapon
                    .fields
                    .insert(keys.stealthy.unwrap(), FieldValue::Bool(stealthy));
                assert_eq!(keys.read(&weapon), (Some(true), Some(stealthy)));
            }
        }
    }

    #[test]
    fn silent_reload_is_unknown_for_missing_or_incompatible_stealth_fields() {
        use crate::entity::FieldValue;
        for class in ["CAK47", "CDEagle", "CWeaponM4A1"] {
            let (keys, mut weapon) = reload_weapon(class);
            weapon
                .fields
                .insert(keys.reloading.unwrap(), FieldValue::Bool(true));
            if let Some(key) = keys.stealthy {
                weapon.fields.insert(key, FieldValue::U32(1));
            }
            assert_eq!(keys.read(&weapon), (Some(true), None));
            weapon
                .fields
                .insert(keys.reloading.unwrap(), FieldValue::Bool(false));
            assert_eq!(keys.read(&weapon), (Some(false), None));
        }
    }

    #[test]
    fn incompatible_reload_fields_keep_both_flags_unknown() {
        use crate::entity::FieldValue;
        let (keys, mut weapon) = reload_weapon("CAK47");
        weapon
            .fields
            .insert(keys.reloading.unwrap(), FieldValue::U32(1));
        assert_eq!(keys.read(&weapon), (None, None));
    }

    #[test]
    fn inactive_weapons_cannot_be_reloading() {
        use crate::entity::FieldValue;
        for class in ["CAK47", "CDEagle", "CWeaponM4A1"] {
            let (keys, mut weapon) = reload_weapon(class);
            weapon
                .fields
                .insert(keys.reloading.unwrap(), FieldValue::Bool(true));
            weapon.active = false;
            assert_eq!(keys.read(&weapon), (Some(false), Some(false)));
        }
    }

    #[test]
    fn controller_fallback_validates_handles_and_prefers_the_current_owner() {
        use crate::entity::FieldValue;

        let keys = PawnKeys {
            controller: Some(0),
            original_controller: Some(1),
            ..Default::default()
        };
        let mut entities = EntityContainer::new();
        for (index, serial, class) in [
            (1, 7, PLAYER_CONTROLLER_CLASS),
            (2, 8, PLAYER_CONTROLLER_CLASS),
            (3, 9, PLAYER_PAWN_CLASS),
        ] {
            entities.insert(entity(index, serial, class)).unwrap();
        }
        let current = (7 << 14) | 1;
        let original = (8 << 14) | 2;
        let reused_slot = (6 << 14) | 1;
        let wrong_class = (9 << 14) | 3;
        for (controller, original_controller, expected) in [
            (Some(current), Some(original), Some(1)),
            (None, Some(original), Some(2)),
            (Some(16_777_215), Some(original), Some(2)),
            (Some(reused_slot), Some(original), Some(2)),
            (Some(wrong_class), Some(original), Some(2)),
            (None, Some(reused_slot), None),
            (None, Some(wrong_class), None),
            (None, None, None),
        ] {
            let mut pawn = entity(4, 1, PLAYER_PAWN_CLASS);
            for (key, handle) in [(0, controller), (1, original_controller)] {
                if let Some(handle) = handle {
                    pawn.fields.insert(key, FieldValue::U32(handle));
                }
            }
            assert_eq!(
                keys.controller(&pawn, &entities).map(|entity| entity.index),
                expected
            );
        }
    }

    #[test]
    fn projectile_thrower_uses_first_handle_that_resolves_to_a_pawn() {
        use crate::entity::FieldValue;

        let mut entities = EntityContainer::new();
        for (index, class) in [
            (1, PLAYER_PAWN_CLASS),
            (2, PLAYER_PAWN_CLASS),
            (3, PLAYER_CONTROLLER_CLASS),
        ] {
            entities.insert(entity(index, 1, class)).unwrap();
        }
        let handle = |index| FieldValue::U32((ENTITY_HANDLE_INDEX_MASK + 1) | index);
        let mut projectile = entity(4, 1, SMOKE_CLASS);
        projectile.fields.insert(1, handle(2));

        for (thrower, expected) in [
            (FieldValue::U32(u32::MAX), 2), // Invalid handle.
            (FieldValue::U32(1), 2),        // Slot 1 with a stale serial.
            (handle(3), 2),                 // Valid handle to a non-pawn.
            (handle(1), 1),                 // Valid thrower takes precedence.
        ] {
            projectile.fields.insert(0, thrower);
            let pawn = projectile_thrower_pawn(&projectile, &entities, [Some(0), Some(1)]);
            assert_eq!(pawn.map(|entity| entity.index), Some(expected));
        }
    }

    #[test]
    fn event_handles_ignore_unused_bits_and_preserve_signed_values() {
        // Valve fixture: pawn 351, serial 165, reported as event handle 1582465375.
        let expected = Some((165 << 14) | 351);
        for tag in 0_u32..128 {
            let raw = (tag << 25) | (165 << 15) | 351;
            assert_eq!(event_entity_handle(i64::from(raw)), expected);
            assert_eq!(event_entity_handle(i64::from(raw as i32)), expected);
        }
        for invalid in [-1, i64::from(u32::MAX), i64::from(u32::MAX) + 1, 1 << 14] {
            assert_eq!(event_entity_handle(invalid), None);
        }
    }

    #[test]
    fn event_handles_resolve_serials_and_reject_reused_slots() {
        use crate::entity::EntityContainer;

        let mut entities = EntityContainer::new();
        for (raw, index, serial) in [
            (1582465375, 351, 165),
            (1968308566, 342, 676),
            (1957364059, 347, 342),
        ] {
            let pawn = entity(index, serial, PLAYER_PAWN_CLASS);
            entities.insert(pawn).unwrap();
            let handle = event_entity_handle(raw).unwrap();
            assert_eq!(entities.get_by_handle(handle).unwrap().serial, serial);

            let replacement = entity(index, serial + 1, PLAYER_PAWN_CLASS);
            entities.insert(replacement).unwrap();
            assert!(entities.get_by_handle(handle).is_none());
        }
    }

    #[test]
    fn direct_say_text2_decodes_as_chat() {
        let payload = CUserMessageSayText2 {
            entityindex: Some(7),
            chat: Some(true),
            messagename: Some("Cstrike_Chat_All".to_string()),
            param1: Some("Player".to_string()),
            param2: Some("hello".to_string()),
            ..Default::default()
        }
        .encode_to_vec();
        for msg_type in [118, 306] {
            let event = GameEvent {
                tick: 42,
                name: crate::user_message_name(msg_type as i32),
                msg_type,
                keys: Vec::new(),
                payload: payload.clone(),
            };

            let chat = decode_chat_message(&event).expect("SayText2 must decode");
            assert_eq!(chat.tick, 42);
            assert_eq!(chat.entity_index, Some(7));
            assert_eq!(chat.name.as_deref(), Some("Player"));
            assert_eq!(chat.message, "hello");
            assert_eq!(chat.channel.as_deref(), Some("Cstrike_Chat_All"));
        }
    }

    #[test]
    fn base_and_legacy_say_text_decode_as_chat() {
        let payload = CUserMessageSayText {
            playerindex: Some(7),
            text: Some("hello".to_string()),
            chat: Some(true),
            ..Default::default()
        }
        .encode_to_vec();
        for msg_type in [117, 305] {
            let event = GameEvent {
                tick: 42,
                name: crate::user_message_name(msg_type as i32),
                msg_type,
                keys: Vec::new(),
                payload: payload.clone(),
            };

            let chat = decode_chat_message(&event).expect("SayText must decode");
            assert_eq!(chat.tick, 42);
            assert_eq!(chat.entity_index, Some(7));
            assert_eq!(chat.message, "hello");
            assert!(chat.name.is_none());
            assert!(chat.channel.is_none());
        }
    }

    #[test]
    fn keys_typed_getters() {
        let e = ev("player_death", 10, &[("userid", "7"), ("headshot", "true")]);
        let k = Keys(&e.keys);
        assert_eq!(k.i32("userid"), 7);
        assert_eq!(k.i64("userid"), 7);
        assert!(k.bool("headshot"));
        assert_eq!(k.i32("missing"), 0);
        assert!(!k.bool("missing"));
        assert_eq!(k.string("userid"), "7");
    }

    #[test]
    fn damage_event_fields_reconstructs_health() {
        let e = ev(
            "player_hurt",
            50,
            &[
                ("userid", "5"),
                ("attacker", "10"),
                ("health", "75"),
                ("armor", "90"),
                ("weapon", "glock"),
                ("dmg_health", "25"),
                ("dmg_armor", "10"),
                ("hitgroup", "3"),
            ],
        );
        let dmg = damage_event_fields(&e);
        assert_eq!(dmg.tick, 50);
        assert_eq!(dmg.weapon, "glock");
        assert_eq!(dmg.hitgroup_name, "stomach");
        assert_eq!(dmg.dmg_health, 25);
        // pre = post + damage
        assert_eq!(dmg.health_post, 75);
        assert_eq!(dmg.health_pre, 100);
        assert_eq!(dmg.armor_post, 90);
        assert_eq!(dmg.armor_pre, 100);
        // Player fields are unresolved until an entity pass fills them.
        assert!(dmg.attacker_name.is_none());
    }

    #[test]
    fn damage_overkill_clamps_pre_health() {
        // A lethal hit reports raw (uncapped) damage, so post + dmg can exceed
        // 100; pre-health must clamp to the 100 HP maximum.
        let e = ev("player_hurt", 10, &[("health", "0"), ("dmg_health", "444")]);
        let dmg = damage_event_fields(&e);
        assert_eq!(dmg.dmg_health, 444); // raw damage is preserved
        assert_eq!(dmg.health_post, 0);
        assert_eq!(dmg.health_pre, 100); // clamped, not 444
    }

    fn kill(tick: i32, attacker: u64, aside: &str, victim: u64, vside: &str) -> Kill {
        Kill {
            tick,
            attacker_steamid: Some(attacker),
            attacker_side: Some(aside.into()),
            victim_steamid: Some(victim),
            victim_side: Some(vside.into()),
            ..Default::default()
        }
    }

    const T: &str = "terrorist";
    const CT: &str = "counter-terrorist";

    #[test]
    fn trade_flags_are_duals() {
        // CT 2 kills T 1; T 3 trades by killing CT 2 inside the window. The first
        // kill's victim was traded, and the second kill *is* that trade.
        let kills = vec![kill(100, 2, CT, 1, T), kill(300, 3, T, 2, CT)];
        let flags = trade_flags(&kills, 320);
        assert_eq!(flags[0], (false, true));
        assert_eq!(flags[1], (true, false));
    }

    #[test]
    fn one_revenge_kill_trades_only_the_earliest_qualifying_death() {
        for (revenge_tick, expected) in [
            (326, [(false, false), (false, true), (true, false)]),
            (426, [(false, true), (false, false), (true, false)]),
        ] {
            // Input order differs from tick order; the oldest death can expire.
            let kills = [
                kill(300, 2, CT, 3, T),
                kill(100, 2, CT, 1, T),
                kill(revenge_tick, 4, T, 2, CT),
            ];
            assert_eq!(trade_flags(&kills, 320), expected);
        }
    }

    #[test]
    fn a_trade_kill_can_itself_be_traded() {
        let kills = [
            kill(100, 2, CT, 1, T),
            kill(150, 2, CT, 3, T),
            kill(200, 4, T, 2, CT),
            kill(250, 5, CT, 4, T),
        ];
        assert_eq!(
            trade_flags(&kills, 320),
            [(false, true), (false, false), (true, true), (true, false)]
        );
    }

    #[test]
    fn equal_tick_deaths_use_input_order() {
        let kills = [
            kill(100, 2, CT, 1, T),
            kill(100, 2, CT, 3, T),
            kill(200, 4, T, 2, CT),
        ];
        assert_eq!(
            trade_flags(&kills, 320),
            [(false, true), (false, false), (true, false)]
        );
    }

    #[test]
    fn trade_flags_respect_the_window() {
        for (tickrate, window) in [(64.0, 336), (128.0, 672)] {
            assert_eq!(trade_ticks(tickrate), window);
            for (delay, traded) in [(window - 1, true), (window, true), (window + 1, false)] {
                let kills = [kill(100, 2, CT, 1, T), kill(100 + delay, 3, T, 2, CT)];
                assert_eq!(
                    trade_flags(&kills, window),
                    [(false, traded), (traded, false)]
                );
            }
        }
    }

    #[test]
    fn a_teammates_revenge_is_required_for_a_trade() {
        // CT 2 kills T 1, then a *fellow CT* kills CT 2 (a team kill). Nobody on
        // T's side avenged the death, so it is not traded.
        let kills = vec![kill(100, 2, CT, 1, T), kill(200, 4, CT, 2, CT)];
        let flags = trade_flags(&kills, 320);
        assert_eq!(flags[0], (false, false));
        assert_eq!(flags[1], (false, false));
    }

    #[test]
    fn trade_flags_follow_ticks_not_input_order() {
        // Same two kills as `trade_flags_are_duals`, supplied out of tick order:
        // the flags must attach to the same kills, positionally.
        let kills = vec![kill(300, 3, T, 2, CT), kill(100, 2, CT, 1, T)];
        let flags = trade_flags(&kills, 320);
        assert_eq!(flags[0], (true, false)); // the tick-300 revenge kill
        assert_eq!(flags[1], (false, true)); // the tick-100 death it avenged
    }

    #[test]
    fn a_death_with_an_unresolved_side_cannot_be_traded() {
        // World / suicide deaths have no victim side, so there is no team to
        // credit a revenge kill to.
        let mut kills = vec![kill(100, 2, CT, 1, T), kill(200, 3, T, 2, CT)];
        kills[0].victim_side = None;
        let flags = trade_flags(&kills, 320);
        assert_eq!(flags[0], (false, false));
        assert_eq!(flags[1], (false, false));
    }
}
