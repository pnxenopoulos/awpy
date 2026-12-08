"""Find the in-game or custom place name at a CS2 world position."""

from __future__ import annotations

import json
import math
from collections.abc import Mapping, Sequence
from functools import cached_property
from typing import TypedDict

from awpy import data

_Point = tuple[float, float, float]


class _Hull(TypedDict):
    name: str
    planes: list[tuple[float, float, float, float]]


def _point(values: Sequence[float]) -> _Point:
    if len(values) != 3 or not all(map(math.isfinite, values)):
        raise ValueError("a position must contain three finite coordinates")
    return values[0], values[1], values[2]


class Callouts:
    """Look up place names on one map. Reuse this object for multiple positions.

    Args:
        map_name: CS2 map name, such as ``"de_anubis"``. Omit it to use only custom boxes.
        boxes: Map each custom name to two corners, minimum and maximum, in Hammer units.
            Each corner has X, Y, and Z coordinates. Put the highest-priority box first.
        version: Optional CS2 ClientVersion for the callout file in awpy-data.

    Raises:
        ValueError: A box name is empty, a corner is invalid, or a minimum exceeds its maximum.
    """

    def __init__(
        self,
        map_name: str | None = None,
        *,
        boxes: Mapping[str, tuple[Sequence[float], Sequence[float]]] | None = None,
        version: int | None = None,
    ) -> None:
        self._map_name = map_name
        self._version = version
        self._boxes: list[tuple[str, _Point, _Point]] = []
        for name, (lower, upper) in (boxes or {}).items():
            if not name.strip():
                raise ValueError("a callout box must have a name")
            low, high = _point(lower), _point(upper)
            if any(a > b for a, b in zip(low, high, strict=True)):
                raise ValueError(f"minimum exceeds maximum in callout box {name!r}")
            self._boxes.append((name, low, high))

    @cached_property
    def _hulls(self) -> list[_Hull]:
        if self._map_name is None:
            return []
        path = data.callouts_path(self._version)
        maps = json.loads(path.read_bytes())
        if self._map_name not in maps:
            raise KeyError(f"no callout data for map {self._map_name!r} in {path}")
        return maps[self._map_name]

    def place_name(self, position: Sequence[float]) -> str | None:
        """Return the name of the first volume that contains a world position.

        Args:
            position: X, Y, and Z in Hammer units.

        Returns:
            The first matching custom name, then the first matching in-game name in map order.
            Volume boundaries count as inside. A position outside all volumes returns ``None``.

        Raises:
            ValueError: The position does not contain three finite coordinates.
            FileNotFoundError: The selected awpy-data release has no callout file.
            KeyError: The callout file has no entry for the requested map.
        """
        x, y, z = _point(position)
        for name, low, high in self._boxes:
            if low[0] <= x <= high[0] and low[1] <= y <= high[1] and low[2] <= z <= high[2]:
                return name
        for hull in self._hulls:
            # Source 2 stores face planes as floats. Allow for roundoff on a face.
            if all(nx * x + ny * y + nz * z <= d + 1e-4 for nx, ny, nz, d in hull["planes"]):
                return hull["name"]
        return None
