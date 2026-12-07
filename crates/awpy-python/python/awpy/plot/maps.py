"""Radar canvases, map levels, and conversions between world and radar coordinates."""

from __future__ import annotations

from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from typing import Any

import matplotlib.image as mpimg
import matplotlib.patheffects as patheffects
import matplotlib.pyplot as plt
from matplotlib.axes import Axes
from matplotlib.figure import Figure

from awpy import data

__all__ = [
    "RADAR_SIZE",
    "has_lower_level",
    "is_lower_level",
    "pixel_to_world",
    "radar",
    "world_to_pixel",
]


#: Side length, in pixels, of the awpy-data radar images.
RADAR_SIZE = 1024


Point2 = tuple[float, float]
Point3 = tuple[float, float, float]


def _meta(map_name: str, version: int | None) -> dict[str, Any]:
    """Read a CS2 map coordinate transform and vertical sections.

    Args:
        map_name: CS2 map name, such as ``"de_inferno"``.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.

    Returns:
        The map metadata dictionary from ``map_data.json``.
    """
    map_data = data.map_data(version)
    try:
        return map_data[map_name]
    except KeyError:
        tag = data.resolve_version(version)
        raise KeyError(f"no map data for '{map_name}' in {data.DATA_REPO} {tag}") from None


def world_to_pixel(map_name: str, point: Sequence[float], *, version: int | None = None) -> Point2:
    """Convert CS2 world coordinates to radar pixels.

    Args:
        map_name: CS2 map name, such as ``"de_inferno"``.
        point: World or radar coordinates, as specified by the function.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.

    Returns:
        ``(px, py)`` pixels, with origin at the upper left and Y increasing downward.
    """
    meta = _meta(map_name, version)
    scale = meta["scale"]
    return (point[0] - meta["pos_x"]) / scale, (meta["pos_y"] - point[1]) / scale


def pixel_to_world(map_name: str, point: Sequence[float], *, version: int | None = None) -> Point2:
    """Convert radar pixels to CS2 world coordinates.

    Args:
        map_name: CS2 map name, such as ``"de_inferno"``.
        point: World or radar coordinates, as specified by the function.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.

    Returns:
        ``(x, y)`` in Hammer units.
    """
    meta = _meta(map_name, version)
    scale = meta["scale"]
    return point[0] * scale + meta["pos_x"], meta["pos_y"] - point[1] * scale


def is_lower_level(map_name: str, z: float, *, version: int | None = None) -> bool:
    """Check whether a CS2 altitude belongs to the lower radar level.

    Args:
        map_name: CS2 map name, such as ``"de_inferno"``.
        z: World altitude in Hammer units.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.

    Returns:
        Whether the altitude is in the lower section. False for a single-level map.
    """
    sections = _meta(map_name, version).get("verticalsections") or {}
    lower = sections.get("lower")
    if lower is None:
        return False
    return float(lower["AltitudeMin"]) <= z < float(lower["AltitudeMax"])


def has_lower_level(map_name: str, *, version: int | None = None) -> bool:
    """Check whether awpy-data defines a lower radar level.

    Args:
        map_name: CS2 map name, such as ``"de_inferno"``.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.

    Returns:
        Whether the map defines a lower section.
    """
    sections = _meta(map_name, version).get("verticalsections") or {}
    return "lower" in sections


@dataclass(frozen=True)
class _MarkerProjection:
    """Project world markers onto one level of a map's radar."""

    map_name: str
    lower: bool
    version: int | None
    off_level_alpha: float = 0.0

    def opacity(self, point: Sequence[float]) -> float:
        z = point[2] if len(point) > 2 else 0.0
        on_level = is_lower_level(self.map_name, z, version=self.version) == self.lower
        return 1.0 if on_level else self.off_level_alpha

    def project(self, point: Sequence[float]) -> tuple[float, float, float] | None:
        alpha = self.opacity(point)
        if alpha <= 0:
            return None
        px, py = world_to_pixel(self.map_name, point, version=self.version)
        if 0 <= px <= RADAR_SIZE and 0 <= py <= RADAR_SIZE:
            return px, py, alpha
        return None


def _split_by_level(
    map_name: str,
    points: Iterable[Sequence[float]],
    *,
    lower: bool,
    version: int | None,
) -> tuple[list[float], list[float], int]:
    """Project positions onto one radar level.

    Args:
        map_name: CS2 map name, such as ``"de_inferno"``.
        points: World ``(x, y)`` or ``(x, y, z)`` positions.
        lower: Select the lower-level radar.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.

    Returns:
        Pixel X values, pixel Y values, and the number of off-level points. Off-radar points are
        omitted.
    """
    xs: list[float] = []
    ys: list[float] = []
    off_level = 0
    for point in points:
        z = point[2] if len(point) > 2 else 0.0
        if is_lower_level(map_name, z, version=version) != lower:
            off_level += 1
            continue
        px, py = world_to_pixel(map_name, point, version=version)
        if 0 <= px <= RADAR_SIZE and 0 <= py <= RADAR_SIZE:
            xs.append(px)
            ys.append(py)
    return xs, ys, off_level


def _pixel_radius(map_name: str, world_radius: float, *, version: int | None) -> float:
    """Convert a Hammer-unit radius to radar pixels.

    Args:
        map_name: CS2 map name, such as ``"de_inferno"``.
        world_radius: Radius in Hammer units.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.

    Returns:
        The radius in radar pixels.
    """
    return world_radius / _meta(map_name, version)["scale"]


def radar(
    map_name: str,
    *,
    version: int | None = None,
    lower: bool = False,
    ax: Axes | None = None,
) -> tuple[Figure, Axes]:
    """Draw a CS2 radar image on matplotlib axes.

    Args:
        map_name: Map to draw, e.g. ``"de_inferno"``.
        version: awpy-data release to use (default: newest cached).
        lower: Draw the lower-level radar of a multi-level map.
        ax: Draw onto an existing axes instead of creating a new figure.

    Returns:
        The matplotlib ``(Figure, Axes)`` pair, with hidden axes and radar-pixel coordinates.
    """
    image = mpimg.imread(data.radar_path(map_name, version, lower=lower))
    if ax is None:
        fig, ax = plt.subplots(figsize=(RADAR_SIZE / 300, RADAR_SIZE / 300), dpi=300)
        fig.patch.set_facecolor("black")
        fig.tight_layout(pad=0.05)
    else:
        fig = ax.get_figure(root=True)
        if fig is None:  # pragma: no cover - an Axes detached from any figure
            raise ValueError("ax is not attached to a figure")
    ax.imshow(image, zorder=0)
    ax.set_xlim(0, image.shape[1])
    ax.set_ylim(image.shape[0], 0)
    ax.axis("off")
    return fig, ax


def _level_panels(map_name: str, *, version: int | None) -> tuple[Figure, tuple[Axes, ...]]:
    """Create one matplotlib radar panel for each map level.

    Args:
        map_name: CS2 map name, such as ``"de_inferno"``.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.

    Returns:
        The figure and a tuple of axes, upper level first.
    """
    n_panels = 2 if has_lower_level(map_name, version=version) else 1
    fig, axes_grid = plt.subplots(
        1,
        n_panels,
        figsize=(n_panels * RADAR_SIZE / 300, RADAR_SIZE / 300),
        dpi=300,
        squeeze=False,
    )
    axes = tuple(axes_grid[0])
    fig.patch.set_facecolor("black")
    if n_panels == 2:
        for panel, label in zip(axes, ("upper", "lower"), strict=True):
            panel.text(
                0.02,
                0.98,
                label,
                transform=panel.transAxes,
                ha="left",
                va="top",
                color="white",
                fontsize=7,
                zorder=20,
                path_effects=[patheffects.withStroke(linewidth=1.5, foreground="black")],
            )
    return fig, axes
