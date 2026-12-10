"""Divide changes in round win probability among players and teams."""

from __future__ import annotations

import math
from collections import defaultdict
from collections.abc import Iterator, Sequence
from functools import cached_property
from itertools import pairwise
from typing import TYPE_CHECKING, NamedTuple

import polars as pl

from awpy._awpy import WEAPONS, Demo, NavMesh, VisibilityChecker
from awpy._win_prob_features import ENEMY_ATTACK, SIDES, round_windows
from awpy.encounters import _aimed_enemy

if TYPE_CHECKING:
    from awpy.win_prob import RoundEndModel

CT, T = SIDES
_KEY = ["tick", "attacker_steamid", "victim_steamid"]
_SCHEMA = {
    "round_num": pl.Int32,
    "tick": pl.Int32,
    "event": pl.String,
    "attacker_steamid": pl.UInt64,
    "victim_steamid": pl.UInt64,
    "side": pl.String,
    "steamid": pl.UInt64,
    "role": pl.String,
    "evidence": pl.String,
    "related_tick": pl.Int32,
    "wpa": pl.Float64,
    "category": pl.String,
}
CATEGORIES = ("damage", "trade", "flash", "bomb")
_SITE_RADIUS = 1200.0  # Hammer units along the navigation mesh
_SNAP_RADIUS = 64.0  # Maximum gap between an off-mesh position and a nearby area
_SUPPORT_SECONDS = 5.25
_FLASH_SHARE = 0.25
_TRADE_RECOVERY_SHARE = 0.5
_PLANT_SUPPORT_SHARE = 0.5
_COVER_CONE = math.cos(math.radians(3))
Point = tuple[float, float, float]


def _live(frame: pl.DataFrame, windows: pl.DataFrame) -> pl.DataFrame:
    """Select events after freeze time and up to the round decision, inclusive."""
    return (
        frame.sort("tick", maintain_order=True)
        .join_asof(windows, left_on="tick", right_on="freeze_end_tick")
        .filter(pl.col("tick").is_between("freeze_end_tick", "end_tick", closed="right"))
    )


class Support(NamedTuple):
    """The weight, action, and tick that determine one teammate's plant share."""

    weight: float
    evidence: str
    tick: int


class _Site:
    """Use the defender's navigation distance to the bomb to calculate the support weight."""

    def __init__(self, map_name: str) -> None:
        self.map_name = map_name
        self._areas: dict[Point, int | None] = {}

    @cached_property
    def nav(self) -> NavMesh | None:
        try:
            return NavMesh(self.map_name)
        except FileNotFoundError:
            return None

    @cached_property
    def geometry(self) -> VisibilityChecker | None:
        try:
            return VisibilityChecker(self.map_name)
        except FileNotFoundError:
            return None

    def _area(self, point: Point) -> int | None:
        if point not in self._areas:
            self._areas[point] = self._resolve_area(point)
        return self._areas[point]

    def _resolve_area(self, point: Point) -> int | None:
        """Find the area's ID at a point or across a short, visible gap."""
        nav = self.nav
        if nav is None:
            return None
        area_id = nav.find_area(point)
        if area_id is not None:
            area = nav.area(area_id)
            if area and abs(point[2] - area["centroid"][2]) <= _SNAP_RADIUS:
                return area_id
        # A planter tight against a crate can sit just outside the walkable mesh.
        # Require a short, clear connection at roughly the same elevation.
        x, y, z = point
        nearby = (
            nav.areas.filter((pl.col("centroid_z") - z).abs() <= 32)
            .with_columns(
                d2=pl.sum_horizontal(
                    (pl.col(f"centroid_{axis}") - value) ** 2
                    for axis, value in zip("xyz", point, strict=True)
                )
            )
            .filter(pl.col("d2") <= _SNAP_RADIUS**2)
            .sort(["d2", "area_id"])
        )
        if not nearby.is_empty() and self.geometry is not None:
            for candidate, cx, cy, cz in nearby.select(
                "area_id", "centroid_x", "centroid_y", "centroid_z"
            ).iter_rows():
                if self.geometry.is_visible((x, y, z + 32), (cx, cy, cz + 32)):
                    return candidate
        return None

    def weight(self, point: Point, bomb: Point) -> float:
        """Return a weight from zero to one. A shorter route gives a higher weight."""
        if any(v is None or not math.isfinite(v) for v in (*point, *bomb)):
            return 0.0
        direct = math.dist(point, bomb)
        if direct >= _SITE_RADIUS or self.nav is None:
            return 0.0
        start, end = self._area(point), self._area(bomb)
        if start is None or end is None:
            return 0.0
        route = self.nav.find_path(start, end, weight="distance")
        if not route:
            return 0.0
        # Within one polygon the straight segment is sufficient. For multiple
        # areas include both endpoints as well as the center-to-center route.
        distance = direct
        if len(route) > 1:
            points = [point]
            for area_id in route:
                area = self.nav.area(area_id)
                if area is None:
                    return 0.0
                points.append(area["centroid"])
            points.append(bomb)
            distance = sum(math.dist(a, b) for a, b in pairwise(points))
        return max(0.0, 1 - distance / _SITE_RADIUS)


def _plant_support(
    plant: dict, contacts: pl.DataFrame, players: pl.DataFrame, site: _Site, lookback: int
) -> dict[int, Support]:
    """Keep each helper's highest weight. If weights are equal, use the later observation."""
    bomb = (plant["x"], plant["y"], plant["z"])
    first = max(plant["freeze_end_tick"], plant["tick"] - lookback)
    support: dict[int, Support] = {}

    def observe(player: int, weight: float, evidence: str, tick: int) -> None:
        # One share per teammate. Repeated bullet hits cannot multiply it.
        if player and player != plant["steamid"] and weight > 0:
            previous = support.get(player)
            if previous is None or (weight, tick) > (previous.weight, previous.tick):
                support[player] = Support(weight, evidence, tick)

    recent = contacts.filter(pl.col("tick").is_between(first, plant["tick"] - 1))
    for hit in recent.iter_rows(named=True):
        weight = site.weight((hit["victim_x"], hit["victim_y"], hit["victim_z"]), bomb)
        observe(hit["attacker_steamid"], weight, hit["evidence"], hit["tick"])
        if hit["traded_death_tick"] is not None and hit["traded_death_tick"] >= first:
            observe(hit["traded_steamid"], weight, "traded_entry", hit["traded_death_tick"])

    for sample in players.partition_by("tick", maintain_order=True):
        for player, weight, tick in _cover(sample, site, bomb, plant["steamid"]):
            observe(player, weight, "cover", tick)
    return support


def _cover(
    sample: pl.DataFrame, site: _Site, bomb: Point, planter: int
) -> Iterator[tuple[int, float, int]]:
    """Find teammates with a firearm who can see and aim at one site defender."""
    defenders, weights = {}, {}
    for p in sample.filter(pl.col("side") == CT).iter_rows(named=True):
        point = (p["x"], p["y"], p["z"])
        weight = site.weight(point, bomb)
        if weight:
            defenders[p["steamid"]] = (*point[:2], point[2] + (46 if p["is_crouched"] else 64))
            weights[p["steamid"]] = weight
    if defenders and site.geometry is not None:
        for p in sample.filter(
            pl.col("side") == T,
            pl.col("steamid") != planter,
            ~pl.col("is_blinded"),
            pl.col("active_weapon").is_in(WEAPONS),
        ).iter_rows(named=True):
            eye = (p["x"], p["y"], p["z"] + (46 if p["is_crouched"] else 64))
            target = _aimed_enemy(
                eye, p["pitch"], p["yaw"], defenders.items(), _COVER_CONE, site.geometry
            )
            if target is not None:
                yield p["steamid"], weights[target], p["tick"]


def _site_contacts(demo: Demo) -> pl.DataFrame:
    """Collect T-side kills, damage, and flashes with the defender's position at each event."""
    frames = []
    for table, kind in ((demo.kills, "kill"), (demo.damages, "damage"), (demo.blinds, "flash")):
        if kind == "flash":
            table = table.filter(pl.col("duration").is_finite(), pl.col("duration") > 0)
        evidence = pl.lit(kind)
        if kind == "kill":
            evidence = pl.when(pl.col("is_trade")).then(pl.lit("trade")).otherwise(evidence)
        else:
            table = table.with_columns(
                traded_death_tick=pl.lit(None, pl.Int32), traded_steamid=pl.lit(None, pl.UInt64)
            )
        frames.append(
            table.filter(
                pl.col("attacker_side") == T,
                pl.col("victim_side") == CT,
                pl.col("attacker_steamid") > 0,
                pl.col("victim_steamid") > 0,
            ).select(
                "tick",
                "attacker_steamid",
                "victim_x",
                "victim_y",
                "victim_z",
                "traded_death_tick",
                "traded_steamid",
                evidence=evidence,
            )
        )
    return pl.concat(frames)


def _bomb_recipients(
    demo: Demo, bombs: dict, mixed_plants: set[int], swings: dict[int, float]
) -> tuple[dict[tuple[int, str], list[int]], dict[int, dict[int, Support]]]:
    """Find the team rosters at bomb events and the T players who supported each plant."""
    ticks = {
        tick
        for tick in (bombs.keys() & swings.keys()) - mixed_plants
        if bombs[tick]["event"] == "defuse" or bombs[tick]["steamid"]
    }
    if not ticks:
        return {}, {}
    cover_ticks = {
        t: [
            s
            for seconds in range(4)
            if (s := t - 1 - demo.seconds_to_tick(seconds)) >= bombs[t]["freeze_end_tick"]
        ]
        for t in ticks
        if bombs[t]["event"] == "finish_plant"
        and swings[t]
        and all(bombs[t][k] is not None for k in ("x", "y", "z"))
    }
    snapshots = demo.snapshots(ticks=sorted(ticks.union(*cover_ticks.values()))).filter(
        pl.col("steamid") > 0
    )
    rosters = (
        snapshots.filter(pl.col("tick").is_in(sorted(ticks)), pl.col("side").is_in(SIDES))
        .group_by("tick", "side")
        .agg(pl.col("steamid").unique().sort())
    )
    helpers = {}
    if cover_ticks:
        contacts = _site_contacts(demo)
        players = (
            snapshots.filter(pl.col("health") > 0)
            .select(
                "tick",
                "steamid",
                "side",
                "x",
                "y",
                "z",
                "pitch",
                "yaw",
                "is_crouched",
                "is_blinded",
                "active_weapon",
            )
            .drop_nulls()
        )
        site = _Site(demo.header["map_name"])
        helpers = {
            t: _plant_support(
                bombs[t],
                contacts,
                players.filter(pl.col("tick").is_in(samples)),
                site,
                demo.seconds_to_tick(_SUPPORT_SECONDS),
            )
            for t, samples in cover_ticks.items()
        }
    return {(t, side): ids for t, side, ids in rosters.iter_rows()}, helpers


def _bomb_rows(
    bomb: dict,
    swing: float,
    mixed: bool,
    rosters: dict[tuple[int, str], list[int]],
    support: dict[int, Support],
) -> Iterator[tuple]:
    """Attribute the bomb swing once, with equal shares on both rosters for a defuse."""
    tick = bomb["tick"]
    defuse = bomb["event"] == "defuse"
    event = "defuse" if defuse else "plant"
    prefix = (bomb["round_num"], tick, "plant_combat" if mixed else event, None, None)
    cts, ts = rosters.get((tick, CT), []), rosters.get((tick, T), [])
    has_t_recipients = bool(ts) if defuse else bool(bomb["steamid"])
    if mixed or not cts or not has_t_recipients:
        category = None if mixed else "bomb"
        yield (*prefix, CT, None, "team", None, None, swing, category)
        yield (*prefix, T, None, "team", None, None, -swing, category)
        return
    if defuse:
        for player in cts:
            role = "defuser" if player == bomb["steamid"] else "defuse_teammate"
            yield (*prefix, CT, player, role, None, None, swing / len(cts), "bomb")
        for player in ts:
            yield (*prefix, T, player, "defuse_opponent", None, None, -swing / len(ts), "bomb")
        return

    for player in cts:
        yield (*prefix, CT, player, "plant_defender", None, None, swing / len(cts), "bomb")
    pool = -swing * _PLANT_SUPPORT_SHARE if support else 0.0
    yield (*prefix, T, bomb["steamid"], "planter", None, None, -swing - pool, "bomb")
    weight = sum(s.weight for s in support.values())
    for player, s in sorted(support.items()):
        yield (
            *prefix,
            T,
            player,
            "plant_support",
            s.evidence,
            s.tick,
            pool * s.weight / weight,
            "bomb",
        )


def _combat_rows(
    tick: int,
    swing: float,
    combat: Sequence[dict],
    flashers: dict,
    losses: dict,
    legacy: bool,
) -> list[tuple]:
    """Divide each pair's share. Apply flash assists before trade recovery."""
    rows = []
    gaining = CT if swing > 0 else T
    pairs = sum(a["attacker_side"] == gaining for a in combat)
    for a in combat:
        num, attacker, victim = a["round_num"], a["attacker_steamid"], a["victim_steamid"]
        side, role = a["attacker_side"], a["event"]
        death, entry = a["traded_death_tick"], a["traded_steamid"]
        trade = death is not None and a["freeze_end_tick"] <= death < tick
        category = "trade" if trade else "damage"
        prefix = (num, tick, role, attacker, victim)
        share = abs(swing) / pairs if side == gaining else 0.0
        remainder = share
        rows.append((*prefix, a["victim_side"], victim, "victim", None, None, -share, category))
        if role == "kill":
            key = (tick, attacker, victim)
            losses[num, tick, attacker, victim] = share
            assists = flashers.get(key, [])
            if assists:
                pool = share * _FLASH_SHARE
                remainder -= pool
                for player in assists:
                    rows.append(
                        (
                            *prefix,
                            side,
                            player,
                            "flash_assist",
                            None,
                            None,
                            pool / len(assists),
                            "flash",
                        )
                    )
            if trade and not legacy:
                loss = losses.get((num, death, victim, entry))
                if loss is not None:
                    recovery = min(remainder, loss) * _TRADE_RECOVERY_SHARE
                    rows.append(
                        (*prefix, side, entry, "trade_recovery", None, death, recovery, "trade")
                    )
                    remainder -= recovery
        rows.append((*prefix, side, attacker, role, None, None, remainder, category))
    if not legacy and not pairs and swing:
        for side, value in ((CT, swing), (T, -swing)):
            rows.append(
                (
                    combat[0]["round_num"],
                    tick,
                    "combat",
                    None,
                    None,
                    side,
                    None,
                    "team",
                    None,
                    None,
                    value,
                    None,
                )
            )
    return rows


def events(
    model: RoundEndModel, demo: Demo, round_num: int | None, *, legacy: bool = False
) -> pl.DataFrame:
    """Compare each event tick with the preceding tick. Return one row per WPA share."""
    windows = round_windows(demo, round_num)
    datasets = ("damages", "kills") if legacy else ("damages", "kills", "blinds", "bomb")
    demo.load(*datasets)
    bombs = {}
    mixed_plants = set()
    defuse_ticks = set()
    if not legacy:
        defuses = _live(demo.bomb.filter(pl.col("event") == "defuse"), windows).unique(
            "round_num", keep="first", maintain_order=True
        )
        # A completed defuse ends attribution even if the recorded round_end arrives later.
        if not defuses.is_empty():
            end_ticks = dict(defuses.select("round_num", "tick").iter_rows())
            defuse_ticks = set(end_ticks.values())
            windows = windows.with_columns(
                end_tick=pl.col("round_num").replace_strict(
                    end_ticks, default=pl.col("end_tick"), return_dtype=pl.Int32
                )
            )
        plants = _live(demo.bomb.filter(pl.col("event") == "finish_plant"), windows).unique(
            "round_num", keep="first", maintain_order=True
        )
        # Even unresolved or friendly combat can change the full-tick plant prediction.
        mixed_plants = (set(plants["tick"]) - defuse_ticks) & (
            set(demo.kills["tick"]) | set(demo.damages["tick"])
        )
        for event in pl.concat([plants, defuses]).iter_rows(named=True):
            bombs[event["tick"]] = event

    enemy = ENEMY_ATTACK & (pl.col("attacker_steamid") > 0) & (pl.col("victim_steamid") > 0)
    enemy &= pl.col("attacker_steamid") != pl.col("victim_steamid")
    pair = [*_KEY, "attacker_side", "victim_side"]
    hits = demo.damages.filter(enemy).select(
        *pair,
        event=pl.lit("damage"),
        traded_death_tick=pl.lit(None, pl.Int32),
        traded_steamid=pl.lit(None, pl.UInt64),
    )
    kills = demo.kills.filter(enemy).select(
        *pair,
        pl.lit("kill").alias("event"),
        "traded_death_tick",
        "traded_steamid",
    )
    attacks = _live(
        pl.concat([hits, kills]).unique(subset=pair, keep="last", maintain_order=True), windows
    )
    by_tick = defaultdict(list)
    for attack in attacks.iter_rows(named=True):
        by_tick[attack["tick"]].append(attack)

    flashers: dict[tuple, list[int]] = defaultdict(list)
    if not legacy:
        for tick, attacker, victim, assister in (
            demo.kill_assists.filter(pl.col("flash"), pl.col("steamid") > 0)
            .select(*_KEY, "steamid")
            .unique()
            .sort([*_KEY, "steamid"])
            .iter_rows()
        ):
            flashers[tick, attacker, victim].append(assister)

    ticks = sorted(by_tick.keys() | bombs.keys())
    live_ticks = (set(ticks) - defuse_ticks) | {t - 1 for t in ticks}
    scores = model._predict(demo, sorted(live_ticks), allow_missing=True)
    probabilities = dict(scores.select("tick", "ct_win_probability").iter_rows())
    probabilities.update(dict.fromkeys(defuse_ticks, 1.0))
    swings = {
        t: (probabilities[t] - probabilities[t - 1]) * 100
        for t in ticks
        if t in probabilities and t - 1 in probabilities
    }
    rosters, helpers = _bomb_recipients(demo, bombs, mixed_plants, swings)

    rows = []
    losses = {}
    for tick, swing in swings.items():
        if tick in bombs:
            rows.extend(
                _bomb_rows(bombs[tick], swing, tick in mixed_plants, rosters, helpers.get(tick, {}))
            )
        else:
            rows.extend(_combat_rows(tick, swing, by_tick[tick], flashers, losses, legacy))
    return pl.DataFrame(rows, schema=_SCHEMA, orient="row")
