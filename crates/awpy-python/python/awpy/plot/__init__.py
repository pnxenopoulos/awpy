"""Draw Counter-Strike 2 replay data with matplotlib and awpy-data.

Install the ``awpy[plot]`` extra. Map images and coordinate transforms come from
``awpy.data``. Set ``version=`` to select an awpy-data release.

Use ``frame`` for player state, ``heatmap`` for position density, and ``gif`` for
animations. Plot functions return matplotlib figures and axes for customization.

Examples:
    >>> from awpy import Demo, plot
    >>> demo = Demo("match.dem")
    >>> deaths = demo.kills.select("victim_x", "victim_y", "victim_z").rows()
    >>> fig, ax = plot.heatmap(demo.header["map_name"], deaths, method="kde")
    >>> fig.savefig("deaths.png")
"""

try:
    from .encounters import encounter_gif
    from .frames import FIRE_RADIUS, SMOKE_RADIUS, frame, frame_levels, gif
    from .heatmaps import heatmap, heatmap_levels
    from .maps import (
        RADAR_SIZE,
        has_lower_level,
        is_lower_level,
        pixel_to_world,
        radar,
        world_to_pixel,
    )
    from .maps import Point2 as Point2
    from .maps import Point3 as Point3
    from .navigation import CONTESTED_COLOR, NAV_COLOR, NAV_HIGHLIGHT_COLOR, map_control, nav
    from .players import CT_COLOR, NEUTRAL_COLOR, T_COLOR, Player
    from .win_prob import round_win_probability
except ModuleNotFoundError as exc:  # pragma: no cover - exercised without the plot extra
    if (exc.name or "").split(".")[0] != "matplotlib":
        raise
    raise ImportError(
        "awpy.plot requires matplotlib -- install it with: "
        "uv add 'awpy[plot]' / pip install 'awpy[plot]'"
    ) from exc

__all__ = [
    "CONTESTED_COLOR",
    "CT_COLOR",
    "FIRE_RADIUS",
    "NAV_COLOR",
    "NAV_HIGHLIGHT_COLOR",
    "NEUTRAL_COLOR",
    "RADAR_SIZE",
    "SMOKE_RADIUS",
    "T_COLOR",
    "Player",
    "encounter_gif",
    "frame",
    "frame_levels",
    "gif",
    "has_lower_level",
    "heatmap",
    "heatmap_levels",
    "is_lower_level",
    "map_control",
    "nav",
    "pixel_to_world",
    "radar",
    "round_win_probability",
    "world_to_pixel",
]
