"""Encounter detection, player attribution, and public search options."""

from unittest.mock import Mock

import polars as pl
import pytest
from awpy import WEAPONS, encounters
from awpy.encounters import _Contact, _infer_shots, _split_round


def test_weapons_are_short_primary_and_secondary_names():
    assert {"ak47", "glock"} <= set(WEAPONS)
    assert {"weapon_ak47", "hegrenade", "knife"}.isdisjoint(WEAPONS)


def test_join_preserves_the_earlier_duel():
    fights = _split_round({10: [_Contact(1, 2)], 12: [_Contact(3, 2)]}, {}, end=13, gap=4)
    assert [(f.members, f.start, f.end, f.reason) for f in fights] == [
        ({1, 2}, 10, 10, "membership_change"),
        ({1, 2, 3}, 12, 12, "round_end"),
    ]


def test_disjoint_fights_remain_independent():
    fights = _split_round({10: [_Contact(1, 2), _Contact(3, 4)]}, {}, end=10, gap=0)
    assert [f.members for f in fights] == [{1, 2}, {3, 4}]


@pytest.mark.parametrize("order", [(1, 3), (3, 1)])
def test_same_tick_contacts_form_one_group(order):
    fights = _split_round({10: [_Contact(a, 2) for a in order]}, {}, end=10, gap=0)
    assert [f.members for f in fights] == [{1, 2, 3}]


def test_only_gaps_longer_than_the_limit_split_a_duel():
    attacks = {tick: [_Contact(1, 2)] for tick in (10, 12, 15)}
    fights = _split_round(attacks, {}, end=15, gap=2)
    assert [(f.start, f.end, f.reason) for f in fights] == [
        (10, 12, "inactivity"),
        (15, 15, "round_end"),
    ]


def test_expired_contact_splits_a_surviving_group():
    attacks = {10: [_Contact(1, 2), _Contact(3, 2)], 12: [_Contact(1, 2)], 13: [_Contact(1, 2)]}
    fights = _split_round(attacks, {}, end=13, gap=2)
    assert [(f.members, f.start, f.end) for f in fights] == [({1, 2, 3}, 10, 12), ({1, 2}, 13, 13)]


def test_posthumous_damage_cannot_reopen_a_fight():
    attacks = {10: [_Contact(1, 2, kill=True)], 15: [_Contact(2, 3, damage=20)]}
    fights = _split_round(attacks, {10: {2}}, end=30, gap=64)
    assert [(f.members, f.deaths, f.end) for f in fights] == [({1, 2}, {2}, 10)]


@pytest.fixture
def shot():
    return pl.DataFrame(
        {"tick": [10], "steamid": [1], "side": ["counter-terrorist"], "pitch": [0], "yaw": [0]}
    )


@pytest.mark.parametrize(
    ("enemies", "visible", "expected"),
    [
        ([(100, 0)], True, [2]),
        ([(100, 0), (200, 0)], True, []),
        ([(100, 30)], True, []),
        ([(100, 0)], False, []),
    ],
    ids=["one-target", "ambiguous", "outside-cone", "obstructed"],
)
def test_inference_requires_one_visible_target(shot, enemies, visible, expected, monkeypatch):
    xs, ys = zip((0, 0), *enemies, strict=True)
    demo = Mock(header={"map_name": "test"})
    demo.snapshots.return_value = pl.DataFrame(
        {
            "tick": 10,
            "steamid": range(1, len(xs) + 1),
            "health": 100,
            "side": ["counter-terrorist", *(["terrorist"] * len(enemies))],
            "x": xs,
            "y": ys,
            "z": 0,
            "is_crouched": False,
        }
    )
    checker = Mock()
    checker.is_visible.return_value = visible
    monkeypatch.setattr(encounters, "VisibilityChecker", lambda _: checker)
    assert [c.target for c in _infer_shots(demo, shot, set(), 3).get(10, [])] == expected


def test_confirmed_shot_is_not_inferred_again(shot):
    assert not _infer_shots(Mock(), shot, {(10, 1)}, 3)


@pytest.mark.parametrize(
    ("option", "value"),
    [
        ("max_gap_seconds", -1),
        ("max_gap_seconds", float("nan")),
        ("aim_tolerance_degrees", 0),
        ("aim_tolerance_degrees", 91),
    ],
)
def test_invalid_search_parameter(encounter_demo, option, value):
    with pytest.raises(ValueError, match=option):
        encounters.find(encounter_demo, **{option: value})


@pytest.mark.parametrize(
    ("column", "expected"),
    [
        ("shots_fired", [2, 0]),
        ("damage_dealt", [80, 0]),
        ("damage_taken", [0, 80]),
        ("health_before", [100, 80]),
        ("snapshot_tick", [14, 14]),
        ("kills", [1, 0]),
        ("died", [False, True]),
    ],
)
def test_participant_column(encounter_tables, column, expected):
    _, players = encounter_tables
    assert players[column].to_list() == expected


def test_enemy_death_closes_the_encounter(encounter_tables):
    fights, _ = encounter_tables
    assert fights.select("start_tick", "end_tick", "n_players", "kills", "end_reason").rows() == [
        (15, 17, 2, 1, "death")
    ]


def test_encounter_table_key_types(encounter_tables):
    fights, players = encounter_tables
    assert fights.schema["encounter_id"] == players.schema["encounter_id"] == pl.UInt32
    assert players.schema["steamid"] == pl.UInt64


def test_friendly_damage_has_no_participants(encounter_demo, monkeypatch):
    monkeypatch.setattr(encounter_demo, "damages", encounter_demo.damages.head(1))
    monkeypatch.setattr(encounter_demo, "kills", encounter_demo.kills.clear())
    fights, players = encounters.find(encounter_demo)
    assert (fights.height, players.height) == (0, 0)


def test_simultaneous_hits_are_capped_at_remaining_health(encounter_demo, monkeypatch):
    hits = encounter_demo.damages.with_columns(pl.col("tick").replace(15, 17))
    monkeypatch.setattr(encounter_demo, "damages", hits)
    _, players = encounters.find(encounter_demo)
    assert players["damage_dealt"].to_list() == [80, 0]


def test_utility_damage_engages_players_without_counting_a_shot(encounter_demo, monkeypatch):
    for dataset in ("damages", "kills", "shots"):
        frame = getattr(encounter_demo, dataset)
        monkeypatch.setattr(encounter_demo, dataset, frame.with_columns(weapon=pl.lit("hegrenade")))
    _, players = encounters.find(encounter_demo)
    assert players.select("steamid", "shots_fired").rows() == [(1, 0), (2, 0)]
