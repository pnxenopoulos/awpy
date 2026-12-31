# Changelog

## 3.8.0

- Update to pbdems2 0.4.5 to reuse decoded field paths and skip groups of
  unrequested integer array elements during replay.
- `Demo.load()` and Rust's `Parser::collect_datasets` now share entity updates
  across tables and decode eligible keyframe segments in parallel. Awpy merges
  results in match order to preserve trades, purchases, projectile paths and
  effect durations. Set `AWPY_TICK_SEGMENTS=1` for continuous playback.
- Pass `snapshot_every=64` to `Demo.load()` to include player samples across
  the match and retrieve them with `demo.snapshots(every=64)`.
- Roster, projectile and item-event queries decode fewer fields. Item tracking
  reuses inventory buffers and resolves player details when the loadout changes.
- Standalone and batch queries share the same combat and round collectors.
  Awpy applies freeze and score changes in match order, including round restores.
  Economy queries retain only the player fields needed to classify buys.
- Opening a multipart demo now validates each recording and caches its rounds
  in one pass. Match-wide pistol detection reuses the economy samples from
  each recording.
- Combat and snapshot queries locate metadata updates concurrently and replay
  them in file order. Short windows and sparse tick lists skip intervals
  without samples and stop after the last requested tick in each interval.
- Bulk loads track pawn, projectile and game-rule slots as entities change.
- `NavMesh.find_area()` uses a spatial index on larger meshes. The new
  `NavMesh.find_areas(points)` accepts batches of XYZ positions. Rust callers
  can use `Nav::indexed()` or `Nav::into_indexed()`.
- Fixed weapon names in `Demo.snapshots()` when a keyframe omits an earlier
  weapon baseline. Parallel queries and direct tick lookups could report
  `mp7` for an MP5-SD or `m4a1` for an M4A1-S in the loadout and inventory.
  [#552](https://github.com/pnxenopoulos/awpy/issues/552)

## 3.7.0

- Win probability predictions, WPA and round plots now default to `catboost-round-win/v3.0.0`.
  The five reason columns use `catboost-round-end/v2.0.0` to divide each side's win probability
  among its possible outcomes. Pass `"kumo-round-end/v1.0.0"` to reproduce the previous model.
  Run `awpy models get` to cache the default models.

- `Demo.encounters()` and `awpy.encounters.find()` now default to `scale="skirmish"`.
  Nearby exchanges that share a player can form one fight, so encounter counts and IDs can change.
  Use `scale="exchange"` to reproduce 3.6.0 results.
- Use `scale="episode"` to group nearby skirmishes, including fights involving different players.
  Skirmishes and episodes each have configurable time, distance, and height limits.
  Both include `source_encounter_ids` for looking up their constituent exchanges.
- Nonlethal utility damage can attach to one nearby skirmish. Isolated utility damage remains
  available at exchange scale, and lethal utility can start a skirmish.

## 3.6.0

- Player WPA combines ordinary kills and nonlethal hits in `damage_wpa`, including the victim's loss.
  Use `damage_wpa` wherever you previously summed `damage_wpa` and `kill_wpa`. Event rows still identify kills.
- On a standalone bomb plant, every identified CT at plant completion receives an equal share
  of the CT probability change, including dead teammates. This balances the planter and helpers' shares
  in player totals.
- `bomb_wpa` replaces `plant_wpa` and includes completed defuses. Every CT shares the gain
  from the last live tick to a certain CT win. Every T shares the matching loss, including dead teammates.
  In `wpa_events()`, plants and defuses both have category `bomb`.

- A round-winning enemy kill receives the change from the preceding tick to a certain win.
  Flash assists and trade recovery split that swing in the usual way.
- `bomb_wpa` includes explosions. Surviving Ts split the remaining gain and surviving CTs split the loss.
  The roster is sampled immediately before the blast.
- `clock_wpa` measures the gain from the last scored event to a CT win on time. Surviving CTs split
  the gain and surviving Ts split the loss. If the round has no earlier scored event, scoring starts at freeze end.

## 3.5.0

- Awpy requires `serde_json` 1.0.157 or later to fix three errors in JSON parsing.

- An encounter can continue when a player joins, leaves, or dies.
  The default contact gap is 1.5 seconds. Fire from both opponents can connect two hits across a longer gap.
- An encounter can include several kills. Awpy keeps a trade kill and the earlier kill in the same encounter.
  The new `trades` column counts trade kills. Each trade kill also counts in `kills`.
- Awpy counts each player's shots only during their time in the encounter.

- Navigation routes can use ladders in both directions when the map permits travel.
- Use `weight="travel_time"` to find the fastest estimated route. Use
  `NavMesh.travel_time()` to get its time in seconds.
- Set `jumps=True` when loading a nav mesh to add standing jumps across gaps and ledges.
  Awpy checks the flight path against the map's player collision mesh.

- `Callouts.place_name()` returns the in-game place name at a world position.
  Supply named boxes to give custom names priority.

- `RoundEndModel.wpa()` now reports total Win Probability Added (WPA) and five components per player.
  The components are damage, kills, trades, flash assists, and bomb plants.
  A traded player can recover part of the loss from their death. Flash assisters share credit for the kill.
  A completed plant gives credit to the planter and to teammates with evidence of site support.
  Use `method="legacy"` for the original player totals.
- `RoundEndModel.wpa_events()` shows each player's or team's share of an event in percentage points.
- `Demo.kill_assists` lists the assisters for each kill. For a trade, `Demo.kills`
  identifies the teammate who died (`traded_steamid`) and the tick of that death (`traded_death_tick`).

## 3.4.0

- Awpy uses pbdems2 0.4.4 and the CS2 protobufs for build `2000951`.
- `awpy.plot` groups functions by plot type. Existing import paths still work.
- `plot.encounter_gif()` saves a slow-motion radar replay with player health, combat events, and encounter times.
- `awpy.WEAPONS` lists the primary and secondary firearms.
- `awpy.encounters.find()` and `Demo.encounters()` return one table for encounters and one for participants.
  An optional aim-angle check includes missed shots.

## 3.3.1

- Keep completed rounds when a match backup is restored. Replace the discarded
  round with its replay instead of clearing the match history.
- Add regression tests for RED Canids vs 9z on Nuke. Check rounds 1 through 24,
  the replayed round 16, and RED Canids' 13–11 win.

## 3.3.0

- Add the `win-prob` extra. `RoundEndModel.predict` gives the round-end reason
  and the CT and T win probabilities at demo ticks.
- Add `RoundEndModel.wpa` to calculate player Win Probability Added (WPA) from
  damage and kills.
- Add `plot.round_win_probability` to plot the CT win probability through a round.
- Add `awpy models get` to download versioned Kumo models.
- Sync CS2 protobufs to build `2000943`.
  In `awpy-proto` 0.2, `CsvcMsgCreateStringTable` loses `uncompressed_size`.

## 3.2.0

- Use pbdems2 0.4.2 to look up grenade ammo slots.
- Add Rust `Parser::events_with_players`. Read legacy events using end-of-tick
  state. Check the full user ID before using a player slot.
- Keep smoke and fire intervals that end at round reset. Fix thrower attribution.
- Add `start_tick` and `end_tick` to grenade trajectories.
- Keep dead players' identities and current teams in snapshots. Count grenades
  from recorded ammo. Exclude spectators from round economy.
- Identify knife and weapon variants in snapshots, inventories, and damage rows.
- Add a contributor guide.

## 3.1.2

- Add `llms.txt`. Put code examples first in the README and guides. Use clear headings.
- Add Google-style docstrings and missing type hints. Match native API docstrings to Python stubs.
- Add `VisibilityChecker.is_visible_many` and `is_occluded_many`. Check many
  segments per call on a rayon pool with the GIL released and return a Boolean
  Polars Series. Answers match `is_visible` exactly.

## 3.1.1

- Update locked TLS dependencies to rustls 0.23.46 and rustls-webpki 0.103.16.

## 3.1.0

- Parse player ticks with names and combat datasets in parallel. Preserve event
  order, late baselines, and flash history across combat segments.
- Use pbdems2 0.4.1 to decode only the properties needed by combat datasets.
  Keep full decoding for round and roster collection and later schema changes.
- Add multipart demos. Pass paths to `Demo` in recording order. Combine stats by
  Steam ID. Keep local ticks with a `part` column. Reject incompatible files,
  missing or overlapping rounds, and splits during live play.
- Return an empty snapshot table when a selected event has no matches.
- Fix ADR and utility damage. Use recorded damage capped at remaining health.
  Exclude extra points from health rounding and cap hits in the same tick.

## 3.0.0

Rust parser for CS2 demos with Python bindings and Polars DataFrames.

- Publish wheels for Python 3.11–3.15 on Linux, macOS, and Windows.
  Python 3.15 uses a stable-ABI wheel built with Python 3.14.
- Release Rust and Python packages from manual workflows with a version check.
- Split tests by behavior and share replay fixtures.
- Correct player IDs in combat events. Convert legacy event handles before serial validation.
- Keep dead players' event IDs through validated original-controller handles.
- Count recorded assisters and active flash throwers once each per kill.
- Match each trade kill to the earliest qualifying death within 5.25 seconds.
  Use the same rule for kill flags, traded deaths, and KAST.
- Require Python Polars 2.x. The lockfile now selects `2.0.0`.
  Awpy dataset schemas are unchanged. See the
  [Polars migration guide](https://docs.pola.rs/releases/upgrade/2/) for changes
  to downstream queries, including lazy-query ordering.
- Shortened documentation and corrected cache, chat, and snapshot descriptions.
- Shared developer CLI helpers for file opening, JSON output, row limits,
  and player labels. Removed redundant output buffers and an unused dependency.
- Simplified Python dataset dispatch and shared map-control dataset selection.
- Combat datasets: `rounds`, `kills`, `damages`, `bomb`, `shots`, `stats`.
- Grenade datasets: `grenades` (trajectories), `fires`, `smokes`, and `blinds`
  (flash events — who was blinded, by whom, and for how long).
- `item_events` — weapon-item transactions (purchases, pickups, and drops),
  reconstructed from inventory state so they work on demos without the
  `item_purchase` event.
- Player datasets: `players` (roster, including each player's team /
  organization name); `snapshots(...)` for per-player state — position,
  velocity (components and 3D speed), health, armor, economy, and loadout — at
  a tick, a list of ticks, a contiguous range
  (`start_tick` / `end_tick`), or sampled across the match by a stride and/or
  event ticks.
- Snapshots now include nullable Boolean `is_reloading` and
  `is_silent_reloading` columns from the active weapon. Both are false when
  there is no active weapon. Missing schema fields on an active weapon remain
  null. The silent-reload mapping has synthetic tests; real-demo validation
  is pending.
- `stats` also reports clutches (`clutches_played`, `clutches_won`, and
  `clutch_1v1` … `clutch_1v5`) and utility (grenade damage, flashes thrown,
  enemies flashed, blind duration dealt); `round_economy` classifies each team's
  buy per round (`pistol` / `eco` / `force` / `full`).
- `kills` flags trades: `is_trade` (this kill avenged a teammate) and
  `victim_traded` (this kill's victim was avenged) — the same classification
  behind `stats.traded_deaths`.
- Metadata: `header`, `tick_rate`, `chat`, `convars`.
- Fixed `Demo.chat`. Awpy now reads user messages that packets store directly
  and messages inside `svc_UserMessage`. It also reads `SayTextChannel`.
- Updated CS2 protobuf definitions to game build `2000924` (source revision
  `11076591`). The generator uses a bundled compiler and removes unsupported
  C++ annotations from temporary inputs. Upstream files stay unchanged.
- Added the required Valve extension definitions. Hit group names now cover
  the engine's `unused` (9) and `special` (11) values.
- Added an advisory protobuf freshness check to CI. Run
  `./scripts/sync-protos.sh --check` to compare local files with upstream without
  changing them. This check does not block CI Check or releases.
- `awpy.SNAPSHOT_PROPERTIES` and `awpy.GAME_EVENTS` — discoverable catalogs of the
  per-player snapshot features (mapped to engine properties) and common events.
- Generic access: `header`, the `events` mapping, and `ticks()` — one natively
  typed row per player per tick, with default props and friendly aliases
  (`X`/`Y`/`Z`, velocity components and 3D speed, `health`, `armor`,
  `team_num`, `name`, `money`).
- Updated pbdems2 to `0.4.0` for field-path fixes and faster decoding.
- Snapshot queries with two to four explicit ticks now use direct keyframe
  seeks when no other selector is set. These queries return only exact ticks,
  in tick order, without duplicates. Single-tick behavior is unchanged.
- Reduced snapshot memory use. Segment columns stay separate, and plain
  numeric columns use their existing buffers when passed to Polars.
- Added isolated Python API benchmarks with output checks, peak memory,
  runtime samples, and environment metadata.
- Enabled level-one optimization for Awpy and pbdems2 in debug builds to
  reduce local and CI test time. Release settings are unchanged.
- Kept the public names of legacy CS user messages after upstream enum renames.
- Fixed weapon variant names in snapshots and item events. Shared entity
  classes now use the item-definition index, with a subclass-token fallback
  when that index is absent or unknown. This distinguishes Deagle/Revolver,
  M4A4/M4A1-S, and P2000/USP-S. Combat event weapon names are unchanged.
- Player, flash, projectile, and inventory tracking keys entities by slot
  plus serial, preventing state
  from leaking when Source 2 reuses a slot. Raw `ticks(players_only=False)` rows
  expose `entity_serial` alongside `entity_id`.
- Combat datasets collect selected game events during entity decoding.
  This removes a separate event scan and unused payload copies.
  `ticks` and `snapshots` decode keyframe segments in parallel.
- Reduced parser overhead in entity-heavy datasets. Field-key caches now use
  numeric class IDs and do not allocate a class-name string for each lookup.
- Fixed truncated command streams. Message, event, and console-variable scans
  now return a parse error instead of incomplete data.
- Faster cold `stats`: combat events, rounds, and the player roster are now
  collected in one filtered pass. Stats-mode shots retain the identity and side
  needed for clutch reconstruction without decoding active-weapon entities.
  Player and blind tracking process only entities changed on the current tick.
- New `Demo.load(*datasets)` plans, batches, and caches compatible datasets.
  Compatible event and projectile tables share passes. Stats reuse combat,
  round, and roster inputs and can collect requested bomb and shot rows.
  `Demo.available_datasets()` lists valid names.
- Enriched event and projectile datasets now expose each resolved entity's
  create serial with its slot. This identity stays stable when Source 2 reuses a
  slot.
- Snapshots now expose `is_blinded` from `m_bFlashing`. The existing
  `flash_duration` is documented as the replicated onset duration, not a
  remaining-time counter. Map control uses both values and no longer treats a
  stale duration as an active blind.
- Event-based snapshot selection decodes only the requested legacy event names
  instead of materializing the complete event stream. Projectile tracking also
  caches invariant thrower data.
- `Demo.player_stats()` reuses decoded inputs and caches both knife-round
  variants. Calling the default form after `demo.stats` no longer parses the
  demo again.
- Steam ID columns now have an explicit `UInt64` type, including empty and
  all-null columns. This prevents accidental floating-point conversion inside
  Awpy datasets.
- Added `tick_to_seconds()` and `seconds_to_tick()` conversion helpers.
- `awpy.plot` for radars, frames, heatmaps, nav meshes, and GIFs (`awpy[plot]`
  extra). `plot.nav` draws a map's walkable areas and can highlight a set of them
  — e.g. a route from `NavMesh.find_path`.
- `awpy.VisibilityChecker` for line-of-sight queries against map meshes, and
  `awpy.NavMesh` for navigation-mesh area lookups and pathfinding.
- `awpy.map_control` estimates control with `raycast`, `vision`, or
  `reachability`;
  `awpy.plot.map_control` shades the radar by controlling side.
- `awpy.data` — map-data cache (mesh / nav / radar assets, versioned releases).
- `awpy` command-line tool; `awpy-dev` developer CLI for parser internals.
