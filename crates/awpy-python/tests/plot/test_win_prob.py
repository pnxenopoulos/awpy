"""Round win-probability plots and event markers."""

import polars as pl
import pytest
from awpy import plot
from matplotlib.collections import LineCollection
from matplotlib.colors import to_hex
from win_prob_fixtures import CT, KILLS, MODEL, T, jump_model, round_demo


def markers(ax) -> dict:
    return {
        line.get_label(): (
            to_hex(line.get_markerfacecolor()),
            line.get_fillstyle(),
            list(zip(line.get_xdata(), line.get_ydata(), strict=True)),
        )
        for line in ax.lines
        if line.get_marker() == "o"
    }


@pytest.mark.parametrize("show", [True, False])
def test_round_plot_draws_plant_lines_in_front(show: bool) -> None:
    _, ax = plot.round_win_probability(round_demo(), 1, model=MODEL, show_bomb_plants=show)
    plants = [line for line in ax.lines if line.get_label() == "Bomb Planted"]
    assert len(plants) == show
    (trace,) = (item for item in ax.collections if isinstance(item, LineCollection))
    for plant in plants:
        assert list(plant.get_xdata()) == [1.25, 1.25]
        assert (plant.get_color(), plant.get_linestyle()) == (plot.NEUTRAL_COLOR, "-")
        assert plant.get_zorder() > trace.get_zorder()


@pytest.mark.parametrize("show", [True, False])
def test_round_plot_marks_enemy_kills_in_the_victim_color(show: bool) -> None:
    _, ax = plot.round_win_probability(round_demo(), 1, model=MODEL, show_kills=show)
    expected = {
        "CT Death": (plot.CT_COLOR.lower(), "full", [(1.75, 0.375)]),
        "T Death": (plot.T_COLOR.lower(), "full", [(0.25, 0.375)]),
    }
    assert markers(ax) == (expected if show else {})


def test_round_plot_splits_the_dot_when_both_teams_lose_a_player() -> None:
    demo = round_demo(kills=[*KILLS, (11, 2, 1, T, CT)])
    _, ax = plot.round_win_probability(demo, 1, model=MODEL)
    assert markers(ax)["Both Teams"] == (plot.CT_COLOR.lower(), "left", [(0.25, 0.375)])
    (dot,) = (line for line in ax.lines if line.get_label() == "Both Teams")
    assert dot.get_markerfacecoloralt() == plot.T_COLOR


@pytest.mark.parametrize(
    ("title", "expected"), [(None, "Round 1 | match.dem"), ("Pistol", "Pistol")]
)
def test_round_plot_title(title: str | None, expected: str) -> None:
    _, ax = plot.round_win_probability(round_demo(), 1, model=MODEL, title=title)
    assert ax.get_title(loc="left") == expected


def test_round_plot_changes_team_color_at_even_odds() -> None:
    model = jump_model(pl.when(pl.col("tick") < 11).then(0.25).otherwise(0.75))
    _, ax = plot.round_win_probability(round_demo(), 1, model=model)
    (trace,) = (item for item in ax.collections if isinstance(item, LineCollection))
    crossing = [
        (segment[:, 1].tolist(), to_hex(color))
        for segment, color in zip(trace.get_segments(), trace.get_colors(), strict=True)
        if (segment[:, 0] == 0.25).all()
    ]
    assert crossing == [([0.25, 0.5], plot.T_COLOR.lower()), ([0.5, 0.75], plot.CT_COLOR.lower())]
