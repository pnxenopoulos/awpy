"""Shared test fixtures.

Cache verified paths for the session. Keep parsed demos only for one module
or parameter. Tests that change parser state must create their own Demo.
"""

from collections.abc import Callable
from functools import cache
from pathlib import Path
from unittest.mock import Mock

import fixture_store
import polars as pl
import pytest
from awpy import Demo, data, encounters

FIXTURES_DIR = Path(__file__).parent / "fixtures"


@pytest.fixture(scope="module")
def encounter_demo():
    """One duel on two radar levels. Bravo takes friendly damage before Alpha hits twice."""
    ct, t = "counter-terrorist", "terrorist"
    demo = Mock(spec=Demo, tick_rate=64, header={"map_name": "de_duplex"}, paths=("test.dem",))
    demo.parts = (demo,)
    demo.seconds_to_tick.side_effect = lambda seconds: round(seconds * demo.tick_rate)
    demo.rounds = pl.DataFrame(
        [(1, 10, 40)],
        orient="row",
        schema=dict.fromkeys(("round_num", "freeze_end_tick", "end_tick"), pl.Int32),
    )
    demo.damages = pl.DataFrame(
        {
            "tick": [13, 15, 17],
            "attacker_steamid": [3, 1, 1],
            "attacker_name": ["Charlie", "Alpha", "Alpha"],
            "attacker_side": [ct, t, t],
            "dmg_health": [20, 15, 130],
            "health_post": [80, 65, 0],
            "victim_steamid": 2,
            "victim_name": "Bravo",
            "victim_side": ct,
            "victim_x": 200.0,
            "victim_y": 0.0,
            "victim_z": -120.0,
            "weapon": "ak47",
        },
        schema_overrides={"tick": pl.Int32, "victim_steamid": pl.UInt64},
    )
    demo.kills = demo.damages.tail(1).with_columns(
        traded_death_tick=pl.lit(None, pl.Int32), traded_steamid=pl.lit(None, pl.UInt64)
    )
    demo.shots = demo.damages.tail(2).select(
        "tick", steamid="attacker_steamid", side="attacker_side", weapon=pl.lit("weapon_ak47")
    )
    players = pl.DataFrame(
        [(1, "Alpha", t, 100.0, 0.0, "ak47"), (2, "Bravo", ct, 200.0, -120.0, "m4a1")],
        schema=["steamid", "name", "side", "x", "z", "primary_weapon"],
        schema_overrides={"steamid": pl.UInt64},
        orient="row",
    ).with_columns(y=0.0, yaw=0.0, armor=100, equipment_value=4000, active_weapon="primary_weapon")
    health = demo.damages.select("tick", steamid="victim_steamid", health="health_post")

    def snapshots(*, ticks):
        samples = pl.DataFrame({"tick": ticks}, schema={"tick": pl.Int32}).join(
            players, how="cross"
        )
        return samples.join_asof(
            health, on="tick", by="steamid", check_sortedness=False
        ).with_columns(pl.col("health").fill_null(100))

    demo.snapshots.side_effect = snapshots
    demo.encounters.side_effect = lambda **opts: encounters.find(demo, **opts)
    return demo


@pytest.fixture(scope="module")
def encounter_tables(encounter_demo):
    return encounters.find(encounter_demo)


@pytest.fixture
def source_file(tmp_path: Path) -> Path:
    """A valid empty header is sufficient for checks that must not decode."""
    path = tmp_path / "single.dem"
    path.write_bytes(b"PBDEMS2\0" + bytes(8))
    return path


@pytest.fixture(scope="module")
def multipart() -> Demo:
    """Use the local Overpass pair without downloading or reopening it per test."""
    root = Path(__file__).resolve().parents[3]
    paths = [root / f"apeks-vs-gamerlegion-m2-overpass-p{i}.dem" for i in (1, 2)]
    if not all(path.is_file() for path in paths):
        pytest.skip("local Overpass multipart recordings are unavailable")
    return Demo([str(paths[0]), paths[1]])


@pytest.fixture
def asset_cache(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """Use an empty local asset cache for this test."""
    monkeypatch.setattr(data, "AWPY_DATA_DIR", tmp_path)
    monkeypatch.setattr(data, "_latest_cache", None)
    return tmp_path


def pytest_collection_modifyitems(items: list[pytest.Item]) -> None:
    """Put all demo-backed tests in the CI fixture job."""
    for item in items:
        if {"demo_path", "match_demo", "multipart"}.intersection(getattr(item, "fixturenames", ())):
            item.add_marker(pytest.mark.fixtures)


@pytest.fixture(scope="session")
def demo_file() -> Callable[[str | None], Path]:
    """Verify each named demo once. Do not keep parsed demos in this cache."""

    @cache
    def resolve(name: str | None) -> Path:
        entry = next((f for f in fixture_store.load_manifest() if f["name"] == name), None)
        if entry is not None:
            path = fixture_store.ensure_demo(entry)
            if path is not None:
                return path
        message = (
            "fixture manifest has no ground-truth cases"
            if name is None
            else f"required fixture {name!r} is missing from the manifest or unavailable"
        )
        if fixture_store.download_enabled():
            pytest.fail(message, pytrace=False)
        pytest.skip(message)

    return resolve


@pytest.fixture(scope="session")
def demo_path(demo_file: Callable[[str | None], Path]) -> Path:
    """Use the smallest local demo, or the smallest demo in the manifest."""
    local = list(FIXTURES_DIR.glob("*.dem"))
    if local:
        return min(local, key=lambda path: (path.stat().st_size, path.name))
    entries = fixture_store.load_manifest()
    if entries:
        smallest = min(entries, key=lambda entry: entry.get("size", float("inf")))
        return demo_file(smallest["name"])
    if fixture_store.download_enabled():
        pytest.fail("demo fixture manifest is missing or empty", pytrace=False)
    pytest.skip("no demo fixture available; set AWPY_RUN_FIXTURES=1 to allow downloads")


@pytest.fixture(scope="module")
def demo(demo_path: Path) -> Demo:
    """Share a demo for read-only checks. Do not change its cached DataFrames."""
    return Demo(demo_path)


@pytest.fixture(scope="module")
def match_demo(request: pytest.FixtureRequest, demo_file: Callable[[str | None], Path]) -> Demo:
    """Load one manifest demo per parameter, then release its parsed data."""
    return Demo(demo_file(request.param))
