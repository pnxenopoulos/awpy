"""Exercise full-match collection across different keyframe boundaries."""

from pathlib import Path

import pytest
from awpy import Demo
from polars.testing import assert_frame_equal


@pytest.mark.parametrize("segments", [3, 256])
def test_parallel_load_matches_continuous_playback(
    demo_path: Path, monkeypatch: pytest.MonkeyPatch, segments: int
) -> None:
    names = Demo.available_datasets()
    # Keep sampling independent of the keyframe interval.
    stride = 67
    monkeypatch.setenv("AWPY_TICK_SEGMENTS", "1")
    serial = Demo(demo_path)
    serial.load(*names, snapshot_every=stride)

    monkeypatch.setenv("AWPY_TICK_SEGMENTS", str(segments))
    parallel = Demo(demo_path)
    parallel.load(*names, snapshot_every=stride)
    for name in names:
        assert_frame_equal(getattr(parallel, name), getattr(serial, name), check_exact=True)
    assert_frame_equal(
        parallel.snapshots(every=stride), serial.snapshots(every=stride), check_exact=True
    )
