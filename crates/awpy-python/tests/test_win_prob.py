"""Tests for awpy.win_prob using synthetic demos and models."""

import json
from hashlib import sha256
from pathlib import Path

import polars as pl
import pytest
from awpy import data, win_prob
from awpy._win_prob_features import features_at
from awpy.cli import app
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
    assert WPA_MODEL.wpa(demo, round_num=1).rows() == [(1, 25.0), (2, -25.0)]


def test_wpa_shares_a_tick_swing_and_counts_lethal_damage_once() -> None:
    lethal_hit, other_hit = (11, 1, 2, CT, T), (11, 3, 4, CT, T)
    demo = round_demo(damages=[lethal_hit, other_hit], kills=[lethal_hit])
    assert WPA_MODEL.wpa(demo).rows() == [(1, 12.5), (3, 12.5), (2, -12.5), (4, -12.5)]


def test_wpa_gives_a_mixed_tick_swing_to_the_side_that_gained() -> None:
    demo = round_demo(damages=[(11, 1, 2, CT, T), (11, 3, 4, T, CT)], kills=[])
    assert WPA_MODEL.wpa(demo).rows() == [(1, 25.0), (3, 0.0), (4, 0.0), (2, -25.0)]


@pytest.mark.parametrize("tick", [9, 10, 13, 14, 21])
def test_wpa_needs_both_snapshots_in_the_same_live_round(tick: int) -> None:
    result = WPA_MODEL.wpa(round_demo(damages=[(tick, 1, 2, CT, T)], kills=[]))
    assert result.is_empty()
    assert result.schema == {"steamid": pl.UInt64, "wpa": pl.Float64}


@pytest.fixture
def model_cache(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> list[str]:
    """Serve one release from a fake download. Return the requested URLs."""
    requests = []
    context = b"the release context"
    manifest = {
        "schema_version": 1,
        "tag": f"model/{win_prob.DEFAULT_MODEL}",
        "target": "round_end_reason",
        "assets": {"round-end-reason-context.parquet": sha256(context).hexdigest()},
    }

    def download(url: str, destination: Path) -> Path:
        requests.append(url)
        if url.endswith("/model-manifest.json"):
            destination.write_text(json.dumps(manifest), encoding="utf-8")
        else:
            destination.write_bytes(context)
        return destination

    monkeypatch.setattr(data, "AWPY_DATA_DIR", tmp_path)
    monkeypatch.setattr(data, "_download", download)
    return requests


def test_get_model_uses_the_verified_cached_context(model_cache: list[str]) -> None:
    path = win_prob.get_model()
    assert win_prob.get_model() == path
    assert path.read_bytes() == b"the release context"
    assert len(model_cache) == 2
    assert data.local_versions() == []


def test_cli_downloads_versioned_model(model_cache: list[str]) -> None:
    result = CliRunner().invoke(app, ["models", "get", win_prob.DEFAULT_MODEL])
    assert result.exit_code == 0, result.output
    assert Path(result.output.strip()).is_file()
    assert model_cache[0].endswith("model%2Fkumo-round-end%2Fv1.0.0/model-manifest.json")


def test_get_model_rejects_bad_checksum(
    model_cache: list[str], monkeypatch: pytest.MonkeyPatch
) -> None:
    download = data._download

    def corrupt_context(url: str, destination: Path) -> Path:
        download(url, destination)
        if url.endswith(".parquet"):
            destination.write_bytes(b"corrupt")
        return destination

    monkeypatch.setattr(data, "_download", corrupt_context)
    with pytest.raises(ValueError, match="checksum mismatch"):
        win_prob.get_model()
    assert list(data.AWPY_DATA_DIR.rglob("*.parquet")) == []
