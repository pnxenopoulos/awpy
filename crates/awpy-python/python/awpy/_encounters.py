"""Build atomic encounters from opposing players' combat contacts."""

from __future__ import annotations

import math
from bisect import bisect_left, bisect_right
from collections import defaultdict
from dataclasses import dataclass, field

import polars as pl

from awpy._awpy import _FIREARMS, Demo, VisibilityChecker
from awpy._win_prob_features import ENEMY_ATTACK, SIDES, round_windows

_ENCOUNTER = pl.Schema(
    {
        "encounter_id": pl.UInt32,
        "round_num": pl.Int32,
        "start_tick": pl.Int32,
        "end_tick": pl.Int32,
        "n_players": pl.UInt32,
        "kills": pl.UInt32,
        "inferred_shots": pl.UInt32,
        "end_reason": pl.String,
    }
)
_PLAYER = pl.Schema(
    {
        "encounter_id": pl.UInt32,
        "steamid": pl.UInt64,
        "shots_fired": pl.UInt32,
        "damage_dealt": pl.UInt32,
        "damage_taken": pl.UInt32,
        "kills": pl.UInt32,
        "died": pl.Boolean,
    }
)
_BEFORE = pl.Schema(
    {
        "health": pl.Int32,
        "armor": pl.Int32,
        "primary_weapon": pl.String,
        "active_weapon": pl.String,
        "equipment_value": pl.Int32,
        "x": pl.Float32,
        "y": pl.Float32,
        "z": pl.Float32,
    }
)
_STATE = pl.Schema(
    {"tick": pl.Int32, "steamid": pl.UInt64, "name": pl.String, "side": pl.String, **_BEFORE}
)
_IS_GUN = pl.col("weapon").str.strip_prefix("weapon_").is_in(_FIREARMS)


@dataclass(frozen=True)
class _Contact:
    attacker: int
    target: int
    damage: int = 0
    kill: bool = False
    inferred: bool = False


@dataclass
class _Fight:
    members: frozenset[int]
    start: int
    end: int
    reason: str = ""
    contacts: list[_Contact] = field(default_factory=list)
    deaths: set[int] = field(default_factory=set)


def _components(edges: dict[tuple[int, int], int]) -> list[frozenset[int]]:
    """Connected components of the live opponent-pair graph (at most ten players)."""
    groups: list[set[int]] = []
    for a, b in edges:
        joined = {a, b}
        separate = []
        for group in groups:
            if group.isdisjoint(joined):
                separate.append(group)
            else:
                joined.update(group)
        groups = [*separate, joined]
    return sorted((frozenset(group) for group in groups), key=min)


def _split_round(
    contacts: dict[int, list[_Contact]], deaths: dict[int, set[int]], end: int, gap: int
) -> list[_Fight]:
    """Apply all contacts on a tick together, then remove that tick's casualties."""
    edges: dict[tuple[int, int], int] = {}
    active: dict[frozenset[int], _Fight] = {}
    fights: list[_Fight] = []
    dead: set[int] = set()

    def close_changed(groups: list[frozenset[int]], reason: str) -> None:
        for members in active.keys() - groups:
            active.pop(members).reason = reason

    for tick in sorted(contacts.keys() | deaths.keys() | {end}):
        edges = {pair: last for pair, last in edges.items() if tick - last <= gap}
        close_changed(_components(edges), "inactivity")
        # Lingering grenades can deal damage after their thrower has died.
        attacks = [
            c for c in contacts.get(tick, []) if c.attacker not in dead and c.target not in dead
        ]
        for attack in attacks:
            pair = (min(attack.attacker, attack.target), max(attack.attacker, attack.target))
            edges[pair] = tick
        groups = _components(edges)
        close_changed(groups, "membership_change")
        casualties = deaths.get(tick, set())
        for group in groups:
            evidence = [attack for attack in attacks if attack.attacker in group]
            if evidence:
                if group not in active:
                    active[group] = _Fight(group, tick, tick)
                    fights.append(active[group])
                active[group].contacts.extend(evidence)
                active[group].end = tick
            if group in active and casualties.intersection(group):
                fight = active.pop(group)
                fight.deaths.update(casualties.intersection(group))
                fight.end = tick
                fight.reason = "death"
        if casualties:
            dead.update(casualties)
            edges = {pair: last for pair, last in edges.items() if casualties.isdisjoint(pair)}

    close_changed([], "round_end")
    return fights


def _infer_shots(
    demo: Demo, shots: pl.DataFrame, known: set[tuple[int, int]], angle: float
) -> dict[int, list[_Contact]]:
    """Accept one living enemy in the shot cone with a clear static sightline."""
    inferred: dict[int, list[_Contact]] = defaultdict(list)
    candidates = [
        (tick, shooter, side, pitch, yaw)
        for tick, shooter, side, pitch, yaw in shots.select(
            "tick", "steamid", "side", "pitch", "yaw"
        )
        .drop_nulls()
        .iter_rows()
        if shooter and (tick, shooter) not in known
    ]
    if not candidates:
        return inferred
    ticks = sorted({shot[0] for shot in candidates})
    samples = (
        demo.snapshots(ticks=ticks)
        .select("tick", "steamid", "side", "health", "x", "y", "z", "is_crouched")
        .drop_nulls()
    )
    eyes: dict[int, dict[int, tuple[str, int, tuple[float, float, float]]]] = defaultdict(dict)
    for tick, player, side, hp, x, y, z, crouch in samples.iter_rows():
        if player:
            eyes[tick][player] = (side, hp, (x, y, z + (46 if crouch else 64)))
    geometry = VisibilityChecker(demo.header["map_name"])
    threshold = math.cos(math.radians(angle))
    for tick, shooter, side, pitch, yaw in candidates:
        players = eyes[tick]
        if shooter not in players:
            continue
        origin = players[shooter][2]
        pitch, yaw = math.radians(pitch), math.radians(yaw)
        direction = (
            math.cos(pitch) * math.cos(yaw),
            math.cos(pitch) * math.sin(yaw),
            -math.sin(pitch),
        )
        targets = []
        for player, (other_side, hp, eye) in players.items():
            if other_side == side or other_side not in SIDES or hp <= 0:
                continue
            delta = tuple(b - a for a, b in zip(origin, eye, strict=True))
            length = math.hypot(*delta)
            projection = sum(d * v for d, v in zip(direction, delta, strict=True))
            if length and projection >= threshold * length and geometry.is_visible(origin, eye):
                targets.append(player)
        if len(targets) == 1:
            inferred[tick].append(_Contact(shooter, targets[0], inferred=True))
    return inferred


def _with_rounds(frame: pl.DataFrame, rounds: pl.DataFrame) -> pl.DataFrame:
    return (
        frame.sort("tick", maintain_order=True)
        .join_asof(rounds, left_on="tick", right_on="freeze_end_tick", strategy="backward")
        .filter(pl.col("tick") <= pl.col("end_tick"))
    )


def _recording(
    demo: Demo, first_id: int, gap: int, angle: float | None
) -> tuple[pl.DataFrame, pl.DataFrame]:
    rounds = round_windows(demo)
    demo.load("damages", "kills", "shots")
    damages = _with_rounds(demo.damages, rounds)
    # Advance health with every hit, including team damage, as in player_stats.
    before = pl.col("health_post").shift(1).over("round_num", "victim_steamid").fill_null(100)
    hits = damages.with_columns(
        pl.min_horizontal(before, "dmg_health").clip(lower_bound=0).alias("removed")
    ).filter(ENEMY_ATTACK)
    kills = _with_rounds(demo.kills, rounds)
    shots = _with_rounds(demo.shots.filter(_IS_GUN & pl.col("side").is_in(SIDES)), rounds)
    attacks: dict[int, dict[int, list[_Contact]]] = defaultdict(lambda: defaultdict(list))
    known_shots: set[tuple[int, int]] = set()
    for frame, lethal in ((hits, False), (kills.filter(ENEMY_ATTACK), True)):
        damage = pl.lit(0) if lethal else pl.col("removed")
        for num, tick, attacker, target, removed, firearm in (
            frame.select("round_num", "tick", "attacker_steamid", "victim_steamid", damage, _IS_GUN)
            .drop_nulls()
            .iter_rows()
        ):
            if attacker and target and attacker != target:
                attacks[num][tick].append(_Contact(attacker, target, removed, kill=lethal))
                if firearm:
                    known_shots.add((tick, attacker))
    if angle is not None:
        inferred = _infer_shots(demo, shots, known_shots, angle)
        for num, tick in shots.select("round_num", "tick").unique().iter_rows():
            if tick in inferred:
                attacks[num][tick].extend(inferred[tick])
    deaths: dict[int, dict[int, set[int]]] = defaultdict(lambda: defaultdict(set))
    for num, tick, victim in (
        kills.select("round_num", "tick", "victim_steamid").drop_nulls().iter_rows()
    ):
        deaths[num][tick].add(victim)
    shot_ticks: dict[int, list[int]] = defaultdict(list)
    for player, tick in shots.select("steamid", "tick").drop_nulls().iter_rows():
        shot_ticks[player].append(tick)

    rows, player_rows = [], []
    for num, _, end in rounds.iter_rows():
        for fight in _split_round(attacks[num], deaths[num], end, gap):
            key = first_id + len(rows)
            rows.append(
                (
                    key,
                    num,
                    fight.start,
                    fight.end,
                    len(fight.members),
                    sum(c.kill for c in fight.contacts),
                    sum(c.inferred for c in fight.contacts),
                    fight.reason,
                )
            )
            for player in sorted(fight.members):
                fired = shot_ticks[player]
                shots_fired = bisect_right(fired, fight.end) - bisect_left(fired, fight.start)
                player_rows.append(
                    (
                        key,
                        player,
                        shots_fired,
                        sum(c.damage for c in fight.contacts if c.attacker == player),
                        sum(c.damage for c in fight.contacts if c.target == player),
                        sum(c.kill for c in fight.contacts if c.attacker == player),
                        player in fight.deaths,
                    )
                )
    encounters = pl.DataFrame(rows, schema=_ENCOUNTER, orient="row")
    players = pl.DataFrame(player_rows, schema=_PLAYER, orient="row")
    starts = encounters.select("encounter_id", (pl.col("start_tick") - 1).alias("tick"))
    ticks = starts["tick"].unique().sort().to_list()
    state = demo.snapshots(ticks=ticks).select(*_STATE) if ticks else pl.DataFrame(schema=_STATE)
    state = state.rename({col: col + "_before" for col in _BEFORE}).with_columns(
        snapshot_tick=pl.col("tick")
    )
    players = (
        players.join(starts, on="encounter_id", how="left")
        .join(
            state.filter(pl.col("steamid") > 0),
            on=["steamid", "tick"],
            how="left",
            validate="m:1",
        )
        .drop("tick")
        .sort("encounter_id", "steamid")
    )
    return encounters, players


def find_encounters(
    demo: Demo, max_gap_seconds: float, aim_tolerance_degrees: float | None
) -> tuple[pl.DataFrame, pl.DataFrame]:
    if not math.isfinite(max_gap_seconds) or max_gap_seconds < 0:
        raise ValueError("max_gap_seconds must be finite and nonnegative")
    if aim_tolerance_degrees is not None and not (0 < aim_tolerance_degrees <= 90):
        raise ValueError("aim_tolerance_degrees must be in (0, 90]")
    parts = demo.parts
    encounters, players = [], []
    first_id = 1
    for index, part in enumerate(parts):
        frames = _recording(
            part, first_id, part.seconds_to_tick(max_gap_seconds), aim_tolerance_degrees
        )
        first_id += frames[0].height
        for frame, output in zip(frames, (encounters, players), strict=True):
            if len(parts) > 1:
                frame = frame.with_columns(part=pl.lit(index, dtype=pl.UInt32))
            output.append(frame)
    return pl.concat(encounters), pl.concat(players)
