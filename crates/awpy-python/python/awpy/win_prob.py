"""Predict CS2 round outcomes and calculate Win Probability Added (WPA)."""

import json
import re
from collections.abc import Callable, Sequence
from hashlib import file_digest
from importlib import import_module
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any, Literal, cast
from urllib.parse import quote

import polars as pl

from awpy import _wpa, data
from awpy._awpy import Demo
from awpy._win_prob_features import (
    BASE_FEATURE_COLUMNS,
    FEATURE_COLUMNS,
    features_at,
    recording_for,
)

__all__ = ["DEFAULT_MODEL", "ROUND_END_REASONS", "RoundEndModel", "get_model", "load_model"]

DEFAULT_MODEL = "catboost-round-win/v3.0.0"
_REASON_MODEL = "catboost-round-end/v2.0.0"
#: The round-end reasons that the model predicts.
ROUND_END_REASONS = (
    "bomb_defusal",
    "ct_eliminated",
    "t_eliminated",
    "bomb_exploded",
    "time_ran_out",
)
_CT_REASONS = ("bomb_defusal", "t_eliminated", "time_ran_out")
_T_REASONS = ("ct_eliminated", "bomb_exploded")
_REPO = "pnxenopoulos/cs2-win-prob"
_MODEL_ID = re.compile(
    r"(?:catboost-round-(?:win|end)|kumo-round-end)/v[0-9]+\.[0-9]+\.[0-9]+"
    r"(?:-[0-9A-Za-z]+(?:[.-][0-9A-Za-z]+)*)?"
)
_CONTEXT = "round-end-reason-context.parquet"
_CONTEXT_METADATA = "cs_win_prob.kumo.v1"
_TARGET = "round_end_reason"
_CATEGORICAL = {"map", "phase", "bombsite", _TARGET}
_OUTPUT_SCHEMA = {
    "tick": pl.Int32,
    "round_num": pl.Int32,
    "predicted_round_end_reason": pl.String,
    **dict.fromkeys(ROUND_END_REASONS, pl.Float64),
    "ct_win_probability": pl.Float64,
    "t_win_probability": pl.Float64,
}


def get_model(model: str = DEFAULT_MODEL, *, force: bool = False) -> Path:
    """Download and verify a model and the assets needed for its predictions.

    Args:
        model: Versioned release ID. Defaults to the CatBoost round-win model.
        force: If ``True``, download fresh copies of the assets.

    Returns:
        The path to the CatBoost model or Kumo context in the Awpy cache.

    Raises:
        ValueError: If the ID, manifest, or checksum is not valid.
        FileNotFoundError: If the release or context does not exist.
        OSError: If the download or the cache write fails.
    """
    path = _get_release(model, force)
    if model.startswith("catboost-round-win/"):
        _get_release(_REASON_MODEL, force)
    return path


def _get_release(model: str, force: bool) -> Path:
    if not _MODEL_ID.fullmatch(model):
        raise ValueError(f"expected a model ID such as {DEFAULT_MODEL}")
    files = ("model.cbm", "features.json") if model.startswith("catboost-") else (_CONTEXT,)
    destination = data.AWPY_DATA_DIR / "models" / model
    target = destination / files[0]
    if not force and all((destination / name).is_file() for name in files):
        return target
    tag = f"model/{model}"
    url = f"https://github.com/{_REPO}/releases/download/{quote(tag, safe='')}"
    target.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=target.parent) as temp:
        directory = Path(temp)
        try:
            manifest_file = data._download(
                f"{url}/model-manifest.json", directory / "manifest.json"
            )
            manifest = json.loads(manifest_file.read_text(encoding="utf-8"))
            target_name = "round_winner" if model.startswith("catboost-round-win/") else _TARGET
            expected = {"schema_version": 1, "tag": tag, "target": target_name}
            if not isinstance(manifest, dict) or {k: manifest.get(k) for k in expected} != expected:
                raise ValueError(f"invalid model manifest for {model}")
            assets = manifest.get("assets")
            for name in files:
                checksum = assets.get(name) if isinstance(assets, dict) else None
                if not isinstance(checksum, str) or not re.fullmatch(r"[0-9a-f]{64}", checksum):
                    raise ValueError(f"missing {name} checksum for {model}")
                path = data._download(f"{url}/{name}", directory / name)
                with path.open("rb") as file:
                    if file_digest(file, "sha256").hexdigest() != checksum:
                        raise ValueError(f"{name} checksum mismatch for {model}")
        except FileNotFoundError as exc:
            raise FileNotFoundError(f"model {model} is unavailable from {_REPO}") from exc
        for name in reversed(files):
            (directory / name).replace(destination / name)
    return target


def _load_scorer(model_id: str, device: str | None) -> Callable[[pl.DataFrame], pl.DataFrame]:
    try:
        torch = import_module("torch")
        sdm = import_module("sdm")
        kumo = import_module("sdm.models").KumoTabular
    except ImportError as exc:
        raise ImportError("install 'awpy[win-prob]' to use Kumo round predictions") from exc

    path = get_model(model_id)
    with path.open("rb") as file:
        metadata = pl.read_parquet_metadata(file)
        if _CONTEXT_METADATA not in metadata:
            raise ValueError(f"missing Kumo context settings in {path}")
        settings = json.loads(metadata[_CONTEXT_METADATA])
        file.seek(0)
        context = pl.read_parquet(file)
    required = {*BASE_FEATURE_COLUMNS, _TARGET}
    if settings.get("target", _TARGET) != _TARGET or not required <= set(context.columns):
        raise ValueError(f"incompatible round-end context in {path}")

    features = [name for name in FEATURE_COLUMNS if name in context.columns]
    model_device = torch.device(device or ("cuda" if torch.cuda.is_available() else "cpu"))

    def to_table(frame: pl.DataFrame) -> Any:
        types = {
            name: "categorical" if name in _CATEGORICAL else "numerical" for name in frame.columns
        }
        return sdm.TableTensor.from_arrow(frame.to_arrow(), stypes=types, device=model_device)

    table = to_table(context.select(*features, _TARGET))
    model = kumo(task="classification", size="small", device=model_device)
    model.fit(
        x=table.drop_columns(_TARGET),
        y=table[_TARGET],
        num_estimators=settings["num_estimators"],
        generator=torch.Generator(device=model_device).manual_seed(settings["seed"] % (1 << 64)),
    )

    def score(states: pl.DataFrame) -> pl.DataFrame:
        query = to_table(states.select(features))
        return cast(pl.DataFrame, pl.from_arrow(model.predict(query).to_arrow()))

    return score


class RoundEndModel:
    """A model for round outcomes and player WPA. Use :func:`load_model` to load it."""

    def __init__(
        self,
        model_id: str,
        score: Callable[[pl.DataFrame], pl.DataFrame],
        *,
        postplant: bool = False,
    ) -> None:
        self.model_id = model_id
        self._score = score
        self._postplant = postplant

    def predict(
        self, demo: Demo, *, ticks: int | Sequence[int] | pl.Series, part: int | None = None
    ) -> pl.DataFrame:
        """Calculate the probability of each round-end reason and each side's win probability.

        Args:
            demo: CS2 demo to score.
            ticks: One tick, a sequence of ticks, or a Polars Series. Each tick
                must be between the end of freeze time and the round decision, inclusive.
            part: Recording index, starting at zero. Required for a multipart demo.

        Returns:
            One row per tick in input order. Each row includes ``tick``, ``round_num``,
            and ``predicted_round_end_reason``. Each reason in :data:`ROUND_END_REASONS`
            has a probability column. The side probabilities are ``ct_win_probability``
            and ``t_win_probability``. All probabilities range from 0 to 1.

        Raises:
            ValueError: If a tick is not valid, is not in live play, or has no
                player snapshot.
        """
        recording = recording_for(demo, part)
        requested = [ticks] if isinstance(ticks, int) else list(ticks)
        if any(type(tick) is not int or not 0 <= tick < 2**31 for tick in requested):
            raise ValueError("ticks must be nonnegative 32-bit integers")
        return self._predict(recording, requested)

    def wpa_events(
        self,
        demo: Demo,
        *,
        round_num: int | None = None,
        part: int | None = None,
    ) -> pl.DataFrame:
        """Return player and team WPA shares for combat, bomb events, and clock expiries.

        Args:
            demo: CS2 demo to score.
            round_num: Round number. The default includes all completed rounds.
            part: Recording index, starting at zero. Required for a multipart demo.

        Returns:
            One row per share, with signed ``wpa`` in percentage points.
            The ``event``, ``round_num``, and ``tick`` identify the play.
            Combat rows can include ``attacker_steamid`` and ``victim_steamid``.
            The ``side``, ``steamid``, and ``role`` identify the recipient.
            A null ``steamid`` identifies a team share. The ``category`` gives the WPA component.
            Ordinary kills and hits both contribute to ``damage``. At a standalone plant,
            each identified CT receives an equal ``plant_defender`` share, including dead CTs.
            A completed defuse brings CT win probability to 100%. The CT roster splits the gain
            and the T roster splits the loss. A bomb explosion divides its terminal swing among
            survivors on both sides just before the blast. All three bomb events use ``bomb``.
            A round-winning kill receives the remaining swing, including flash and trade shares.
            On clock expiry, survivors on both sides split the change since the round's last scored
            event, or freeze end if it had none. Its ``related_tick`` gives that baseline.
            For trade recovery, ``related_tick`` gives the earlier death tick.
            For plant support, ``evidence`` and ``related_tick`` identify the supporting action.

        Raises:
            ValueError: The round or recording selection is invalid.

        Notes:
            Events need a score at their baseline tick. Ordinary combat and plants also need
            a prediction on the event tick. Round-deciding events use the known winner.
        """
        return _wpa.events(self, recording_for(demo, part), round_num)

    def wpa(
        self,
        demo: Demo,
        *,
        round_num: int | None = None,
        part: int | None = None,
        method: Literal["attributed", "legacy"] = "attributed",
    ) -> pl.DataFrame:
        """Calculate total WPA and its five components for each player.

        Args:
            demo: CS2 demo to score.
            round_num: Round number. The default includes all completed rounds.
            part: Recording index, starting at zero. Required for a multipart demo.
            method: ``"attributed"`` uses the player shares from :meth:`wpa_events`.
                ``"legacy"`` uses the original attack-only calculation.

        Returns:
            One row per identified player who receives a share, highest total first.
            The columns are ``steamid``, ``wpa``, ``damage_wpa``,
            ``trade_wpa``, ``flash_wpa``, ``bomb_wpa``, and ``clock_wpa``. The five signed
            components sum to ``wpa`` in percentage points. Team shares appear only
            in :meth:`wpa_events`.

        Raises:
            ValueError: The method, round, or recording selection is invalid.
        """
        if method not in ("attributed", "legacy"):
            raise ValueError("method must be 'attributed' or 'legacy'")
        events = _wpa.events(self, recording_for(demo, part), round_num, legacy=method == "legacy")
        return (
            events.filter(pl.col("steamid").is_not_null())
            .group_by("steamid", maintain_order=True)
            .agg(
                pl.col("wpa").sum(),
                *(
                    pl.col("wpa")
                    .filter(pl.col("category") == category)
                    .sum()
                    .alias(f"{category}_wpa")
                    for category in _wpa.CATEGORIES
                ),
            )
            .sort(["wpa", "steamid"], descending=[True, False])
        )

    def _predict(
        self, recording: Demo, ticks: list[int], *, allow_missing: bool = False
    ) -> pl.DataFrame:
        """Score the ticks in input order.

        If ``allow_missing``, omit ticks without a player snapshot. If not, raise
        ``ValueError`` for them.
        """
        if not ticks:
            return pl.DataFrame(schema=_OUTPUT_SCHEMA)
        states = features_at(recording, sorted(set(ticks)), postplant=self._postplant)
        if not allow_missing and (missing := set(ticks) - set(states["tick"])):
            raise ValueError(f"no CT or T player snapshot at tick {min(missing)}")
        if states.is_empty():
            return pl.DataFrame(schema=_OUTPUT_SCHEMA)
        scores = pl.concat([self._score(batch) for batch in states.iter_slices(n_rows=256)])
        if scores.height != states.height or not set(scores.columns) <= {*ROUND_END_REASONS, "CT"}:
            raise ValueError("model returned an unexpected round-end probability table")
        # Kumo omits the reasons that are not in the context.
        reasons = scores.select(
            pl.col(name).cast(pl.Float64) if name in scores.columns else pl.lit(0.0).alias(name)
            for name in ROUND_END_REASONS
        )
        predictions = (
            states.select("tick", "round_num")
            .hstack(reasons)
            .with_columns(
                predicted_round_end_reason=pl.concat_list(ROUND_END_REASONS)
                .list.arg_max()
                .replace_strict(dict(enumerate(ROUND_END_REASONS)), return_dtype=pl.String),
                ct_win_probability=scores["CT"]
                if "CT" in scores
                else pl.sum_horizontal(_CT_REASONS),
                t_win_probability=1 - scores["CT"]
                if "CT" in scores
                else pl.sum_horizontal(_T_REASONS),
            )
        )
        return (
            pl.DataFrame({"tick": ticks}, schema={"tick": pl.Int32})
            .join(predictions, on="tick", maintain_order="left")
            .select(*_OUTPUT_SCHEMA)
        )


def load_model(model: str = DEFAULT_MODEL, *, device: str | None = None) -> RoundEndModel:
    """Load a versioned model, downloading missing assets to the Awpy cache.

    Args:
        model: Model ID. The default is ``catboost-round-win/v3.0.0``.
        device: CatBoost uses CPU. Kumo accepts a PyTorch device and defaults to CUDA
            when available.

    Returns:
        A model that is ready to score ticks. Reuse this model for subsequent queries.

    Raises:
        ImportError: If the ``awpy[win-prob]`` dependencies are not installed.

    Notes:
        Kumo downloads its pretrained checkpoint if the Hugging Face cache does not contain it.
    """
    if not _MODEL_ID.fullmatch(model):
        raise ValueError(f"expected a model ID such as {DEFAULT_MODEL}")
    if model.startswith("kumo-"):
        return RoundEndModel(model, _load_scorer(model, device))
    if device not in (None, "cpu"):
        raise ValueError("CatBoost predictions require device='cpu'")

    from awpy._win_prob_catboost import scorer

    if model.startswith("catboost-round-end/"):
        return RoundEndModel(
            model, scorer(get_model(model), set(ROUND_END_REASONS)), postplant=True
        )
    win_score = scorer(_get_release(model, False), {"T", "CT"})
    reason_score = scorer(_get_release(_REASON_MODEL, False), set(ROUND_END_REASONS))

    def score(states: pl.DataFrame) -> pl.DataFrame:
        teams = win_score(states)
        # Keep the reason mix conditional on each winner and the v3 side probabilities.
        return (
            reason_score(states)
            .hstack(teams)
            .select(
                "CT",
                *(
                    pl.col(r) / pl.sum_horizontal(reasons) * pl.col(side)
                    for side, reasons in (("CT", _CT_REASONS), ("T", _T_REASONS))
                    for r in reasons
                ),
            )
        )

    return RoundEndModel(model, score, postplant=True)
