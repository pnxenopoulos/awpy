"""Run a released CatBoost classifier with its training-time feature encoding."""

import json
from collections.abc import Callable
from importlib import import_module
from pathlib import Path

import polars as pl


def scorer(path: Path, expected_classes: set[str]) -> Callable[[pl.DataFrame], pl.DataFrame]:
    try:
        classifier = import_module("catboost").CatBoostClassifier()
    except ImportError as exc:
        raise ImportError("install 'awpy[win-prob]' to use CatBoost round predictions") from exc
    classifier.load_model(str(path))
    schema = json.loads(path.with_name("features.json").read_text(encoding="utf-8"))
    classes = schema["classes"]
    if list(classifier.classes_) != classes or set(classes) != expected_classes:
        raise ValueError(f"CatBoost class order mismatch in {path}")
    inputs = []
    for name in schema["features"]:
        if name in schema["categories"]:
            inputs.extend(
                (pl.col(name) == category)
                .fill_null(False)
                .cast(pl.Float32)
                .alias(f"{name}={category}")
                for category in schema["categories"][name]
            )
        else:
            missing = schema["numeric_missing_value"]
            inputs.append(pl.col(name).cast(pl.Float32).fill_null(missing).fill_nan(missing))
    columns = [expr.meta.output_name() for expr in inputs]
    if columns != classifier.feature_names_ or columns != schema["input_columns"]:
        raise ValueError(f"CatBoost input order mismatch in {path}")

    def score(states: pl.DataFrame) -> pl.DataFrame:
        values = classifier.predict_proba(states.select(inputs).to_numpy(), thread_count=4)
        probabilities = pl.DataFrame(values, schema=classes, orient="row")
        if estimate := schema.get("uncontested_defuse"):
            # The release uses its empirical CT win rate for a safe, uncontested defuse.
            eligible = states.select(
                (pl.col("phase") == "bomb_planted")
                & (pl.col("t_dead") >= 5)
                & (pl.col("t_live_hp") == 0)
                & (pl.col("ct_live_hp") > 0)
                & pl.col("defuse_in_progress")
                & (pl.col("active_defuse_duration") > 0)
                & (pl.col("active_defuse_margin") > 0)
                & (pl.col("bomb_seconds_left") > 0)
            ).to_series()
            probabilities = probabilities.with_columns(
                CT=pl.when(eligible).then(estimate["ct_probability"]).otherwise(pl.col("CT"))
            ).with_columns(T=1 - pl.col("CT"))
        return probabilities

    return score
