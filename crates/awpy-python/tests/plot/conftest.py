"""Offline radar assets and figure cleanup shared by plotting tests."""

import json
from pathlib import Path

import matplotlib
import pytest
from PIL import Image

matplotlib.use("Agg")

# A flat map and a two-level map, on a fabricated release "9".
MAP_DATA = {
    "de_flat": {"pos_x": -512.0, "pos_y": 512.0, "scale": 1.0},
    "de_duplex": {
        "pos_x": -2048.0,
        "pos_y": 2048.0,
        "scale": 4.0,
        "verticalsections": {
            "default": {"AltitudeMin": "-100", "AltitudeMax": "10000"},
            "lower": {"AltitudeMin": "-10000", "AltitudeMax": "-100"},
        },
    },
}


@pytest.fixture
def radar_cache(asset_cache: Path) -> Path:
    """Add map data and radar images to the test cache."""
    release = asset_cache / "9"
    radars = release / "radars"
    radars.mkdir(parents=True)
    (release / "map_data.json").write_text(json.dumps(MAP_DATA))
    (release / ".images.zip.done").touch()
    image = Image.new("RGBA", (16, 16), "black")
    for name in ("de_flat", "de_duplex", "de_duplex_lower"):
        image.save(radars / f"{name}.png")
    return asset_cache


@pytest.fixture(autouse=True)
def _close_figures():
    import matplotlib.pyplot as plt

    yield
    plt.close("all")
