"""Atomic membership, inferred targets, and the public encounter tables."""

from unittest.mock import Mock

import polars as pl
import pytest
from awpy import Demo
from awpy._encounters import _STATE, _Contact, _infer_shots, _recording, _split_round
from polars.testing import assert_frame_equal


def test_join_change_does_not_rewrite_earlier_duel() -> None:
    attacks = {
        10: [_Contact(1, 2), _Contact(4, 5)],
        12: [_Contact(3, 2)],
        13: [_Contact(4, 5), _Contact(1, 2, kill=True)],
        14: [_Contact(1, 6)],
    }
    fights = _split_round(attacks, {13: {2}}, end=20, gap=4)
    assert [(sorted(f.members), f.start, f.end, f.reason) for f in fights] == [
        ([1, 2], 10, 10, "membership_change"),
        ([4, 5], 10, 13, "inactivity"),
        ([1, 2, 3], 12, 13, "death"),
        ([1, 6], 14, 14, "inactivity"),
    ]
    assert fights[2].deaths == {2}


def test_same_tick_edges_and_timeout_are_order_independent() -> None:
    attacks = {
        10: [_Contact(3, 2), _Contact(1, 2)],
        12: [_Contact(1, 2)],
        13: [_Contact(2, 1)],
        16: [_Contact(1, 2)],
    }
    fights = _split_round(attacks, {}, end=16, gap=2)
    assert [(sorted(f.members), f.start, f.end) for f in fights] == [
        ([1, 2, 3], 10, 12),
        ([1, 2], 13, 13),
        ([1, 2], 16, 16),
    ]
    assert fights[-1].reason == "round_end"
    assert all(not f.deaths for f in fights)


def test_damage_after_death_cannot_reopen_an_encounter() -> None:
    fights = _split_round(
        {10: [_Contact(1, 2, kill=True)], 15: [_Contact(2, 3, damage=20)]},
        {10: {2}},
        end=30,
        gap=64,
    )
    assert [(f.members, f.start, f.end) for f in fights] == [(frozenset({1, 2}), 10, 10)]


@pytest.mark.parametrize(
    ("enemies", "clear", "expected"),
    [
        ([(100, 0)], True, [2]),  # silent target, no hits or kills
        ([(100, 0), (200, 0)], True, []),  # ambiguous: two possible targets
        ([(100, 30)], True, []),  # outside cone
        ([(100, 0)], False, []),  # behind map geometry
    ],
)
def test_inferred_shot_requires_one_clear_opponent(enemies, clear, expected, monkeypatch):
    ct, t = "counter-terrorist", "terrorist"
    positions = [(0, 0), *enemies]
    state = pl.DataFrame(
        {
            "tick": [10] * len(positions),
            "steamid": list(range(1, len(positions) + 1)),
            "side": [ct, *([t] * len(enemies))],
            "health": [100] * len(positions),
            "x": [x for x, _ in positions],
            "y": [y for _, y in positions],
            "z": [0] * len(positions),
            "is_crouched": [False] * len(positions),
        }
    )
    demo = Mock(header={"map_name": "test"})
    demo.snapshots.return_value = state
    mesh = Mock()
    mesh.is_visible.return_value = clear
    monkeypatch.setattr("awpy._encounters.VisibilityChecker", lambda _: mesh)
    shots = pl.DataFrame({"tick": [10], "steamid": [1], "side": [ct], "pitch": [0], "yaw": [0]})
    assert [c.target for c in _infer_shots(demo, shots, set(), 3).get(10, [])] == expected
    assert not _infer_shots(demo, shots, {(10, 1)}, 3)


@pytest.mark.parametrize(
    "options",
    [
        {"max_gap_seconds": -1},
        {"max_gap_seconds": float("nan")},
        {"aim_tolerance_degrees": 0},
        {"aim_tolerance_degrees": 91},
    ],
)
def test_invalid_search_parameters(source_file, options):
    with pytest.raises(ValueError):
        Demo(source_file).encounters(**options)


@pytest.mark.parametrize(
    ("enemy", "weapon", "shots"), [(False, "ak47", 0), (True, "ak47", 1), (True, "hegrenade", 0)]
)
def test_recorded_contact_tables(enemy: bool, weapon: str, shots: int) -> None:
    # One friendly hit first, then two hits on the same tick. The final one also kills.
    ct, t = "counter-terrorist", "terrorist"
    demo = Mock()
    demo.rounds = pl.DataFrame(
        {"round_num": [1], "freeze_end_tick": [10], "end_tick": [20]},
        schema={"round_num": pl.Int32, "freeze_end_tick": pl.Int32, "end_tick": pl.Int32},
    )
    demo.damages = pl.DataFrame(
        {
            "tick": [13, 15, 15],
            "attacker_steamid": [3, 1, 1],
            "victim_steamid": [2, 2, 2],
            "attacker_side": [t, ct if enemy else t, ct if enemy else t],
            "victim_side": [t, t, t],
            "weapon": [weapon] * 3,
            "dmg_health": [20, 15, 130],
            "health_post": [80, 65, 0],
        },
        schema_overrides={"tick": pl.Int32},
    )
    demo.kills = demo.damages.tail(1).drop("dmg_health", "health_post")
    demo.shots = pl.DataFrame(
        {"tick": [15], "steamid": [1], "weapon": [f"weapon_{weapon}"], "side": [ct]},
        schema_overrides={"tick": pl.Int32},
    )
    demo.snapshots.return_value = pl.DataFrame(
        [
            {"tick": 14, "steamid": 1, "side": ct, "health": 100},
            {"tick": 14, "steamid": 2, "side": t, "health": 80},
        ],
        schema=_STATE,
    )
    encounters, players = _recording(demo, 1, 16, None)
    assert encounters.schema["encounter_id"] == players.schema["encounter_id"] == pl.UInt32
    assert players.schema["steamid"] == pl.UInt64
    if enemy:
        assert encounters.select("n_players", "kills", "end_reason").rows() == [(2, 1, "death")]
        assert players.select(
            "shots_fired", "damage_dealt", "damage_taken", "health_before"
        ).rows() == [(shots, 80, 0, 100), (0, 0, 80, 80)]
        demo.snapshots.assert_called_once_with(ticks=[14])
    else:
        assert encounters.is_empty() and players.is_empty()
        demo.snapshots.assert_not_called()


def test_multipart_encounters_match_each_recording(multipart: Demo) -> None:
    encounters, players = multipart.encounters()
    offset = 0
    for index, part in enumerate(multipart.parts):
        single, participants = part.encounters()
        for combined, local in ((encounters, single), (players, participants)):
            actual = combined.filter(pl.col("part") == index).drop("part")
            assert_frame_equal(actual, local.with_columns(pl.col("encounter_id") + offset))
        offset += single.height
    assert encounters["n_players"].sum() == players.height
    assert encounters["n_players"].max() > 2
    assert encounters["kills"].sum() == players["kills"].sum()
    assert players["damage_dealt"].sum() == players["damage_taken"].sum()
    assert players["shots_fired"].min() == 0
    assert encounters["kills"].min() == 0
