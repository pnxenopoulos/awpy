"""Player markers, bars, and view direction."""

from pathlib import Path

import matplotlib
import numpy as np
import pytest
from awpy import plot
from awpy.plot.players import _BOMB_CARRIER_BORDER, _MARKER_RADIUS_PT


def test_frame_bomb_carrier_border(radar_cache: Path) -> None:
    import matplotlib.colors as mcolors

    players = [
        plot.Player(x=0.0, y=0.0, side="t", has_bomb=True),  # red border
        plot.Player(x=10.0, y=10.0, side="t"),  # black border
    ]
    fig, ax = plot.frame("de_flat", players)
    # No extra artist: the carrier's own marker edge turns red.
    assert len(ax.collections) == 2
    edges = [tuple(c.get_edgecolor()[0]) for c in ax.collections]
    assert mcolors.to_rgba(_BOMB_CARRIER_BORDER) in edges
    assert mcolors.to_rgba("black") in edges


def test_frame_side_colors() -> None:
    assert plot.Player(x=0, y=0, side="T")._color == plot.T_COLOR
    assert plot.Player(x=0, y=0, side="ct")._color == plot.CT_COLOR
    # The demo dataframes spell sides out in full.
    assert plot.Player(x=0, y=0, side="terrorist")._color == plot.T_COLOR
    assert plot.Player(x=0, y=0, side="counter-terrorist")._color == plot.CT_COLOR
    assert plot.Player(x=0, y=0)._color == plot.NEUTRAL_COLOR
    assert plot.Player(x=0, y=0, side="t", color="pink")._color == "pink"


def test_player_bars_track_save_dpi(radar_cache: Path) -> None:
    """HP/armor bars must scale with the dpi a figure is *saved* at.

    ``_marker_offset`` used to bake ``fig.dpi / 72`` into a static transform. The
    marker, label, and yaw tick are sized by matplotlib's own point handling, which
    follows the dpi override ``savefig(dpi=...)`` applies — so a frozen factor left
    the bars at a fixed pixel size while everything around them scaled: oversized
    at low dpi, and shrunk *inside* the marker when saving at high dpi.
    """
    fig, ax = plot.frame("de_flat", [plot.Player(x=0.0, y=0.0, side="ct", hp=100, armor=100)])
    bar = next(p for p in ax.patches if isinstance(p, matplotlib.patches.Rectangle))

    def bar_width_px() -> float:
        """The bar's width in display pixels, at the figure's current dpi."""
        transform = bar.get_transform()
        x0, x1 = bar.get_x(), bar.get_x() + bar.get_width()
        (px0, _), (px1, _) = transform.transform([(x0, 0.0), (x1, 0.0)])
        return abs(px1 - px0)

    fig.dpi = 300
    at_300 = bar_width_px()
    fig.dpi = 600
    at_600 = bar_width_px()

    assert at_300 > 0
    # Doubling the dpi must double the bar's pixel size, as it does the marker's.
    assert at_600 == pytest.approx(2 * at_300, rel=0.01)


def test_player_bars_sit_below_the_marker(radar_cache: Path) -> None:
    """The bars belong under the circle, not inside it, at any dpi.

    A layout invariant, not the guard for the frozen-dpi bug — that one is
    :func:`test_player_bars_track_save_dpi`. This assertion has slack in it (the
    bar's top edge sits ~3x the marker radius away), so a frozen scale only trips
    it at very high dpi. It is here to catch the geometry constants drifting into
    the marker.
    """
    fig, ax = plot.frame("de_flat", [plot.Player(x=0.0, y=0.0, side="ct", hp=100, armor=100)])
    bar = next(p for p in ax.patches if isinstance(p, matplotlib.patches.Rectangle))

    # The marker is anchored in *radar-pixel* data coordinates, not world ones, so
    # the centre has to be projected the same way `frame` projects it.
    centre_px = plot.world_to_pixel("de_flat", (0.0, 0.0))

    for dpi in (150, 300, 600):
        fig.dpi = dpi
        centre = ax.transData.transform(centre_px)
        top = bar.get_transform().transform((bar.get_x(), bar.get_y()))
        gap_px = abs(top[1] - centre[1])
        marker_radius_px = _MARKER_RADIUS_PT * dpi / 72.0
        assert gap_px >= marker_radius_px, (
            f"at {dpi} dpi the bar's top edge is {gap_px:.1f}px from the marker "
            f"centre, inside its {marker_radius_px:.1f}px radius"
        )


def _yaw_tick_offset(ax) -> tuple[float, float]:
    """The view tick's offset from the marker, in points (+x right, +y up).

    ``textcoords="offset points"`` puts the offset in **display** space, so this is
    directly comparable to how it appears on screen.
    """
    tick = next(t for t in ax.texts if getattr(t, "arrow_patch", None) is not None)
    assert tick.anncoords == "offset points"
    return tick.xyann


@pytest.mark.parametrize(
    ("yaw", "direction"),
    [
        (0.0, (1.0, 0.0)),
        (30.0, (np.sqrt(3) / 2, 0.5)),
        (45.0, (np.sqrt(0.5), np.sqrt(0.5))),
        (90.0, (0.0, 1.0)),
        (180.0, (-1.0, 0.0)),
        (270.0, (0.0, -1.0)),
    ],
)
def test_yaw_tick_direction_and_length(
    radar_cache: Path, yaw: float, direction: tuple[float, float]
) -> None:
    """Check the direction and length in display coordinates (+y up)."""
    fig, ax = plot.frame("de_flat", [plot.Player(x=0.0, y=0.0, side="ct", yaw=yaw)])
    expected = tuple(component * _MARKER_RADIUS_PT for component in direction)
    assert _yaw_tick_offset(ax) == pytest.approx(expected, abs=1e-9)
