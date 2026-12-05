"""Position density on single- and multi-level maps."""

import warnings
from pathlib import Path

import numpy as np
import pytest
from awpy import plot


@pytest.mark.parametrize("method", ["hex", "hist", "kde"])
def test_heatmap_methods_draw_overlay(radar_cache: Path, method: str) -> None:
    rng = np.random.default_rng(7)
    points = [(x, y, 0.0) for x, y in rng.normal(0.0, 100.0, size=(200, 2))]
    fig, ax = plot.heatmap("de_flat", points, method=method)
    assert len(ax.collections) == 1  # the density overlay


def test_heatmap_rejects_unknown_method(radar_cache: Path) -> None:
    with pytest.raises(ValueError, match="method"):
        plot.heatmap("de_flat", [(0.0, 0.0)], method="voronoi")


def test_heatmap_warns_and_skips_off_level_points(radar_cache: Path) -> None:
    points = [(0.0, 0.0, 50.0), (0.0, 0.0, -500.0)]
    with pytest.warns(UserWarning, match="lower"):
        fig, ax = plot.heatmap("de_duplex", points)
    assert len(ax.collections) == 1


def test_heatmap_empty_after_filtering(radar_cache: Path) -> None:
    with pytest.warns(UserWarning):
        fig, ax = plot.heatmap("de_duplex", [(0.0, 0.0, -500.0)])  # all points lower
    assert len(ax.collections) == 0


def test_heatmap_accepts_xy_points(radar_cache: Path) -> None:
    fig, ax = plot.heatmap("de_flat", [(0.0, 0.0), (10.0, 10.0)], method="hist")
    assert len(ax.collections) == 1


def test_heatmap_levels_covers_both_levels_without_warning(radar_cache: Path) -> None:
    points = [(0.0, 0.0, 50.0), (5.0, 5.0, 60.0), (10.0, 10.0, -500.0)]
    with warnings.catch_warnings():
        warnings.simplefilter("error")  # any off-level warning would fail the test
        fig, axes = plot.heatmap_levels("de_duplex", points, method="hist")
    assert len(axes) == 2
    assert len(axes[0].collections) == 1  # upper overlay (2 points)
    assert len(axes[1].collections) == 1  # lower overlay (1 point)


def test_heatmap_levels_single_level_map(radar_cache: Path) -> None:
    fig, axes = plot.heatmap_levels("de_flat", [(0.0, 0.0), (10.0, 10.0)])
    assert len(axes) == 1
    assert len(axes[0].collections) == 1
