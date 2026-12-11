"""Encounter detection, player attribution, and public search options."""

from pathlib import Path
from unittest.mock import Mock

import polars as pl
import pytest
from awpy import WEAPONS, Demo, encounters
from awpy.encounters import _Contact, _infer_shots, _split_round


def test_weapons_are_short_primary_and_secondary_names():
    assert {"ak47", "glock"} <= set(WEAPONS)
    assert {"weapon_ak47", "hegrenade", "knife"}.isdisjoint(WEAPONS)


def test_join_continues_the_earlier_duel():
    fights = _split_round({10: [_Contact(1, 2)], 12: [_Contact(3, 2)]}, {}, end=13, gap=4)
    assert [(f.members, f.start, f.end, f.reason) for f in fights] == [
        ({1, 2, 3}, 10, 12, "round_end"),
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


def test_expired_contact_preserves_a_surviving_group():
    attacks = {10: [_Contact(1, 2), _Contact(3, 2)], 12: [_Contact(1, 2)], 13: [_Contact(1, 2)]}
    fights = _split_round(attacks, {}, end=13, gap=2)
    assert [(f.members, f.start, f.end) for f in fights] == [({1, 2, 3}, 10, 13)]


def test_former_participant_can_start_an_independent_fight():
    attacks = {
        10: [_Contact(1, 2), _Contact(3, 2)],
        12: [_Contact(1, 2)],
        13: [_Contact(4, 3, kill=True)],
        14: [_Contact(1, 2)],
    }
    fights = _split_round(attacks, {13: {3}}, end=14, gap=2)
    assert [(f.members, f.start, f.end, f.reason) for f in fights] == [
        ({1, 2, 3}, 10, 14, "round_end"),
        ({3, 4}, 13, 13, "death"),
    ]


def test_contact_between_two_fights_does_not_merge_their_histories():
    attacks = {10: [_Contact(1, 2), _Contact(3, 4)], 12: [_Contact(1, 4)]}
    fights = _split_round(attacks, {}, end=12, gap=2)
    assert [(f.members, f.start, f.end, f.reason) for f in fights] == [
        ({1, 2}, 10, 10, "membership_change"),
        ({3, 4}, 10, 10, "membership_change"),
        ({1, 4}, 12, 12, "round_end"),
    ]


def test_two_duels_become_independent_when_their_connecting_contact_expires():
    duels = [_Contact(1, 2), _Contact(3, 4)]
    fights = _split_round({10: [*duels, _Contact(1, 4)], 12: duels, 13: duels}, {}, 13, 2)
    assert [(f.members, f.start, f.end) for f in fights] == [
        ({1, 2, 3, 4}, 10, 12),
        ({1, 2}, 13, 13),
        ({3, 4}, 13, 13),
    ]


def test_late_joiner_shots_only_count_while_engaged(encounter_demo, monkeypatch):
    hit = encounter_demo.damages[1]
    hits = pl.concat(
        [
            hit.with_columns(
                tick=pl.lit(tick, pl.Int32), attacker_steamid=pl.lit(player, pl.UInt64)
            )
            for tick, player in [(14, 1), (16, 3), (18, 1), (20, 1), (22, 3)]
        ]
    )
    shots = encounter_demo.shots.head(1).with_columns(steamid=pl.lit(3, pl.UInt64))
    monkeypatch.setattr(encounter_demo, "damages", hits)
    monkeypatch.setattr(encounter_demo, "kills", encounter_demo.kills.clear())
    monkeypatch.setattr(
        encounter_demo,
        "shots",
        pl.concat([shots.with_columns(tick=pl.lit(t, pl.Int32)) for t in (14, 16, 18, 20, 22)]),
    )
    fights, players = encounters.find(encounter_demo, scale="exchange", max_gap_seconds=2 / 64)
    assert fights.height == 1
    assert players.filter(pl.col("steamid") == 3)["shots_fired"].item() == 3


def test_bestia_imperial_dust2_round_one():
    path = Path(__file__).resolve().parents[3] / "bestia-vs-imperial-m2-dust2.dem"
    if not path.is_file():
        pytest.skip("local BESTIA–Imperial Dust 2 recording is unavailable")
    fights, players = Demo(path).encounters(scale="exchange")
    opening = fights.filter((pl.col("round_num") == 1) & (pl.col("start_tick") <= 9347))
    assert opening.select("start_tick", "end_tick", "n_players", "kills", "end_reason").rows() == [
        (9234, 9347, 3, 1, "death")
    ]
    roster = players.filter(pl.col("encounter_id") == opening["encounter_id"].item())
    assert roster.sort("name").select("name", "kills", "died").rows() == [
        ("nacho", 0, False),
        ("tomaszin", 1, False),
        ("vini", 0, True),
    ]
    first = fights.filter(pl.col("round_num") == 1)
    assert first.height == 9
    for start, end, kills, trades, names in [
        (10023, 10112, 2, 1, ["decenty", "timo", "tomaszin"]),
        (12466, 12594, 1, 0, ["chelo", "nacho"]),
    ]:
        (row,) = first.filter(pl.col("start_tick") == start).to_dicts()
        assert (row["end_tick"], row["kills"], row["trades"]) == (end, kills, trades)
        assert (
            sorted(players.filter(pl.col("encounter_id") == row["encounter_id"])["name"]) == names
        )


def test_trade_chain_links_only_its_own_kills_across_gaps():
    attacks = {
        10: [_Contact(1, 2, kill=True)],
        14: [_Contact(7, 8, kill=True)],
        20: [_Contact(3, 1, kill=True, trade_for=(10, 2))],
        28: [_Contact(4, 3, kill=True, trade_for=(20, 1))],
    }
    deaths = {10: {2}, 14: {8}, 20: {1}, 28: {3}}
    fights = _split_round(attacks, deaths, end=30, gap=3)
    assert [(f.start, f.end, f.trades, f.deaths) for f in fights] == [
        (10, 28, 2, {1, 2, 3}),
        (14, 14, 0, {8}),
    ]
    assert [sum(c.kill for c in f.contacts) for f in fights] == [3, 1]
    assert len(_split_round(attacks, deaths, end=30, gap=0)) == 4


def test_killer_can_engage_the_next_opponent():
    attacks = {
        10: [_Contact(1, 2, kill=True)],
        12: [_Contact(3, 1)],
        14: [_Contact(1, 3, kill=True)],
        18: [_Contact(1, 4, kill=True)],
    }
    fights = _split_round(attacks, {10: {2}, 14: {3}, 18: {4}}, end=20, gap=2)
    assert [(f.start, f.end, f.deaths, f.trades) for f in fights] == [
        (10, 14, {2, 3}, 0),
        (18, 18, {4}, 0),
    ]
    assert fights[0].windows[1] == [(10, 10), (11, 14)]


def test_death_preserves_a_surviving_pair():
    attacks = {
        10: [_Contact(1, 2), _Contact(1, 3)],
        11: [_Contact(1, 2, kill=True)],
        12: [_Contact(1, 3, kill=True)],
    }
    (fight,) = _split_round(attacks, {11: {2}, 12: {3}}, end=15, gap=2)
    assert (fight.start, fight.end, fight.deaths) == (10, 12, {2, 3})


@pytest.mark.parametrize(
    ("shots", "expected"),
    [
        ({1: [13, 16], 2: [14, 17]}, 1),
        ({1: [13, 16]}, 2),
        ({1: [11], 2: [12]}, 2),
        ({1: [19], 2: [19]}, 2),
    ],
)
def test_fire_between_hits_needs_both_opponents_throughout(shots, expected):
    contacts = {10: [_Contact(1, 2)], 19: [_Contact(2, 1)]}
    fights = _split_round(contacts, {}, end=30, gap=4, shots=shots)
    assert len(fights) == expected
    assert sum(len(f.contacts) for f in fights) == 2
    assert fights[-1].end == 19


def test_shots_do_not_bridge_a_change_of_opponent():
    contacts = {10: [_Contact(1, 2)], 15: [_Contact(1, 3)], 20: [_Contact(2, 1)]}
    fights = _split_round(contacts, {}, end=30, gap=4, shots={1: [13, 17], 2: [13, 17]})
    assert [f.members for f in fights] == [{1, 2}, {1, 3}, {1, 2}]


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
        ("scale", "round"),
        ("skirmish_gap_seconds", -1),
        ("skirmish_radius", float("nan")),
        ("skirmish_max_height", -1),
        ("episode_gap_seconds", float("inf")),
        ("episode_radius", -1),
        ("episode_max_height", float("nan")),
    ],
)
def test_invalid_search_parameter(encounter_demo, option, value):
    with pytest.raises(ValueError, match=option):
        encounters.find(encounter_demo, **{option: value})


@pytest.fixture
def local_fights(encounter_demo, monkeypatch):
    """Two re-peeks, one fight involving different players, and two HE tags."""
    hit = encounter_demo.damages[1]
    hits = [
        (12, 1, 2, "ak47", 0.0, 0.0),
        (16, 1, 2, "hegrenade", 0.0, 0.0),
        (20, 1, 4, "ak47", 3.0, 4.0),
        (32, 5, 6, "ak47", 9.0, 12.0),
        (36, 7, 8, "hegrenade", None, None),
    ]
    frame = pl.concat(
        [
            hit.with_columns(
                tick=pl.lit(tick, pl.Int32),
                attacker_steamid=pl.lit(attacker, pl.UInt64),
                victim_steamid=pl.lit(target, pl.UInt64),
                weapon=pl.lit(weapon),
                victim_x=pl.lit(x, pl.Float64),
                victim_z=pl.lit(z, pl.Float64),
            )
            for tick, attacker, target, weapon, x, z in hits
        ]
    )
    monkeypatch.setattr(encounter_demo, "damages", frame)
    monkeypatch.setattr(encounter_demo, "kills", encounter_demo.kills.clear())
    monkeypatch.setattr(encounter_demo, "shots", encounter_demo.shots.clear())
    return encounter_demo


@pytest.mark.parametrize(
    ("options", "sources"),
    [
        ({}, [[1, 2, 3], [4]]),
        ({"scale": "episode"}, [[1, 2, 3, 4]]),
        ({"skirmish_gap_seconds": 7 / 64}, [[1, 2], [3], [4]]),
        ({"skirmish_radius": 4.9}, [[1, 2], [3], [4]]),
        ({"skirmish_max_height": 3.9}, [[1, 2], [3], [4]]),
        ({"episode_gap_seconds": 11 / 64, "scale": "episode"}, [[1, 2, 3], [4]]),
        ({"episode_radius": 9.9, "scale": "episode"}, [[1, 2, 3], [4]]),
        ({"episode_max_height": 7.9, "scale": "episode"}, [[1, 2, 3], [4]]),
        (
            {
                "scale": "episode",
                "skirmish_gap_seconds": 8 / 64,
                "skirmish_radius": 5,
                "skirmish_max_height": 4,
                "episode_gap_seconds": 12 / 64,
                "episode_radius": 10,
                "episode_max_height": 8,
            },
            [[1, 2, 3, 4]],
        ),
    ],
)
def test_grouping_scales_and_limits(local_fights, options, sources):
    fights, players = encounters.find(local_fights, max_gap_seconds=0, **options)
    assert fights["source_encounter_ids"].to_list() == sources
    assert players["damage_dealt"].sum() == 60
    exchanges, people = encounters.find(local_fights, scale="exchange", max_gap_seconds=0)
    assert exchanges["encounter_id"].to_list() == [1, 2, 3, 4, 5]
    assert people["damage_dealt"].sum() == 75


def test_missing_position_preserves_combat_without_a_spatial_link(local_fights, monkeypatch):
    hits = local_fights.damages.with_columns(
        pl.when(pl.col("tick") == 20).then(None).otherwise(pl.col("victim_x")).alias("victim_x")
    )
    monkeypatch.setattr(local_fights, "damages", hits)
    fights, _ = encounters.find(local_fights, max_gap_seconds=0)
    assert fights["source_encounter_ids"].to_list() == [[1, 2], [3], [4]]


def test_skirmish_counts_shots_only_during_child_exchanges(local_fights, monkeypatch):
    shot = pl.DataFrame(
        {"tick": [12, 14, 20], "steamid": 1, "side": "terrorist", "weapon": "ak47"},
        schema_overrides={"tick": pl.Int32},
    )
    monkeypatch.setattr(local_fights, "shots", shot)
    _, players = encounters.find(local_fights, max_gap_seconds=0)
    assert players.filter(steamid=1)["shots_fired"].to_list() == [2]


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
