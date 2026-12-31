"""Check the bulk path against the ordinary Awpy APIs."""

from pathlib import Path

import pytest
from awpy import Demo
from polars.testing import assert_frame_equal


def test_load_shared_datasets_and_snapshots(demo_path: Path) -> None:
    reference = Demo(demo_path)
    batch = Demo(demo_path)
    names = Demo.available_datasets()
    assert batch.load(*names, snapshot_every=64) is None

    for name in names:
        assert_frame_equal(getattr(batch, name), getattr(reference, name), check_exact=True)
    expected = reference.snapshots(every=64)
    assert_frame_equal(batch.snapshots(every=64), expected, check_exact=True)

    # A cached stride cannot satisfy a window or a union with explicit ticks.
    for query in ({"start_tick": 100, "end_tick": 512}, {"ticks": [101, 107]}):
        assert_frame_equal(
            batch.snapshots(every=64, **query),
            reference.snapshots(every=64, **query),
            check_exact=True,
        )


def test_load_extends_cached_selection(demo_path: Path) -> None:
    reference = Demo(demo_path)
    batch = Demo(demo_path)
    batch.load("players", "smokes", snapshot_every=128)
    players = batch.players
    batch.load("players", "fires", "item_events", "round_economy", snapshot_every=32)
    assert batch.players is players
    for name in ("fires", "smokes", "players", "item_events", "round_economy"):
        assert_frame_equal(getattr(batch, name), getattr(reference, name), check_exact=True)
    for stride in (32, 128):
        assert_frame_equal(
            batch.snapshots(every=stride), reference.snapshots(every=stride), check_exact=True
        )


def test_load_validates_snapshot_interval_before_parsing(source_file: Path) -> None:
    with pytest.raises(ValueError, match="snapshot_every"):
        Demo(source_file).load("players", snapshot_every=0)
