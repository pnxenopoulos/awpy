"""Build the clock and movement inputs used by the CatBoost releases."""

from collections import defaultdict
from collections.abc import Callable
from functools import cache
from itertools import pairwise
from math import dist, isfinite

import polars as pl

from awpy import data
from awpy._awpy import Demo, NavMesh

POSTPLANT_COLUMNS = (
    "bomb_seconds_left",
    "defuse_seconds_left",
    "active_defuse_margin",
    "active_defuse_duration",
    "nearest_ct_closing_speed",
    "fastest_defuser_closing_speed",
    "new_defuse_margin",
    "defuse_eta_uses_nav",
)
Point = tuple[float, float, float]


def movement_samples(samples: pl.DataFrame, step: int) -> pl.DataFrame:
    """Align queries to the training extractor's half-second grid, anchored at each plant."""
    return (
        samples.filter(pl.col("_plant_tick").is_not_null())
        .with_columns(
            _movement_tick=pl.col("tick") - (pl.col("tick") - pl.col("_plant_tick")) % step
        )
        .with_columns(
            _previous_tick=pl.when(
                pl.col("_movement_tick") - 4 * step >= pl.col("_plant_tick")
            ).then(pl.col("_movement_tick") - 4 * step)
        )
    )


def _route_distance(map_name: str) -> Callable[[Point, Point], float | None]:
    """Use the newest cached nav release when available, as in the training exporter."""
    versions = data.local_versions()
    if not versions:
        return lambda _pos, _bomb: None
    path = data.AWPY_DATA_DIR / versions[-1] / "navs" / f"{map_name}.nav"
    if not path.is_file():
        return lambda _pos, _bomb: None
    nav = NavMesh(path)

    @cache
    def center(area: int) -> Point:
        entry = nav.area(area)
        assert entry is not None  # IDs come from this mesh.
        return entry["centroid"]

    @cache
    def area(point: Point) -> int | None:
        i = nav.find_area(point)
        return i if i is not None and abs(point[2] - center(i)[2]) <= 64 else None

    @cache
    def middle(start: int, end: int) -> float | None:
        path = nav.find_path(start, end, weight="distance")
        return sum(dist(center(a), center(b)) for a, b in pairwise(path)) if path else None

    def route(pos: Point, bomb: Point) -> float | None:
        start, end = area(pos), area(bomb)
        if start is None or end is None:
            return None
        if start == end:
            return dist(pos, bomb)
        length = middle(start, end)
        return (
            None if length is None else dist(pos, center(start)) + length + dist(center(end), bomb)
        )

    return route


def postplant_features(
    demo: Demo, planted: pl.DataFrame, players: pl.DataFrame, step: int
) -> pl.DataFrame:
    schema = {"tick": pl.Int32, **dict.fromkeys(POSTPLANT_COLUMNS, pl.Float64)}
    if planted.is_empty():
        return pl.DataFrame(schema=schema)
    ct = players.filter((pl.col("health") > 0) & (pl.col("side") == "counter-terrorist"))
    positions: dict[int, list] = defaultdict(list)
    for tick, player, kit, x, y, z in ct.select(
        "tick", "steamid", "has_defuser", "x", "y", "z"
    ).iter_rows():
        if all(v is not None and isfinite(v) for v in (x, y, z)):
            positions[tick].append((player, kit, (x, y, z)))

    route = _route_distance(planted["map"][0])
    movement = []
    for tick, prev, x, y, z in (
        planted.select("_movement_tick", "_previous_tick", "_bomb_x", "_bomb_y", "_bomb_z")
        .unique("_movement_tick")
        .iter_rows()
    ):
        bomb = (x, y, z)
        nearest = best = float("inf")
        nearest_speed = best_speed = best_eta = routed = None
        if all(v is not None and isfinite(v) for v in bomb):
            previous = {pid: dist(pos, bomb) for pid, _, pos in positions.get(prev, []) if pid}
            for pid, kit, pos in positions[tick]:
                direct = dist(pos, bomb)
                speed = (
                    (previous[pid] - direct) * demo.tick_rate / (4 * step)
                    if pid in previous
                    else None
                )
                if direct < nearest:
                    nearest, nearest_speed = direct, speed
                travel = route(pos, bomb)
                eta = max(0.0, (direct if travel is None else travel) - 64) / 250 + (
                    5 if kit else 10
                )
                if eta < best:
                    best = best_eta = eta
                    best_speed, routed = speed, travel is not None
        movement.append((tick, nearest_speed, best_speed, best_eta, routed))
    motion = pl.DataFrame(
        movement,
        orient="row",
        schema={
            "_movement_tick": pl.Int32,
            "nearest_ct_closing_speed": pl.Float64,
            "fastest_defuser_closing_speed": pl.Float64,
            "_eta": pl.Float64,
            "defuse_eta_uses_nav": pl.Boolean,
        },
    )
    return (
        planted.join_asof(demo._bomb_clocks(), on="tick", strategy="backward")
        .join(motion, on="_movement_tick")
        .with_columns(bomb_seconds_left=pl.col("_fuse") - pl.col("time_since_phase_start"))
        .with_columns(
            defuse_seconds_left=pl.col("bomb_seconds_left") - pl.col("active_defuse_margin"),
            new_defuse_margin=pl.col("bomb_seconds_left") - pl.col("_eta"),
        )
        .select(pl.col(name).cast(dtype) for name, dtype in schema.items())
    )
