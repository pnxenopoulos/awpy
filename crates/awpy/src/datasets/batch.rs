//! Plan requested datasets together, then feed their collectors in tick order.
use super::items::{ITEM_FIELDS, ItemTracker};
use super::projectiles::ProjectileTracker;
use super::*;
use std::borrow::Cow;

/// Tables to collect in a shared entity replay. Unselected outputs are empty.
#[derive(Clone, Copy, Debug, Default)]
pub struct DatasetSelection {
    pub events: EventDatasetSelection,
    pub projectiles: ProjectileSelection,
    pub rounds: bool,
    pub players: bool,
    pub round_economy: bool,
    pub item_events: bool,
    pub chat: bool,
    /// Include player snapshots at this positive tick interval.
    pub snapshot_every: Option<i32>,
}

/// Owned rows returned by [`Parser::collect_datasets`]. Use
/// [`Parser::player_stats_from`] to compute stats from the events and rounds.
#[derive(Default)]
pub struct Datasets {
    pub events: EventDatasets,
    pub projectiles: Projectiles,
    pub rounds: Vec<Round>,
    pub players: Vec<Player>,
    pub round_economy: Vec<RoundEconomy>,
    pub item_events: Vec<ItemEvent>,
    pub chat: Vec<ChatMessage>,
    pub snapshots: Vec<PlayerState>,
}

fn paths<'a>(fields: &'a [&'a str]) -> impl Iterator<Item = String> + 'a {
    fields.iter().map(|s| (*s).to_owned())
}

/// The union of player and weapon fields consumed by the selected collectors.
/// Keep the network paths next to the corresponding key resolvers.
pub(super) fn player_fields(
    request: DatasetSelection,
    full_shots: bool,
) -> Vec<(&'static str, Vec<String>)> {
    let events = request.events;
    let snapshots = request.snapshot_every.is_some();
    let needs_pawn = events.any()
        || request.projectiles.any()
        || request.item_events
        || snapshots
        || request.round_economy;
    let mut classes = Vec::new();
    if request.players {
        classes.push((
            TEAM_CLASS,
            paths(&["m_iTeamNum", "m_szClanTeamname"]).collect(),
        ));
    }
    if needs_pawn || request.players {
        let mut ctrl = vec!["m_steamID".to_owned(), "m_iszPlayerName".to_owned()];
        if request.players {
            ctrl.push("m_iTeamNum".into());
        }
        if request.item_events {
            ctrl.push("m_pInGameMoneyServices.m_iAccount".into());
        }
        if snapshots {
            ctrl = paths(CTRL_FIELDS).collect();
        }
        if request.round_economy && !snapshots {
            ctrl.extend(paths(&["m_hPlayerPawn", "m_iTeamNum"]));
        }
        classes.push((PLAYER_CONTROLLER_CLASS, ctrl));
    }
    if needs_pawn {
        let mut pawn: Vec<_> = paths(PAWN_FIELDS).collect();
        if events.any() || request.item_events || snapshots {
            pawn.extend(
                [
                    "m_cellX", "m_cellY", "m_cellZ", "m_vecX", "m_vecY", "m_vecZ",
                ]
                .map(|axis| format!("{ORIGIN_PATH}.{axis}")),
            );
        }
        if snapshots {
            pawn.extend(paths(SNAPSHOT_FIELDS));
            pawn.extend(paths(&VELOCITY_PATHS));
            pawn.push("m_pWeaponServices.m_iAmmo".into());
        } else {
            if events.blinds {
                pawn.push("m_flFlashDuration".into());
            }
            if events.shots && full_shots {
                pawn.extend(paths(SHOT_FIELDS));
            } else if events.damages {
                pawn.push("m_pWeaponServices.m_hActiveWeapon".into());
            }
            if request.item_events {
                pawn.push("m_pWeaponServices.m_hMyWeapons".into());
            }
            if request.round_economy {
                pawn.push("m_unCurrentEquipmentValue".into());
            }
        }
        classes.push((PLAYER_PAWN_CLASS, pawn));
    }
    if events.bomb {
        classes.push((PLANTED_C4_CLASS, vec!["m_nBombSite".into()]));
    }
    if snapshots || request.item_events || (events.shots && full_shots) || events.damages {
        for name in weapon_classes() {
            let mut fields = Vec::new();
            if snapshots {
                fields.extend(paths(RELOAD_FIELDS));
            }
            if request.item_events {
                fields.extend(paths(ITEM_FIELDS));
            }
            if snapshots
                || request.item_events
                || (events.damages && VARIANT_CLASSES.contains(&name))
            {
                fields.extend(paths(&VARIANT_FIELDS));
            }
            if events.shots && full_shots {
                fields.extend(paths(&["m_iClip1", "m_fAccuracyPenalty"]));
            }
            if !fields.is_empty() {
                classes.push((name, fields));
            }
        }
    }
    classes
}

impl Parser {
    /// Collect the requested tables together, sharing entity updates and events.
    /// Independent keyframe ranges decode in parallel when the schema and
    /// tick order allow it. Set `AWPY_TICK_SEGMENTS=1` for serial playback.
    pub fn collect_datasets(&self, request: DatasetSelection) -> Result<Datasets> {
        self.collect_selected(request, request.events.shots)
    }

    /// Return reconstructed rounds and the boundary evidence for a recording
    /// in one replay. Used to validate consecutive parts before joining them.
    pub fn rounds_with_coverage(&self) -> Result<(Vec<Round>, RoundCoverage)> {
        let batch = self.collect_batch(
            DatasetSelection {
                rounds: true,
                ..Default::default()
            },
            false,
        )?;
        Ok((batch.data.rounds, batch.coverage))
    }

    pub(super) fn collect_selected(
        &self,
        request: DatasetSelection,
        full_shots: bool,
    ) -> Result<Datasets> {
        Ok(self
            .collect_batch(request, full_shots)?
            .finish(request, None))
    }

    pub(super) fn collect_batch(
        &self,
        request: DatasetSelection,
        full_shots: bool,
    ) -> Result<Batch> {
        let mut fields = player_fields(request, full_shots);
        let collect_rounds = request.rounds || request.round_economy;
        if collect_rounds {
            fields.push((GAME_RULES_CLASS, paths(GAMERULES_FIELDS).collect()));
        }
        if fields.is_empty() {
            let mut batch = Batch::default();
            if request.chat {
                batch.data.chat = self.chat()?;
            }
            return Ok(batch);
        }
        if request.snapshot_every.is_some_and(|step| step < 1) {
            return Err(crate::Error::Parse {
                context: "snapshot_every must be positive".into(),
            });
        }
        let samples = request
            .snapshot_every
            .map(|step| self.periodic_ticks(step))
            .transpose()?;
        let mut classes: HashSet<_> = fields.iter().map(|(name, _)| *name).collect();
        let properties = self.tick_property_filter(fields)?;
        let projectile = ProjectileTracker::new(request.projectiles);
        classes.extend(projectile.classes());
        let mut event_names = request.events.legacy_event_names();
        event_names.extend(projectile.event_names());
        if collect_rounds {
            event_names.insert("player_death");
        }

        let plan = BatchPlan {
            request,
            full_shots,
            samples,
            collect_rounds,
            classes,
            event_names,
        };
        let collect =
            |projection: Option<&pbdems2::PropertyFilter>, parallel: bool| -> Result<Batch> {
                // Standalone rounds and combat share the complete combat stream.
                // A partial selection must never populate the complete cache.
                let events = if !parallel {
                    Cow::Borrowed(&[][..])
                } else if !request.chat
                    && !request.projectiles.any()
                    && (request.events.any() || collect_rounds)
                {
                    Cow::Borrowed(self.combat_bootstrap()?)
                } else {
                    Cow::Owned(self.dataset_events(&plan.event_names, request.chat)?)
                };
                let mut chat = Vec::new();
                if request.chat {
                    chat.extend(self.signon_events()?.iter().filter_map(decode_chat_message));
                }
                let parts = self.map_segments(parallel, |segment| {
                    plan.decode(self, segment, projection, &events)
                })?;
                Ok(self.merge_datasets(request, parts, chat))
            };
        // Discard every worker's partial output before retrying. Malformed
        // update lengths still have the ordinary field decoder as a fallback.
        if properties.is_some()
            && self.can_segment()?
            && let Ok(result) = collect(properties.as_ref(), true)
        {
            return Ok(result);
        }
        match properties.as_ref() {
            Some(properties) => collect(Some(properties), false).or_else(|_| collect(None, false)),
            None => collect(None, false),
        }
    }

    fn merge_datasets(
        &self,
        request: DatasetSelection,
        mut parts: Vec<BatchPart>,
        mut chat: Vec<ChatMessage>,
    ) -> Batch {
        let coverage = (
            parts.iter().find_map(|p| p.coverage.0),
            parts.iter().rev().find_map(|p| p.coverage.1),
        );
        let mut merged = merge_event_segments(
            parts
                .iter_mut()
                .map(|part| std::mem::take(&mut part.combat)),
        );
        self.mark_trades(&mut merged.events.kills);
        let economy;
        (merged.rounds, economy) = merge_rules(
            parts
                .iter_mut()
                .flat_map(|part| std::mem::take(&mut part.rules)),
        );
        if request.events.kills {
            mark_knife_rounds(
                &mut merged.rounds,
                merged
                    .events
                    .kills
                    .iter()
                    .map(|k| (k.tick, k.weapon.as_str())),
            );
        } else {
            mark_knife_rounds(
                &mut merged.rounds,
                parts
                    .iter()
                    .flat_map(|part| part.deaths.iter().map(|(t, w)| (*t, w.as_str()))),
            );
        }
        let mut players = PlayerTracker::default();
        let mut snapshots = Vec::new();
        for part in &mut parts {
            chat.append(&mut part.chat);
            if snapshots.is_empty() {
                snapshots = std::mem::take(&mut part.snapshots);
            } else {
                snapshots.extend(std::mem::take(&mut part.snapshots));
            }
            // Keep disconnected players and preserve information absent from
            // later updates. Deduplicate by Steam ID only after all segments.
            for (id, player) in std::mem::take(&mut part.players.seen) {
                let earlier = players.seen.entry(id).or_default();
                earlier.steamid = player.steamid.or(earlier.steamid);
                if player.name.is_some() {
                    earlier.name = player.name;
                }
                if player.side.is_some() {
                    earlier.side = player.side;
                }
                if player.team_clan_name.is_some() {
                    earlier.team_clan_name = player.team_clan_name;
                }
            }
        }
        merged.players = players.into_players();
        let item_events =
            ItemTracker::merge(parts.iter_mut().map(|part| std::mem::take(&mut part.items)));
        let projectiles = ProjectileTracker::merge(parts.into_iter().map(|part| part.projectiles));
        Batch {
            data: Datasets {
                events: merged.events,
                rounds: merged.rounds,
                players: merged.players,
                projectiles,
                item_events,
                chat,
                snapshots,
                ..Default::default()
            },
            coverage,
            economy,
        }
    }
}

/// Fixed inputs shared by workers. In particular the stride is global
/// and events are decoded once even when they precede a keyframe.
struct BatchPlan {
    request: DatasetSelection,
    full_shots: bool,
    samples: Option<HashSet<i32>>,
    collect_rounds: bool,
    classes: HashSet<&'static str>,
    event_names: HashSet<&'static str>,
}

impl BatchPlan {
    fn decode(
        &self,
        parser: &Parser,
        segment: Option<crate::demo::Segment>,
        projection: Option<&pbdems2::PropertyFilter>,
        events: &[GameEvent],
    ) -> Result<BatchPart> {
        let request = self.request;
        let has_prior = segment.is_some_and(|(start, _)| start.is_some());
        let mut part = BatchPart {
            projectiles: ProjectileTracker::new(request.projectiles),
            ..Default::default()
        };
        let mut combat = CombatTracker::default();
        let mut reader = RuleReader::default();
        let mut keys = None;
        let observe = |ctx: &Context, events: &[GameEvent]| {
            if request.chat {
                part.chat
                    .extend(events.iter().filter_map(decode_chat_message));
            }
            if self.collect_rounds && !request.events.kills && !events.is_empty() {
                part.deaths.extend(
                    events
                        .iter()
                        .filter(|e| e.name == "player_death")
                        .map(|e| (e.tick, Keys(&e.keys).string("weapon"))),
                );
            }
            if request.events.any() {
                combat.observe(ctx, events, request.events, self.full_shots, has_prior);
            }
            if request.players {
                part.players.observe(ctx);
            }
            if request.projectiles.any() {
                part.projectiles.observe(ctx, events);
            }
            if request.item_events {
                part.items.observe(ctx, has_prior);
            }

            // Sampling is planned across the whole match. A segment
            // boundary must never reset the stride or the round clock.
            let tick = ctx.tick();
            let sample = self
                .samples
                .as_ref()
                .is_some_and(|ticks| ticks.contains(&tick));
            let change = if self.collect_rounds {
                reader
                    .read(ctx)
                    .filter(|&rules| part.rules.last().is_none_or(|last| last.rules != rules))
            } else {
                None
            };
            let buy = request.round_economy && change.is_some();
            let mut players = Vec::new();
            if sample || buy {
                let keys = keys.get_or_insert_with(|| SnapshotKeys::resolve(ctx));
                Parser::visit_players(ctx, keys, sample, |state| {
                    if buy {
                        players.push(EconomyPlayer::from(&state));
                    }
                    if sample {
                        part.snapshots.push(state);
                    }
                });
            }
            if let Some(rules) = change {
                part.rules.push(RoundSample {
                    tick,
                    rules,
                    players,
                });
            }
        };
        if let Some(range) = segment {
            parser.decode_event_range(range, &self.classes, projection, events, observe)?;
        } else {
            parser.run_dataset_pass(
                &self.classes,
                &self.event_names,
                request.chat,
                projection,
                observe,
            )?;
        }
        part.coverage = reader.coverage;
        part.combat = combat.segment;
        Ok(part)
    }
}

#[derive(Default)]
struct BatchPart {
    combat: EventSegment,
    rules: Vec<RoundSample>,
    coverage: RoundCoverage,
    deaths: Vec<(i32, String)>,
    players: PlayerTracker,
    projectiles: ProjectileTracker,
    items: ItemTracker,
    chat: Vec<ChatMessage>,
    snapshots: Vec<PlayerState>,
}

fn merge_rules(samples: impl Iterator<Item = RoundSample>) -> (Vec<Round>, Vec<EconomyPlayer>) {
    let mut tracker = RoundTracker::default();
    let mut states = Vec::new();
    for sample in samples {
        let tick = sample.tick;
        tracker.advance(tick, sample.rules);
        // A missing freeze end falls back to the round start or end.
        if tracker.start_tick == Some(tick)
            || tracker.freeze_end_tick == Some(tick)
            || tracker
                .rounds
                .last()
                .is_some_and(|round| round.end_tick == tick)
        {
            states.extend(sample.players);
        }
    }
    (tracker.rounds, states)
}

/// Keep each segment's first sample, since the preceding state is unknown
/// until the ordered merge. A freeze or a restored round can span many cuts.
struct RoundSample {
    tick: i32,
    rules: RuleState,
    players: Vec<EconomyPlayer>,
}

/// Only the fields used to classify a team's buy survive the segment merge.
pub(super) struct EconomyPlayer {
    pub(super) tick: i32,
    pub(super) steamid: Option<u64>,
    pub(super) side: Option<&'static str>,
    pub(super) equipment_value: i32,
}

impl From<&PlayerState> for EconomyPlayer {
    fn from(state: &PlayerState) -> Self {
        Self {
            tick: state.tick,
            steamid: state.steamid,
            side: state.side,
            equipment_value: state.equipment_value,
        }
    }
}

#[derive(Default)]
pub(super) struct Batch {
    data: Datasets,
    coverage: RoundCoverage,
    economy: Vec<EconomyPlayer>,
}

impl Batch {
    pub(super) fn finish(
        mut self,
        request: DatasetSelection,
        pistols: Option<&HashSet<i32>>,
    ) -> Datasets {
        if request.round_economy {
            self.data.round_economy = Parser::summarize_round_economy(
                &self.data.rounds,
                &Parser::economy_ticks(&self.data.rounds),
                self.economy,
                pistols,
            );
        }
        if !request.rounds {
            self.data.rounds.clear();
        }
        self.data
    }
}

/// Carry the starting pistol and first side switch across consecutive recordings.
/// Use a fresh value for each match and pass its parts in playback order.
#[derive(Default)]
pub struct MatchEconomy {
    pistols: HashSet<i32>,
    previous: HashMap<u64, &'static str>,
}

impl MatchEconomy {
    /// Collect the requested tables and economy from the same replay of one part.
    pub fn collect_part(
        &mut self,
        parser: &Parser,
        mut request: DatasetSelection,
    ) -> Result<Datasets> {
        request.round_economy = true;
        let batch = parser.collect_batch(request, request.events.shots)?;
        for round in batch.data.rounds.iter().filter(|r| !r.is_knife_round) {
            if self.pistols.len() == 2 {
                break;
            }
            let current = batch
                .economy
                .iter()
                .filter(|s| Some(s.tick) == round.freeze_end_tick)
                .filter(|s| matches!(s.side, Some("terrorist" | "counter-terrorist")))
                .filter_map(|s| s.steamid.filter(|&id| id != 0).zip(s.side))
                .collect::<HashMap<_, _>>();
            if self.pistols.is_empty() || sides_flipped(&self.previous, &current) {
                self.pistols.insert(round.round_num);
            }
            if !current.is_empty() {
                self.previous = current;
            }
        }
        Ok(batch.finish(request, Some(&self.pistols)))
    }
}
