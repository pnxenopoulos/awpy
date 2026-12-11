"""Group combat contacts into fights in each live round."""

from __future__ import annotations

import math
from bisect import bisect_left, bisect_right
from collections import Counter, defaultdict, deque
from collections.abc import Iterable, KeysView
from dataclasses import dataclass, field
from itertools import pairwise
from typing import Literal

import polars as pl

from awpy._awpy import WEAPONS, Demo, VisibilityChecker
from awpy._win_prob_features import ENEMY_ATTACK, SIDES, round_windows

__all__ = ["find"]

_ENCOUNTER = {
    "encounter_id": pl.UInt32,
    "round_num": pl.Int32,
    "start_tick": pl.Int32,
    "end_tick": pl.Int32,
    "n_players": pl.UInt32,
    "kills": pl.UInt32,
    "trades": pl.UInt32,
    "inferred_shots": pl.UInt32,
    "end_reason": pl.String,
}
_PLAYER = {
    "encounter_id": pl.UInt32,
    "steamid": pl.UInt64,
    "shots_fired": pl.UInt32,
    "damage_dealt": pl.UInt32,
    "damage_taken": pl.UInt32,
    "kills": pl.UInt32,
    "died": pl.Boolean,
}
_BEFORE = {
    "health": pl.Int32,
    "armor": pl.Int32,
    "primary_weapon": pl.String,
    "active_weapon": pl.String,
    "equipment_value": pl.Int32,
    "x": pl.Float32,
    "y": pl.Float32,
    "z": pl.Float32,
}
_STATE = {"tick": pl.Int32, "steamid": pl.UInt64, "name": pl.String, "side": pl.String, **_BEFORE}
_WEAPON = pl.col("weapon").str.strip_prefix("weapon_").str.strip_suffix("_off")
_IS_GUN = _WEAPON.is_in(WEAPONS)
_UTILITY = {"hegrenade", "inferno", "incgrenade", "molotov", "flashbang", "smokegrenade", "decoy"}


@dataclass(frozen=True)
class _Contact:
    attacker: int
    target: int
    damage: int = 0
    kill: bool = False
    inferred: bool = False
    trade_for: tuple[int, int] | None = None  # Earlier death tick and victim Steam ID.
    tick: int = 0
    position: tuple[float, float, float] | None = None  # Target's location at contact.
    utility_only: bool = False  # Nonlethal utility cannot link two larger fights.

    @property
    def pair(self) -> tuple[int, int]:
        return min(self.attacker, self.target), max(self.attacker, self.target)


@dataclass(eq=False)
class _Fight:
    start: int
    end: int
    reason: str = "round_end"
    contacts: list[_Contact] = field(default_factory=list)
    deaths: set[int] = field(default_factory=set)
    windows: dict[int, list[tuple[int, int]]] = field(default_factory=dict)
    trades: int = 0
    source_ids: list[int] = field(default_factory=list)

    @property
    def members(self) -> KeysView[int]:
        return self.windows.keys()

    def record(self, contact: _Contact, tick: int, gap: int) -> None:
        """Keep the contact and the intervals when each player could contribute shots."""
        self.contacts.append(contact)
        self.end = tick
        self.reason = "round_end"
        for player in contact.pair:
            spans = self.windows.setdefault(player, [])
            if spans and tick <= spans[-1][1]:
                spans[-1] = (spans[-1][0], max(spans[-1][1], tick + gap))
            else:
                spans.append((tick, tick + gap))


def _components(edges: Iterable[tuple[int, int]]) -> list[frozenset[int]]:
    """Connected components of the live opponent-pair graph (at most ten players)."""
    groups: set[frozenset[int]] = set()
    for pair in edges:
        touching = {group for group in groups if not group.isdisjoint(pair)}
        groups.difference_update(touching)
        groups.add(frozenset(pair).union(*touching))
    return sorted(groups, key=min)


def _live_groups(
    live: dict[tuple[int, int], tuple[int, _Fight]], pairs: set[tuple[int, int]]
) -> list[tuple[frozenset[int], set[_Fight]]]:
    """Find connected players and the earlier fights with a live pair in each group."""
    return [
        (group, {fight for (a, _), (_, fight) in live.items() if a in group})
        for group in _components(live.keys() | pairs)
    ]


def _split_round(
    contacts: dict[int, list[_Contact]],
    deaths: dict[int, set[int]],
    end: int,
    gap: int,
    shots: dict[int, list[int]] | None = None,
) -> list[_Fight]:
    """Group live contacts, then join exchanges linked by a kill or its trade."""
    edges: dict[tuple[int, int], tuple[int, _Fight]] = {}
    fights: list[_Fight] = []
    death_tick = {p: t for t, casualties in deaths.items() for p in casualties}
    contacts = {
        tick: [c for c in attacks if all(death_tick.get(p, end) >= tick for p in c.pair)]
        for tick, attacks in contacts.items()
    }
    extensions = _return_fire(contacts, shots or {}, gap)
    kill_owner: dict[tuple[int, int], _Fight] = {}
    last_kill: dict[int, tuple[int, _Fight]] = {}
    links: list[tuple[_Fight, _Fight]] = []

    for tick in sorted(contacts.keys() | deaths.keys() | {end}):
        attacks = contacts.get(tick, [])
        pairs = {c.pair for c in attacks}
        previous = {fight for _, fight in edges.values()}
        edges = {pair: edge for pair, edge in edges.items() if tick <= edge[0]}
        groups = _live_groups(edges, pairs)
        successors = Counter(fight for _, owners in groups for fight in owners)
        for fight in previous - successors.keys():
            if fight.reason != "death":
                fight.reason = "inactivity"

        # One earlier fight with one continuing group keeps its identity. If two
        # fights join or a fight forks, start the next fights from fresh evidence.
        regrouped = {
            fight
            for _, owners in groups
            for fight in owners
            if len(owners) > 1 or successors[fight] > 1
        }
        if regrouped:
            for fight in regrouped:
                fight.reason = "membership_change"
            edges = {pair: edge for pair, edge in edges.items() if edge[1] not in regrouped}
            groups = _live_groups(edges, pairs)

        casualties = deaths.get(tick, set())
        new_kills = {}
        for group, owners in groups:
            if owners:
                (fight,) = owners
            else:
                fight = _Fight(tick, tick)
                fights.append(fight)
            for contact in attacks:
                if contact.attacker in group:
                    stop = extensions.get((tick, contact.pair), tick + gap)
                    for p in contact.pair:
                        previous_kill = last_kill.pop(p, None)
                        if previous_kill:
                            when, earlier = previous_kill
                            if tick - when <= gap and earlier.end == when < fight.start:
                                links.append((earlier, fight))
                                # Include this survivor's shots on the way into the next exchange.
                                fight.windows.setdefault(p, []).append((when + 1, tick))
                    fight.record(contact, tick, stop - tick)
                    edges[contact.pair] = (stop, fight)
                    if contact.kill:
                        kill_owner[tick, contact.target] = fight
                        new_kills[contact.attacker] = (tick, fight)
                        traded = kill_owner.get(contact.trade_for) if contact.trade_for else None
                        if gap and traded is not None:
                            links.append((traded, fight))
                            fight.trades += 1
            if losses := casualties & group:
                fight.deaths.update(losses)
                fight.end = tick
                fight.reason = "death"
        if casualties:
            edges = {pair: edge for pair, edge in edges.items() if casualties.isdisjoint(pair)}
            continuing = {fight for _, fight in edges.values()}
            last_kill.update(
                (p, kill) for p, kill in new_kills.items() if kill[1] not in continuing
            )

    return _join_exchanges(fights, links)


def _return_fire(
    contacts: dict[int, list[_Contact]], shots: dict[int, list[int]], gap: int
) -> dict[tuple[int, tuple[int, int]], int]:
    """Bridge two contacts when both opponents kept firing throughout the interval."""
    if not shots or not gap:
        return {}
    last_seen: dict[int, int] = {}
    last_pair: dict[tuple[int, int], int] = {}
    extensions = {}
    for tick in sorted(contacts):
        pairs = {c.pair for c in contacts[tick]}
        for pair in pairs:
            start = last_pair.get(pair)
            if start is None or tick - start <= gap or any(last_seen[p] != start for p in pair):
                continue
            for p in pair:
                fired = shots.get(p, [])
                between = fired[bisect_right(fired, start) : bisect_left(fired, tick)]
                if not between or any(b - a > gap for a, b in pairwise((start, *between, tick))):
                    break
            else:
                extensions[start, pair] = tick
        for pair in pairs:
            last_pair[pair] = tick
            for p in pair:
                last_seen[p] = tick
    return extensions


def _join_exchanges(fights: list[_Fight], links: Iterable[tuple[_Fight, _Fight]]) -> list[_Fight]:
    """Combine linked exchanges once. Keep the observed participant intervals."""
    parent: dict[_Fight, _Fight] = {}

    def root(fight: _Fight) -> _Fight:
        while fight in parent:
            fight = parent[fight]
        return fight

    for a, b in links:
        first, second = root(a), root(b)
        if first is not second:
            parent[second] = first
    if not parent:
        return fights
    groups: dict[_Fight, list[_Fight]] = defaultdict(list)
    for fight in fights:
        groups[root(fight)].append(fight)
    result = []
    for parts in groups.values():
        if len(parts) == 1:
            result.append(parts[0])
            continue
        last = max(parts, key=lambda f: (f.end, f.reason == "death"))
        merged = _Fight(parts[0].start, last.end, last.reason)
        for part in parts:
            merged.contacts.extend(part.contacts)
            merged.source_ids.extend(part.source_ids)
            merged.deaths.update(part.deaths)
            merged.trades += part.trades
            for p, spans in part.windows.items():
                merged.windows.setdefault(p, []).extend((a, min(b, part.end)) for a, b in spans)
        for p, spans in merged.windows.items():
            intervals: list[tuple[int, int]] = []
            for a, b in sorted(spans):
                if intervals and a <= intervals[-1][1]:
                    intervals[-1] = (intervals[-1][0], max(intervals[-1][1], b))
                else:
                    intervals.append((a, b))
            merged.windows[p] = intervals
        result.append(merged)
    return result


@dataclass(frozen=True)
class _Neighborhood:
    gap_ticks: int
    radius: float
    max_height: float

    def distance(self, a: _Contact, b: _Contact) -> float | None:
        """Return the 3D separation for a pair inside both spatial limits."""
        first, second = a.position, b.position
        if first is None or second is None or abs(first[2] - second[2]) > self.max_height:
            return None
        distance = math.dist(first, second)
        return distance if distance <= self.radius else None


def _group_nearby(
    fights: list[_Fight], limits: _Neighborhood, *, shared_player: bool
) -> list[_Fight]:
    """Join fights through combat contacts. Attach each utility-only exchange to one neighbor."""
    combat = {i for i, f in enumerate(fights) if any(not c.utility_only for c in f.contacts)}
    contacts = sorted(
        (
            (c, i)
            for i, f in enumerate(fights)
            for c in f.contacts
            if c.position is not None and (not c.utility_only or i not in combat)
        ),
        key=lambda entry: entry[0].tick,
    )
    recent: deque[tuple[_Contact, int]] = deque()
    links: set[tuple[int, int]] = set()
    nearest: dict[int, tuple[int, float, int]] = {}
    for contact, i in contacts:
        while recent and contact.tick - recent[0][0].tick > limits.gap_ticks:
            recent.popleft()
        for other, j in recent:
            if i == j or (contact.utility_only and other.utility_only):
                continue
            if (
                shared_player
                and contact.attacker not in other.pair
                and contact.target not in other.pair
            ):
                continue
            distance = limits.distance(contact, other)
            if distance is None:
                continue
            if i in combat and j in combat:
                links.add((min(i, j), max(i, j)))
            else:
                utility, neighbor = (i, j) if j in combat else (j, i)
                rank = (contact.tick - other.tick, distance, neighbor)
                if utility not in nearest or rank < nearest[utility]:
                    nearest[utility] = rank
        recent.append((contact, i))
    links.update((i, neighbor) for i, (_, _, neighbor) in nearest.items())
    included = [f for i, f in enumerate(fights) if i in combat or i in nearest]
    return _join_exchanges(included, ((fights[i], fights[j]) for i, j in links))


def _aimed_enemy(
    origin: tuple[float, float, float],
    pitch: float,
    yaw: float,
    enemies: Iterable[tuple[int, tuple[float, float, float]]],
    threshold: float,
    geometry: VisibilityChecker,
) -> int | None:
    """Return the enemy ID if exactly one visible enemy's eyes are inside the aim cone."""
    pitch, yaw = math.radians(pitch), math.radians(yaw)
    direction = (
        math.cos(pitch) * math.cos(yaw),
        math.cos(pitch) * math.sin(yaw),
        -math.sin(pitch),
    )
    targets = []
    for player, eye in enemies:
        delta = tuple(b - a for a, b in zip(origin, eye, strict=True))
        length = math.hypot(*delta)
        projection = sum(d * v for d, v in zip(direction, delta, strict=True))
        if length and projection >= threshold * length and geometry.is_visible(origin, eye):
            targets.append(player)
    return targets[0] if len(targets) == 1 else None


def _infer_shots(
    demo: Demo, shots: pl.DataFrame, known: set[tuple[int, int]], angle: float
) -> dict[int, list[_Contact]]:
    """Accept one living enemy in the shot cone with a clear static sightline."""
    inferred: dict[int, list[_Contact]] = defaultdict(list)
    candidates = [
        shot
        for shot in shots.select("tick", "steamid", "side", "pitch", "yaw").drop_nulls().iter_rows()
        if shot[1] and (shot[0], shot[1]) not in known
    ]
    if not candidates:
        return inferred
    ticks = sorted({shot[0] for shot in candidates})
    samples = (
        demo.snapshots(ticks=ticks)
        .select("tick", "steamid", "side", "health", "x", "y", "z", "is_crouched")
        .drop_nulls()
    )
    eyes = defaultdict(dict)
    for tick, player, side, hp, x, y, z, crouch in samples.iter_rows():
        if player:
            eyes[tick][player] = (side, hp, (x, y, z + (46 if crouch else 64)), (x, y, z))
    geometry = VisibilityChecker(demo.header["map_name"])
    threshold = math.cos(math.radians(angle))
    for tick, shooter, side, pitch, yaw in candidates:
        players = eyes[tick]
        if shooter not in players:
            continue
        origin = players[shooter][2]
        enemies = (
            (p, eye)
            for p, (team, hp, eye, _) in players.items()
            if team in SIDES and team != side and hp > 0
        )
        target = _aimed_enemy(origin, pitch, yaw, enemies, threshold, geometry)
        if target is not None:
            inferred[tick].append(
                _Contact(shooter, target, inferred=True, tick=tick, position=players[target][3])
            )
    return inferred


def _with_rounds(frame: pl.DataFrame, rounds: pl.DataFrame) -> pl.DataFrame:
    return (
        frame.sort("tick", maintain_order=True)
        .join_asof(rounds, left_on="tick", right_on="freeze_end_tick", strategy="backward")
        .filter(pl.col("tick") <= pl.col("end_tick"))
    )


def _recording(
    demo: Demo,
    first_id: int,
    next_exchange_id: int,
    gap: int,
    angle: float | None,
    skirmish: _Neighborhood | None,
    episode: _Neighborhood | None,
) -> tuple[pl.DataFrame, pl.DataFrame, int]:
    rounds = round_windows(demo)
    demo.load("damages", "kills", "shots")
    damages = _with_rounds(demo.damages, rounds)
    # Advance health with every hit, including team damage, as in player_stats.
    before = pl.col("health_post").shift(1).over("round_num", "victim_steamid").fill_null(100)
    hits = damages.with_columns(
        pl.min_horizontal(before, "dmg_health").clip(lower_bound=0).alias("removed")
    ).filter(ENEMY_ATTACK)
    kills = _with_rounds(demo.kills, rounds)
    trades = {
        (num, tick, victim): (death_tick, teammate)
        for num, tick, victim, death_tick, teammate in kills.select(
            "round_num", "tick", "victim_steamid", "traded_death_tick", "traded_steamid"
        )
        .drop_nulls()
        .iter_rows()
    }
    shots = _with_rounds(
        demo.shots.filter((_IS_GUN | (_WEAPON == "taser")) & pl.col("side").is_in(SIDES)), rounds
    )
    attacks: dict[int, dict[int, list[_Contact]]] = defaultdict(lambda: defaultdict(list))
    known_shots: set[tuple[int, int]] = set()
    for frame, lethal in ((hits, False), (kills.filter(ENEMY_ATTACK), True)):
        damage = pl.lit(0) if lethal else pl.col("removed")
        for num, tick, attacker, target, removed, weapon, x, y, z in (
            frame.select(
                "round_num",
                "tick",
                "attacker_steamid",
                "victim_steamid",
                damage.alias("removed"),
                _WEAPON,
                "victim_x",
                "victim_y",
                "victim_z",
            )
            .drop_nulls(
                subset=[
                    "round_num",
                    "tick",
                    "attacker_steamid",
                    "victim_steamid",
                    "removed",
                    "weapon",
                ]
            )
            .iter_rows()
        ):
            if attacker and target and attacker != target:
                trade_for = trades.get((num, tick, target)) if lethal else None
                attacks[num][tick].append(
                    _Contact(
                        attacker,
                        target,
                        removed,
                        kill=lethal,
                        trade_for=trade_for,
                        tick=tick,
                        position=(x, y, z) if None not in (x, y, z) else None,
                        utility_only=not lethal and weapon in _UTILITY,
                    )
                )
                if angle is not None and weapon in WEAPONS:
                    known_shots.add((tick, attacker))
    if angle is not None:
        inferred = _infer_shots(demo, shots.filter(_IS_GUN), known_shots, angle)
        round_at = dict(shots.select("tick", "round_num").iter_rows())
        for tick, contacts in inferred.items():
            attacks[round_at[tick]][tick].extend(contacts)
    deaths: dict[int, dict[int, set[int]]] = defaultdict(lambda: defaultdict(set))
    for num, tick, victim in (
        kills.select("round_num", "tick", "victim_steamid").drop_nulls().iter_rows()
    ):
        deaths[num][tick].add(victim)
    shot_ticks: dict[int, list[int]] = defaultdict(list)
    return_fire_ticks: dict[int, list[int]] = defaultdict(list)
    for player, tick, firearm in shots.select("steamid", "tick", _IS_GUN).drop_nulls().iter_rows():
        return_fire_ticks[player].append(tick)
        if firearm:
            shot_ticks[player].append(tick)

    rows, player_rows = [], []
    sources: list[list[int]] = []
    for num, _, end in rounds.iter_rows():
        fights = _split_round(attacks[num], deaths[num], end, gap, return_fire_ticks)
        if skirmish is not None:
            for fight in fights:
                fight.source_ids.append(next_exchange_id)
                next_exchange_id += 1
            fights = _group_nearby(fights, skirmish, shared_player=True)
        if episode is not None:
            fights = _group_nearby(fights, episode, shared_player=False)
        for fight in fights:
            key = first_id + len(rows)
            dealt, taken, kills_by_player = Counter(), Counter(), Counter()
            for contact in fight.contacts:
                dealt[contact.attacker] += contact.damage
                taken[contact.target] += contact.damage
                kills_by_player[contact.attacker] += contact.kill
            inferred_count = sum(c.inferred for c in fight.contacts)
            rows.append(
                (
                    key,
                    num,
                    fight.start,
                    fight.end,
                    len(fight.members),
                    kills_by_player.total(),
                    fight.trades,
                    inferred_count,
                    fight.reason,
                )
            )
            if skirmish is not None:
                sources.append(sorted(fight.source_ids))
            for player in sorted(fight.members):
                fired = shot_ticks[player]
                shots_fired = sum(
                    bisect_right(fired, min(stop, fight.end)) - bisect_left(fired, start)
                    for start, stop in fight.windows[player]
                )
                stats = shots_fired, dealt[player], taken[player], kills_by_player[player]
                player_rows.append((key, player, *stats, player in fight.deaths))
    encounters = pl.DataFrame(rows, schema=_ENCOUNTER, orient="row")
    if skirmish is not None:
        encounters = encounters.with_columns(
            pl.Series("source_encounter_ids", sources, dtype=pl.List(pl.UInt32))
        )
    players = pl.DataFrame(player_rows, schema=_PLAYER, orient="row")
    starts = encounters.select("encounter_id", (pl.col("start_tick") - 1).alias("tick"))
    ticks = starts["tick"].unique().sort().to_list()
    state = demo.snapshots(ticks=ticks).select(*_STATE) if ticks else pl.DataFrame(schema=_STATE)
    state = state.filter(pl.col("steamid") > 0).rename({col: f"{col}_before" for col in _BEFORE})
    players = (
        players.join(starts, on="encounter_id", how="left")
        .join(
            state.with_columns(snapshot_tick=pl.col("tick")),
            on=["steamid", "tick"],
            how="left",
            validate="m:1",
        )
        .drop("tick")
        .sort("encounter_id", "steamid")
    )
    return encounters, players, next_exchange_id


def find(
    demo: Demo,
    *,
    scale: Literal["exchange", "skirmish", "episode"] = "skirmish",
    max_gap_seconds: float = 1.5,
    aim_tolerance_degrees: float | None = None,
    skirmish_gap_seconds: float = 4.0,
    skirmish_radius: float = 650.0,
    skirmish_max_height: float = 128.0,
    episode_gap_seconds: float = 8.0,
    episode_radius: float = 800.0,
    episode_max_height: float = 128.0,
) -> tuple[pl.DataFrame, pl.DataFrame]:
    """Find encounters between opponents. Return one table for encounters and one for participants.

    The options are the same as for ``Demo.encounters()``. Choose exchanges for
    individual combat, skirmishes for local fights, or episodes for nearby team
    action. Join the two tables on ``encounter_id``.
    """
    if scale not in ("exchange", "skirmish", "episode"):
        raise ValueError("scale must be 'exchange', 'skirmish', or 'episode'")
    for name, value in (
        ("max_gap_seconds", max_gap_seconds),
        ("skirmish_gap_seconds", skirmish_gap_seconds),
        ("skirmish_radius", skirmish_radius),
        ("skirmish_max_height", skirmish_max_height),
        ("episode_gap_seconds", episode_gap_seconds),
        ("episode_radius", episode_radius),
        ("episode_max_height", episode_max_height),
    ):
        if not math.isfinite(value) or value < 0:
            raise ValueError(f"{name} must be finite and nonnegative")
    if aim_tolerance_degrees is not None and not (0 < aim_tolerance_degrees <= 90):
        raise ValueError("aim_tolerance_degrees must be in (0, 90]")
    parts = demo.parts
    encounters, players = [], []
    first_id = 1
    next_exchange_id = 1
    for index, part in enumerate(parts):
        skirmish = episode = None
        if scale != "exchange":
            skirmish = _Neighborhood(
                part.seconds_to_tick(skirmish_gap_seconds), skirmish_radius, skirmish_max_height
            )
        if scale == "episode":
            episode = _Neighborhood(
                part.seconds_to_tick(episode_gap_seconds), episode_radius, episode_max_height
            )
        fights, participants, next_exchange_id = _recording(
            part,
            first_id,
            next_exchange_id,
            part.seconds_to_tick(max_gap_seconds),
            aim_tolerance_degrees,
            skirmish,
            episode,
        )
        if len(parts) == 1:
            return fights, participants
        part_id = pl.lit(index, dtype=pl.UInt32).alias("part")
        encounters.append(fights.with_columns(part_id))
        players.append(participants.with_columns(part_id))
        first_id += fights.height
    return pl.concat(encounters), pl.concat(players)
