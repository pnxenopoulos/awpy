"""Player markers, view direction, and health and armor bars."""

from __future__ import annotations

import math
from dataclasses import dataclass

import matplotlib.patheffects as patheffects
from matplotlib.axes import Axes
from matplotlib.patches import Rectangle
from matplotlib.transforms import Affine2D, ScaledTranslation, Transform

__all__ = ["CT_COLOR", "NEUTRAL_COLOR", "T_COLOR", "Player"]


#: Default marker colors, keyed off :attr:`Player.side`.
T_COLOR = "#EAB308"
CT_COLOR = "#3B82F6"
NEUTRAL_COLOR = "#EF4444"


#: Marker-border color for the bomb carrier.
_BOMB_CARRIER_BORDER = "#EF4444"
#: Border width, in points, of a highlighted (carrier / planted) marker.
_HIGHLIGHT_BORDER_WIDTH = 1.8

#: On-screen radius, in points, of the ``s=72`` player marker (measured). The
#: yaw tick extends this far so it reaches the marker edge at any zoom.
_MARKER_RADIUS_PT = 3.7

#: HP/armor bar geometry in screen points (see :func:`_marker_offset`). The bars
#: are anchored to the marker in points, not data units, so they stay the same
#: size relative to the marker at any zoom. Values reproduce the 1x look.
_BAR_WIDTH_PT = 9.6
_BAR_HEIGHT_PT = 1.92
_BAR_GAP_PT = 0.48
_BAR_TOP_PT = 3.84  # top of the first bar, below the marker center
#: Label baseline offset above the marker center, in screen points.
_LABEL_OFFSET_PT = 4.0


@dataclass
class Player:
    """Set the drawing attributes for one CS2 player marker.

    Attributes:
        x: World X position in Hammer units.
        y: World Y position in Hammer units.
        z: World altitude in Hammer units; default 0.
        side: ``t`` or ``terrorist``, or ``ct`` or ``counter-terrorist``. Matching ignores case.
        hp: Health for the marker bar. Zero draws a dim death marker; ``None`` omits the bar.
        armor: Armor for the marker bar, or ``None`` to omit it.
        yaw: View direction in degrees, counterclockwise from positive X. ``None`` omits it.
        label: Text beside the marker, or ``None``.
        color: Matplotlib color override, or ``None`` to use the side color.
        has_bomb: Add a red border for the bomb carrier.
    """

    x: float
    y: float
    z: float = 0.0
    side: str | None = None
    hp: int | None = None
    armor: int | None = None
    yaw: float | None = None
    label: str | None = None
    color: str | None = None
    has_bomb: bool = False

    @property
    def _color(self) -> str:
        """Select an explicit marker color or the CS2 side color.

        Returns:
            The matplotlib color string.
        """
        if self.color is not None:
            return self.color
        # Demo dataframes say "terrorist"/"counter-terrorist"; people say "t"/"ct".
        side = (self.side or "").lower()
        if side in ("ct", "counter-terrorist"):
            return CT_COLOR
        if side in ("t", "terrorist"):
            return T_COLOR
        return NEUTRAL_COLOR


def _marker_offset(ax: Axes, px: float, py: float) -> Transform:
    """Create a screen-point transform anchored at a player marker.

    Args:
        ax: Existing matplotlib axes, or ``None`` to create a figure.
        px: Radar pixel X coordinate.
        py: Radar pixel Y coordinate.

    Returns:
        A matplotlib transform with positive X right and positive Y down. Marker attachments retain
        their screen size when the axes or DPI changes.

    Raises:
        ValueError: If the axes are not attached to a figure.
    """
    fig = ax.get_figure(root=True)
    if fig is None:  # pragma: no cover - an Axes detached from any figure
        raise ValueError("ax is not attached to a figure")
    # Points -> inches (flipping y so +y is downward on screen), then
    # `dpi_scale_trans` for inches -> display pixels, then pin the origin to the
    # marker's (pixel-snapped) data position.
    #
    # The inches step must go through `dpi_scale_trans` rather than baking
    # `fig.dpi / 72` into the scale: `savefig(dpi=...)` temporarily overrides the
    # figure's dpi, and a baked factor would not follow it. The marker, label, and
    # yaw tick are all sized by matplotlib's own point handling, which does follow
    # it — so a frozen factor here makes the bars the wrong size relative to the
    # marker at any dpi other than the figure's own (they land *inside* the circle
    # when saving at a higher dpi). `dpi_scale_trans` is invalidated on a dpi
    # change, so composing with it keeps every piece in step.
    return (
        Affine2D().scale(1 / 72.0, -1 / 72.0)
        + fig.dpi_scale_trans
        + ScaledTranslation(
            round(px),
            round(py),
            ax.transData,  # ty: ignore[invalid-argument-type]
        )
    )


def _draw_player(ax: Axes, px: float, py: float, player: Player, alpha: float) -> None:
    """Draw one CS2 player marker and its labels.

    Args:
        ax: Existing matplotlib axes, or ``None`` to create a figure.
        px: Radar pixel X coordinate.
        py: Radar pixel Y coordinate.
        player: Player marker attributes.
        alpha: Opacity from 0 to 1.
    """
    color = player._color
    if player.hp == 0:
        ax.scatter(
            px, py, s=48, marker="x", color=color, linewidths=1.5, alpha=alpha * 0.5, zorder=10
        )
        return

    # The bomb carrier's marker gets a red border (in place of the usual black),
    # hugging the circle exactly since it's the marker's own edge.
    edge = _BOMB_CARRIER_BORDER if player.has_bomb else "black"
    edge_width = _HIGHLIGHT_BORDER_WIDTH if player.has_bomb else 0.8
    ax.scatter(
        px, py, s=72, color=color, edgecolors=edge, linewidths=edge_width, alpha=alpha, zorder=11
    )

    if player.yaw is not None:
        # A view-direction tick from the marker center to its edge. Drawn as a
        # points offset (like the marker itself, which is sized in points) so it
        # stays inside the circle at any zoom — a data-unit line would grow past
        # the fixed-size marker when zoomed in.
        #
        # The offset is in **display** space, where +y is up — not in radar-pixel
        # space, where +y is down. So the world facing vector `(cos, sin)` is used
        # as-is: negating the y component here mirrors the tick vertically, which
        # points every view direction at its reflection.
        dx = math.cos(math.radians(player.yaw))
        dy = math.sin(math.radians(player.yaw))
        tick = ax.annotate(
            "",
            xy=(px, py),
            xycoords="data",
            xytext=(dx * _MARKER_RADIUS_PT, dy * _MARKER_RADIUS_PT),
            textcoords="offset points",
            arrowprops={
                "arrowstyle": "-",
                "color": "white",
                "linewidth": 1.2,
                "shrinkA": 0,
                "shrinkB": 1.5,
                "capstyle": "round",
                "alpha": alpha,
            },
            zorder=12,
        )
        if tick.arrow_patch is not None:
            tick.arrow_patch.set_path_effects(
                [patheffects.withStroke(linewidth=2.2, foreground="black")]
            )

    # HP/armor bars, anchored to the marker in screen points (see
    # _marker_offset) so they keep their size relative to the fixed-size marker
    # at any zoom, centered beneath it. Point y grows downward here.
    trans = _marker_offset(ax, px, py)
    bar_left = -_BAR_WIDTH_PT / 2
    # (value, filled color, depleted color): health fills green and drains to
    # red; armor fills light grey and drains to dark grey.
    bars = (
        (player.hp, "#22C55E", "#B91C1C"),
        (player.armor, "#D1D5DB", "#4B5563"),
    )
    for row, (value, filled, depleted) in enumerate(bars):
        if value is None:
            continue
        y0 = _BAR_TOP_PT + row * (_BAR_HEIGHT_PT + _BAR_GAP_PT)
        frac = max(0, min(value, 100)) / 100
        # Draw the full track, the nonempty fill, then the black border.
        for width, face, zorder, edgecolor, linewidth in (
            (1, depleted, 12, None, None),
            (frac, filled, 13, None, None),
            (1, "none", 14, "black", 0.8),
        ):
            if width <= 0:
                continue
            ax.add_patch(
                Rectangle(
                    (bar_left, y0),
                    _BAR_WIDTH_PT * width,
                    _BAR_HEIGHT_PT,
                    facecolor=face,
                    alpha=alpha,
                    zorder=zorder,
                    transform=trans,
                    edgecolor=edgecolor,
                    linewidth=linewidth,
                )
            )

    if player.label:
        # Anchored above the marker by a point offset, so it too stays put on zoom.
        ax.annotate(
            player.label,
            (px, py),
            textcoords="offset points",
            xytext=(0, _LABEL_OFFSET_PT),
            ha="center",
            va="bottom",
            color="white",
            fontsize=5,
            alpha=alpha,
            zorder=14,
            path_effects=[patheffects.withStroke(linewidth=1.5, foreground="black")],
        )
