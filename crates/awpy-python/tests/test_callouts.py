import json
from pathlib import Path

import pytest
from awpy import Callouts


def test_custom_boxes_and_map_volumes(asset_cache: Path) -> None:
    # The game hull has a slanted face (x + y <= 5) and extends from z=0 to z=10.
    planes = [[-1, 0, 0, 0], [0, -1, 0, 0], [1, 1, 0, 5], [0, 0, -1, 0], [0, 0, 1, 10]]
    hull = {"name": "Bridge", "planes": planes}
    directory = asset_cache / "123"
    directory.mkdir()
    asset = directory / "callouts.json"
    asset.write_text(json.dumps({"example": [hull, {**hull, "name": "Other"}], "empty": []}))
    places = Callouts(
        "example",
        boxes={"Top": ((0, 0, 8), (1, 1, 9)), "Corner": ((0, 0, 8), (3, 2, 10))},
        version=123,
    )
    assert places.place_name((1, 1, 9)) == "Top"
    assert places.place_name((1, 1, 10)) == "Corner"
    assert places.place_name((1, 1, 0)) == "Bridge"
    assert places.place_name((3, 2, 3)) == "Bridge"
    assert places.place_name((3, 3, 3)) is None
    assert places.place_name((1, 1, -5)) is None
    assert Callouts("empty", version=123).place_name((0, 0, 0)) is None
    with pytest.raises(KeyError, match="unknown"):
        Callouts("unknown", version=123).place_name((0, 0, 0))
    asset.unlink()
    assert places.place_name((1, 1, 0)) == "Bridge"


def test_custom_lookup_without_map_data() -> None:
    boxes = {"Upper": ((0, 0, 10), (5, 5, 20))}
    assert Callouts("workshop", boxes=boxes).place_name((0, 0, 10)) == "Upper"
    assert Callouts(boxes=boxes).place_name((0, 0, 9)) is None


@pytest.mark.parametrize(
    "point", [(1, 2), (1, 2, 3, 4), (1, float("nan"), 0), (0, 0, float("inf"))]
)
def test_invalid_position(point) -> None:
    with pytest.raises(ValueError, match="coordinates"):
        Callouts().place_name(point)


@pytest.mark.parametrize("boxes", [{"": ((0, 0, 0), (1, 1, 1))}, {"Bad": ((0, 1, 0), (1, 0, 1))}])
def test_invalid_box(boxes) -> None:
    with pytest.raises(ValueError):
        Callouts(boxes=boxes)
