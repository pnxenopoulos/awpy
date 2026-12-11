"""Tests for awpy.win_prob using synthetic demos and models."""

import json
import sys
from hashlib import sha256
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import unquote

import polars as pl
import pytest
from awpy import NavMesh, VisibilityChecker, _wpa, data, win_prob
from awpy._win_prob_features import features_at
from awpy.cli import app
from spatial_fixtures import square, write_mesh, write_nav
from typer.testing import CliRunner
from win_prob_fixtures import CT, MODEL, T, jump_model, round_demo

#: CT win probability goes from 50% to 75% at tick 11, and back to 50% at tick 12.
WPA_MODEL = jump_model(pl.when(pl.col("tick") == 11).then(0.75).otherwise(0.5))


def test_round_features_use_the_plant_only_after_it_completes() -> None:
    states = features_at(round_demo(), [14, 15, 16])
    assert states.select(
        "phase",
        "time_since_phase_start",
        "bombsite",
        "defuse_in_progress",
        "ct_distance_to_bomb",
        "t_distance_to_bomb",
    ).rows() == [
        ("bomb_not_planted", 1.0, None, False, None, None),
        ("bomb_planted", 0.0, "A", True, 5.0, 12.0),
        ("bomb_planted", 0.25, "A", True, 5.0, 12.0),
    ]


def test_only_live_players_contribute_to_equipment_features() -> None:
    state = features_at(round_demo(), [10])
    assert state.select("t_dead", "t_live_hp", "t_rifles", "t_equipment_value").row(0) == (
        1,
        90,
        1,
        1000,
    )


def test_predict_keeps_tick_order_and_duplicates() -> None:
    ticks = MODEL.predict(round_demo(), ticks=pl.Series([15, 10, 15]))["tick"]
    assert ticks.to_list() == [15, 10, 15]


def test_predict_sums_reasons_by_winning_side() -> None:
    assert MODEL.predict(round_demo(), ticks=15).select(
        "predicted_round_end_reason", "time_ran_out", "ct_win_probability", "t_win_probability"
    ).row(0) == ("ct_eliminated", 0.0, 0.375, 0.625)


@pytest.mark.parametrize(
    ("call", "message"),
    [
        (lambda demo: MODEL.predict(demo, ticks=9), "outside"),
        (lambda demo: MODEL.predict(demo, ticks=13), "no CT or T"),
        (lambda demo: MODEL.predict(demo, ticks=10, part=1), "part"),
        (lambda demo: MODEL.wpa(demo, round_num=2), "round 2"),
    ],
)
def test_unavailable_ticks_parts_and_rounds_raise(call, message: str) -> None:
    with pytest.raises(ValueError, match=message):
        call(round_demo())


@pytest.mark.parametrize("dataset", ["damages", "kills"])
@pytest.mark.parametrize("attack", [(11, 1, 2, CT, T), (12, 1, 2, T, CT)])
def test_wpa_credits_attacker_and_debits_victim(dataset: str, attack: tuple) -> None:
    demo = round_demo(**{"damages": [], "kills": [], dataset: [attack]})
    report = WPA_MODEL.wpa(demo, round_num=1)
    assert report.select("steamid", "wpa", "damage_wpa").rows() == [
        (1, 25.0, 25.0),
        (2, -25.0, -25.0),
    ]


def test_wpa_shares_a_tick_swing_and_counts_lethal_damage_once() -> None:
    lethal_hit, other_hit = (11, 1, 2, CT, T), (11, 3, 4, CT, T)
    demo = round_demo(damages=[lethal_hit, other_hit], kills=[lethal_hit])
    assert WPA_MODEL.wpa(demo).select("steamid", "wpa", "damage_wpa").rows() == [
        (1, 12.5, 12.5),
        (3, 12.5, 12.5),
        (2, -12.5, -12.5),
        (4, -12.5, -12.5),
    ]


def test_wpa_gives_a_mixed_tick_swing_to_the_side_that_gained() -> None:
    demo = round_demo(damages=[(11, 1, 2, CT, T), (11, 3, 4, T, CT)], kills=[])
    assert WPA_MODEL.wpa(demo).select("steamid", "wpa").rows() == [
        (1, 25.0),
        (3, 0.0),
        (4, 0.0),
        (2, -25.0),
    ]


@pytest.mark.parametrize("tick", [9, 10, 13, 14, 21])
def test_wpa_needs_both_snapshots_in_the_same_live_round(tick: int) -> None:
    result = WPA_MODEL.wpa(round_demo(damages=[(tick, 1, 2, CT, T)], kills=[]))
    assert result.is_empty()
    assert result.schema == {
        "steamid": pl.UInt64,
        "wpa": pl.Float64,
        "damage_wpa": pl.Float64,
        "trade_wpa": pl.Float64,
        "flash_wpa": pl.Float64,
        "bomb_wpa": pl.Float64,
        "clock_wpa": pl.Float64,
    }


def test_flash_assisted_ordinary_kill_balances_across_damage_and_flash(monkeypatch) -> None:
    demo = round_demo(kills=[(11, 1, 2, CT, T)])
    monkeypatch.setattr(
        demo,
        "kill_assists",
        pl.DataFrame([(11, 1, 2, 3, True)], schema=demo.kill_assists.schema, orient="row"),
    )
    events = WPA_MODEL.wpa_events(demo).filter(pl.col("tick") == 11)
    assert events.select("event", "role", "category", "steamid", "wpa").rows() == [
        ("kill", "victim", "damage", 2, -25),
        ("kill", "flash_assist", "flash", 3, 6.25),
        ("kill", "kill", "damage", 1, 18.75),
    ]
    assert events["wpa"].sum() == 0


@pytest.mark.parametrize(("after", "recovery"), [(0.55, 7.5), (0.25, 12.5)])
def test_trade_shares_only_the_matched_loss_after_flash_credit(
    after, recovery, monkeypatch
) -> None:
    demo = round_demo(kills=[(11, 1, 2, CT, T), (12, 3, 1, T, CT)])
    monkeypatch.setattr(
        demo,
        "kills",
        demo.kills.with_columns(
            is_trade=pl.col("tick") == 12,
            traded_death_tick=pl.when(pl.col("tick") == 12).then(11),
            traded_steamid=pl.when(pl.col("tick") == 12).then(2).cast(pl.UInt64),
        ),
    )
    # One recorded and one inferred flash. A repeated source counts once.
    monkeypatch.setattr(
        demo,
        "kill_assists",
        pl.DataFrame(
            [(12, 3, 1, i, True) for i in (4, 5, 4)], schema=demo.kill_assists.schema, orient="row"
        ),
    )
    model = jump_model(
        pl.when(pl.col("tick") == 11)
        .then(0.75)
        .when(pl.col("tick") == 12)
        .then(after)
        .otherwise(0.5)
    )
    events = model.wpa_events(demo).filter(pl.col("tick") == 12)
    credited = {
        (role, player): w for role, player, w in events.select("role", "steamid", "wpa").rows()
    }
    swing = (0.75 - after) * 100
    assert credited == pytest.approx(
        {
            ("victim", 1): -swing,
            ("kill", 3): 0.75 * swing - recovery,
            ("flash_assist", 4): 0.125 * swing,
            ("flash_assist", 5): 0.125 * swing,
            ("trade_recovery", 2): recovery,
        }
    )
    assert events["wpa"].sum() == pytest.approx(0)
    assert events.filter(pl.col("side") == T)["wpa"].sum() == pytest.approx(swing)
    assert events.filter(pl.col("role") == "trade_recovery")["related_tick"].item() == 11
    assert dict(events.select("role", "category").rows()) == {
        "kill": "trade",
        "victim": "trade",
        "trade_recovery": "trade",
        "flash_assist": "flash",
    }
    report = model.wpa(demo)
    assert report["wpa"].sum() == pytest.approx(0)
    for player, damage, trade, flash in [
        (1, 25, -swing, 0),
        (2, -25, recovery, 0),
        (3, 0, 0.75 * swing - recovery, 0),
        (4, 0, 0, 0.125 * swing),
        (5, 0, 0, 0.125 * swing),
    ]:
        row = report.filter(pl.col("steamid") == player)
        assert row.select("damage_wpa", "trade_wpa", "flash_wpa", "bomb_wpa", "wpa").row(
            0
        ) == pytest.approx((damage, trade, flash, 0, damage + trade + flash))
    legacy = model.wpa(demo, method="legacy")
    assert legacy.filter(pl.col("steamid") == 2)["wpa"].item() == -25
    assert legacy.filter(pl.col("steamid") == 3).select("damage_wpa", "trade_wpa", "flash_wpa").row(
        0
    ) == pytest.approx((0, swing, 0))


def test_plant_rewards_local_evidence_and_debits_defenders(monkeypatch) -> None:
    demo = round_demo(kills=[(11, 4, 1, T, CT), (16, 5, 1, T, CT)])
    monkeypatch.setattr(demo, "bomb", demo.bomb.with_columns(steamid=pl.lit(2, pl.UInt64)))
    monkeypatch.setattr(_wpa._Site, "weight", lambda self, point, bomb: 1.0)
    monkeypatch.setattr(_wpa._Site, "geometry", None)
    model = jump_model(pl.when(pl.col("tick") >= 15).then(0.25).otherwise(0.5))
    events = model.wpa_events(demo).filter(pl.col("event") == "plant")
    assert events.select("side", "steamid", "role", "wpa").rows() == [
        (CT, 1, "plant_defender", -25),
        (T, 2, "planter", 12.5),
        (T, 4, "plant_support", 12.5),
    ]
    assert events.filter(pl.col("role") == "plant_support").select("evidence", "related_tick").row(
        0
    ) == ("kill", 11)
    report = model.wpa(demo)
    assert report["wpa"].sum() == 0
    assert report.filter(pl.col("bomb_wpa") != 0).select("steamid", "bomb_wpa").rows() == [
        (2, 12.5),
        (4, 12.5),
        (1, -25),
    ]
    assert model.wpa(demo, method="legacy")["wpa"].sum() == 0
    monkeypatch.setattr(_wpa._Site, "weight", lambda self, point, bomb: 0.0)
    assert model.wpa_events(demo).filter(pl.col("role") == "planter")["wpa"].item() == 25


@pytest.mark.parametrize("after", [0.25, 0.75])
def test_plant_splits_the_signed_swing_across_the_entire_ct_roster(after, monkeypatch) -> None:
    demo = round_demo(kills=[])
    monkeypatch.setattr(
        demo, "bomb", demo.bomb.with_columns(steamid=pl.lit(2, pl.UInt64), x=pl.lit(None))
    )
    snapshots = demo.snapshots

    def with_roster(*, ticks: list[int]) -> pl.DataFrame:
        base = snapshots(ticks=ticks)
        ct = base.filter(pl.col("side") == CT)
        dead = ct.with_columns(steamid=pl.lit(3, pl.UInt64), health=0)
        spectator = ct.with_columns(steamid=pl.lit(4, pl.UInt64), side=pl.lit("spectator"))
        return pl.concat([base, dead, dead, spectator])

    monkeypatch.setattr(demo, "snapshots", with_roster)
    model = jump_model(pl.when(pl.col("tick") >= 15).then(after).otherwise(0.5))
    swing = (after - 0.5) * 100
    events = model.wpa_events(demo)
    assert events.select("steamid", "role", "category", "wpa").rows() == [
        (1, "plant_defender", "bomb", swing / 2),
        (3, "plant_defender", "bomb", swing / 2),
        (2, "planter", "bomb", -swing),
    ]
    assert model.wpa(demo)["wpa"].sum() == 0


@pytest.mark.parametrize("unknown", ["planter", "defenders"])
def test_unidentified_plant_recipients_keep_both_sides_on_teams(unknown, monkeypatch) -> None:
    demo = round_demo(kills=[])
    if unknown == "defenders":
        monkeypatch.setattr(
            demo, "bomb", demo.bomb.with_columns(steamid=pl.lit(2, pl.UInt64), x=pl.lit(None))
        )
        snapshots = demo.snapshots
        monkeypatch.setattr(
            demo,
            "snapshots",
            lambda *, ticks: snapshots(ticks=ticks).with_columns(
                steamid=pl.when(pl.col("side") == CT).then(0).otherwise(pl.col("steamid"))
            ),
        )
    model = jump_model(pl.when(pl.col("tick") >= 15).then(0.25).otherwise(0.5))
    assert model.wpa_events(demo).select("side", "steamid", "role", "wpa").rows() == [
        (CT, None, "team", -25),
        (T, None, "team", 25),
    ]
    assert model.wpa(demo).is_empty()


def test_defuse_splits_remaining_probability_across_both_complete_rosters(monkeypatch) -> None:
    # round_end arrives at 20. The defuse at 18 settles the round, including combat on that tick.
    demo = round_demo(kills=[(18, 1, 2, CT, T), (19, 1, 2, CT, T)])
    defuse = demo.bomb.with_columns(
        event=pl.lit("defuse"), tick=pl.lit(18), steamid=pl.lit(1, pl.UInt64)
    )
    monkeypatch.setattr(demo, "bomb", pl.concat([demo.bomb, defuse, defuse.with_columns(tick=19)]))
    snapshots = demo.snapshots

    def with_rosters(*, ticks: list[int]) -> pl.DataFrame:
        rows = snapshots(ticks=ticks).with_columns(
            steamid=pl.when(pl.col("health") == 0)
            .then(4)
            .otherwise(pl.col("steamid"))
            .cast(pl.UInt64)
        )
        dead_ct = rows.filter(pl.col("side") == CT).with_columns(
            health=0, steamid=pl.lit(3, pl.UInt64)
        )
        spectator = dead_ct.with_columns(steamid=pl.lit(5, pl.UInt64), side=pl.lit("spectator"))
        return pl.concat([rows, dead_ct, dead_ct, spectator])

    monkeypatch.setattr(demo, "snapshots", with_rosters)

    def score(states):
        assert states["tick"].max() < 18
        return states.select(pl.repeat(0.75, pl.len()).alias("t_eliminated"))

    model = win_prob.RoundEndModel("test", score)
    events = model.wpa_events(demo)
    assert events["tick"].max() == 18
    assert events.filter(pl.col("tick") == 18).select(
        "event", "category", "steamid", "role", "wpa"
    ).rows() == [
        ("defuse", "bomb", 1, "defuser", 12.5),
        ("defuse", "bomb", 3, "defuse_teammate", 12.5),
        ("defuse", "bomb", 2, "defuse_opponent", -12.5),
        ("defuse", "bomb", 4, "defuse_opponent", -12.5),
    ]
    players = model.wpa(demo)
    assert players["wpa"].to_list() == players["bomb_wpa"].to_list() == [12.5, 12.5, -12.5, -12.5]
    assert players["wpa"].sum() == 0


@pytest.mark.parametrize("missing_side", [CT, T])
def test_defuse_with_unidentified_team_keeps_both_team_shares(missing_side, monkeypatch) -> None:
    demo = round_demo(kills=[])
    monkeypatch.setattr(demo, "bomb", demo.bomb.with_columns(event=pl.lit("defuse")))
    snapshots = demo.snapshots
    monkeypatch.setattr(
        demo,
        "snapshots",
        lambda *, ticks: snapshots(ticks=ticks).with_columns(
            steamid=pl.when(pl.col("side") == missing_side).then(0).otherwise(pl.col("steamid"))
        ),
    )
    assert WPA_MODEL.wpa_events(demo).select(
        "event", "category", "steamid", "side", "wpa"
    ).rows() == [
        ("defuse", "bomb", None, CT, 50),
        ("defuse", "bomb", None, T, -50),
    ]
    assert WPA_MODEL.wpa(demo).is_empty()


@pytest.mark.parametrize(("tick", "expected"), [(14, []), (15, [0, 0]), (21, [])])
def test_defuse_needs_a_live_preceding_score_and_credits_only_remaining_probability(
    tick, expected, monkeypatch
) -> None:
    demo = round_demo(kills=[])
    monkeypatch.setattr(
        demo, "bomb", demo.bomb.with_columns(event=pl.lit("defuse"), tick=pl.lit(tick))
    )
    model = jump_model(pl.lit(1.0))
    assert model.wpa_events(demo)["wpa"].to_list() == expected
    assert model.wpa(demo, method="legacy").is_empty()


@pytest.mark.parametrize(
    ("winner", "loser", "reason", "gain"),
    [
        (CT, T, "ct_win", 75),
        (T, CT, "terrorists_win", 25),
    ],
)
def test_winning_kill_gets_remaining_probability_once(winner, loser, reason, gain, monkeypatch):
    demo = round_demo(
        kills=[(20, 1, 2, winner, loser)], damages=[(20, 3, 4, winner, loser)], reason_name=reason
    )
    monkeypatch.setattr(demo, "bomb", demo.bomb.clear())
    model = jump_model(pl.when(pl.col("tick") == 19).then(0.25).otherwise(0.5))
    monkeypatch.setattr(
        demo,
        "kill_assists",
        pl.DataFrame([(20, 1, 2, 5, True)], schema=demo.kill_assists.schema, orient="row"),
    )
    events = model.wpa_events(demo)
    assert events.select("tick", "steamid", "role", "wpa").rows() == [
        (20, 2, "victim", -gain),
        (20, 5, "flash_assist", gain / 4),
        (20, 1, "kill", gain * 0.75),
    ]
    assert model.wpa(demo)["wpa"].sum() == 0
    assert model.wpa(demo, method="legacy").filter(pl.col("steamid") == 1)["wpa"].item() != gain


@pytest.mark.parametrize(("wiped", "expected_gain"), [(True, 50), (False, 25)])
def test_delayed_elimination_requires_a_losing_team_wipe(wiped, expected_gain, monkeypatch):
    demo = round_demo(kills=[(17, 1, 2, CT, T)], reason_name="ct_win")
    monkeypatch.setattr(demo, "bomb", demo.bomb.clear())
    snapshots = demo.snapshots
    monkeypatch.setattr(
        demo,
        "snapshots",
        lambda *, ticks: snapshots(ticks=ticks).with_columns(
            health=pl.when((pl.col("side") == T) & (pl.col("tick") >= 17) & pl.lit(wiped))
            .then(0)
            .otherwise(pl.col("health"))
        ),
    )
    model = jump_model(pl.when(pl.col("tick") >= 17).then(0.75).otherwise(0.5))
    assert model.wpa_events(demo).filter(pl.col("role") == "kill")["wpa"].item() == expected_gain


@pytest.mark.parametrize(
    ("reason", "event", "category", "sample", "ct_change"),
    [
        ("target_bombed", "explosion", "bomb", 19, -25),
        ("target_saved", "clock_expiry", "clock", 20, 40),
    ],
)
def test_surviving_players_split_the_objective_on_both_sides(
    reason, event, category, sample, ct_change, monkeypatch
):
    demo = round_demo(kills=[(16, 6, 8, CT, T), (20, 1, 2, CT, T)], reason_name=reason)
    monkeypatch.setattr(demo, "bomb", demo.bomb.clear())
    snapshots = demo.snapshots

    def roster(*, ticks):
        rows = snapshots(ticks=ticks).with_columns(
            steamid=pl.when(pl.col("health") == 0)
            .then(8)
            .otherwise(pl.col("steamid"))
            .cast(pl.UInt64)
        )
        ct = rows.filter(pl.col("side") == CT)
        # Only player 3 survives at the sampling tick in addition to player 1.
        extra = ct.with_columns(
            steamid=pl.lit(3, pl.UInt64),
            health=pl.when(pl.col("tick") == sample).then(20).otherwise(0),
        )
        dead = ct.with_columns(steamid=pl.lit(6, pl.UInt64), health=0)
        spectator = extra.with_columns(steamid=pl.lit(10, pl.UInt64), side=pl.lit("spectator"))
        return pl.concat([rows, extra, extra, dead, spectator])

    monkeypatch.setattr(demo, "snapshots", roster)
    model = jump_model(
        pl.when(pl.col("tick") == 16).then(0.6).when(pl.col("tick") == 19).then(0.25).otherwise(0.5)
    )
    end = model.wpa_events(demo).filter(pl.col("tick") == 20)
    assert end.select("event", "category", "steamid", "wpa").rows() == [
        (event, category, 1, ct_change / 2),
        (event, category, 3, ct_change / 2),
        (event, category, 2, -ct_change),
    ]
    assert end["related_tick"].to_list() == ([16] * 3 if event == "clock_expiry" else [None] * 3)
    report = model.wpa(demo)
    assert report["wpa"].sum() == pytest.approx(0)
    assert report.filter(pl.col("steamid") == 2)[category + "_wpa"].item() == -ct_change


def test_expiry_without_a_scored_event_uses_freeze_end_in_its_own_round(monkeypatch):
    demo = round_demo(kills=[(11, 1, 2, CT, T), (13, 1, 2, CT, T)], reason_name="target_saved")
    monkeypatch.setattr(demo, "bomb", demo.bomb.clear())
    # The second round's first attack has no snapshot at tick 13.
    first = demo.rounds.with_columns(end_tick=12, reason_name=pl.lit(None, pl.String))
    second = demo.rounds.with_columns(round_num=2, freeze_end_tick=12)
    monkeypatch.setattr(demo, "rounds", pl.concat([first, second]))
    model = jump_model(pl.when(pl.col("tick") == 12).then(0.75).otherwise(0.5))
    for selection in (None, 2):
        end = model.wpa_events(demo, round_num=selection).filter(pl.col("event") == "clock_expiry")
        assert end.select("side", "related_tick", "wpa").rows() == [(CT, 12, 25), (T, 12, -25)]


def test_explosion_after_all_ts_die_keeps_the_balanced_team_entries(monkeypatch):
    demo = round_demo(kills=[(17, 1, 2, CT, T)], reason_name="target_bombed")
    snapshots = demo.snapshots
    monkeypatch.setattr(
        demo,
        "snapshots",
        lambda *, ticks: snapshots(ticks=ticks).with_columns(
            health=pl.when((pl.col("tick") >= 17) & (pl.col("side") == T))
            .then(0)
            .otherwise(pl.col("health"))
        ),
    )
    model = jump_model(pl.when(pl.col("tick") >= 17).then(0.75).otherwise(0.5))
    events = model.wpa_events(demo)
    assert events.filter(pl.col("role") == "kill")["wpa"].item() == 25
    explosion = events.filter(pl.col("event") == "explosion")
    assert explosion.select("steamid", "side", "role", "wpa").rows() == [
        (None, CT, "team", -75),
        (None, T, "team", 75),
    ]
    assert model.wpa(demo)["wpa"].sum() == 0


def test_plant_support_uses_walkable_routes_and_short_clear_mesh_connections(
    tmp_path, monkeypatch
) -> None:
    nav = tmp_path / "site.nav"
    mesh = tmp_path / "site.mesh"
    # The third area is directly above the first two, with no connection between floors.
    write_nav(nav, [(1, square(0, 0), [2]), (2, square(100, 0), []), (3, square(0, 0, 200), [])])
    write_mesh(mesh, [(110, -50, 0), (110, 50, 0), (110, 0, 100)], [(0, 1, 2)])
    monkeypatch.setattr(_wpa._Site, "nav", NavMesh(nav))
    monkeypatch.setattr(_wpa._Site, "geometry", VisibilityChecker(mesh))
    site = _wpa._Site("test")
    point = (0.5, 0.5, 0.0)
    assert site.weight(point, (100.5, 0.5, 0)) == pytest.approx(1 - 100 / 1200)
    assert site.weight(point, (105.5, 0.5, 0)) == pytest.approx(1 - 105 / 1200)
    assert site.weight(point, (115.5, 0.5, 0)) == 0  # across the wall
    assert site.weight(point, (0.5, 0.5, 200)) == 0
    assert site.weight(point, (170, 0.5, 0)) == 0


@pytest.mark.parametrize("victim_id", [1, None])
def test_mixed_plant_tick_is_one_signed_team_event(victim_id) -> None:
    demo = round_demo(kills=[(15, 2, victim_id, T, CT)])
    model = jump_model(pl.when(pl.col("tick") >= 15).then(0.75).otherwise(0.5))
    assert model.wpa_events(demo).select("event", "side", "steamid", "wpa").rows() == [
        ("plant_combat", CT, None, 25),
        ("plant_combat", T, None, -25),
    ]
    assert model.wpa(demo).is_empty()
    assert model.wpa_events(demo)["category"].to_list() == [None, None]


def test_unexplained_combat_swing_is_accounted_to_teams() -> None:
    demo = round_demo(kills=[(11, 1, 2, T, CT)])
    teams = WPA_MODEL.wpa_events(demo).filter(pl.col("tick") == 11, pl.col("role") == "team")
    assert teams.select("side", "wpa").rows() == [(CT, 25), (T, -25)]


@pytest.fixture
def model_cache(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> list[str]:
    """Serve one release from a fake download. Return the requested URLs."""
    requests = []
    context = b"the release context"
    bodies = {
        "round-end-reason-context.parquet": context,
        "model.cbm": b"model",
        "features.json": b"schema",
    }

    def download(url: str, destination: Path) -> Path:
        requests.append(url)
        if url.endswith("/model-manifest.json"):
            tag = unquote(url.split("/")[-2])
            manifest = {
                "schema_version": 1,
                "tag": tag,
                "target": "round_winner" if "round-win/" in tag else "round_end_reason",
                "assets": {name: sha256(body).hexdigest() for name, body in bodies.items()},
            }
            destination.write_text(json.dumps(manifest), encoding="utf-8")
        else:
            destination.write_bytes(bodies[destination.name])
        return destination

    monkeypatch.setattr(data, "AWPY_DATA_DIR", tmp_path)
    monkeypatch.setattr(data, "_download", download)
    return requests


def test_get_model_uses_the_verified_cached_context(model_cache: list[str]) -> None:
    path = win_prob.get_model("kumo-round-end/v1.0.0")
    assert win_prob.get_model("kumo-round-end/v1.0.0") == path
    assert path.read_bytes() == b"the release context"
    assert len(model_cache) == 2
    assert data.local_versions() == []


def test_cli_downloads_versioned_model(model_cache: list[str]) -> None:
    result = CliRunner().invoke(app, ["models", "get"])
    assert result.exit_code == 0, result.output
    assert Path(result.output.strip()).is_file()
    assert model_cache[0].endswith("model%2Fcatboost-round-win%2Fv3.0.0/model-manifest.json")
    assert model_cache[3].endswith("model%2Fcatboost-round-end%2Fv2.0.0/model-manifest.json")
    path = win_prob.get_model()
    assert path.name == "model.cbm"
    assert path.with_name("features.json").is_file()
    assert len(model_cache) == 6


def test_get_model_rejects_bad_checksum(
    model_cache: list[str], monkeypatch: pytest.MonkeyPatch
) -> None:
    download = data._download

    def corrupt_context(url: str, destination: Path) -> Path:
        download(url, destination)
        if url.endswith("/features.json"):
            destination.write_bytes(b"corrupt")
        return destination

    monkeypatch.setattr(data, "_download", corrupt_context)
    with pytest.raises(ValueError, match="checksum mismatch"):
        win_prob.get_model()
    assert list(data.AWPY_DATA_DIR.rglob("*.cbm")) == []
    assert list(data.AWPY_DATA_DIR.rglob("features.json")) == []


def test_catboost_features_use_only_observed_clocks_and_movement(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(data, "AWPY_DATA_DIR", tmp_path)
    demo = round_demo()
    monkeypatch.setattr(demo, "tick_rate", 2)
    states = features_at(demo, [14, 15, 16, 17, 19], postplant=True)
    assert states.select(
        "bomb_seconds_left",
        "defuse_seconds_left",
        "active_defuse_duration",
        "active_defuse_margin",
        "new_defuse_margin",
        "nearest_ct_closing_speed",
        "fastest_defuser_closing_speed",
        "defuse_eta_uses_nav",
    ).rows() == [
        (None,) * 8,
        (40, None, None, None, 35, None, None, 0),
        (39.5, None, None, None, 34.5, None, None, 0),
        (39, 5, 5, 34, 34, None, None, 0),
        (38, None, None, None, 33, 0, 0, 0),
    ]


def test_default_catboost_scores_in_release_order_and_preserves_side_totals(tmp_path, monkeypatch):
    models = tmp_path / "models"
    columns = ["bombsite=B", "bombsite=A", "bomb_seconds_left"]
    classes = ["T", "CT"]
    reasons = sorted(win_prob.ROUND_END_REASONS)
    for model_id, names in [
        (win_prob.DEFAULT_MODEL, classes),
        ("catboost-round-end/v2.0.0", reasons),
    ]:
        directory = models / model_id
        directory.mkdir(parents=True)
        (directory / "model.cbm").touch()
        schema = {
            "classes": names,
            "features": ["bombsite", "bomb_seconds_left"],
            "categories": {"bombsite": ["B", "A"]},
            "input_columns": columns,
            "numeric_missing_value": -1,
        }
        if names == classes:
            schema["uncontested_defuse"] = {"ct_probability": 0.99}
        (directory / "features.json").write_text(json.dumps(schema))

    class Classifier:
        feature_names_ = columns

        def load_model(self, path):
            self.classes_ = json.loads(Path(path).with_name("features.json").read_text())["classes"]

        def predict_proba(self, inputs, thread_count):
            assert inputs.tolist() == [[0, 0, -1], [0, 1, 39.5]]
            return [[0.2, 0.8] if self.classes_ == classes else [0.3, 0.25, 0.25, 0.1, 0.1]] * 2

    monkeypatch.setattr(data, "AWPY_DATA_DIR", tmp_path)
    monkeypatch.setitem(sys.modules, "catboost", SimpleNamespace(CatBoostClassifier=Classifier))
    states = features_at(round_demo(), [14, 17], postplant=True).with_columns(t_dead=5, t_live_hp=0)
    monkeypatch.setattr(win_prob, "features_at", lambda *args, **kwargs: states)
    model = win_prob.load_model()
    assert model.model_id == "catboost-round-win/v3.0.0"
    predictions = model.predict(round_demo(), ticks=[17, 14, 17])
    assert predictions["ct_win_probability"].to_list() == [0.99, 0.8, 0.99]
    assert predictions["bomb_defusal"].to_list() == pytest.approx([0.594, 0.48, 0.594])
    assert predictions["bomb_exploded"].to_list() == pytest.approx([0.005, 0.1, 0.005])
    assert predictions.select(
        pl.sum_horizontal(win_prob.ROUND_END_REASONS)
    ).to_series().to_list() == pytest.approx([1, 1, 1])
