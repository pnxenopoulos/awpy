"""Radar canvases, coordinates, and map levels."""

import json
from pathlib import Path

import pytest
from awpy import plot


def test_world_to_pixel_known_values(radar_cache: Path) -> None:
    assert plot.world_to_pixel("de_flat", (0.0, 0.0)) == (512.0, 512.0)
    assert plot.world_to_pixel("de_flat", (-512.0, 512.0)) == (0.0, 0.0)
    # Scale divides, and pixel y grows as world y falls.
    assert plot.world_to_pixel("de_duplex", (0.0, -2048.0)) == (512.0, 1024.0)


def test_pixel_world_round_trip(radar_cache: Path) -> None:
    world = (123.5, -456.25)
    assert plot.pixel_to_world("de_duplex", plot.world_to_pixel("de_duplex", world)) == world


def test_transform_pins_version(radar_cache: Path) -> None:
    other = {"de_flat": {"pos_x": 0.0, "pos_y": 0.0, "scale": 1.0}}
    release = radar_cache / "10"
    release.mkdir()
    (release / "map_data.json").write_text(json.dumps(other))

    assert plot.world_to_pixel("de_flat", (0.0, 0.0), version=9) == (512.0, 512.0)
    assert plot.world_to_pixel("de_flat", (0.0, 0.0), version=10) == (0.0, 0.0)
    # Unpinned resolves to the newest cached release (10).
    assert plot.world_to_pixel("de_flat", (0.0, 0.0)) == (0.0, 0.0)


def test_unknown_map_raises(radar_cache: Path) -> None:
    with pytest.raises(KeyError, match="de_nonexistent"):
        plot.world_to_pixel("de_nonexistent", (0.0, 0.0))


def test_is_lower_level(radar_cache: Path) -> None:
    assert plot.is_lower_level("de_duplex", -500.0)
    assert not plot.is_lower_level("de_duplex", 50.0)
    assert not plot.is_lower_level("de_flat", -500.0)  # single-level map


def test_has_lower_level(radar_cache: Path) -> None:
    assert plot.has_lower_level("de_duplex")
    assert not plot.has_lower_level("de_flat")


def test_radar_draws_image(radar_cache: Path) -> None:
    fig, ax = plot.radar("de_flat")
    assert len(ax.images) == 1
    assert not ax.axison


def test_radar_lower_level(radar_cache: Path) -> None:
    fig, ax = plot.radar("de_duplex", lower=True)
    assert len(ax.images) == 1


def test_radar_missing_map_raises(radar_cache: Path) -> None:
    with pytest.raises(FileNotFoundError):
        plot.radar("de_nonexistent")
