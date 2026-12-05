"""Draw navigation mesh areas, routes, and map control."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import TYPE_CHECKING, Literal

import polars as pl
from matplotlib.axes import Axes
from matplotlib.figure import Figure
from matplotlib.patches import Patch, Polygon

from awpy.map_control import LINE_OF_SIGHT_METHODS, MapControlParams, map_control_at

from .frames import _FIRE_COLOR, _SMOKE_COLOR, _draw_area
from .maps import RADAR_SIZE, _pixel_radius, has_lower_level, is_lower_level, radar, world_to_pixel
from .players import CT_COLOR, T_COLOR, Player, _draw_player

if TYPE_CHECKING:
    from awpy import Demo, NavMesh

__all__ = ["CONTESTED_COLOR", "NAV_COLOR", "NAV_HIGHLIGHT_COLOR", "map_control", "nav"]


#: Fill color for map-control areas held by both sides at once (see
#: :func:`map_control`).
CONTESTED_COLOR = "#A855F7"


#: Fill color per map-control label; ``"neutral"`` is left unfilled so the bare
#: radar shows through.
_CONTROL_COLORS = {"ct": CT_COLOR, "t": T_COLOR, "contested": CONTESTED_COLOR}

#: Fill color for nav areas drawn by :func:`nav` — a muted amber that reads as
#: "the walkable surface" without competing with the radar underneath.
NAV_COLOR = "#F5A524"
#: Fill color for the areas passed as ``highlight`` to :func:`nav`.
NAV_HIGHLIGHT_COLOR = "#22D3EE"


def _fill_nav_areas(
    ax: Axes,
    mesh: NavMesh,
    map_name: str,
    colors: Mapping[int, str],
    *,
    version: int | None,
    lower: bool,
    alpha: float,
    zorder: int = 4,
    edge: bool = False,
    linewidth: float = 0.4,
) -> int:
    """Fill navigation polygons on one radar level.

    Args:
        ax: Axes to draw on.
        mesh: The map's nav mesh.
        map_name: Map the axes is showing (for the world -> pixel transform).
        colors: Area id -> fill color. Areas absent from this mapping are skipped.
        version: awpy-data release, for the coordinate transform.
        lower: Whether ``ax`` is showing the lower level.
        alpha: Fill opacity.
        zorder: Draw order for the patches.
        edge: Outline each area in its fill color — this is what makes a mesh legible *as* a mesh
            rather than one flat blob.
        linewidth: Outline width when ``edge`` is set.

    Returns:
        The number of areas drawn.
    """
    drawn = 0
    for area_id, color in colors.items():
        info = mesh.area(int(area_id))
        if info is None or len(info["corners"]) < 3:
            continue
        if is_lower_level(map_name, info["centroid"][2], version=version) != lower:
            continue
        corners = [
            world_to_pixel(map_name, (cx, cy), version=version) for cx, cy, _ in info["corners"]
        ]
        ax.add_patch(
            Polygon(
                corners,
                closed=True,
                facecolor=color,
                edgecolor=color if edge else "none",
                linewidth=linewidth if edge else 0.0,
                alpha=alpha,
                zorder=zorder,
            )
        )
        drawn += 1
    return drawn


def nav(
    map_name: str,
    *,
    highlight: Sequence[int] | None = None,
    version: int | None = None,
    lower: bool = False,
    alpha: float = 0.25,
    edge: bool = True,
    legend: bool = True,
    ax: Axes | None = None,
) -> tuple[Figure, Axes]:
    """Draw CS2 navigation areas and selected routes.

    Args:
        map_name: Map to draw, e.g. ``"de_dust2"``.
        highlight: Area ids to emphasize in a contrasting color, drawn above the rest. Pass the
            result of :meth:`awpy.NavMesh.find_path` to show a route.
        version: awpy-data release to use (default: newest cached).
        lower: Draw the lower-level radar of a multi-level map. Areas are filtered to the level
            being drawn, so a two-level map needs one call per level (or use
            :func:`frame_levels`-style side-by-side axes).
        alpha: Fill opacity of the areas.
        edge: Outline each area, which is what makes the mesh legible as a mesh.
        legend: Label the area count (and highlighted count, if any).
        ax: Draw onto an existing axes instead of creating a new figure.

    Returns:
        The matplotlib ``(Figure, Axes)`` pair.
    """
    from awpy import NavMesh

    mesh = NavMesh(map_name, version=version)
    fig, ax = radar(map_name, version=version, lower=lower, ax=ax)

    marked = {int(a) for a in highlight or ()}
    base = {int(a): NAV_COLOR for a in mesh.areas["area_id"] if int(a) not in marked}
    drawn = _fill_nav_areas(
        ax, mesh, map_name, base, version=version, lower=lower, alpha=alpha, edge=edge
    )

    # Highlights go on top, at full strength — a route is the subject of the plot,
    # not part of the backdrop.
    highlighted = 0
    if marked:
        highlighted = _fill_nav_areas(
            ax,
            mesh,
            map_name,
            dict.fromkeys(marked, NAV_HIGHLIGHT_COLOR),
            version=version,
            lower=lower,
            alpha=min(1.0, alpha * 3),
            zorder=6,
            edge=edge,
            linewidth=0.8,
        )

    if legend:
        label = f"{drawn + highlighted} nav areas"
        # On a multi-level map the count is per level, so say which one — otherwise
        # it reads as the map's total.
        if has_lower_level(map_name, version=version):
            label += f" · {'lower' if lower else 'upper'} level"
        if highlighted:
            label += f" · {highlighted} highlighted"
        ax.text(
            0.5,
            0.985,
            label,
            transform=ax.transAxes,
            ha="center",
            va="top",
            fontsize=8,
            color="#E5E7EB",
        )
    return fig, ax


def map_control(
    demo: Demo,
    tick: int,
    *,
    method: Literal["raycast", "vision", "reachability"] = "vision",
    params: MapControlParams | None = None,
    players: bool = True,
    occluders: bool = True,
    legend: bool = True,
    alpha: float = 0.5,
    version: int | None = None,
    map_name: str | None = None,
    lower: bool = False,
    ax: Axes | None = None,
) -> tuple[Figure, Axes]:
    """Draw estimated CS2 map control at one demo tick.

    Args:
        demo: The parsed demo.
        tick: The tick to draw.
        method: ``"raycast"``, ``"vision"``, or ``"reachability"`` (see :mod:`awpy.map_control`).
        params: Model parameters (defaults if omitted).
        players: Overlay the players at the tick.
        occluders: Draw the active smokes (vision) or fires (reachability).
        legend: Draw a legend with each side's share of the map.
        alpha: Opacity of the area shading.
        version: awpy-data release to use (default: newest cached).
        map_name: Override the map (defaults to the demo header's map).
        lower: Draw the lower-level radar of a multi-level map.
        ax: Draw onto an existing axes instead of creating a new figure.

    Returns:
        The matplotlib ``(Figure, Axes)`` pair.
    """
    from awpy import NavMesh

    params = params or MapControlParams()
    if map_name is None:
        map_name = demo.header.get("map_name")
        if not map_name:
            msg = "could not read map_name from the demo header; pass map_name=..."
            raise ValueError(msg)

    control = map_control_at(
        demo, tick, method=method, params=params, map_name=map_name, version=version
    )
    labels = dict(zip(control["area_id"], control["control"], strict=True))
    mesh = NavMesh(map_name, version=version)

    fig, ax = radar(map_name, version=version, lower=lower, ax=ax)

    # Fill each non-neutral area with its controlling side's color.
    _fill_nav_areas(
        ax,
        mesh,
        map_name,
        {
            int(area): _CONTROL_COLORS[label]
            for area, label in labels.items()
            if label in _CONTROL_COLORS
        },
        version=version,
        lower=lower,
        alpha=alpha,
    )

    if occluders:
        # Smokes shape both line-of-sight models; molotovs shape reachability.
        line_of_sight = method in LINE_OF_SIGHT_METHODS
        source = demo.smokes if line_of_sight else demo.fires
        color = _SMOKE_COLOR if line_of_sight else _FIRE_COLOR
        world_r = params.smoke_radius if line_of_sight else params.fire_radius
        radius_px = _pixel_radius(map_name, world_r, version=version)
        active = source.filter((pl.col("start_tick") <= tick) & (pl.col("end_tick") >= tick))
        for x, y, z in zip(active["x"], active["y"], active["z"], strict=True):
            if is_lower_level(map_name, z, version=version) != lower:
                continue
            px, py = world_to_pixel(map_name, (x, y), version=version)
            if 0 <= px <= RADAR_SIZE and 0 <= py <= RADAR_SIZE:
                _draw_area(ax, px, py, radius_px, color, 0.5, zorder=6)

    if players:
        for row in demo.snapshots(ticks=tick).iter_rows(named=True):
            if row["x"] is None:
                continue
            z = row["z"] or 0.0
            if is_lower_level(map_name, z, version=version) != lower:
                continue
            px, py = world_to_pixel(map_name, (row["x"], row["y"]), version=version)
            if 0 <= px <= RADAR_SIZE and 0 <= py <= RADAR_SIZE:
                # Carry everything the snapshot knows, so a player here reads the
                # same as one drawn by `frame` — armor included. `label` is left
                # off deliberately: ten names over shaded areas is unreadable.
                player = Player(
                    x=row["x"],
                    y=row["y"],
                    z=z,
                    side=row["side"],
                    hp=row["health"],
                    armor=row["armor"],
                    yaw=row["yaw"],
                    has_bomb=row["has_bomb"],
                )
                _draw_player(ax, px, py, player, 1.0)

    if legend:
        _map_control_legend(ax, control)
    return fig, ax


def _map_control_legend(ax: Axes, control: pl.DataFrame) -> None:
    """Draw each control label and its share of the map.

    Args:
        ax: Existing matplotlib axes, or ``None`` to create a figure.
        control: Per-area control rows.
    """
    total = float(control["size"].sum()) or 1.0
    share = {
        row["control"]: row["size"] / total
        for row in control.group_by("control").agg(pl.col("size").sum()).iter_rows(named=True)
    }
    entries = [
        ("ct", "CT", CT_COLOR),
        ("t", "T", T_COLOR),
        ("contested", "Contested", CONTESTED_COLOR),
    ]
    handles = [
        Patch(facecolor=color, edgecolor="none", label=f"{name}  {100 * share.get(key, 0.0):.0f}%")
        for key, name, color in entries
    ]
    legend = ax.legend(
        handles=handles,
        loc="upper right",
        fontsize=5,
        framealpha=0.6,
        facecolor="black",
        edgecolor="none",
        labelcolor="white",
        handlelength=1.0,
        borderpad=0.5,
    )
    legend.set_zorder(20)
