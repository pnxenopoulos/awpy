"""Render a detector encounter on its recording's radar."""

from __future__ import annotations

import math
from bisect import bisect_left, bisect_right
from collections import defaultdict
from itertools import pairwise
from pathlib import Path
from tempfile import NamedTemporaryFile
from typing import TYPE_CHECKING, Any

import matplotlib.patheffects as effects
import polars as pl
from matplotlib.axes import Axes
from matplotlib.backends.backend_agg import FigureCanvasAgg
from matplotlib.figure import Figure
from matplotlib.patches import Rectangle
from matplotlib.transforms import Bbox
from PIL import Image

from awpy import WEAPONS
from awpy._win_prob_features import ENEMY_ATTACK, recording_for, round_windows

from .frames import _FIRE_COLOR
from .maps import RADAR_SIZE, is_lower_level, radar, world_to_pixel
from .players import CT_COLOR, T_COLOR, Player, _draw_player

if TYPE_CHECKING:
    from awpy import Demo

__all__ = ["encounter_gif"]

_BG = "#10181e"
_TEXT = "#f0f5f6"
_MUTED = "#a5b7c2"


def _combat_events(source: Demo, ids: list[int], first: int, end: int) -> pl.DataFrame:
    """Keep distinct hurt and death events, including outside causes of participant deaths."""
    window = pl.col("tick").is_between(first, end) & pl.col("victim_steamid").is_in(ids)
    hits = source.damages.filter(window & ENEMY_ATTACK & pl.col("attacker_steamid").is_in(ids))
    kills = source.kills.filter(window)
    columns = (
        "tick",
        "attacker_steamid",
        "victim_steamid",
        "attacker_name",
        "victim_name",
        "weapon",
    )
    frames = [
        frame.select(*columns, lethal=pl.lit(lethal))
        for frame, lethal in ((hits, False), (kills, True))
    ]
    return pl.concat(frames).sort("tick", maintain_order=True)


def _save(frames: list[Image.Image], durations: list[int], path: Path) -> None:
    # A failed encode must not truncate an existing replay.
    with NamedTemporaryFile(dir=path.parent, suffix=".gif", delete=False) as tmp:
        temporary = Path(tmp.name)
    try:
        frames[0].save(
            temporary, save_all=True, append_images=frames[1:], duration=durations, loop=0
        )
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)


def _frame_times(
    first: int,
    start: int,
    end: int,
    rate: float,
    speed: float,
    event_ticks: list[int],
    spans: list[dict[str, Any]],
) -> tuple[list[int], list[int]]:
    """Include each contact and boundary, with delays rounded to centiseconds."""
    span = max(1, end - first)
    stride = max(1, round(min(span, rate / 12 * speed)), math.ceil(span / 240))
    ticks = sorted(
        set(range(first, end + 1, stride))
        | {start, end}
        | set(event_ticks)
        | {t for s in spans for t in (s["start_tick"], s["end_tick"]) if first <= t <= end}
    )
    durations = []
    for a, b in pairwise(ticks):
        milliseconds = (b - a) * 1000 / rate / speed
        if milliseconds > 655350:
            raise ValueError("speed is too slow for a GIF frame duration")
        durations.append(max(20, round(milliseconds / 10) * 10))
    durations.append(1100)
    return ticks, durations


def _radar_states(source: Demo, ticks: list[int], ids: list[int], version: int | None):
    """Index participant positions by frame and map level."""
    states = source.snapshots(ticks=ticks).filter(pl.col("steamid").is_in(ids))
    by_tick = defaultdict(dict)
    map_name = source.header["map_name"]
    positions: dict[bool, list[tuple[float, float]]] = defaultdict(list)
    last_alive = {}
    for state in states.sort("tick").iter_rows(named=True):
        key = state["steamid"]
        by_tick[state["tick"]][key] = state
        # Dead pawns can lose their world coordinates. Keep the last observed live position.
        if state["health"] <= 0 and key in last_alive:
            point, lower = last_alive[key]
        elif state["x"] is not None and state["y"] is not None:
            point = world_to_pixel(map_name, (state["x"], state["y"]), version=version)
            lower = is_lower_level(map_name, state["z"] or 0, version=version)
            if state["health"] > 0:
                last_alive[key] = (point, lower)
        else:
            continue
        if all(math.isfinite(v) and 0 <= v <= RADAR_SIZE for v in point):
            state["point"], state["lower"] = point, lower
            positions[lower].append(point)
    if not positions:
        raise ValueError("no participant positions on the radar for this encounter")
    return by_tick, positions


def _draw_contact(
    panel: Axes,
    axes: dict[bool, Axes],
    rows: list[dict[str, Any]],
    event_ticks: list[int],
    tick: int,
    rate: float,
    by_tick: dict,
    inferred: bool,
) -> None:
    """Show the latest recorded event and briefly mark hits at their observed positions."""
    last = bisect_right(event_ticks, tick) - 1
    if last < 0:
        if inferred:
            panel.text(0, 0.10, "Inferred shot contact", color=_MUTED, fontsize=10)
        return
    ev = rows[last]
    hit_tick = ev["tick"]
    actor = ev["attacker_name"] or str(ev["attacker_steamid"] or "World")
    victim = ev["victim_name"] or str(ev["victim_steamid"])
    verb = "killed" if ev["lethal"] else "hit"
    panel.text(
        0,
        0.10,
        f"{actor} {verb} {victim}",
        color=_TEXT,
        fontsize=11,
        weight="bold",
        parse_math=False,
        clip_on=True,
    )
    panel.text(0, 0.02, f"{ev['weapon']}   ·   Tick {hit_tick}", color=_MUTED, fontsize=9)
    if tick - hit_tick > rate * 0.12:
        return
    state = by_tick[hit_tick]
    for event in rows[bisect_left(event_ticks, hit_tick) : last + 1]:
        a, b = (state.get(event[k], {}) for k in ("attacker_steamid", "victim_steamid"))
        if event["lethal"] or "point" not in a or "point" not in b or a["lower"] != b["lower"]:
            continue
        ax = axes[a["lower"]]
        if event["weapon"].removeprefix("weapon_") in WEAPONS:
            line = zip(a["point"], b["point"], strict=True)
            ax.plot(*line, lw=1, color=_TEXT, alpha=0.85, zorder=8)
        else:
            ax.scatter(*b["point"], s=160, facecolors="none", edgecolors=_FIRE_COLOR, zorder=8)


def _draw_players(
    panel: Axes,
    axes: dict[bool, Axes],
    players: list[tuple],
    state: dict,
    active_ids: set[int] | None,
) -> None:
    """Draw positions and health for the selected roster, including silent players."""
    labels: dict[bool, list[Bbox]] = defaultdict(list)
    for i, (player_id, name, side) in enumerate(players):
        row = state.get(player_id, {})
        side = row.get("side") or side
        color = CT_COLOR if side == "counter-terrorist" else T_COLOR
        if active_ids is not None and player_id not in active_ids:
            color = _MUTED
        hp = row.get("health")
        name = row.get("name") or name or str(player_id)
        y = 0.95 - i * min(0.14, 0.73 / len(players))
        panel.text(
            0, y, name, va="center", color=color, fontsize=11, weight="bold", parse_math=False
        )
        hp_label = f"{hp} HP" if hp is not None else "—"
        panel.text(1, y, hp_label, ha="right", va="center", color=_TEXT, fontsize=10)
        bar_y = y - 0.038
        panel.hlines(bar_y, 0, 1, color="#35434c", linewidth=2)
        if hp is not None:
            panel.hlines(bar_y, 0, max(0, min(100, hp)) / 100, color=color, linewidth=2)
        if "point" in row:
            ax = axes[row["lower"]]
            marker = Player(x=row["x"], y=row["y"], hp=hp, yaw=row["yaw"], color=color)
            _draw_player(ax, *row["point"], marker, 1)
            label = ax.annotate(
                name,
                row["point"],
                xytext=(0, 8),
                textcoords="offset points",
                ha="center",
                fontsize=8,
                color=_TEXT,
                zorder=15,
                parse_math=False,
                path_effects=[effects.withStroke(linewidth=2.5, foreground=_BG)],
            )
            occupied = labels[row["lower"]]
            for offset in ((0, 8), (0, -15), (0, 21), (0, -28)):
                label.set_position(offset)
                bounds = label.get_window_extent().expanded(1.08, 1.10)
                if not any(bounds.overlaps(other) for other in occupied):
                    break
            occupied.append(bounds)


def encounter_gif(
    demo: Demo,
    encounter_id: int,
    path: str | Path | None = None,
    *,
    encounters: tuple[pl.DataFrame, pl.DataFrame] | None = None,
    speed: float = 0.25,
    version: int | None = None,
) -> Path:
    """Save a radar replay of one encounter and return its path.

    Args:
        demo: The source Demo, including all parts for a multipart match.
        encounter_id: ID in the encounter table.
        path: Destination. Defaults to ``encounter-<id>.gif`` in the working directory.
        encounters: The two tables from a previous ``demo.encounters(...)`` call on
            this demo. Omit to run the default encounter search.
        speed: Playback speed relative to the demo. Defaults to quarter speed.
        version: Optional awpy-data release for the radar and its coordinates.

    The clip includes up to half a second of lead-in, participant health, and
    recorded damage and deaths. The timeline marks the selected encounter.
    """
    if type(encounter_id) is not int or encounter_id < 1:
        raise ValueError("encounter_id must be a positive integer")
    if not math.isfinite(speed) or speed <= 0:
        raise ValueError("speed must be finite and positive")
    fights, people = demo.encounters() if encounters is None else encounters
    selected = fights.filter(pl.col("encounter_id") == encounter_id)
    if selected.height != 1:
        raise ValueError(f"expected one encounter with ID {encounter_id}, found {selected.height}")
    fight = selected.row(0, named=True)
    source = recording_for(demo, fight.get("part"))
    start, end = fight["start_tick"], fight["end_tick"]
    _, freeze, round_end = round_windows(source, fight["round_num"]).row(0)
    if not freeze <= start <= end <= round_end:
        raise ValueError("encounter ticks are outside the selected live round")
    rate = source.tick_rate
    first = max(freeze, start - round(rate / 2))
    roster = people.filter(pl.col("encounter_id") == encounter_id).sort("side", "name", "steamid")
    ids = roster["steamid"].to_list()
    if len(set(ids)) != fight["n_players"] or len(ids) != fight["n_players"] or not ids:
        raise ValueError("encounter participant rows do not match n_players")

    # Only show an earlier encounter in the lead-in when every member is on this replay.
    nearby = fights.filter(
        (pl.col("round_num") == fight["round_num"])
        & (pl.col("end_tick") >= first)
        & (pl.col("start_tick") <= end)
    )
    if "part" in fight:
        nearby = nearby.filter(pl.col("part") == fight["part"])
    members = people.group_by("encounter_id").agg(pl.col("steamid").alias("members"))
    spans = [
        s
        for s in nearby.join(members, on="encounter_id").to_dicts()
        if set(s["members"]).issubset(ids)
    ]
    events = _combat_events(source, ids, first, end)
    event_ticks = events["tick"].to_list()
    ticks, durations = _frame_times(first, start, end, rate, speed, event_ticks, spans)

    by_tick, positions = _radar_states(source, ticks, ids, version)
    map_name = source.header["map_name"]
    fire_events = events.filter(pl.col("weapon") == "inferno")
    fires = []
    if not fire_events.is_empty():
        fires = (
            source.fires.filter(
                (pl.col("start_tick") <= end)
                & (pl.col("end_tick") >= first)
                & pl.col("thrower_steamid").is_in(
                    fire_events["attacker_steamid"].unique().to_list()
                )
            )
            .drop_nulls(["x", "y", "z"])
            .to_dicts()
        )

    fig = Figure(figsize=(8.6, 4.5), dpi=100, facecolor=_BG)
    canvas = FigureCanvasAgg(fig)
    levels = sorted(positions)
    axes = {}
    for index, lower in enumerate(levels):
        ax = fig.add_axes((0.018 + index * 0.59 / len(levels), 0.12, 0.58 / len(levels), 0.71))
        radar(map_name, version=version, lower=lower, ax=ax)
        ax.images[0].set_extent((0, RADAR_SIZE, RADAR_SIZE, 0))
        ax.set_facecolor(_BG)
        xs, ys = zip(*positions[lower], strict=True)
        box = ax.get_position(original=True)
        aspect = box.width * fig.get_figwidth() / (box.height * fig.get_figheight())
        width = max(max(xs) - min(xs) + 76, (max(ys) - min(ys) + 76) * aspect)
        height = width / aspect
        cx, cy = (min(xs) + max(xs)) / 2, (min(ys) + max(ys)) / 2
        ax.set_xlim(cx - width / 2, cx + width / 2)
        ax.set_ylim(cy + height / 2, cy - height / 2)
        if len(levels) == 1:
            inset = fig.add_axes((0.915, 0.10, 0.065, 0.13))
            inset.imshow(ax.images[0].get_array(), extent=(0, RADAR_SIZE, RADAR_SIZE, 0))
            inset.add_patch(
                Rectangle(
                    (cx - width / 2, cy - height / 2),
                    width,
                    height,
                    fill=False,
                    edgecolor=_TEXT,
                    linewidth=0.8,
                )
            )
            inset.set_axis_off()
        if len(levels) > 1 or lower:
            ax.set_title("Lower" if lower else "Upper", fontsize=9, color=_MUTED)
        axes[lower] = ax
    fig.text(
        0.019,
        0.94,
        f"{map_name.removeprefix('de_').upper()}   /   Round {fight['round_num']}",
        fontsize=11,
        color=_MUTED,
    )
    fig.text(0.018, 0.855, f"Encounter {encounter_id}", fontsize=23, weight="bold", color=_TEXT)
    fig.text(0.645, 0.110, "CT", color=CT_COLOR, weight="bold", fontsize=9)
    fig.text(0.685, 0.110, "T", color=T_COLOR, weight="bold", fontsize=9)
    clock = fig.text(0.98, 0.91, "", ha="right", fontsize=10, color=_MUTED)
    panel = fig.add_axes((0.635, 0.145, 0.34, 0.67))
    panel.set(xlim=(0, 1), ylim=(0, 1))
    panel.axis("off")
    timeline = fig.add_axes((0.025, 0.065, 0.95, 0.018))
    timeline.set(xlim=(first - 0.5, end + 0.5), ylim=(0, 1))
    timeline.axis("off")
    timeline.axhspan(0, 1, color="#35434c")
    timeline.axvspan(start - 0.5, end + 0.5, color="#76aab3")
    cursor = timeline.axvline(first, color="white", linewidth=2)
    fig.text(0.025, 0.022, "Lead-in" if first < start else "Start", fontsize=9, color=_MUTED)
    fig.text(
        0.975,
        0.022,
        f"#{encounter_id}   /   {fight['end_reason'].replace('_', ' ')}",
        ha="right",
        fontsize=9,
        color=_MUTED,
    )

    players = roster.select("steamid", "name", "side").rows()
    rows = events.to_dicts()
    frames = []
    for tick in ticks:
        state = by_tick[tick]
        active = [s for s in spans if s["start_tick"] <= tick <= s["end_tick"]]
        group = active[0] if len(active) == 1 else None
        phase = (
            f"#{group['encounter_id']}   ·   {group['n_players']} players" if group else "Lead-in"
        )
        clock.set_text(f"Tick {tick}   ·   {speed:g}× speed")
        cursor.set_xdata([tick, tick])
        if group and group["encounter_id"] == encounter_id:
            phase = f"{group['n_players']} participants"
        panel.set_title(phase, loc="left", fontsize=14, color=_TEXT, weight="bold", pad=8)
        _draw_players(panel, axes, players, state, set(group["members"]) if group else None)
        for fire in fires:
            if fire["start_tick"] <= tick <= fire["end_tick"]:
                lower = is_lower_level(map_name, fire["z"], version=version)
                if lower in axes:
                    point = world_to_pixel(map_name, (fire["x"], fire["y"]), version=version)
                    axes[lower].scatter(*point, marker="^", s=50, color=_FIRE_COLOR, zorder=9)
        _draw_contact(
            panel,
            axes,
            rows,
            event_ticks,
            tick,
            rate,
            by_tick,
            tick >= start and bool(fight["inferred_shots"]),
        )
        canvas.draw()
        image = Image.frombytes("RGBA", canvas.get_width_height(), bytes(canvas.buffer_rgba()))
        frames.append(image.convert("RGB").quantize())
        # Keep the radar images, crop and timeline fixed while replacing the tick's artists.
        for ax in [panel, *axes.values()]:
            for artist in [*ax.collections, *ax.patches, *ax.lines, *ax.texts]:
                artist.remove()
    output = Path(path) if path is not None else Path(f"encounter-{encounter_id}.gif")
    _save(frames, durations, output)
    return output
