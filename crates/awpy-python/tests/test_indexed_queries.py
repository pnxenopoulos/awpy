"""Check sparse and spatial queries against ordered results."""

from array import array
from pathlib import Path

import pytest
from awpy import Demo, NavMesh
from polars.testing import assert_frame_equal
from spatial_fixtures import square, write_nav


def test_sparse_queries_share_ordered_metadata(
    demo_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("AWPY_TICK_SEGMENTS", "1")
    serial = Demo(demo_path)
    stride = serial.snapshots(every=64)
    ticks = stride["tick"].unique().sort().to_list()
    selected = ticks[:: max(len(ticks) // 8, 1)]
    mid = ticks[len(ticks) // 2]
    requests = [
        {"ticks": [*reversed(selected), mid, mid]},
        {"start_tick": mid, "end_tick": mid + 90},
        {"every": 64, "ticks": [mid + 1], "start_tick": mid - 10, "end_tick": mid + 130},
        {"ticks": selected, "start_tick": ticks[-1] + 1},
    ]
    expected = [serial.snapshots(**request) for request in requests]
    tables = {
        name: getattr(serial, name) for name in ("rounds", "round_economy", "kills", "blinds")
    }
    monkeypatch.setenv("AWPY_TICK_SEGMENTS", "4")
    parallel = Demo(demo_path)
    for request, frame in zip(requests, expected, strict=True):
        assert_frame_equal(parallel.snapshots(**request), frame, check_exact=True)
    for name, table in tables.items():
        assert_frame_equal(getattr(parallel, name), table, check_exact=True)
    assert_frame_equal(parallel.snapshots(every=64), stride, check_exact=True)


def test_nav_batch_uses_same_heights_and_preserves_misses(tmp_path: Path) -> None:
    path = tmp_path / "grid.nav"
    areas = [(100 + i, square(i % 16, i // 16), []) for i in range(256)]
    write_nav(path, [*areas, (1, square(0, 0, 10), [])])
    nav = NavMesh(path)
    points = [(0.5, 0.5, 5), (0.5, 0.5, 10), (19, 19, 0), (1, 0.5, 0)]
    expected = [100, 1, None, 101]
    assert [nav.find_area(p) for p in points] == expected
    assert nav.find_areas([]) == []
    assert nav.find_areas(points) == expected
    for dtype in ("f", "d"):
        flat = array(dtype, (value for point in points for value in point))
        buf = memoryview(flat).cast("B")
        assert nav.find_areas(buf.cast(dtype, (4, 3))) == expected
        with pytest.raises(ValueError, match="shape"):
            nav.find_areas(buf.cast(dtype, (6, 2)))
