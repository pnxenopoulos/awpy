# Datasets

```python
from awpy import Demo

demo = Demo("match.dem")
demo.load("players", "stats")
print(Demo.available_datasets())
print(demo.stats)
```

Dataset properties on `Demo` return cached Polars DataFrames with typed columns.

<a id="batch-loading"></a>

## Load Awpy datasets in one request

Use `Demo.load()` when an analysis needs several datasets:

```python
demo.load("players", "stats")
players = demo.players
stats = demo.stats
```

The method returns `None` and caches the requested DataFrames.
It validates all names before decoding and skips cached datasets.
Use `Demo.available_datasets()` to list valid names.

For a mixed request, Awpy reads the entity fields needed by the selected
datasets in one pass. For example, collect grenade trajectories, item events,
round economy and one player sample every 64 ticks together.

```python
demo.load("grenades", "item_events", "round_economy", snapshot_every=64)
positions = demo.snapshots(every=64)
```

`snapshot_every` must be a positive number of ticks. Only the most recently
requested interval is cached. A different interval, a tick window, explicit
ticks or an event filter runs a separate query. Calling `snapshots()` directly
does not replace the cached interval. In multipart demos each file keeps its
own sample. Round economy uses the game clock to find the end of freeze time,
so changing the snapshot interval has no effect on buy classifications.

To load a full match, request all tables and a sampling interval together.

```python
demo.load(*Demo.available_datasets(), snapshot_every=64)
```

Awpy divides eligible demos at full packets and decodes the segments in
parallel. Each worker shares entity updates between the selected tables.
The sample interval applies across the whole demo. Awpy merges results in
match order so trades, purchases, grenade paths and smoke or fire durations
can span a boundary. A round restore can discard an earlier round.

The segment limit defaults to the available CPU count. Lower
`AWPY_TICK_SEGMENTS` to reduce concurrent memory use or set it to `1` for
continuous playback. Awpy also uses continuous playback when the recording
lacks usable keyframes, the clock rewinds or the schema changes.
Standalone combat, round and economy queries can also run in parallel.

Stats reuse combat, round and roster inputs. Direct property access prepares the corresponding
combat or projectile group. Use `load()` to limit collection to selected tables.

Entity rows expose a slot (`entity_id`) and generation (`entity_serial`).
Use both as the identity: the engine can reuse slots after deletion.

All Steam ID columns use Polars `UInt64`, including columns that are empty or
contain only null values. Keep this type when you join datasets. To convert a
dataset to pandas without a floating-point conversion, use Arrow extension
arrays:

```python
pandas_kills = demo.kills.to_pandas(use_pyarrow_extension_array=True)
```

This conversion requires `pyarrow`. The default NumPy-backed pandas conversion
cannot represent nullable integers and can change a nullable Steam ID column to
`float64`.

<a id="rounds"></a>

## Read Awpy rounds data

```python
demo.rounds
```

One row per round, reconstructed from `CCSGameRules`.
Round events are not required. Overtime rounds are included.

| Column | Type | Description |
| --- | --- | --- |
| `round_num` | i32 | 1-indexed round number (`m_totalRoundsPlayed` at round end). |
| `start_tick` | i32? | Tick the round's freeze time began (null if not observed). |
| `freeze_end_tick` | i32? | Tick freeze time ended and play began. |
| `end_tick` | i32 | Tick the round was decided (a winner was set). |
| `official_end_tick` | i32? | Tick the round *officially* ended (post-round reset, ≈ the next round's freeze start); null for the last round. |
| `winner` | i32 | Winning team number (2 = terrorist, 3 = counter-terrorist). |
| `winner_side` | str | Winning side name. |
| `reason` | i32 | Raw round-end reason code (`RoundEndReason_t`). |
| `reason_name` | str | Human-readable reason (e.g. `bomb_defused`, `ct_win`). |
| `is_knife_round` | bool | Whether this is a knife round — a side-decider round where every kill is a melee (knife) kill, with no firearm or grenade kills. Excluded from `stats` by default. |

```python
# Final score by side
demo.rounds.group_by("winner_side").len()
```

(encounter-search)=
## Find encounters

`demo.encounters()` and `awpy.encounters.find(demo)` return the same two Polars tables.
Each encounter has an ID. IDs start at 1 for each search. The default scale is
`"skirmish"`. Use `scale="exchange"` for the previous encounter definition.
This example selects the participants in encounters with a trade kill.

```python
import polars as pl
from awpy import Demo

demo = Demo("match.dem")
encounters, encounter_players = demo.encounters()
trades = encounters.filter(pl.col("trades") > 0)
participants = encounter_players.join(trades, on="encounter_id", how="semi")
```

| Scale | How contacts are grouped | Parameters and defaults |
| --- | --- | --- |
| `"exchange"` | Track opponents in contact, including trades and return fire. | `max_gap_seconds=1.5`, `aim_tolerance_degrees=None` |
| `"skirmish"` | Join exchanges when two combat contacts share a player and their targets are close in time and space. | `skirmish_gap_seconds=4.0`, `skirmish_radius=650.0`, `skirmish_max_height=128.0` |
| `"episode"` | Join nearby skirmishes, including contacts involving entirely different players. | `episode_gap_seconds=8.0`, `episode_radius=800.0`, `episode_max_height=128.0` |

This search builds exchanges with a one-second gap, joins them into skirmishes
with the default settings, and groups skirmishes into episodes.

```python
episodes, players = demo.encounters(
    scale="episode", max_gap_seconds=1.0, episode_gap_seconds=6.0, episode_radius=600.0
)
exchanges, _ = demo.encounters(scale="exchange", max_gap_seconds=1.0)
first_episode = episodes.head(1).explode("source_encounter_ids")
children = exchanges.join(first_episode, left_on="encounter_id", right_on="source_encounter_ids", how="semi")
```

Radius is the maximum 3D distance between the two targets at contact time, in
Hammer units. Height limits the vertical component of that distance. Both limits
and the time limit are inclusive. Contacts with missing positions can belong to an
exchange but cannot establish a spatial link. Links are transitive, so a group
can last longer than the gap or extend beyond the radius. Each round and
recording part is grouped separately.

Nonlethal utility damage stays in the exchange table. A utility-only exchange
can attach to one skirmish through a shared player under the skirmish limits.
The closest contact in time wins, then the shortest distance, then the earliest
exchange ID. Unattached utility-only exchanges appear only at exchange scale.
Lethal utility can start a skirmish. Attached exchanges contribute their
participants, damage and time bounds. Only combat contacts can link two skirmishes.

By default, a contact occurs when one living opponent damages or kills another.
Melee and utility damage count. Awpy checks contacts from the end of freeze time
through the tick that decides the round. An encounter can last one tick.

- **Participants.** Two opponents stay in contact for `max_gap_seconds` (default 1.5 seconds).
  Other players can join or leave the encounter. Separate encounters can occur at the same time.
  If active groups join or split, new contacts start new groups.
- **Kills.** Surviving opponents can continue the encounter after a kill.
  If a kill ends contact, the killer's next contact with an opponent can continue the encounter within the same time limit.
- **Trades.** Awpy keeps a {ref}`trade kill <kill-trades>` with the earlier kill of the teammate.
  The trade window is 5.25 seconds. A series of trades can form one encounter.
- **Shots between contacts.** Two contacts between the same opponents can belong to one encounter across a longer gap.
  Each opponent must fire between the contacts. Each pause in that player's fire must stay within the contact limit.
  This includes the pauses before the first shot and after the last shot.
  Contact with a different opponent between these ticks breaks the link.

Use `scale="exchange", max_gap_seconds=0` to group only contacts on the same tick.

To include missed shots as contacts, set `aim_tolerance_degrees` to a value above 0 and at most 90.
Awpy checks shots on ticks when the shooter has no confirmed firearm hit.
Awpy uses the map's collision mesh to check visibility.
Exactly one visible opponent's eye position must be within the angle.
Smoke, recoil, and bullet spread can affect the estimate.

| Encounter column | Meaning |
| --- | --- |
| `encounter_id`, `round_num` | Encounter key and match round. |
| `source_encounter_ids` | At skirmish and episode scales, the IDs of all constituent exchanges, including attached utility. Use the same exchange gap and aim tolerance when looking them up. |
| `start_tick`, `end_tick` | First and last contact ticks, including a death that ends the encounter. |
| `n_players`, `kills` | Number of participants and number of enemy kills. |
| `trades` | Number of trade kills for which the teammate also died in this encounter. Each trade kill also counts in `kills`. |
| `inferred_shots` | Number of shots the optional aim check adds as contacts. |
| `end_reason` | `death`, `membership_change` (active fights joined or split), `inactivity` (all contacts expired), or `round_end`. A group inherits the reason from its last exchange, preferring a death when end ticks tie. |

| Participant column | Meaning |
| --- | --- |
| `encounter_id`, `steamid` | One row per participant. Steam IDs are UInt64. |
| `shots_fired` | Firearm shots during the player's active intervals in the encounter. This count can include shots at other targets. |
| `damage_dealt`, `damage_taken` | Health points the player took from opponents or lost to opponents. Damage cannot exceed the target's remaining health. |
| `kills`, `died` | Number of opponents the player killed and whether the player died in the encounter. |
| `snapshot_tick`, `name`, `side` | Tick, name, and side one tick before the encounter starts. If the sample is missing, these fields and the starting state are null. |
| `health_before`, `armor_before`, `primary_weapon_before`, `active_weapon_before`, `equipment_value_before`, `x_before`, `y_before`, `z_before` | Starting health, armor, loadout, equipment value, and world position. |

For multipart demos, both tables include `part`. Part numbers start at zero.
Each encounter belongs to one round in one part. Tick numbers refer to that part.

<a id="kills"></a>

## Read Awpy kills data

```python
demo.kills
```

One row per `player_death` event. Entity decoding resolves participants and
positions, so this costs more than reading raw events.

For each of `attacker`, `victim`, `assister`:

| Column | Type | Description |
| --- | --- | --- |
| `<who>_entity_id` | i32? | Player-pawn entity slot. |
| `<who>_entity_serial` | u32? | Player-pawn entity generation. |
| `<who>_steamid` | u64? | 64-bit Steam id (from the controller's `m_steamID`). |
| `<who>_name` | str? | Display name (`m_iszPlayerName`). |
| `<who>_side` | str? | `terrorist` / `counter-terrorist`. |
| `<who>_x` / `_y` / `_z` | f32? | World position (Hammer units) at the kill tick. |

Each kill also has `tick`, `weapon`, `headshot`, `assist_flash`, `dominated`,
`noscope`, `penetrated`, `revenge`, `thrusmoke`, `hitgroup`, and `hitgroup_name`.
Missing participant data has a null value.

(kill-trades)=
### Trades

A **trade** occurs when a player kills the opponent who killed a teammate within the previous 5.25 seconds.
Each revenge kill matches the earliest eligible death on an earlier tick. If two deaths have the same tick,
Awpy uses event order. Each death can have one match.

| Column | Type | Meaning |
| --- | --- | --- |
| `is_trade` | bool | True on the revenge kill. |
| `victim_traded` | bool | True on the earlier kill. This flag contributes to `traded_deaths`. |
| `traded_death_tick` | i32? | Tick of the earlier death, on the revenge kill. |
| `traded_steamid` | u64? | Steam ID of the teammate who died, on the revenge kill. |

A kill can have both flags.

```python
import polars as pl

# Headshot rate per weapon
kills = demo.kills
kills.group_by("weapon").agg(
    total=pl.len(),
    hs_rate=pl.col("headshot").mean(),
).sort("total", descending=True)

# Kills by side
kills.group_by("attacker_side").len()

# Who trades for their team the most?
kills.filter(pl.col("is_trade")).group_by("attacker_name").len().sort("len", descending=True)

# Fraction of each player's deaths that a teammate traded
kills.group_by("victim_name").agg(
    deaths=pl.len(),
    traded=pl.col("victim_traded").sum(),
).with_columns(trade_rate=pl.col("traded") / pl.col("deaths"))
```

(kill-assists)=
## Read assists for each kill

`demo.kill_assists` has one row per assister per kill. Awpy includes the recorded assister
and teammates whose flash still blinds the victim at death. Each player appears once per kill.
The `demo.kills` table contains the single assister that the game recorded.

| Column | Meaning |
| --- | --- |
| `tick`, `attacker_steamid`, `victim_steamid` | Kill tick, attacker, and victim. |
| `steamid` | Steam ID of the assister. |
| `flash` | True for a recorded flash assist or a match to an active flash. |
| `part` | Recording index in a multipart demo. |

<a id="damages"></a>

## Read Awpy damages data

```python
demo.damages
```

One row per `player_hurt` game event, with the attacker and victim resolved to a
Steam id, name, side, and world position (like `kills`), plus the victim's
health/armor before and after the hit.

For each of `attacker`, `victim`: `<who>_entity_id`, `<who>_entity_serial`,
`<who>_steamid`, `<who>_name`, `<who>_side`, and `<who>_x` / `_y` / `_z`.
Other columns: `weapon`, `dmg_health`, `dmg_armor`, `hitgroup`, `hitgroup_name`,
`health_pre`, `health_post`, `armor_pre`, `armor_post`, and `tick`.

Awpy resolves weapon variants such as `usp_silencer`, `m4a1_silencer`, and
`revolver` when the replay identifies the weapon.
Pre-hit values are estimates: `post + damage`, capped at 100.
They are not recorded pre-hit values. Do not use `health_pre` to cap successive hits.
Raw damage can exceed the victim's remaining health.
`stats` caps event damage at the previous reported health; it does not sum health changes.

<a id="bomb"></a>

## Read Awpy bomb data

```python
demo.bomb
```

Bomb actions with the acting player and their position. Columns: `tick`,
`event` (one of `pickup`, `drop`, `start_plant`, `interrupt_plant`,
`finish_plant`, `defuse`), `entity_id`, `entity_serial`, `steamid`, `name`,
`bombsite` (`A` / `B`; null before the plant), `x`, `y`, `z`.

`start_plant` and `interrupt_plant` rows require the corresponding events.

<a id="grenades"></a>

## Read Awpy grenades data

```python
demo.grenades
```

Awpy records a grenade's first observed position and each position change.
The columns are `tick`, `thrower_name`, `thrower_steamid`, `thrower_side`,
`type`, `entity_id`, `entity_serial`, `x`, `y`, `z`, `start_tick`, and
`end_tick`.

Awpy tries the projectile's thrower handle first and then its owner handle.

The start and end ticks bound each observed trajectory. The end includes
stationary ticks. When a grenade leaves view and returns, it starts a new
trajectory with the same entity ID and serial. Use `entity_id`,
`entity_serial`, and `start_tick` to identify a trajectory within a demo part.

<a id="fires--smokes"></a>
<a id="fires-smokes"></a>

## Read Awpy fire and smoke intervals

```python
demo.fires    # burning infernos (molotov / incendiary)
demo.smokes   # deployed smoke clouds
```

**One row per fire / smoke.** Columns: `start_tick`, `end_tick`,
`thrower_name`, `thrower_steamid`, `thrower_side`, `entity_id`,
`entity_serial`, `x`, `y`, `z`. `fires` also has a `type` column.

Fire intervals start at `inferno_startburn`. Smoke intervals start at
`smokegrenade_detonate`. The expire event sets `end_tick` when present. If a
round reset removes the effect without an expire event, `end_tick` is the
last tick when Awpy saw that effect active.

Awpy reads the thrower from the projectile's thrower or owner handle.

Use an interval join to find player samples during fires.
Apply a spatial filter to test whether a player was inside a fire:

```python
import polars as pl

pos = demo.snapshots(start_tick=demo.fires["start_tick"].min(), end_tick=demo.fires["end_tick"].max())
in_fire = pos.join_where(
    demo.fires,
    pl.col("tick") >= pl.col("start_tick"),
    pl.col("tick") <= pl.col("end_tick"),
)
```

<a id="shots"></a>

## Read Awpy shots data

```python
demo.shots
```

One row per `weapon_fire` event, with the shooter's state and active-weapon
state. Columns: `tick`, `entity_id`, `entity_serial`, `steamid`, `name`, `side`,
`x`, `y`, `z`, `pitch`, `yaw`, `weapon`, `scoped`, `inaccuracy` (the
weapon's networked accuracy penalty), and `num_bullets_remaining` (active
weapon's clip).

<a id="blinds"></a>

## Read Awpy blinds data

```python
demo.blinds
```

One row per **flash event** — a player blinded by a flashbang — resolved like
`kills`: the `attacker` (the flash's thrower) and `victim` (the blinded player)
each get a Steam id, name, side, and world position, plus a `duration`.

| Column | Type | Description |
| --- | --- | --- |
| `tick` | i32 | Tick the flash detonated and the blind began. |
| `attacker_steamid` / `_name` / `_side` / `_x` / `_y` / `_z` | | The flash's thrower. |
| `attacker_entity_id` / `attacker_entity_serial` | | The thrower's pawn identity. |
| `victim_entity_id` / `victim_entity_serial` | | The blinded pawn's identity. |
| `victim_steamid` / `_name` / `_side` / `_x` / `_y` / `_z` | | The blinded player. |
| `duration` | f32 | Blind duration in seconds. |

The attacker may be a teammate (a team-flash) or the victim themselves (a
self-flash), so filter on `attacker_side` / `victim_side` or compare Steam ids
as needed.

Awpy reconstructs blinds from increases in a pawn's flash duration.
It attributes the flash to a `flashbang_detonate` event on the same tick.
Without those events, the result is empty.

```python
# Enemy flashes only, longest first
import polars as pl
demo.blinds.filter(pl.col("attacker_side") != pl.col("victim_side")).sort(
    "duration", descending=True
)
```

<a id="item_events"></a>
<a id="item-events"></a>

## Read Awpy item_events data

```python
demo.item_events
```

Weapon-item transactions — **purchases, pickups, and drops** — one row each,
with the acting player resolved.

| Column | Type | Description |
| --- | --- | --- |
| `tick` | i32 | Tick the transaction occurred. |
| `action` | str | `purchase`, `pickup`, or `drop`. |
| `entity_id` / `entity_serial` | | The acting player's pawn identity. |
| `steamid` / `name` / `side` | | The acting player. |
| `item` | str | Short weapon name (e.g. `ak47`, `deagle`, `hegrenade`). |
| `x` / `y` / `z` | f32? | The player's world position. |
| `original_owner_steamid` | u64? | Steam id of the weapon's original owner. For a `pickup`, whose weapon it originally was; equals `steamid` for a `purchase`. |
| `cost` | i32? | Money spent, for a `purchase` (null otherwise). May bundle other buys made on the same tick. |
| `near_buy_zone` | bool? | For a `drop`, whether it was dropped near a buy zone (e.g. dropping a weapon for a teammate); null otherwise. |

Awpy tracks each player's inventory (`m_hMyWeapons`).
An acquired weapon is a purchase if money decreases on that tick; otherwise,
it is a pickup. A weapon left on the ground is a drop.
Thrown grenades, knives, and free default equipment are excluded.

Scope is weapon-type items (guns, pistols, grenades, C4, taser). Armor, helmet,
and defuser purchases are not included (they are pawn fields, not weapon
entities). Note that C4 pickups/drops also appear, in resolved form, in the
`bomb` dataset.

```python
# Every player's buy on the pistol round
import polars as pl
r1 = demo.rounds.row(0, named=True)
demo.item_events.filter(
    (pl.col("action") == "purchase")
    & (pl.col("tick") >= r1["start_tick"])
    & (pl.col("tick") <= r1["freeze_end_tick"])
).select("name", "item", "cost")

# Guns picked up off the ground (someone else's weapon)
demo.item_events.filter(
    (pl.col("action") == "pickup")
    & (pl.col("original_owner_steamid") != pl.col("steamid"))
)
```

<a id="stats"></a>

## Read Awpy stats data

```python
demo.stats
```

One row per player, aggregating the kill / damage / round datasets into the
common scoreboard metrics. Columns: `steamid`, `name`, `rounds_played`, `kills`,
`deaths`, `assists`, `flash_assists`, `headshot_kills`, `headshot_pct`,
`opening_kills`, `opening_deaths`, `traded_deaths`, `multikill_2k` …
`multikill_5k`, `kast`, `adr`, clutches (`clutches_played`, `clutches_won`,
`clutch_1v1` … `clutch_1v5`), plus utility: `utility_damage`, `flashes_thrown`,
`enemies_flashed`, `flash_duration_dealt`.

The `assists` count includes flash assists. To check the totals, select the same rounds
in the {ref}`kill assist table <kill-assists>` and the scoreboard.

See {doc}`reference` for metric definitions.
KAST is the percentage of rounds with a kill, assist, survival, or traded death.
ADR is the average recorded enemy damage per round, capped at remaining health.

Every player is treated as having played every round (the denominator for KAST
and ADR is the match's round count), so players who join or leave mid-match are
approximate.

Knife rounds are excluded from counts and denominators by default.
Set `include_knife_rounds=True` to include them:

```python
demo.stats                                    # excludes knife rounds (default)
demo.player_stats(include_knife_rounds=True)  # counts them
```

**Both forms are cached.** `demo.stats` and
`demo.player_stats(include_knife_rounds=False)` return the same cached default
result. The `include_knife_rounds=True` variant reuses the decoded combat and
round inputs, then caches its aggregated DataFrame separately.

```python
# Top fraggers with KAST and ADR
demo.stats.sort("kills", descending=True).select("name", "kills", "kast", "adr")

# Clutch success rate
demo.stats.filter(pl.col("clutches_played") > 0).select(
    "name", "clutches_won", "clutches_played",
    rate=pl.col("clutches_won") / pl.col("clutches_played"),
).sort("rate", descending=True)
```

<a id="round_economy"></a>
<a id="round-economy"></a>

## Read Awpy round_economy data

```python
demo.round_economy
```

One row per playing side (T or CT) per round, with equipment value at freeze end and buy type. Columns: `round_num`,
`side`, `equipment_value`, `buy_type`, `n_players`. `buy_type` is `pistol` / `eco`
/ `force` / `full` — see the {doc}`Reference <reference>` for the thresholds and
how pistol rounds are detected. (This is the *current* equipment at freeze end —
the finished buy; the `equipment_value_round_start` snapshot column is the pre-buy
carry-over.) Awpy excludes knife rounds and spectators.

```python
# Full-buy rounds
demo.round_economy.filter(pl.col("buy_type") == "full")
```

<a id="players"></a>

## Read Awpy players data

```python
demo.players  # steamid, name, side, team_clan_name
```

The roster: one row per player seen in the demo. `side` is the last team the
player was observed on (players swap at halftime); bots (e.g. the GOTV camera
controller) have `steamid` 0.

`team_clan_name` comes from `CCSTeam` entities and is null if not set.
It is recorded with `side`, so players who leave retain their last team name.

```python
# Group a match's players by organization
demo.players.drop_nulls("team_clan_name").group_by("team_clan_name").agg("name")

# Join team names onto the scoreboard
demo.stats.join(
    demo.players.select("steamid", "team_clan_name"), on="steamid", how="left"
).sort("kills", descending=True)
```

<a id="chat"></a>

## Read Awpy chat data

```python
demo.chat  # tick, entity_index, name, message, channel
```

Chat messages from `SayText`, `SayText2`, and `SayTextChannel`.
`channel` identifies the chat channel, such as `Cstrike_Chat_All`.
The DataFrame is empty if no supported chat messages are recorded.
The absence of chat entries in `demo.events` does not establish this:
user messages and game events are different streams.

<a id="convars"></a>

## Read Awpy convars data

```python
demo.convars                  # -> dict[str, str]
demo.convars["mp_maxrounds"]  # -> "24"
```

Server console variables collected from the demo stream — useful for round
math (`mp_maxrounds`, `mp_freezetime`, `mp_overtime_enable`) and for telling
match formats apart programmatically.

<a id="multipart-demos"></a>

## Read multipart CS2 demos with Awpy

Pass files in recording order. You can mix strings and `Path` objects.

```python
from awpy import Demo

demo = Demo(["overpass-p1.dem", "overpass-p2.dem"])
demo.stats                                # Combined player statistics
demo.snapshots(part=1, ticks=5333)          # Local tick in the second file
```

Parts must have the same map, game build, and tick rate. Their completed match
rounds must be consecutive. Awpy rejects repeated paths, overlapping or missing
rounds, and recordings that start or end during live play. It also rejects
boundaries without enough game-state evidence. Do not join the binary files.
Splits inside a round are not supported.

Multipart event, round, snapshot, and tick tables have a `part` column (`UInt32`).
Part numbers start at zero and follow the supplied file order. Ticks, interval
bounds, and entity handles stay local. Join moments on `(part, tick)` and
entities on `(part, entity_id, entity_serial)`; never join parts on tick alone.
Raw events retain warmup and restart events. Match statistics exclude them
under the same rules as a single file.

`stats` and `players` combine players by Steam ID and have no `part` column.
Only completed rounds contribute to match totals. ADR, KAST, and headshot
percentages use combined counts. Trades, flash effects,
and entity state do not cross file boundaries. `demo.round_economy` tracks
pistol rounds across the whole match. Starting a new recording does not
reset the count. Each `demo.parts[i].round_economy` treats that recording
as a standalone demo. Reading either result first gives the same classifications
for each scope.

Use `part=` for explicit ticks or tick windows. Stride and event-name queries
can read all parts. `demo.parts[index]` gives one recording as a `Demo`,
which is useful for plots and other tools that take one demo. `demo.paths` and
`demo.headers` keep the source paths and playback metadata. The combined
`header` has no playback fields because there is no shared tick counter.
`convars` uses the last recorded value; use a part's `convars` for local values.

A single file, including a one-element sequence, keeps its existing schema.
Single-file construction remains lazy. Opening a multipart demo checks
the boundaries and caches the rounds in one pass per recording. Reading
`demo.rounds` then uses those cached rows.

<a id="game-state-snapshots"></a>

## Select Awpy player snapshots

```python
demo.snapshots(ticks=29000)                       # one moment
demo.snapshots(ticks=[29000, 30000, 31000])       # specific ticks
demo.snapshots(start_tick=29000, end_tick=30000)  # every tick in a window
demo.snapshots(every=64)                          # every 64 ticks
demo.snapshots(seconds=1.0)                        # every second
demo.snapshots(events="player_death")             # at each kill tick
demo.snapshots(every=64, start_tick=29000, end_tick=64000)  # stride, bounded
```

Read a fixed schema of player position, aim, health, weapons, economy, and status.
Use `ticks` for other properties or non-player entities.

One row per active player per tick. Pass any combination of `ticks` (an int or a
list), a stride (`every` / `seconds`), `events` (a name or list), and a
`start_tick` / `end_tick` window — given on their own, the window is a contiguous
range; combined with a sampler, they bound it. At least one must be given. An event query with no matches returns an empty table.

**Identity, position & movement:** `tick`, `steamid`, `name`, `side`, `x`, `y`, `z`,
`velocity_x`, `velocity_y`, `velocity_z`, `velocity`, `pitch`, `yaw`.

| Column | Type | Description |
| --- | --- | --- |
| `velocity_x` | f32? | X velocity in Hammer units per second. |
| `velocity_y` | f32? | Y velocity in Hammer units per second. |
| `velocity_z` | f32? | Z velocity in Hammer units per second. |
| `velocity` | f32? | Three-dimensional speed derived from the velocity vector. |
| `health` | i32 | Hit points. |
| `armor` | i32 | Armor value. |
| `has_helmet` | bool | Kevlar + helmet. |
| `has_defuser` | bool | Defuse kit. |
| `has_bomb` | bool | Carrying the C4. |
| `active_weapon` | str? | Short name of the weapon currently held. (Per-shot clip / accuracy is on `shots`.) |
| `primary_weapon` | str? | Primary-slot weapon (rifle / SMG / shotgun / sniper / LMG), or null. |
| `secondary_weapon` | str? | Pistol held, or null. |
| `fire_grenades` | i32 | Molotov + incendiary held. |
| `smoke_grenades` | i32 | Smoke grenades held. |
| `he_grenades` | i32 | HE grenades held. |
| `flashbangs` | i32 | Flashbangs held. |
| `decoy_grenades` | i32 | Decoy grenades held. |
| `equipment_value` | i32 | Value of current equipment (`m_unCurrentEquipmentValue`). |
| `equipment_value_round_start` | i32 | Equipment value at the round start. |
| `money` | i32 | Cash on hand. |
| `is_crouched` | bool | Fully ducked. |
| `is_walking` | bool | Moving quietly. |
| `is_jumping` | bool | Airborne (off the ground). |
| `is_in_bomb_zone` | bool | Standing in a plant zone. |
| `is_scoped` | bool | Scoped in. |
| `is_reloading` | bool? | Active weapon's `m_bInReload` value. |
| `is_silent_reloading` | bool? | True when the active weapon's `m_bInReload` and `m_bStealthy` values are both true. |
| `is_defusing` | bool | Defusing the bomb. |
| `is_blinded` | bool | Whether `m_bFlashing` says the player is currently blinded. |
| `flash_duration` | f32 | Replicated duration set at flash onset. This is not a remaining-time counter. |
| `inventory` | str | Comma-separated short names of every weapon in the loadout, in slot order (e.g. `ak47,deagle,knife,flashbang,flashbang,smokegrenade`). |

Reload columns are nullable Boolean columns. Both are `false` when there is
no active weapon. A missing schema field on an active weapon produces `null`.
Older demos without `m_bStealthy` have `null` in `is_silent_reloading` when
a weapon is active. If the schema has a Boolean field but the demo omits its
value, the value defaults to `false`.
The silent-reload column reports stealth reload mode, not measured sound.
The mapping has synthetic tests but has not yet been checked against a
demo that contains quiet reloads.

See {doc}`reference` or `awpy.SNAPSHOT_PROPERTIES` for engine properties.

For `active_weapon`, `primary_weapon`, `secondary_weapon`, and `inventory`,
Awpy checks the item definition and then the subclass ID to distinguish
knife models and weapons that share a class, such as `mp5sd` and `mp7`.
If neither field identifies a variant, Awpy uses the class's default
short name. Event weapon strings can differ.

Keyframes can omit unchanged weapon defaults. When seeking or starting
a parallel segment, Awpy restores those defaults from earlier packets.
Reusing the same `Demo` lets later queries reuse the cached keyframe data.

Awpy counts held grenades from recorded ammo, including zero. When ammo is
missing, it counts inventory handles.

Dead players have no weapons and keep their last `equipment_value`. Awpy uses
the controller for the player's identity and current side when it can resolve
the controller.

```python
from awpy import plot

snap = demo.snapshots(ticks=29000)
players = [
    plot.Player(x=r["x"], y=r["y"], z=r["z"], yaw=r["yaw"], hp=r["health"],
                armor=r["armor"], side=r["side"], label=r["name"])
    for r in snap.iter_rows(named=True)
]
fig, ax = plot.frame(demo.header["map_name"], players)
```

Requests for one to four explicit ticks, without other selectors, use seeking.
For short windows and sparse tick lists, Awpy can skip keyframe intervals
without requested ticks. In each remaining interval it decodes up to the last
requested tick. A periodic stride stays aligned to the recording when you
also supply a window or explicit ticks.

On recordings with clock rewinds or schema changes, Awpy uses continuous
playback. Set `AWPY_TICK_SEGMENTS=1` to use a single segment.

<a id="any-game-event-demoevents"></a>
<a id="any-game-event-demo-events"></a>

## Read raw CS2 game events with Awpy Events

For events without a dedicated dataset, `demo.events` maps event names to
DataFrames — a `tick` column plus one string column per event key. Everything
is parsed lazily and cached.

```python
demo.events.names                    # what the demo contains
demo.events.counts                   # {name: occurrences}
demo.events.bomb_planted             # one event as a DataFrame
demo.events["smokegrenade_detonate"]
```

The {doc}`Reference <reference>` catalogs the common events (also
`awpy.GAME_EVENTS`).

<a id="per-tick-entity-state-ticks"></a>

## Read selected CS2 entity fields with Awpy ticks

```python
demo.ticks()                              # default props (below)
demo.ticks(["X", "Y", "Z", "health"])     # friendly aliases
demo.ticks(["m_iHealth", "m_iTeamNum"])   # raw CS2 field names
```

Use `ticks` for a selected set of network properties or for non-player entities.
For example, `demo.ticks(["velocity_x", "velocity_y", "velocity_z", "velocity"])`
returns velocity components and derived speed without the full snapshot schema.

With `players_only=True` (the default) there is **one row per player per tick**,
keyed by `steamid`: each player's pawn and controller are merged into a single
row, and every requested property is read from whichever of the two carries it
(so pawn fields like `health` and controller fields like `name` mix freely).
Columns: `tick`, `steamid`, then one column per requested property, each **typed
natively** — integers → Int64, floats → Float64, booleans → Boolean, strings →
Utf8.

The default `props` are `["X", "Y", "Z", "health", "armor", "team_num"]`.
Use aliases or raw CS2 network names:

| Alias | Meaning |
| --- | --- |
| `X` / `Y` / `Z` | Computed world position (from cell + offset). |
| `health` | `m_iHealth`. |
| `armor` | `m_ArmorValue`. |
| `team_num` | `m_iTeamNum` (2 = T, 3 = CT). |
| `name` | `m_iszPlayerName` (from the controller). |
| `score` | `m_iScore` (from the controller). |
| `money` | `m_pInGameMoneyServices.m_iAccount`. |
| `velocity_x` / `velocity_y` / `velocity_z` | Networked velocity components. Short aliases `vx` / `vy` / `vz` also work. |
| `velocity` / `speed` | Derived three-dimensional speed. |
| *(anything else)* | Used verbatim as a raw network field name. |

Aliases and raw controller paths can both run in parallel, including `score`
and nested money-service fields. Adjacent workers decode the same boundary
tick and compare the requested entity fields and pawn/controller links. As they
decode, workers record where their class baselines or tick interval can change.
Awpy revisits those commands and the first entity update that uses each set of
values. If either check fails, Awpy replays the query from signon. All-entity
queries use serial replay.

Set `players_only=False` for a raw per-entity dump instead — one row per (tick,
entity), with columns `tick`, `entity_id`, `entity_serial`,
`class_name`, then the requested properties. Use `(entity_id, entity_serial)`
as the stable identity because Source 2 can reuse an entity slot.
