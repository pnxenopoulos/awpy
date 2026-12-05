"""Draw game-state frames and animate sequences of frames."""

from __future__ import annotations

from collections.abc import Iterable, Mapping, Sequence
from typing import Any, cast

import matplotlib.pyplot as plt
from matplotlib.axes import Axes
from matplotlib.figure import Figure
from matplotlib.patches import Circle

from .maps import RADAR_SIZE, _level_panels, _pixel_radius, is_lower_level, radar, world_to_pixel
from .players import _HIGHLIGHT_BORDER_WIDTH, Player, _draw_player

__all__ = ["FIRE_RADIUS", "SMOKE_RADIUS", "frame", "frame_levels", "gif"]


_BOMB_COLOR = "#F97316"
_BOMB_PLANTED_BORDER = "#22C55E"


#: Smoke-cloud fill and burning-inferno fill.
_SMOKE_COLOR = "#D1D5DB"
_FIRE_COLOR = "#F97316"

#: World-unit radii of a deployed smoke cloud and a molotov/incendiary fire.
SMOKE_RADIUS = 144.0
FIRE_RADIUS = 150.0

#: Trajectory-line color per grenade ``type`` (as spelled by ``Demo.grenades``).
_GRENADE_COLORS = {
    "smoke": _SMOKE_COLOR,
    "smokegrenade": _SMOKE_COLOR,
    "molotov": _FIRE_COLOR,
    "incendiary": _FIRE_COLOR,
    "inferno": _FIRE_COLOR,
    "he": "#EF4444",
    "hegrenade": "#EF4444",
    "flashbang": "#FACC15",
    "decoy": "#22C55E",
}
_GRENADE_DEFAULT_COLOR = "#E5E7EB"


def _draw_area(
    ax: Axes, px: float, py: float, radius: float, color: str, alpha: float, zorder: int
) -> None:
    """Draw a smoke or fire disc on the radar.

    Args:
        ax: Existing matplotlib axes, or ``None`` to create a figure.
        px: Radar pixel X coordinate.
        py: Radar pixel Y coordinate.
        radius: Radius in radar pixels.
        color: Matplotlib color.
        alpha: Opacity from 0 to 1.
        zorder: Matplotlib drawing order.
    """
    ax.add_patch(
        Circle(
            (px, py),
            radius,
            facecolor=color,
            edgecolor=color,
            linewidth=0.8,
            alpha=alpha,
            zorder=zorder,
        )
    )


def _draw_grenade(ax: Axes, px: float, py: float, color: str, alpha: float) -> None:
    """Draw a live grenade projectile on the radar.

    Args:
        ax: Existing matplotlib axes, or ``None`` to create a figure.
        px: Radar pixel X coordinate.
        py: Radar pixel Y coordinate.
        color: Matplotlib color.
        alpha: Opacity from 0 to 1.
    """
    ax.scatter(
        px,
        py,
        s=28,
        color=color,
        edgecolors="black",
        linewidths=0.8,
        alpha=alpha,
        zorder=8,
    )


def _grenade_marker(
    entry: Sequence[float] | Mapping[str, Any],
) -> tuple[Sequence[float], str] | None:
    """Resolve a grenade position and marker color.

    Args:
        entry: World position or a mapping with position and optional grenade type or color.

    Returns:
        The position and color, or ``None`` for an unsupported entry.
    """
    if not isinstance(entry, Mapping):
        return entry, _GRENADE_DEFAULT_COLOR
    raw = entry.get("pos")
    if raw is None and "x" in entry:
        raw = (entry.get("x"), entry.get("y"), entry.get("z", 0.0))
    if raw is None:
        return None
    color = entry.get("color") or _GRENADE_COLORS.get(
        str(entry.get("type") or "").lower(), _GRENADE_DEFAULT_COLOR
    )
    return cast("Sequence[float]", raw), str(color)


def frame(
    map_name: str,
    players: Iterable[Player],
    *,
    bomb: Sequence[float] | None = None,
    bomb_planted: bool = False,
    smokes: Iterable[Sequence[float]] | None = None,
    fires: Iterable[Sequence[float]] | None = None,
    grenades: Iterable[Sequence[float] | Mapping[str, Any]] | None = None,
    smoke_radius: float = SMOKE_RADIUS,
    fire_radius: float = FIRE_RADIUS,
    version: int | None = None,
    lower: bool = False,
    off_level_alpha: float = 0.3,
    ax: Axes | None = None,
) -> tuple[Figure, Axes]:
    """Draw CS2 players, bomb state, and projectiles with matplotlib.

    Args:
        map_name: CS2 map name.
        players: Player markers. Set ``has_bomb=True`` on the bomb carrier.
        bomb: World ``(x, y, z)`` bomb position, or ``None``. Drawn as an orange diamond.
        bomb_planted: Add a green border to the planted bomb.
        smokes: World ``(x, y)`` or ``(x, y, z)`` centers of active smoke clouds.
        fires: World ``(x, y)`` or ``(x, y, z)`` origins of active fires.
        grenades: Projectile positions or mappings with ``pos`` or ``x``/``y``/``z`` fields. A
            mapping can set ``type`` or ``color``. Include only rows at this tick.
        smoke_radius: Smoke radius in Hammer units; default 144.
        fire_radius: Fire radius in Hammer units; default 150.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.
        lower: Draw the lower-level radar.
        off_level_alpha: Opacity for markers on the other map level. Zero hides them.
        ax: Existing matplotlib axes, or ``None`` to create a figure.

    Returns:
        The matplotlib ``(Figure, Axes)`` pair.
    """
    fig, ax = radar(map_name, version=version, lower=lower, ax=ax)

    def _level_alpha(z: float) -> float:
        """Select marker opacity for the current radar level.

        Args:
            z: World altitude in Hammer units.

        Returns:
            Full opacity on this level, or the configured off-level opacity.
        """
        return 1.0 if is_lower_level(map_name, z, version=version) == lower else off_level_alpha

    def _in_bounds(px: float, py: float) -> bool:
        """Check whether a radar point is inside the image.

        Args:
            px: Radar pixel X coordinate.
            py: Radar pixel Y coordinate.

        Returns:
            Whether both coordinates are within the radar bounds.
        """
        return 0 <= px <= RADAR_SIZE and 0 <= py <= RADAR_SIZE

    # Area effects sit under the players; fires under smokes (smoke smothers fire).
    for source, color, world_r, zorder, base_alpha in (
        (fires, _FIRE_COLOR, fire_radius, 2, 0.45),
        (smokes, _SMOKE_COLOR, smoke_radius, 3, 0.55),
    ):
        if source is None:
            continue
        radius = _pixel_radius(map_name, world_r, version=version)
        for pos in source:
            alpha = _level_alpha(pos[2] if len(pos) > 2 else 0.0)
            if alpha <= 0:
                continue
            px, py = world_to_pixel(map_name, pos, version=version)
            if _in_bounds(px, py):
                _draw_area(ax, px, py, radius, color, base_alpha * alpha, zorder)

    if grenades is not None:
        for entry in grenades:
            spec = _grenade_marker(entry)
            if spec is None:
                continue
            pos, color = spec
            alpha = _level_alpha(pos[2] if len(pos) > 2 else 0.0)
            if alpha <= 0:
                continue
            px, py = world_to_pixel(map_name, pos, version=version)
            if _in_bounds(px, py):
                _draw_grenade(ax, px, py, color, alpha)

    for player in players:
        alpha = _level_alpha(player.z)
        if alpha <= 0:
            continue
        px, py = world_to_pixel(map_name, (player.x, player.y), version=version)
        if _in_bounds(px, py):
            _draw_player(ax, px, py, player, alpha)

    if bomb is not None:
        alpha = _level_alpha(bomb[2] if len(bomb) > 2 else 0.0)
        if alpha > 0:
            px, py = world_to_pixel(map_name, bomb, version=version)
            # A planted bomb gets a green border on its diamond (in place of the
            # usual black), hugging the diamond since it's the marker's own edge.
            edge = _BOMB_PLANTED_BORDER if bomb_planted else "black"
            edge_width = _HIGHLIGHT_BORDER_WIDTH if bomb_planted else 0.8
            ax.scatter(
                px,
                py,
                s=40,
                marker="D",
                color=_BOMB_COLOR,
                edgecolors=edge,
                linewidths=edge_width,
                alpha=alpha,
                zorder=15,
            )

    return fig, ax


def frame_levels(
    map_name: str,
    players: Iterable[Player],
    *,
    bomb: Sequence[float] | None = None,
    bomb_planted: bool = False,
    version: int | None = None,
) -> tuple[Figure, tuple[Axes, ...]]:
    """Draw CS2 player state on one panel per map level.

    Args:
        map_name: Map to draw, e.g. ``"de_nuke"``.
        players: A :class:`Player` per player to draw. Set ``has_bomb`` on the carrier to give its
            marker a red border.
        bomb: World ``(x, y, z)`` of the bomb, drawn as an orange diamond.
        bomb_planted: Give the bomb a green border to mark it planted and ticking.
        version: awpy-data release to use (default: newest cached).

    Returns:
        The figure and axes tuple. Two-level maps return upper and lower panels; single-level maps
        return one panel.
    """
    players = list(players)  # drawn once per panel
    fig, axes = _level_panels(map_name, version=version)
    for panel, lower in zip(axes, (False, True), strict=False):  # 1 panel on flat maps
        frame(
            map_name,
            players,
            bomb=bomb,
            bomb_planted=bomb_planted,
            version=version,
            lower=lower,
            off_level_alpha=0.0,
            ax=panel,
        )
    fig.tight_layout(pad=0.05)
    return fig, axes


def gif(
    map_name: str,
    frames: Sequence[Iterable[Player] | dict[str, Any]],
    path: str,
    *,
    fps: int = 2,
    version: int | None = None,
    lower: bool = False,
    dpi: int = 150,
) -> None:
    """Save CS2 player-state frames as an animated GIF.

    Args:
        map_name: CS2 map name.
        frames: One player iterable or ``frame`` keyword dictionary for each output frame.
        path: Destination GIF file path.
        fps: Frames per second.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.
        lower: Draw the lower-level radar.
        dpi: Render resolution in dots per inch.
    """
    from matplotlib.animation import PillowWriter

    fig, ax = plt.subplots(figsize=(RADAR_SIZE / 300, RADAR_SIZE / 300), dpi=dpi)
    writer = PillowWriter(fps=fps)
    try:
        with writer.saving(fig, path, dpi=dpi):
            for entry in frames:
                kwargs = dict(entry) if isinstance(entry, dict) else {"players": entry}
                ax.clear()
                frame(map_name, version=version, lower=lower, ax=ax, **kwargs)
                writer.grab_frame(facecolor="black")
    finally:
        plt.close(fig)
