"""Synthetic rounds and models shared by prediction and plotting tests."""

from collections.abc import Iterable
from pathlib import Path
from typing import cast

import polars as pl
from awpy import Demo, win_prob

CT, T = "counter-terrorist", "terrorist"
#: Enemy kills at ticks 11, 13 (no snapshot), and 17, and a team kill at tick 18.
KILLS = ((11, 1, 2, CT, T), (13, 1, 3, CT, T), (17, 2, 1, T, CT), (18, 2, 3, T, T))


def combat(rows: Iterable[tuple]) -> pl.DataFrame:
    schema = {
        "tick": pl.Int32,
        "attacker_steamid": pl.UInt64,
        "victim_steamid": pl.UInt64,
        "attacker_side": pl.String,
        "victim_side": pl.String,
    }
    return pl.DataFrame(rows, schema=schema, orient="row")


class RoundDemo:
    """One round, live from tick 10 to tick 20, with a plant at tick 15.

    Each tick has one live CT, one live T, and one dead T, except tick 13.
    """

    paths = (Path("match.dem"),)
    tick_rate = 4.0
    header = {"map_name": "de_mirage"}
    rounds = pl.DataFrame({"round_num": [1], "freeze_end_tick": [10], "end_tick": [20]}).cast(
        pl.Int32
    )
    bomb = pl.DataFrame(
        {"tick": [15], "event": ["finish_plant"], "bombsite": ["A"], "x": [0], "y": [0], "z": [0]}
    ).with_columns(pl.col("tick").cast(pl.Int32), steamid=pl.lit(None, pl.UInt64))
    kill_assists = pl.DataFrame(
        schema={
            "tick": pl.Int32,
            "attacker_steamid": pl.UInt64,
            "victim_steamid": pl.UInt64,
            "steamid": pl.UInt64,
            "flash": pl.Boolean,
        }
    )
    blinds = combat([]).with_columns(
        duration=pl.lit(None, pl.Float32),
        **{f"victim_{axis}": pl.lit(None, pl.Float32) for axis in "xyz"},
    )

    def __init__(
        self,
        damages: Iterable[tuple] = (),
        kills: Iterable[tuple] = KILLS,
        reason_name: str | None = None,
    ) -> None:
        self.rounds = self.rounds.with_columns(reason_name=pl.lit(reason_name, pl.String))
        position = {f"victim_{axis}": pl.lit(0.0, pl.Float32) for axis in "xyz"}
        self.damages = combat(damages).with_columns(**position)
        self.kills = combat(kills).with_columns(
            is_trade=False,
            traded_death_tick=pl.lit(None, pl.Int32),
            traded_steamid=pl.lit(None, pl.UInt64),
            **position,
        )

    def seconds_to_tick(self, seconds: float) -> int:
        return round(seconds * self.tick_rate)

    def load(self, *datasets: str) -> None:
        pass

    def _bomb_clocks(self) -> pl.DataFrame:
        return pl.DataFrame(
            {
                "tick": [15, 17, 19],
                "_fuse": [40.0, 40.0, 40.0],
                "active_defuse_duration": [None, 5.0, None],
                "active_defuse_margin": [None, 34.0, None],
            },
            schema_overrides={"tick": pl.Int32},
        )

    def snapshots(self, *, ticks: list[int]) -> pl.DataFrame:
        players = ((CT, 70, 3, 4, 0, "m4a1"), (T, 90, 0, 0, 12, "ak47"), (T, 0, 0, 0, 0, "ak47"))
        return pl.DataFrame(
            [(tick, *player) for tick in ticks if tick != 13 for player in players],
            schema={
                "tick": pl.Int32,
                "side": pl.String,
                "health": pl.Int32,
                "x": pl.Float64,
                "y": pl.Float64,
                "z": pl.Float64,
                "primary_weapon": pl.String,
            },
            orient="row",
        ).with_columns(
            steamid=pl.when(pl.col("side") == CT).then(1).otherwise(2).cast(pl.UInt64),
            pitch=0.0,
            yaw=0.0,
            is_crouched=False,
            is_blinded=False,
            active_weapon=pl.col("primary_weapon"),
            armor=50,
            has_helmet=True,
            has_defuser=True,
            fire_grenades=1,
            smoke_grenades=1,
            he_grenades=1,
            equipment_value=1000,
            flashbangs=2,
            is_defusing=True,
        )


def round_demo(**events) -> Demo:
    return cast(Demo, RoundDemo(**events))


def fake_model(**reasons: float | pl.Expr) -> win_prob.RoundEndModel:
    """A model that gives each reason a constant or a function of ``tick``."""
    return win_prob.RoundEndModel(
        win_prob.DEFAULT_MODEL,
        lambda states: states.select("tick").with_columns(**reasons).drop("tick"),
    )


#: CT win probability is always 0.375.
MODEL = fake_model(bomb_defusal=0.25, ct_eliminated=0.5, t_eliminated=0.125, bomb_exploded=0.125)


def jump_model(t_eliminated: pl.Expr) -> win_prob.RoundEndModel:
    return fake_model(t_eliminated=t_eliminated, ct_eliminated=1 - t_eliminated)
