"""Game-state frames and frame-sequence GIFs."""

from pathlib import Path

from awpy import plot
from awpy.plot import frames


def test_frame_draws_players_and_bomb(radar_cache: Path) -> None:
    players = [
        plot.Player(x=0.0, y=0.0, side="t", hp=80, armor=50, yaw=90.0, label="a"),
        plot.Player(x=10.0, y=10.0, side="ct"),
        plot.Player(x=20.0, y=20.0, hp=0),  # dead -> cross marker
        plot.Player(x=99999.0, y=0.0),  # off the radar -> dropped
    ]
    fig, ax = plot.frame("de_flat", players, bomb=(5.0, 5.0, 0.0))
    # 2 alive markers + 1 dead cross + 1 bomb = 4 scatter collections.
    assert len(ax.collections) == 4
    assert len(ax.patches) == 6  # hp + armor bars (depleted track + fill + border each)
    # The yaw tick is an (empty-text) annotation; only the label carries text.
    assert [t.get_text() for t in ax.texts if t.get_text()] == ["a"]


def test_frame_planted_bomb_border(radar_cache: Path) -> None:
    import matplotlib.colors as mcolors

    fig, ax = plot.frame("de_flat", [], bomb=(0.0, 0.0, 0.0), bomb_planted=True)
    assert len(ax.collections) == 1  # just the diamond, with a green edge
    assert tuple(ax.collections[0].get_edgecolor()[0]) == mcolors.to_rgba(
        frames._BOMB_PLANTED_BORDER
    )
    # Unplanted: the diamond keeps its black edge.
    fig, ax = plot.frame("de_flat", [], bomb=(0.0, 0.0, 0.0))
    assert tuple(ax.collections[0].get_edgecolor()[0]) == mcolors.to_rgba("black")


def test_frame_draws_smokes_fires_and_grenades(radar_cache: Path) -> None:
    from matplotlib.patches import Circle

    fig, ax = plot.frame(
        "de_flat",
        [],
        smokes=[(0.0, 0.0, 0.0), (100.0, 100.0)],  # z optional
        fires=[(50.0, 50.0, 0.0)],
        grenades=[
            (0.0, 0.0),  # bare position, default color
            {"pos": (30.0, 30.0), "type": "he"},  # dict with a type
        ],
    )
    # 2 smoke discs + 1 fire disc = 3 Circle patches; grenades are markers.
    assert sum(isinstance(p, Circle) for p in ax.patches) == 3
    assert len(ax.collections) == 2  # 2 grenade markers
    assert not ax.lines


def test_frame_grenade_color_by_type(radar_cache: Path) -> None:
    import matplotlib.colors as mcolors

    fig, ax = plot.frame(
        "de_flat",
        [],
        grenades=[
            {"pos": (0.0, 0.0), "type": "molotov"},  # type -> palette
            {"x": 1.0, "y": 1.0, "color": "magenta"},  # row-shaped, explicit color
        ],
    )
    got = [tuple(coll.get_facecolor()[0]) for coll in ax.collections]
    assert got[0] == mcolors.to_rgba(frames._FIRE_COLOR)
    assert got[1] == mcolors.to_rgba("magenta")


def test_frame_area_effects_respect_level(radar_cache: Path) -> None:
    # On a multi-level map, a lower-level smoke is hidden when drawing the upper.
    fig, ax = plot.frame("de_duplex", [], smokes=[(0.0, 0.0, -500.0)], off_level_alpha=0.0)
    from matplotlib.patches import Circle

    assert sum(isinstance(p, Circle) for p in ax.patches) == 0
    fig, ax = plot.frame("de_duplex", [], smokes=[(0.0, 0.0, -500.0)], lower=True)
    assert sum(isinstance(p, Circle) for p in ax.patches) == 1


def test_frame_hides_off_level_players_when_asked(radar_cache: Path) -> None:
    players = [plot.Player(x=0.0, y=0.0, z=-500.0), plot.Player(x=0.0, y=0.0, z=50.0)]
    fig, ax = plot.frame("de_duplex", players, off_level_alpha=0.0)
    assert len(ax.collections) == 1  # only the upper-level player
    fig, ax = plot.frame("de_duplex", players, lower=True, off_level_alpha=0.0)
    assert len(ax.collections) == 1  # only the lower-level player


def test_frame_levels_splits_players_by_altitude(radar_cache: Path) -> None:
    players = [
        plot.Player(x=0.0, y=0.0, z=50.0),  # upper
        plot.Player(x=10.0, y=10.0, z=-500.0),  # lower
        plot.Player(x=20.0, y=20.0, z=-600.0),  # lower
    ]
    fig, axes = plot.frame_levels("de_duplex", players, bomb=(5.0, 5.0, -500.0))
    assert len(axes) == 2
    upper, lower = axes
    assert len(upper.images) == 1 and len(lower.images) == 1
    assert len(upper.collections) == 1  # the one upper player
    assert len(lower.collections) == 3  # two lower players + the bomb
    assert [t.get_text() for t in upper.texts] == ["upper"]
    assert [t.get_text() for t in lower.texts] == ["lower"]


def test_frame_levels_single_level_map(radar_cache: Path) -> None:
    fig, axes = plot.frame_levels("de_flat", [plot.Player(x=0.0, y=0.0)])
    assert len(axes) == 1
    assert len(axes[0].collections) == 1
    assert not axes[0].texts  # no level labels on a single-level map


def test_frame_levels_accepts_generator(radar_cache: Path) -> None:
    players = (plot.Player(x=float(i), y=0.0, z=z) for i, z in enumerate((50.0, -500.0)))
    fig, axes = plot.frame_levels("de_duplex", players)
    # The generator must be drained once and drawn on both panels.
    assert len(axes[0].collections) == 1
    assert len(axes[1].collections) == 1


def test_gif_writes_file(radar_cache: Path, tmp_path: Path) -> None:
    frames = [
        [plot.Player(x=0.0, y=0.0, side="t")],
        {"players": [plot.Player(x=10.0, y=10.0, side="t")], "bomb": (0.0, 0.0, 0.0)},
    ]
    out = tmp_path / "round.gif"
    plot.gif("de_flat", frames, str(out), fps=2)
    assert out.exists()
    assert out.read_bytes()[:6] in (b"GIF87a", b"GIF89a")
