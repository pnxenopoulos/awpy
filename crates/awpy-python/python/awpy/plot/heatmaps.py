"""Draw player-position densities on one or more radar levels."""

from __future__ import annotations

import warnings
from collections.abc import Iterable, Sequence
from typing import Literal

import numpy as np
from matplotlib.axes import Axes
from matplotlib.figure import Figure

from .maps import RADAR_SIZE, _level_panels, _split_by_level, is_lower_level, radar

__all__ = ["heatmap", "heatmap_levels"]


def _gaussian_blur(grid: np.ndarray, sigma: float) -> np.ndarray:
    """Smooth a density array with a separable Gaussian filter.

    Args:
        grid: Two-dimensional density array.
        sigma: Gaussian smoothing radius in grid cells.

    Returns:
        The smoothed density array.
    """
    radius = max(1, int(3 * sigma))
    offsets = np.arange(-radius, radius + 1)
    kernel = np.exp(-(offsets**2) / (2 * sigma**2))
    kernel /= kernel.sum()
    blurred = np.apply_along_axis(np.convolve, 0, grid, kernel, mode="same")
    return np.apply_along_axis(np.convolve, 1, blurred, kernel, mode="same")


def heatmap(
    map_name: str,
    points: Iterable[Sequence[float]],
    *,
    method: Literal["hex", "hist", "kde"] = "hex",
    bins: int = 48,
    cmap: str = "magma",
    alpha: float = 0.8,
    bandwidth: float = 16.0,
    version: int | None = None,
    lower: bool = False,
    ax: Axes | None = None,
) -> tuple[Figure, Axes]:
    """Draw CS2 position density over a radar image.

    Args:
        map_name: CS2 map name.
        points: World ``(x, y)`` or ``(x, y, z)`` positions.
        method: ``hex`` for hexagonal bins, ``hist`` for square bins, or ``kde`` for Gaussian
            smoothing.
        bins: Grid resolution for hexagonal and square bins. Gaussian smoothing uses a fixed grid.
        cmap: Matplotlib colormap name.
        alpha: Overlay opacity from 0 to 1.
        bandwidth: Gaussian smoothing width in radar pixels.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.
        lower: Draw the lower-level radar.
        ax: Existing matplotlib axes, or ``None`` to create a figure.

    Returns:
        The matplotlib ``(Figure, Axes)`` pair.

    Raises:
        ValueError: If the method is unknown.

    Notes:
        Positions on another radar level are omitted with a warning. Use ``heatmap_levels`` to draw
        all levels.
    """
    if method not in ("hex", "hist", "kde"):
        raise ValueError(f"method must be 'hex', 'hist', or 'kde', not {method!r}")

    fig, ax = radar(map_name, version=version, lower=lower, ax=ax)
    xs, ys, off_level = _split_by_level(map_name, points, lower=lower, version=version)
    if off_level:
        warnings.warn(
            f"skipped {off_level} point(s) on the {'upper' if lower else 'lower'} level; "
            f"plot them with lower={not lower}",
            UserWarning,
            stacklevel=2,
        )
    if not xs:
        return fig, ax

    if method == "hex":
        ax.hexbin(
            xs,
            ys,
            gridsize=bins,
            extent=(0, RADAR_SIZE, 0, RADAR_SIZE),
            cmap=cmap,
            alpha=alpha,
            mincnt=1,
            linewidths=0.2,
            zorder=5,
        )
        return fig, ax

    grid_bins = bins if method == "hist" else 256
    grid, xedges, yedges = np.histogram2d(
        xs, ys, bins=grid_bins, range=[[0, RADAR_SIZE], [0, RADAR_SIZE]]
    )
    grid = grid.T  # histogram2d returns (x, y); pcolormesh wants (row=y, col=x)
    if method == "kde":
        grid = _gaussian_blur(grid, sigma=bandwidth * grid_bins / RADAR_SIZE)
        grid[grid < 0.01 * grid.max()] = 0.0
    masked = np.ma.masked_equal(grid, 0.0)
    ax.pcolormesh(xedges, yedges, masked, cmap=cmap, alpha=alpha, zorder=5)
    return fig, ax


def heatmap_levels(
    map_name: str,
    points: Iterable[Sequence[float]],
    *,
    method: Literal["hex", "hist", "kde"] = "hex",
    bins: int = 48,
    cmap: str = "magma",
    alpha: float = 0.8,
    bandwidth: float = 16.0,
    version: int | None = None,
) -> tuple[Figure, tuple[Axes, ...]]:
    """Draw CS2 position density on one panel per map level.

    Args:
        map_name: CS2 map name.
        points: World ``(x, y)`` or ``(x, y, z)`` positions.
        method: ``hex`` for hexagonal bins, ``hist`` for square bins, or ``kde`` for Gaussian
            smoothing.
        bins: Grid resolution for hexagonal and square bins. Gaussian smoothing uses a fixed grid.
        cmap: Matplotlib colormap name.
        alpha: Overlay opacity from 0 to 1.
        bandwidth: Gaussian smoothing width in radar pixels.
        version: awpy-data ClientVersion. Omit to use the newest cached release; an empty cache
            selects the latest release.

    Returns:
        The figure and axes tuple, upper level first. A single-level map returns one panel.

    Raises:
        ValueError: If the method is unknown.
    """
    points = [tuple(point) for point in points]  # split once per panel
    fig, axes = _level_panels(map_name, version=version)
    for panel, lower in zip(axes, (False, True), strict=False):  # 1 panel on flat maps
        on_level = [
            point
            for point in points
            if is_lower_level(map_name, point[2] if len(point) > 2 else 0.0, version=version)
            == lower
        ]
        heatmap(
            map_name,
            on_level,
            method=method,
            bins=bins,
            cmap=cmap,
            alpha=alpha,
            bandwidth=bandwidth,
            version=version,
            lower=lower,
            ax=panel,
        )
    fig.tight_layout(pad=0.05)
    return fig, axes
