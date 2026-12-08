"""Check travel time and jump clearance through the public NavMesh API."""

from pathlib import Path

import pytest
from awpy import NavMesh
from spatial_fixtures import square, write_mesh, write_nav


def floor(x1, x2, z):
    return [(x1, -40, z), (x2, -40, z), (x2, 40, z), (x1, 40, z)]


def platforms(path, *, height=0, extra=(), flags=None, connected=False):
    write_nav(
        path,
        [(1, square(0, 0), [2] if connected else []), (2, square(110, 0, height), [])],
        flags=flags,
    )
    faces = [floor(-50, 32, 0), floor(80, 160, height), *extra]
    triangles = [(i, i + 1, i + 2) for i in range(0, 4 * len(faces), 4)]
    triangles += [(i, i + 2, i + 3) for i in range(0, 4 * len(faces), 4)]
    write_mesh(
        path.with_suffix(".movement"), [v for face in faces for v in face], triangles, magic=b"AWMV"
    )


def test_fastest_route_can_avoid_a_shorter_crouch_passage(tmp_path: Path):
    path = tmp_path / "routes.nav"
    write_nav(
        path,
        [
            (1, square(0, 0), [2, 3]),
            (2, square(100, 0), [4]),
            (3, square(100, 75), [4]),
            (4, square(200, 0), []),
        ],
        flags={2: 0x10000},
    )
    nav = NavMesh(path)
    assert nav.find_path(1, 4) == [1, 2, 4]
    assert nav.find_path(1, 4, weight="travel_time") == [1, 3, 4]
    assert nav.travel_time(1, 2) == pytest.approx(50 / 250 + 50 / 85)
    assert nav.travel_time((0.5, 0.5, 0), 4) == pytest.approx(1.0)
    assert nav.travel_time(1, 1) == 0
    assert nav.travel_time(4, 1) is None
    assert nav.travel_time(4, 999) is None


def test_jump_time_and_opt_in(tmp_path: Path):
    path = tmp_path / "gap.nav"
    platforms(path)
    assert NavMesh(path).neighbors(1) == []
    nav = NavMesh(path, jumps=True)
    assert nav.find_path(1, 2, weight="travel_time") == [1, 2]
    assert nav.neighbors(2) == [1]
    (jump,) = nav.jump_connections(1)
    assert jump["target"] == 2
    assert nav.find_area(jump["takeoff"]) == 1
    assert nav.find_area(jump["landing"]) == 2
    assert jump["airtime"] == pytest.approx(2 * 301.993 / 800)
    assert nav.travel_time(1, 2) == pytest.approx(jump["seconds"])
    assert nav.jump_connections(999) == []


@pytest.mark.parametrize(
    ("height", "flags", "forward", "reverse"),
    [
        (90, {}, False, True),
        (160, {}, False, False),
        (0, {1: 0x8}, False, True),
        (0, {1: 0x10000}, False, False),
    ],
)
def test_jump_direction(tmp_path, height, flags, forward, reverse):
    path = tmp_path / "ledges.nav"
    platforms(path, height=height, flags=flags)
    nav = NavMesh(path, jumps=True)
    assert bool(nav.neighbors(1)) == forward
    assert bool(nav.neighbors(2)) == reverse


@pytest.mark.parametrize(
    "face",
    [
        floor(30, 82, 100),  # ceiling above the gap
        [(49, 12, -10), (60, 12, -10), (60, 12, 180), (49, 12, 180)],  # clip at the shoulder
        floor(32, 80, 0),  # continuous walkable ground
    ],
)
def test_rejects_blocked_and_unnecessary_jumps(tmp_path, face):
    path = tmp_path / "gap.nav"
    platforms(path, extra=[face])
    assert NavMesh(path, jumps=True).neighbors(1) == []


def test_authored_links_take_priority(tmp_path):
    path = tmp_path / "authored.nav"
    platforms(path, connected=True)
    nav = NavMesh(path, jumps=True)
    assert nav.neighbors(1) == [2]
    assert nav.jump_connections(1) == []
    assert len(nav.jump_connections(2)) == 1


@pytest.mark.parametrize("landing_x", [56, 310], ids=["no-floor", "out-of-range"])
def test_jump_needs_support_and_horizontal_reach(tmp_path, landing_x):
    path = tmp_path / "landing.nav"
    platforms(path, extra=[floor(280, 345, 0)])
    write_nav(path, [(1, square(0, 0), []), (2, square(landing_x, 0), [])])
    assert NavMesh(path, jumps=True).neighbors(1) == []


def test_jump_asset_pair_uses_one_release(asset_cache):
    release = asset_cache / "42"
    path = release / "navs" / "de_test.nav"
    path.parent.mkdir(parents=True)
    platforms(path)
    (release / "movement").mkdir()
    path.with_suffix(".movement").rename(release / "movement/de_test.movement")
    (release / ".navs.zip.done").touch()
    (release / ".movement.zip.done").touch()
    (asset_cache / "43").mkdir()
    assert NavMesh("de_test", version=42, jumps=True).neighbors(1) == [2]


def test_requires_player_collision(tmp_path):
    path = tmp_path / "missing.nav"
    write_nav(path, [])
    with pytest.raises(FileNotFoundError, match="missing.movement"):
        NavMesh(path, jumps=True)
    write_mesh(path.with_suffix(".movement"), [], [])
    with pytest.raises(ValueError, match="AWMV"):
        NavMesh(path, jumps=True)
