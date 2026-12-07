"""Navigation mesh and map-control overlays."""

from pathlib import Path

import matplotlib
import polars as pl
import pytest
from awpy import plot
from awpy.plot import navigation


class FakeNav:
    """A stand-in for :class:`awpy.NavMesh`.

    A real nav mesh means parsing a binary Source 2 ``.nav`` file, which there is
    no way to fabricate here — so this exposes just the two members ``plot.nav``
    touches: ``areas`` (for the ids) and ``area()`` (for the polygon and height).
    """

    def __init__(self, areas: dict[int, tuple[list, float]]) -> None:
        self._areas = areas

    @property
    def areas(self):
        return pl.DataFrame({"area_id": list(self._areas)})

    def area(self, area_id: int) -> dict | None:
        entry = self._areas.get(int(area_id))
        if entry is None:
            return None
        corners, z = entry
        return {"area_id": area_id, "corners": corners, "centroid": (0.0, 0.0, z)}


def _square(x: float, y: float, z: float = 0.0, size: float = 10.0) -> tuple[list, float]:
    """A square area at ``(x, y)`` sitting at altitude ``z``."""
    return (
        [(x, y, z), (x + size, y, z), (x + size, y + size, z), (x, y + size, z)],
        z,
    )


@pytest.fixture
def fake_nav(monkeypatch: pytest.MonkeyPatch):
    """Install a FakeNav factory in place of ``awpy.NavMesh``."""

    def install(areas: dict[int, tuple[list, float]]) -> None:
        import awpy

        monkeypatch.setattr(awpy, "NavMesh", lambda *a, **k: FakeNav(areas))

    return install


def test_nav_fills_every_area(radar_cache: Path, fake_nav) -> None:
    fake_nav({1: _square(0, 0), 2: _square(20, 0), 3: _square(40, 0)})
    fig, ax = plot.nav("de_flat")
    assert len(ax.patches) == 3
    assert len(ax.images) == 1  # the radar underneath


def test_nav_highlight_uses_a_distinct_color_on_top(radar_cache: Path, fake_nav) -> None:
    fake_nav({1: _square(0, 0), 2: _square(20, 0), 3: _square(40, 0)})
    fig, ax = plot.nav("de_flat", highlight=[2])
    assert len(ax.patches) == 3  # every area still drawn, just recolored

    highlighted = [p for p in ax.patches if p.get_zorder() == 6]
    assert len(highlighted) == 1
    # Highlights sit above the base fill and are more opaque than it.
    base = [p for p in ax.patches if p.get_zorder() != 6]
    assert all(p.get_alpha() > base[0].get_alpha() for p in highlighted)
    assert highlighted[0].get_facecolor() != base[0].get_facecolor()


def test_nav_highlight_ignores_unknown_areas(radar_cache: Path, fake_nav) -> None:
    """An id that isn't in the mesh is skipped, not an error."""
    fake_nav({1: _square(0, 0)})
    fig, ax = plot.nav("de_flat", highlight=[999])
    assert len(ax.patches) == 1  # area 1 only, drawn as base


def test_nav_skips_degenerate_areas(radar_cache: Path, fake_nav) -> None:
    """Fewer than three corners is not a polygon."""
    fake_nav({1: _square(0, 0), 2: ([(0.0, 0.0, 0.0), (1.0, 1.0, 0.0)], 0.0)})
    fig, ax = plot.nav("de_flat")
    assert len(ax.patches) == 1


def test_nav_filters_to_the_level_being_drawn(radar_cache: Path, fake_nav) -> None:
    # de_duplex puts z < -100 on the lower level.
    fake_nav({1: _square(0, 0, z=0.0), 2: _square(20, 0, z=-500.0), 3: _square(40, 0, z=-600.0)})

    fig, ax = plot.nav("de_duplex")
    assert len(ax.patches) == 1  # the one upper area

    fig, ax = plot.nav("de_duplex", lower=True)
    assert len(ax.patches) == 2  # the two lower areas


def test_nav_legend_reports_counts_and_level(radar_cache: Path, fake_nav) -> None:
    fake_nav({1: _square(0, 0), 2: _square(20, 0)})

    fig, ax = plot.nav("de_flat")
    assert "2 nav areas" in ax.texts[0].get_text()

    fig, ax = plot.nav("de_flat", highlight=[1])
    assert "1 highlighted" in ax.texts[0].get_text()

    fig, ax = plot.nav("de_flat", legend=False)
    assert not ax.texts

    # A multi-level map says which level the count is for, since it is per level.
    fake_nav({1: _square(0, 0, z=0.0)})
    fig, ax = plot.nav("de_duplex")
    assert "upper level" in ax.texts[0].get_text()
    fig, ax = plot.nav("de_duplex", lower=True)
    assert "lower level" in ax.texts[0].get_text()


def test_nav_accepts_an_existing_axes(radar_cache: Path, fake_nav) -> None:
    fake_nav({1: _square(0, 0)})
    fig, ax = plot.radar("de_flat")
    fig2, ax2 = plot.nav("de_flat", ax=ax)
    assert ax2 is ax


class FakeDemo:
    """The slice of :class:`awpy.Demo` that :func:`plot.map_control` touches."""

    def __init__(self, rows: list[dict]) -> None:
        self._rows = rows
        self.header = {"map_name": "de_flat"}

    def snapshots(self, *, ticks: int) -> pl.DataFrame:
        return pl.DataFrame(self._rows)

    @property
    def smokes(self):
        return pl.DataFrame(
            schema={
                "start_tick": pl.Int32,
                "end_tick": pl.Int32,
                "x": pl.Float32,
                "y": pl.Float32,
                "z": pl.Float32,
            }
        )

    fires = smokes


def _snapshot_row(**over) -> dict:
    row = {
        "x": 0.0,
        "y": 0.0,
        "z": 0.0,
        "side": "ct",
        "health": 100,
        "armor": 50,
        "yaw": 90.0,
        "has_bomb": False,
    }
    row.update(over)
    return row


@pytest.fixture
def fake_map_control(fake_nav, monkeypatch: pytest.MonkeyPatch):
    """Stub out the compute layer and the nav mesh so only the drawing is exercised."""
    control = pl.DataFrame(
        {
            "area_id": [1],
            "control": ["ct"],
            "ct": [True],
            "t": [False],
            "centroid_x": [0.0],
            "centroid_y": [0.0],
            "centroid_z": [0.0],
            "size": [100.0],
        }
    )
    monkeypatch.setattr(navigation, "map_control_at", lambda *a, **k: control)
    fake_nav({1: _square(0, 0)})


def test_map_control_draws_players_with_hp_and_armor(
    radar_cache: Path, fake_map_control, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Players on a map-control plot carry the same detail as on a `frame`.

    `map_control` used to build a partial `Player` — hp but no armor — so the armor
    bar was silently dropped even though the snapshot has the value.
    """

    drawn: list[plot.Player] = []
    real_draw = navigation._draw_player
    monkeypatch.setattr(
        navigation,
        "_draw_player",
        lambda ax, px, py, player, alpha: (
            drawn.append(player),
            real_draw(ax, px, py, player, alpha),
        )[1],
    )

    demo = FakeDemo([_snapshot_row(), _snapshot_row(side="t", health=40, armor=0)])
    plot.map_control(demo, tick=1000, method="vision", legend=False)

    assert len(drawn) == 2
    assert [p.hp for p in drawn] == [100, 40]
    # The whole point: armor comes through instead of defaulting to None.
    assert [p.armor for p in drawn] == [50, 0]
    assert all(p.yaw is not None for p in drawn)


def test_map_control_player_gets_both_bars(radar_cache: Path, fake_map_control) -> None:
    """Each drawn player yields both an HP and an armor bar (3 patches each)."""
    demo = FakeDemo([_snapshot_row()])
    fig, ax = plot.map_control(demo, tick=1000, method="vision", legend=False)

    bars = [p for p in ax.patches if isinstance(p, matplotlib.patches.Rectangle)]
    # Two bars, each a depleted track + filled portion + frame.
    assert len(bars) == 6
    # They sit at two distinct heights — one row per bar.
    assert len({round(b.get_y(), 3) for b in bars}) == 2
