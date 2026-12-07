"""Encounter radar GIFs."""

from unittest.mock import Mock

import polars as pl
import pytest
from awpy import plot
from awpy.plot.encounters import _frame_times, _save
from PIL import Image


def test_encounter_gif_writes_a_replay_by_id(radar_cache, encounter_demo, monkeypatch, tmp_path):
    monkeypatch.chdir(tmp_path)
    plot.encounter_gif(encounter_demo, 1)
    with Image.open("encounter-1.gif") as gif:
        assert gif.is_animated and gif.info["loop"] == 0


def test_encounter_gif_uses_the_selected_part(
    radar_cache, encounter_demo, encounter_tables, tmp_path
):
    multipart = Mock(parts=(None, encounter_demo), paths=("a.dem", "b.dem"))
    tables = tuple(frame.with_columns(part=pl.lit(1)) for frame in encounter_tables)
    path = tmp_path / "part-1.gif"
    assert plot.encounter_gif(multipart, 1, path, encounters=tables, speed=2) == path


def test_encounter_gif_single_tick(radar_cache, encounter_demo, encounter_tables, tmp_path):
    fights, players = encounter_tables
    single = fights.with_columns(
        start_tick=pl.lit(10), end_tick=pl.lit(10), inferred_shots=pl.lit(1)
    )
    path = plot.encounter_gif(encounter_demo, 1, tmp_path / "one.gif", encounters=(single, players))
    with Image.open(path) as gif:
        assert (gif.n_frames, gif.info["duration"]) == (1, 1100)


def test_encounter_frame_times_include_contact_and_boundaries():
    ticks, _ = _frame_times(8, 13, 24, 64, 2, [17], [{"start_tick": 10, "end_tick": 11}])
    assert ticks == [8, 10, 11, 13, 17, 19, 24]


@pytest.mark.parametrize(
    ("encounter_id", "speed", "error"),
    [(10, 1, "ID 10"), (0, 1, "positive integer"), (1, 0, "speed"), (1, float("nan"), "speed")],
)
def test_encounter_gif_rejects_invalid_requests(
    encounter_demo, encounter_tables, encounter_id, speed, error
):
    with pytest.raises(ValueError, match=error):
        plot.encounter_gif(encounter_demo, encounter_id, encounters=encounter_tables, speed=speed)


def test_failed_gif_encode_preserves_existing_file(monkeypatch, tmp_path):
    output = tmp_path / "existing.gif"
    output.write_bytes(b"existing")
    monkeypatch.setattr(Image.Image, "save", Mock(side_effect=OSError("encode failed")))
    with pytest.raises(OSError, match="encode failed"):
        _save([Image.new("RGB", (1, 1))], [100], output)
    assert output.read_bytes() == b"existing"
