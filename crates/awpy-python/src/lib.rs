//! Python bindings for the Awpy Counter-Strike 2 demo parser.
//!
//! Exposes a `Demo` class that returns demo metadata as a dict and game
//! events / per-tick entity state as Polars `DataFrame`s.

include!(concat!(env!("OUT_DIR"), "/stub_docs.rs"));

mod snapshot_columns;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use polars::prelude::*;
use pyo3::buffer::PyBuffer;
use pyo3::exceptions::{
    PyAttributeError, PyFileNotFoundError, PyKeyError, PyRuntimeError, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{
    PyByteArray, PyBytes, PyDict, PyIterator, PyList, PyMemoryView, PyString, PyTuple,
};
use pyo3_polars::{PyDataFrame, PySeries};
use rayon::iter::{
    IndexedParallelIterator, IntoParallelIterator, ParallelExtend, ParallelIterator,
};
use rayon::slice::{ParallelSlice, ParallelSliceMut};
use rustc_hash::FxHashMap;
use snapshot_columns::SnapshotColumns;

use awpy::datasets::{
    DatasetSelection, EventDatasetSelection, EventDatasets, MatchEconomy, PlayerStatsInputs,
    ProjectileSelection, Projectiles,
};
use awpy::geometry::VisibilityMesh;
use awpy::lazy::LazyCache;
use awpy::map_control::{
    Observer, Occluder, Params as McParams, Team, raycast_control, reachability_control,
    vision_control,
};
use awpy::nav::{IndexedNav, Nav, PathWeight};
use awpy::{
    Blind, BombEvent, ChatMessage, Context, Damage, Entity, EntityContainer, EntityId, FieldValue,
    Fire, GameEvent, Grenade, ItemEvent, Kill, Parser, Player, PlayerStats, Round, RoundEconomy,
    Serializer, Shot, Smoke, cell_to_world,
};

pyo3::create_exception!(_awpy, InvalidDemoError, pyo3::exceptions::PyException);

/// Event name(s) for `Demo.snapshots(events=...)`: a single name or a list of
/// names. `One(String)` is tried first so a bare `str` is taken whole rather
/// than as a sequence of one-character strings.
#[derive(Clone, FromPyObject)]
enum EventNames {
    One(String),
    Many(Vec<String>),
}

impl EventNames {
    fn into_vec(self) -> Vec<String> {
        match self {
            EventNames::One(name) => vec![name],
            EventNames::Many(names) => names,
        }
    }
}

/// Tick(s) for `Demo.snapshots(ticks=...)`: a single tick or a list.
#[derive(Clone, FromPyObject)]
enum TicksArg {
    One(i32),
    Many(Vec<i32>),
}

impl TicksArg {
    fn into_vec(self) -> Vec<i32> {
        match self {
            TicksArg::One(t) => vec![t],
            TicksArg::Many(ts) => ts,
        }
    }
}

/// Player classes surfaced by [`Demo::ticks`] when `players_only=True`.
const PLAYER_CLASSES: [&str; 2] = ["CCSPlayerPawn", "CCSPlayerController"];

#[derive(Clone, Copy, Default)]
struct LoadRequest {
    tables: DatasetSelection,
    stats: bool,
    kill_assists: bool,
}

/// Keep public dataset order, getter dispatch, and decode requests together.
macro_rules! datasets {
    ($($name:ident $( : $($group:ident).+ )?),+ $(,)?) => {
        const VALID_DATASETS: &[&str] = &[$(stringify!($name)),+];

        fn dataset_selection(names: &[String]) -> PyResult<LoadRequest> {
            let mut request = LoadRequest::default();
            for name in names {
                match name.as_str() {
                    $(stringify!($name) => request.$($($group.)+)?$name = true,)+
                    _ => return Err(PyValueError::new_err(format!(
                        "unknown dataset {name:?}; valid datasets: {VALID_DATASETS:?}"
                    ))),
                }
            }
            Ok(request)
        }

        impl Demo {
            fn dataset(&self, py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
                match name {
                    $(stringify!($name) => self.$name(py),)+
                    "stats_with_knife_rounds" => self.player_stats(py, true),
                    _ => unreachable!("dataset names validated above"),
                }
            }
        }
    };
}

datasets! {
    rounds: tables, kills: tables.events, damages: tables.events, bomb: tables.events,
    grenades: tables.projectiles, fires: tables.projectiles, smokes: tables.projectiles,
    shots: tables.events, kill_assists, stats, players: tables, round_economy: tables,
    chat: tables, blinds: tables.events, item_events: tables,
}

/// Build a `DataFrame` from columns, inferring the row count from the first
/// column (polars 0.53's `DataFrame::new` requires an explicit height).
fn df_from_columns(columns: Vec<Column>) -> PolarsResult<DataFrame> {
    let height = columns.first().map_or(0, Column::len);
    DataFrame::new(height, columns)
}

/// Build a nullable `UInt64` column without type inference.
///
/// The data type stays `UInt64` when the input is empty or all null.
fn nullable_u64_column(name: &str, values: impl Iterator<Item = Option<u64>>) -> Column {
    UInt64Chunked::from_iter_options(name.into(), values).into_column()
}

/// Per-dataset caches. `ensure` decodes every missing requested dataset in one
/// shared pass.
macro_rules! dataset_cache {
    ($cache:ident: $selection:ident => $datasets:ident via $parse:ident {
        $($field:ident: $row:ty),+ $(,)?
    }) => {
        #[derive(Default)]
        struct $cache {
            init: Mutex<()>,
            $($field: OnceLock<Vec<$row>>,)+
        }

        impl $cache {
            fn missing(&self, requested: $selection) -> $selection {
                $selection {
                    $($field: requested.$field && self.$field.get().is_none(),)+
                }
            }

            fn store(&self, missing: $selection, rows: $datasets) {
                $(if missing.$field {
                    let _ = self.$field.set(rows.$field);
                })+
            }

            fn ensure(&self, parser: &Parser, requested: $selection) -> awpy::Result<()> {
                let _guard = self.init.lock().unwrap_or_else(PoisonError::into_inner);
                let missing = self.missing(requested);
                if missing != $selection::default() {
                    self.store(missing,parser.$parse(missing)?);
                }
                Ok(())
            }
        }
    };
}

dataset_cache!(EventDatasetCache: EventDatasetSelection => EventDatasets via event_datasets_selected {
    kills: Kill,
    damages: Damage,
    bomb: BombEvent,
    blinds: Blind,
    shots: Shot,
});

dataset_cache!(ProjectileCache: ProjectileSelection => Projectiles via projectiles_selected {
    grenades: Grenade,
    fires: Fire,
    smokes: Smoke,
});

/// Cached enriched event datasets consumed by the stats aggregator.
type StatsEventParts<'a> = (&'a [Kill], &'a [Damage], &'a [Blind], &'a [Shot]);

impl EventDatasetCache {
    fn stats_parts(&self) -> Option<StatsEventParts<'_>> {
        Some((
            self.kills.get()?.as_slice(),
            self.damages.get()?.as_slice(),
            self.blinds.get()?.as_slice(),
            self.shots.get()?.as_slice(),
        ))
    }
}

/// [`Demo::event_frame`] for the event dataset named by `$field`.
macro_rules! event_frame {
    ($demo:ident, $py:ident, $field:ident) => {
        $demo.event_frame(
            $py,
            stringify!($field),
            |cache| &cache.$field,
            |inputs| {
                let full = inputs.full_datasets().$field;
                full.then(|| inputs.event_datasets().$field.as_slice())
            },
        )
    };
}

fn to_py_err(e: awpy::Error) -> PyErr {
    match e {
        awpy::Error::Io(io_err) => PyErr::from(io_err),
        other => InvalidDemoError::new_err(format!("{other}")),
    }
}

fn ticking_bomb_clock(ctx: &Context) -> Option<(f32, Option<f32>, Option<f32>)> {
    let serializer = ctx.serializers().get("CPlantedC4")?;
    let key = |name| serializer.resolve_field_key(name);
    let bomb = ctx
        .entities()
        .iter()
        .map(|(_, entity)| entity)
        .find(|entity| {
            entity.active
                && entity.class_name.as_ref() == "CPlantedC4"
                && entity.get_bool(key("m_bBombTicking"))
        })?;
    let seconds = |name| {
        let field = key(name);
        bomb.field_value(field)?;
        let value = bomb.get_f32(field);
        (value.is_finite() && value > 0.0).then_some(value)
    };
    let fuse = seconds("m_flTimerLength")?;
    if !bomb.get_bool(key("m_bBeingDefused")) {
        return Some((fuse, None, None));
    }
    let margin = seconds("m_flC4Blow")
        .zip(seconds("m_flDefuseCountDown"))
        .map(|(blow, defuse)| blow - defuse);
    Some((fuse, seconds("m_flDefuseLength"), margin))
}

#[doc = stub_doc!("Demo")]
#[pyclass(weakref)]
struct Demo {
    recording: Arc<Recording>,
    // Empty for a single file. Multipart sources share their parsed inputs
    // with the first recording, but keep their own DataFrame caches.
    parts: Vec<Py<Demo>>,
    events_cache: OnceLock<Py<Events>>,
    frames_cache: Mutex<HashMap<&'static str, Py<PyAny>>>,
    // Only an explicit load request retains a sampled frame. Bound it to one stride.
    sampled: Mutex<Option<(i32, DataFrame)>>,
}

struct Recording {
    parser: Parser,
    path: PathBuf,
    convars_cache: LazyCache<Vec<(String, String)>>,
    event_datasets_cache: EventDatasetCache,
    player_stats_inputs_cache: LazyCache<PlayerStatsInputs>,
    projectiles_cache: ProjectileCache,
    rounds_cache: LazyCache<Vec<Round>>,
    players_cache: LazyCache<Vec<Player>>,
}

#[pymethods]
impl Demo {
    #[new]
    #[pyo3(text_signature = "(path)")]
    #[doc = stub_doc!("Demo.__init__")]
    fn new(py: Python<'_>, path: &Bound<'_, PyAny>) -> PyResult<Self> {
        let path_type = py.import("pathlib")?.getattr("Path")?;
        let paths = if path.is_instance_of::<PyString>() || path.hasattr("__fspath__")? {
            vec![path_type.call1((path,))?]
        } else if !path.is_instance_of::<PyBytes>()
            && !path.is_instance_of::<PyByteArray>()
            && path.is_instance(&py.import("collections.abc")?.getattr("Sequence")?)?
        {
            path.try_iter()?
                .map(|item| path_type.call1((item?,)))
                .collect::<PyResult<Vec<_>>>()?
        } else {
            return Err(PyTypeError::new_err("pass a path or a sequence of paths"));
        };
        if paths.is_empty() {
            return Err(PyValueError::new_err("pass at least one demo path"));
        }
        let mut seen = HashSet::new();
        for path in &paths {
            let resolved: PathBuf = path.call_method0("resolve")?.extract()?;
            if !seen.insert(resolved) {
                return Err(PyValueError::new_err("demo paths must not repeat"));
            }
        }
        let mut sources = paths
            .into_iter()
            .map(|path| Self::open(path.extract()?))
            .collect::<PyResult<Vec<_>>>()?;
        let mut demo = sources.remove(0);
        if !sources.is_empty() {
            let recording = Arc::clone(&demo.recording);
            let parts = std::iter::once(demo)
                .chain(sources)
                .map(|part| Py::new(py, part))
                .collect::<PyResult<_>>()?;
            demo = Self::from_recording(recording);
            demo.parts = parts;
            demo.validate_parts(py)?;
        }
        Ok(demo)
    }

    #[doc = stub_doc!("Demo.paths")]
    #[getter]
    fn paths<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        let paths = if self.parts.is_empty() {
            vec![self.path(py)?]
        } else {
            self.parts
                .iter()
                .map(|part| part.borrow(py).path(py))
                .collect::<PyResult<_>>()?
        };
        PyTuple::new(py, paths)
    }

    /// The single source path. For multipart recordings, use ``paths``.
    #[getter]
    fn path<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        if !self.parts.is_empty() {
            return Err(PyValueError::new_err(
                "multipart demos have multiple paths; use paths",
            ));
        }
        py.import("pathlib")?
            .getattr("Path")?
            .call1((&self.recording.path,))
    }

    #[doc = stub_doc!("Demo.parts")]
    #[getter]
    fn parts(slf: PyRef<'_, Self>) -> PyResult<Bound<'_, PyTuple>> {
        let py = slf.py();
        if slf.parts.is_empty() {
            PyTuple::new(py, [slf.into_pyobject(py)?])
        } else {
            PyTuple::new(py, slf.parts.iter().map(|part| part.bind(py)))
        }
    }

    #[doc = stub_doc!("Demo.headers")]
    #[getter]
    fn headers<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        let headers = if self.parts.is_empty() {
            vec![self.header(py)?]
        } else {
            self.parts
                .iter()
                .map(|part| part.borrow(py).header(py))
                .collect::<PyResult<_>>()?
        };
        PyTuple::new(py, headers)
    }

    #[doc = stub_doc!("Demo.__repr__")]
    fn __repr__(&self) -> String {
        if self.parts.is_empty() {
            format!("Demo(path={:?})", self.recording.path)
        } else {
            format!("Demo(parts={})", self.parts.len())
        }
    }

    #[doc = stub_doc!("Demo.available_datasets")]
    #[staticmethod]
    fn available_datasets() -> Vec<&'static str> {
        VALID_DATASETS.to_vec()
    }

    #[doc = stub_doc!("Demo.load")]
    #[pyo3(signature = (*datasets, snapshot_every=None))]
    fn load(
        &self,
        py: Python<'_>,
        datasets: Vec<String>,
        snapshot_every: Option<i32>,
    ) -> PyResult<()> {
        let mut request = dataset_selection(&datasets)?;
        if snapshot_every.is_some_and(|step| step < 1) {
            return Err(PyValueError::new_err("snapshot_every must be >= 1 tick"));
        }
        request.tables.snapshot_every = snapshot_every;
        if self.parts.is_empty() {
            self.prepare_load(py, request, None)?;
        } else {
            self.prepare_parts(py, request)?;
        }
        for name in datasets {
            self.dataset(py, &name)?;
        }
        Ok(())
    }

    #[doc = stub_doc!("Demo.header")]
    #[getter]
    fn header<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let header = self.recording.parser.file_header().map_err(to_py_err)?;
        let dict = PyDict::new(py);
        dict.set_item("map_name", header.map_name)?;
        dict.set_item("server_name", header.server_name)?;
        dict.set_item("client_name", header.client_name)?;
        dict.set_item("build_num", header.build_num)?;
        dict.set_item("demo_version_name", header.demo_version_name)?;
        dict.set_item("game_directory", header.game_directory)?;

        if self.parts.is_empty()
            && let Ok(info) = self.recording.parser.file_info()
        {
            dict.set_item("playback_ticks", info.playback_ticks)?;
            dict.set_item("playback_frames", info.playback_frames)?;
            dict.set_item("playback_time", info.playback_time)?;
        }
        Ok(dict)
    }

    #[doc = stub_doc!("Demo.tick_rate")]
    #[getter]
    fn tick_rate(&self) -> f32 {
        self.recording.parser.tickrate()
    }

    /// C4 clock changes used by post-plant win probability features.
    fn _bomb_clocks(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.cached_frame(py, "_bomb_clocks", || {
            let mut ticks = Vec::new();
            let mut fuses = Vec::new();
            let mut lengths = Vec::new();
            let mut margins = Vec::new();
            let mut previous = None;
            self.recording
                .parser
                .run_to_end_filtered(&HashSet::from(["CPlantedC4"]), |ctx| {
                    let current = ticking_bomb_clock(ctx);
                    if current != previous {
                        let (fuse, length, margin) =
                            current.map(|(f, l, m)| (Some(f), l, m)).unwrap_or_default();
                        ticks.push(ctx.tick());
                        fuses.push(fuse);
                        lengths.push(length);
                        margins.push(margin);
                        previous = current;
                    }
                })
                .map_err(to_py_err)?;
            df_from_columns(vec![
                Column::new("tick".into(), ticks),
                Column::new("_fuse".into(), fuses),
                Column::new("active_defuse_duration".into(), lengths),
                Column::new("active_defuse_margin".into(), margins),
            ])
            .map_err(polars_err)
        })
    }

    #[doc = stub_doc!("Demo.tick_to_seconds")]
    fn tick_to_seconds(&self, tick: i32) -> f64 {
        f64::from(tick) / f64::from(self.recording.parser.tickrate())
    }

    #[doc = stub_doc!("Demo.seconds_to_tick")]
    fn seconds_to_tick(&self, seconds: f64) -> PyResult<i32> {
        let tick = (seconds * f64::from(self.recording.parser.tickrate())).round();
        if !tick.is_finite() || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&tick) {
            return Err(PyValueError::new_err(
                "seconds must convert to a finite 32-bit demo tick",
            ));
        }
        Ok(tick as i32)
    }

    #[doc = stub_doc!("Demo.events")]
    #[getter]
    fn events(&self, py: Python<'_>) -> PyResult<Py<Events>> {
        if let Some(cached) = self.events_cache.get() {
            return Ok(cached.clone_ref(py));
        }
        let events = if self.parts.is_empty() {
            vec![
                py.detach(|| self.recording.parser.events_shared())
                    .map_err(to_py_err)?,
            ]
        } else {
            self.parts
                .iter()
                .map(|part| {
                    let part = part.borrow(py);
                    let parser = &part.recording.parser;
                    py.detach(|| parser.events_shared()).map_err(to_py_err)
                })
                .collect::<PyResult<_>>()?
        };
        let mut groups: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
        for (part, stream) in events.iter().enumerate() {
            for (index, event) in stream.iter().enumerate() {
                if let Some(group) = groups.get_mut(&event.name) {
                    group.push((part, index));
                } else {
                    groups.insert(event.name.clone(), vec![(part, index)]);
                }
            }
        }
        let obj = Py::new(
            py,
            Events {
                events,
                groups,
                frames: Mutex::new(HashMap::new()),
            },
        )?;
        let _ = self.events_cache.set(obj.clone_ref(py));
        Ok(self
            .events_cache
            .get()
            .expect("events object cache populated")
            .clone_ref(py))
    }

    #[doc = stub_doc!("Demo.ticks")]
    #[pyo3(signature = (props=None, players_only=true, *, part=None))]
    #[pyo3(text_signature = "($self, props=None, players_only=True, *, part=None)")]
    fn ticks(
        &self,
        py: Python<'_>,
        props: Option<Vec<String>>,
        players_only: bool,
        part: Option<i64>,
    ) -> PyResult<PyDataFrame> {
        if !self.parts.is_empty() || part.is_some() {
            return self.query_parts(py, part, |source| {
                source.ticks(py, props.clone(), players_only, None)
            });
        }
        py.detach(move || {
            let props = props.unwrap_or_else(default_tick_props);
            if players_only {
                return self.ticks_by_player(&props);
            }
            let mut ticks: Vec<i64> = Vec::new();
            let mut entity_ids: Vec<i64> = Vec::new();
            let mut entity_serials: Vec<u32> = Vec::new();
            let mut classes: Vec<String> = Vec::new();
            let mut prop_cols: Vec<TickColumn> =
                (0..props.len()).map(|_| TickColumn::new()).collect();

            // Cache field keys by class ID. This avoids a string allocation for
            // each entity lookup.
            let mut key_cache: HashMap<i32, Vec<Option<u64>>> = HashMap::new();
            let parser = &self.recording.parser;
            let serializers = parser.parse_send_tables().map_err(to_py_err)?;
            let selection = parser
                .tick_property_filter(
                    serializers
                        .iter()
                        .map(|(name, _)| (name, props.clone()))
                        .collect(),
                )
                .map_err(to_py_err)?;

            // `players_only=False`: dump every entity separately (the merged
            // one-row-per-player path returned earlier).
            parser
                .run_to_end_with_properties(selection.as_ref(), |ctx| {
                    for (_, entity) in ctx.entities().iter() {
                        if !entity.active {
                            continue;
                        }
                        let Some(serializer) = ctx.serializers().get(&entity.class_name) else {
                            continue;
                        };
                        let keys = key_cache
                            .entry(entity.class_id)
                            .or_insert_with(|| resolve_keys(serializer, &props));

                        ticks.push(i64::from(ctx.tick()));
                        entity_ids.push(i64::from(entity.index));
                        entity_serials.push(entity.serial);
                        classes.push(entity.class_name.to_string());
                        for (i, key) in keys.iter().enumerate() {
                            prop_cols[i].push(read_field(entity, *key));
                        }
                    }
                })
                .map_err(to_py_err)?;

            let mut columns: Vec<Column> = vec![
                Column::new("tick".into(), ticks),
                Column::new("entity_id".into(), entity_ids),
                Column::new("entity_serial".into(), entity_serials),
                Column::new("class_name".into(), classes),
            ];
            for (prop, col) in props.iter().zip(prop_cols) {
                columns.push(col.into_column(prop.as_str()));
            }
            let df = df_from_columns(columns).map_err(polars_err)?;
            Ok(PyDataFrame(df))
        })
    }

    #[doc = stub_doc!("Demo.rounds")]
    #[getter]
    fn rounds(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let rounds = self.parsed_rounds(py)?;
        self.cached_frame(py, "rounds", move || {
            Rows::frame(rounds).map_err(polars_err)
        })
    }

    #[doc = stub_doc!("Demo.encounters")]
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (*, scale="skirmish", max_gap_seconds=1.5, aim_tolerance_degrees=None,
        skirmish_gap_seconds=4.0, skirmish_radius=650.0, skirmish_max_height=128.0,
        episode_gap_seconds=8.0, episode_radius=800.0, episode_max_height=128.0))]
    fn encounters(
        slf: PyRef<'_, Self>,
        scale: &str,
        max_gap_seconds: f64,
        aim_tolerance_degrees: Option<f64>,
        skirmish_gap_seconds: f64,
        skirmish_radius: f64,
        skirmish_max_height: f64,
        episode_gap_seconds: f64,
        episode_radius: f64,
        episode_max_height: f64,
    ) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        let options = PyDict::new(py);
        options.set_item("scale", scale)?;
        options.set_item("max_gap_seconds", max_gap_seconds)?;
        options.set_item("aim_tolerance_degrees", aim_tolerance_degrees)?;
        options.set_item("skirmish_gap_seconds", skirmish_gap_seconds)?;
        options.set_item("skirmish_radius", skirmish_radius)?;
        options.set_item("skirmish_max_height", skirmish_max_height)?;
        options.set_item("episode_gap_seconds", episode_gap_seconds)?;
        options.set_item("episode_radius", episode_radius)?;
        options.set_item("episode_max_height", episode_max_height)?;
        Ok(py
            .import("awpy.encounters")?
            .getattr("find")?
            .call((slf,), Some(&options))?
            .unbind())
    }

    #[doc = stub_doc!("Demo.kills")]
    #[getter]
    fn kills(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        event_frame!(self, py, kills)
    }

    #[doc = stub_doc!("Demo.kill_assists")]
    #[getter]
    fn kill_assists(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let cache = &self.recording.event_datasets_cache;
        let (kills, blinds) = if let Some(pair) = cache.kills.get().zip(cache.blinds.get()) {
            pair
        } else {
            let events = self.parsed_player_stats_inputs(py)?.event_datasets();
            (&events.kills, &events.blinds)
        };
        let rounds = self.parsed_rounds(py)?;
        let rate = self.tick_rate();
        self.cached_frame(py, "kill_assists", || {
            let resolved = awpy::stats::kill_assists(kills, blinds, rounds, rate);
            let rows: Vec<_> = kills
                .iter()
                .zip(resolved)
                .flat_map(|(k, assisters)| {
                    assisters
                        .into_iter()
                        .map(move |(steamid, (_, flash))| KillAssist {
                            tick: k.tick,
                            attacker_steamid: k.attacker_steamid,
                            victim_steamid: k.victim_steamid,
                            steamid,
                            flash,
                        })
                })
                .collect();
            Rows::frame(&rows).map_err(polars_err)
        })
    }

    #[doc = stub_doc!("Demo.damages")]
    #[getter]
    fn damages(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        event_frame!(self, py, damages)
    }

    #[doc = stub_doc!("Demo.bomb")]
    #[getter]
    fn bomb(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        event_frame!(self, py, bomb)
    }

    #[doc = stub_doc!("Demo.grenades")]
    #[getter]
    fn grenades(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.projectile_frame(py, "grenades", |cache| &cache.grenades)
    }

    #[doc = stub_doc!("Demo.fires")]
    #[getter]
    fn fires(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.projectile_frame(py, "fires", |cache| &cache.fires)
    }

    #[doc = stub_doc!("Demo.smokes")]
    #[getter]
    fn smokes(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.projectile_frame(py, "smokes", |cache| &cache.smokes)
    }

    #[doc = stub_doc!("Demo.shots")]
    #[getter]
    fn shots(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        event_frame!(self, py, shots)
    }

    #[doc = stub_doc!("Demo.stats")]
    #[getter]
    fn stats(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.player_stats(py, false)
    }

    #[doc = stub_doc!("Demo.player_stats")]
    #[pyo3(signature = (include_knife_rounds=false))]
    #[pyo3(text_signature = "($self, include_knife_rounds=False)")]
    fn player_stats(&self, py: Python<'_>, include_knife_rounds: bool) -> PyResult<Py<PyAny>> {
        let key = if include_knife_rounds {
            "stats_with_knife_rounds"
        } else {
            "stats"
        };
        let (kills, damages, blinds, shots) = self.stats_event_parts(py)?;
        let rounds = self.parsed_rounds(py)?;
        self.cached_frame(py, key, move || {
            let stats = self.recording.parser.player_stats_from_parts(
                kills,
                damages,
                blinds,
                shots,
                rounds,
                !include_knife_rounds,
            );
            Rows::frame(&stats).map_err(polars_err)
        })
    }

    #[doc = stub_doc!("Demo.players")]
    #[getter]
    fn players(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let players = self.parsed_players(py)?;
        self.cached_frame(py, "players", move || {
            Rows::frame(players).map_err(polars_err)
        })
    }

    #[doc = stub_doc!("Demo.round_economy")]
    #[getter]
    fn round_economy(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        if !self.parts.is_empty() && !self.has_frame("round_economy") {
            let mut request = LoadRequest::default();
            request.tables.round_economy = true;
            self.prepare_parts(py, request)?;
        }
        self.cached_frame(py, "round_economy", || {
            let econ = self.recording.parser.round_economy().map_err(to_py_err)?;
            Rows::frame(&econ).map_err(polars_err)
        })
    }

    #[doc = stub_doc!("Demo.chat")]
    #[getter]
    fn chat(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.cached_frame(py, "chat", || {
            let chat = self.recording.parser.chat().map_err(to_py_err)?;
            Rows::frame(&chat).map_err(polars_err)
        })
    }

    #[doc = stub_doc!("Demo.blinds")]
    #[getter]
    fn blinds(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        event_frame!(self, py, blinds)
    }

    #[doc = stub_doc!("Demo.item_events")]
    #[getter]
    fn item_events(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.cached_frame(py, "item_events", || {
            let items = self.recording.parser.item_events().map_err(to_py_err)?;
            Rows::frame(&items).map_err(polars_err)
        })
    }

    #[doc = stub_doc!("Demo.convars")]
    #[getter]
    fn convars<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let convars = py
            .detach(|| {
                self.recording
                    .convars_cache
                    .get_or_try_init(|| self.recording.parser.convars())
            })
            .map_err(to_py_err)?;
        let dict = PyDict::new(py);
        for (name, value) in convars {
            dict.set_item(name, value)?;
        }
        for part in self.parts.iter().skip(1) {
            dict.call_method1("update", (part.borrow(py).convars(py)?,))?;
        }
        Ok(dict)
    }

    #[doc = stub_doc!("Demo.snapshots")]
    #[pyo3(signature = (*, ticks=None, every=None, seconds=None, events=None, start_tick=None, end_tick=None, part=None))]
    #[pyo3(
        text_signature = "($self, *, ticks=None, every=None, seconds=None, events=None, start_tick=None, end_tick=None, part=None)"
    )]
    #[allow(clippy::too_many_arguments)]
    fn snapshots(
        &self,
        py: Python<'_>,
        ticks: Option<TicksArg>,
        every: Option<i32>,
        seconds: Option<f32>,
        events: Option<EventNames>,
        start_tick: Option<i32>,
        end_tick: Option<i32>,
        part: Option<i64>,
    ) -> PyResult<PyDataFrame> {
        if !self.parts.is_empty() || part.is_some() {
            if !self.parts.is_empty()
                && part.is_none()
                && (ticks.is_some() || start_tick.is_some() || end_tick.is_some())
            {
                return Err(PyValueError::new_err(
                    "select part when querying local ticks in a multipart demo",
                ));
            }
            return self.query_parts(py, part, |source| {
                source.snapshots(
                    py,
                    ticks.clone(),
                    every,
                    seconds,
                    events.clone(),
                    start_tick,
                    end_tick,
                    None,
                )
            });
        }
        if every.is_some() && seconds.is_some() {
            return Err(PyValueError::new_err(
                "pass either `every` or `seconds`, not both",
            ));
        }
        let mut explicit = ticks.map(TicksArg::into_vec).unwrap_or_default();
        let has_window = start_tick.is_some() || end_tick.is_some();

        // A single tick with no other selector seeks directly (fast path).
        if explicit.len() == 1
            && every.is_none()
            && seconds.is_none()
            && events.is_none()
            && !has_window
        {
            return py.detach(|| {
                let states = self
                    .recording
                    .parser
                    .snapshot(explicit[0])
                    .map_err(to_py_err)?;
                Ok(PyDataFrame(
                    states
                        .into_iter()
                        .collect::<SnapshotColumns>()
                        .into_frame()
                        .map_err(polars_err)?,
                ))
            });
        }

        // A small explicit query needs only a few keyframe seeks.
        if (2..=4).contains(&explicit.len())
            && every.is_none()
            && seconds.is_none()
            && events.is_none()
            && !has_window
        {
            return py.detach(|| {
                explicit.sort_unstable();
                explicit.dedup();
                let mut columns = SnapshotColumns::default();
                for tick in explicit {
                    let states = self.recording.parser.snapshot(tick).map_err(to_py_err)?;
                    // A seek can stop at a nearby tick. A list selects exact ticks.
                    columns.extend(states.into_iter().filter(|state| state.tick == tick));
                }
                Ok(PyDataFrame(columns.into_frame().map_err(polars_err)?))
            });
        }

        let stride: Option<i32> = match (every, seconds) {
            (Some(step), _) if step < 1 => {
                return Err(PyValueError::new_err("`every` must be >= 1 tick"));
            }
            (Some(step), _) => Some(step),
            (_, Some(secs)) if !secs.is_finite() || secs <= 0.0 => {
                return Err(PyValueError::new_err("`seconds` must be a positive number"));
            }
            (_, Some(secs)) => {
                Some(((secs * self.recording.parser.tickrate()).round() as i32).max(1))
            }
            (None, None) => None,
        };

        if let Some(step) = stride
            && events.is_none()
            && explicit.is_empty()
            && !has_window
            && let Some((cached, frame)) = self
                .sampled
                .lock()
                .expect("snapshot cache poisoned")
                .as_ref()
            && *cached == step
        {
            return Ok(PyDataFrame(frame.clone()));
        }
        let has_events = events.is_some();
        let mut tick_set: HashSet<i32> = HashSet::new();
        if let Some(events) = events {
            let names = events.into_vec();
            let refs: HashSet<&str> = names.iter().map(String::as_str).collect();
            tick_set = py
                .detach(|| self.recording.parser.event_ticks(&refs))
                .map_err(to_py_err)?;
        }
        tick_set.extend(&explicit);

        if has_events && stride.is_none() && tick_set.is_empty() {
            // An explicit event selection may have no matches in one part.
            return Ok(PyDataFrame(
                SnapshotColumns::default()
                    .into_frame()
                    .map_err(polars_err)?,
            ));
        }
        if stride.is_none() && tick_set.is_empty() && !has_window {
            return Err(PyValueError::new_err(
                "specify at least one of `ticks`, `every`, `seconds`, `events`, \
                 or `start_tick` / `end_tick`",
            ));
        }

        py.detach(|| {
            let chunks = self
                .recording
                .parser
                .snapshots_query_chunks::<SnapshotColumns>(
                    stride,
                    &tick_set,
                    start_tick.unwrap_or(i32::MIN),
                    end_tick.unwrap_or(i32::MAX),
                )
                .map_err(to_py_err)?;
            let mut chunks = chunks.into_iter();
            let mut df = chunks
                .next()
                .unwrap_or_default()
                .into_frame()
                .map_err(polars_err)?;
            for chunk in chunks {
                df.vstack_mut(&chunk.into_frame().map_err(polars_err)?)
                    .map_err(polars_err)?;
            }
            Ok(PyDataFrame(df))
        })
    }
}

impl Demo {
    fn open(path: PathBuf) -> PyResult<Self> {
        if !path.exists() {
            return Err(PyFileNotFoundError::new_err(format!(
                "no such file: {}",
                path.display()
            )));
        }
        let parser = Parser::from_file(&path).map_err(to_py_err)?;
        parser.verify().map_err(to_py_err)?;
        Ok(Self::from_recording(Arc::new(Recording {
            parser,
            path,
            convars_cache: LazyCache::default(),
            event_datasets_cache: EventDatasetCache::default(),
            player_stats_inputs_cache: LazyCache::default(),
            projectiles_cache: ProjectileCache::default(),
            rounds_cache: LazyCache::default(),
            players_cache: LazyCache::default(),
        })))
    }

    fn from_recording(recording: Arc<Recording>) -> Self {
        Self {
            recording,
            parts: Vec::new(),
            events_cache: OnceLock::new(),
            frames_cache: Mutex::new(HashMap::new()),
            sampled: Mutex::new(None),
        }
    }

    fn validate_parts(&self, py: Python<'_>) -> PyResult<()> {
        let header = self.recording.parser.file_header().map_err(to_py_err)?;
        let rate = self.tick_rate();
        let mut previous = None;
        for (index, part) in self.parts.iter().enumerate() {
            let part = part.borrow(py);
            let other = part.recording.parser.file_header().map_err(to_py_err)?;
            for (key, same) in [
                ("map_name", other.map_name == header.map_name),
                ("build_num", other.build_num == header.build_num),
            ] {
                if !same {
                    return Err(PyValueError::new_err(format!(
                        "part {index} has a different {key}"
                    )));
                }
            }
            if (part.tick_rate() - rate).abs() > 1e-6 * rate.max(part.tick_rate()) {
                return Err(PyValueError::new_err(format!(
                    "part {index} has a different tick rate"
                )));
            }
            let parser = &part.recording.parser;
            let (rounds, coverage) = py
                .detach(|| parser.rounds_with_coverage())
                .map_err(to_py_err)?;
            previous = Some(
                validate_rounds(previous, &rounds, coverage)
                    .map_err(|error| PyValueError::new_err(format!("part {index} {error}")))?,
            );
            part.recording
                .rounds_cache
                .get_or_try_init(|| Ok::<_, PyErr>(rounds))?;
        }
        Ok(())
    }

    fn query_parts(
        &self,
        py: Python<'_>,
        part: Option<i64>,
        mut query: impl FnMut(&Self) -> PyResult<PyDataFrame>,
    ) -> PyResult<PyDataFrame> {
        let count = self.parts.len().max(1);
        if part.is_some_and(|index| index < 0 || index as u64 >= count as u64) {
            return Err(PyValueError::new_err(format!(
                "part must be between 0 and {}",
                count - 1
            )));
        }
        if self.parts.is_empty() {
            return query(self);
        }
        let indices: Vec<_> = part.map_or_else(|| (0..count).collect(), |i| vec![i as usize]);
        let frames = indices
            .into_iter()
            .map(|i| Ok((i, query(&self.parts[i].borrow(py))?.0)))
            .collect::<PyResult<_>>()?;
        Ok(PyDataFrame(combine_frames(py, frames)?))
    }

    fn stats_event_parts(&self, py: Python<'_>) -> PyResult<StatsEventParts<'_>> {
        if let Some(parts) = self.recording.event_datasets_cache.stats_parts() {
            return Ok(parts);
        }
        let events = self.parsed_player_stats_inputs(py)?.event_datasets();
        Ok((
            &events.kills,
            &events.damages,
            &events.blinds,
            &events.shots,
        ))
    }

    fn multipart_frame(&self, py: Python<'_>, key: &'static str) -> PyResult<DataFrame> {
        let parts: Vec<_> = self.parts.iter().map(|part| part.borrow(py)).collect();
        if matches!(key, "stats" | "stats_with_knife_rounds") {
            let inputs = parts
                .iter()
                .map(|part| {
                    Ok((
                        part.stats_event_parts(py)?,
                        part.parsed_rounds(py)?,
                        part.tick_rate(),
                    ))
                })
                .collect::<PyResult<Vec<_>>>()?;
            return py.detach(|| {
                let mut total = awpy::stats::PlayerStatsAccumulator::default();
                for ((kills, damages, blinds, shots), rounds, rate) in inputs {
                    total.add_part_from_rows(
                        kills,
                        damages,
                        blinds,
                        shots,
                        rounds,
                        rate,
                        key == "stats",
                    );
                }
                Rows::frame(&total.finish()).map_err(polars_err)
            });
        }
        if key == "players" {
            let mut players: Vec<Player> = Vec::new();
            for part in &parts {
                for player in part.parsed_players(py)? {
                    let known = player.steamid.is_some_and(|id| id != 0);
                    if let Some(existing) = players
                        .iter_mut()
                        .find(|p| p.steamid == player.steamid && (known || p.name == player.name))
                    {
                        *existing = player.clone();
                    } else {
                        players.push(player.clone());
                    }
                }
            }
            players.sort_by_key(|p| p.steamid.is_none_or(|id| id == 0));
            return Rows::frame(&players).map_err(polars_err);
        }
        let frames = parts
            .iter()
            .enumerate()
            .map(|(i, part)| {
                let frame = part.dataset(py, key)?.bind(py).extract::<PyDataFrame>()?.0;
                Ok((i, frame))
            })
            .collect::<PyResult<_>>()?;
        combine_frames(py, frames)
    }

    /// A part's local pistol rounds must never enter the match-wide frame.
    fn prepare_parts(&self, py: Python<'_>, mut request: LoadRequest) -> PyResult<()> {
        request.tables.round_economy &= !self.has_frame("round_economy");
        let mut economy = request.tables.round_economy.then(MatchEconomy::default);
        let mut frames = Vec::new();
        for (i, part) in self.parts.iter().enumerate() {
            if let Some(frame) = part
                .borrow(py)
                .prepare_load(py, request, economy.as_mut())?
            {
                frames.push((i, frame));
            }
        }
        if economy.is_some() {
            self.store_frame(py, "round_economy", combine_frames(py, frames)?)?;
        }
        Ok(())
    }

    fn missing_events(&self, mut selection: EventDatasetSelection) -> EventDatasetSelection {
        if let Some(inputs) = self.recording.player_stats_inputs_cache.get() {
            let full = inputs.full_datasets();
            selection.kills &= !full.kills;
            selection.damages &= !full.damages;
            selection.bomb &= !full.bomb;
            selection.blinds &= !full.blinds;
            selection.shots &= !full.shots;
        }
        self.recording.event_datasets_cache.missing(selection)
    }

    /// Resolve cache hits and dependencies once. Only fully enriched event
    /// rows can satisfy public dataset requests.
    fn prepare_load(
        &self,
        py: Python<'_>,
        load: LoadRequest,
        economy: Option<&mut MatchEconomy>,
    ) -> PyResult<Option<DataFrame>> {
        let rec = &self.recording;
        let mut request = load.tables;
        let has_inputs = rec.player_stats_inputs_cache.get().is_some();
        let stats = load.stats && !has_inputs;
        let assists = load.kill_assists && !has_inputs;
        request.rounds =
            (request.rounds || stats || assists) && !has_inputs && rec.rounds_cache.get().is_none();
        request.players &= !has_inputs && rec.players_cache.get().is_none();
        request.projectiles = rec.projectiles_cache.missing(request.projectiles);
        request.snapshot_every = request.snapshot_every.filter(|step| {
            self.sampled
                .lock()
                .expect("snapshot cache poisoned")
                .as_ref()
                .is_none_or(|(cached, _)| cached != step)
        });
        {
            let frames = self.frames_cache.lock().expect("dataset cache poisoned");
            request.chat &= !frames.contains_key("chat");
            request.item_events &= !frames.contains_key("item_events");
            request.round_economy &= economy.is_some() || !frames.contains_key("round_economy");
        }

        // The stats pass only needs shot identities unless full shots were requested.
        let projectiles = request.projectiles != ProjectileSelection::default();
        if stats
            && rec.event_datasets_cache.stats_parts().is_none()
            && !projectiles
            && !request.chat
            && !request.item_events
            && !request.round_economy
            && request.snapshot_every.is_none()
        {
            self.parsed_player_stats_inputs_selected(py, request.events)?;
            return Ok(None);
        }
        if stats {
            request.events = request.events.union(EventDatasetSelection::PLAYER_STATS);
        }
        if assists {
            request.events.kills = true;
            request.events.blinds = true;
        }
        request.events = self.missing_events(request.events);
        let events = request.events != EventDatasetSelection::default();
        let groups = [
            events,
            projectiles,
            request.players,
            request.rounds,
            request.item_events,
            request.round_economy,
            request.chat,
        ]
        .into_iter()
        .filter(|&needed| needed)
        .count();
        if groups == 0 {
            if let Some(step) = request.snapshot_every {
                let frame = self.snapshots(py, None, Some(step), None, None, None, None, None)?;
                *self.sampled.lock().expect("snapshot cache poisoned") = Some((step, frame.0));
            }
            return Ok(None);
        }
        if groups == 1 && request.snapshot_every.is_none() && economy.is_none() {
            // Single table getters load themselves. Only group getters need a
            // selection here to avoid eagerly decoding their siblings.
            if events {
                self.ensure_event_datasets(py, request.events)?;
            } else if projectiles {
                self.ensure_projectiles(py, request.projectiles)?;
            }
            return Ok(None);
        }
        let multipart = economy.is_some();
        let result = py
            .detach(|| match economy {
                Some(match_state) => match_state.collect_part(&rec.parser, request),
                None => rec.parser.collect_datasets(request),
            })
            .map_err(to_py_err)?;
        rec.event_datasets_cache
            .store(request.events, result.events);
        rec.projectiles_cache
            .store(request.projectiles, result.projectiles);
        if request.players {
            rec.players_cache
                .get_or_try_init(|| Ok::<_, PyErr>(result.players))?;
        }
        if request.rounds {
            rec.rounds_cache
                .get_or_try_init(|| Ok::<_, PyErr>(result.rounds))?;
        }
        if request.item_events {
            self.cached_frame(py, "item_events", || {
                Rows::frame(&result.item_events).map_err(polars_err)
            })?;
        }
        if request.chat {
            self.cached_frame(py, "chat", || Rows::frame(&result.chat).map_err(polars_err))?;
        }
        if let Some(step) = request.snapshot_every {
            let frame = py
                .detach(|| {
                    result
                        .snapshots
                        .into_iter()
                        .collect::<SnapshotColumns>()
                        .into_frame()
                })
                .map_err(polars_err)?;
            *self.sampled.lock().expect("snapshot cache poisoned") = Some((step, frame));
        }
        if request.round_economy {
            let frame = py
                .detach(|| Rows::frame(&result.round_economy))
                .map_err(polars_err)?;
            if multipart {
                return Ok(Some(frame));
            }
            self.store_frame(py, "round_economy", frame)?;
        }
        Ok(None)
    }

    /// Decode the selected event datasets that are not cached yet. Rows the
    /// fused stats pass already enriched in full are not decoded again.
    fn ensure_event_datasets(
        &self,
        py: Python<'_>,
        selection: EventDatasetSelection,
    ) -> PyResult<()> {
        let selection = self.missing_events(selection);
        py.detach(|| {
            self.recording
                .event_datasets_cache
                .ensure(&self.recording.parser, selection)
        })
        .map_err(to_py_err)
    }

    /// Preserve eager group reuse for ordinary property access. `load()` skips
    /// this helper and prepares exactly the caller's requested union instead.
    fn ensure_default_event_group(&self, py: Python<'_>) -> PyResult<()> {
        self.ensure_event_datasets(py, EventDatasetSelection::ALL)
    }

    fn parsed_player_stats_inputs(&self, py: Python<'_>) -> PyResult<&PlayerStatsInputs> {
        self.parsed_player_stats_inputs_selected(py, EventDatasetSelection::default())
    }

    fn parsed_player_stats_inputs_selected(
        &self,
        py: Python<'_>,
        extra_full: EventDatasetSelection,
    ) -> PyResult<&PlayerStatsInputs> {
        let existing_rounds = self.recording.rounds_cache.get().map(Vec::as_slice);
        py.detach(|| {
            self.recording
                .player_stats_inputs_cache
                .get_or_try_init(|| {
                    self.recording
                        .parser
                        .player_stats_inputs_selected(existing_rounds, extra_full)
                })
        })
        .map_err(to_py_err)
    }

    fn ensure_projectiles(&self, py: Python<'_>, selection: ProjectileSelection) -> PyResult<()> {
        py.detach(|| {
            self.recording
                .projectiles_cache
                .ensure(&self.recording.parser, selection)
        })
        .map_err(to_py_err)
    }

    fn parsed_rounds(&self, py: Python<'_>) -> PyResult<&[Round]> {
        if let Some(rounds) = self.recording.rounds_cache.get() {
            return Ok(rounds);
        }
        if let Some(inputs) = self.recording.player_stats_inputs_cache.get() {
            return Ok(inputs.rounds());
        }
        py.detach(|| {
            self.recording
                .rounds_cache
                .get_or_try_init(|| self.recording.parser.rounds())
        })
        .map(Vec::as_slice)
        .map_err(to_py_err)
    }

    fn parsed_players(&self, py: Python<'_>) -> PyResult<&[Player]> {
        if let Some(players) = self.recording.players_cache.get() {
            return Ok(players);
        }
        if let Some(inputs) = self.recording.player_stats_inputs_cache.get() {
            return Ok(inputs.players());
        }
        py.detach(|| {
            self.recording
                .players_cache
                .get_or_try_init(|| self.recording.parser.players())
        })
        .map(Vec::as_slice)
        .map_err(to_py_err)
    }

    /// `ticks(players_only=True)`: one row per player per tick, decoded in
    /// **parallel** across keyframe segments.
    ///
    /// Merge each pawn with its controller, preserving tick order across
    /// segments. A query requiring history outside a keyframe uses one segment.
    fn ticks_by_player(&self, props: &[String]) -> PyResult<PyDataFrame> {
        let parts = player_tick_parts(&self.recording.parser, props).map_err(to_py_err)?;

        // A player's Steam id is constant for one pawn identity, so union each
        // segment's map to fill early rows before the sticky controller link
        // reappears. Including the serial prevents a reused slot from inheriting
        // another occupant's Steam id.
        let mut identity_steamid: FxHashMap<EntityId, u64> = FxHashMap::default();
        for part in &parts {
            identity_steamid.extend(part.identity_steamid.iter().map(|(&k, &v)| (k, v)));
        }

        // Stitch the segments back together in tick order.
        let workers = parts.len();
        let rows = parts.iter().map(|part| part.ticks.len()).sum();
        let mut ticks = Vec::with_capacity(rows);
        let mut steamids = PrimitiveChunkedBuilder::<UInt64Type>::new("steamid".into(), rows);
        let mut col_parts: Vec<Vec<TickColumn>> =
            props.iter().map(|_| Vec::with_capacity(workers)).collect();
        for part in parts {
            ticks.extend(part.ticks);
            for id in part.pawn_ids {
                steamids.append_option(identity_steamid.get(&id).copied());
            }
            for (segments, column) in col_parts.iter_mut().zip(part.cols) {
                segments.push(column);
            }
        }

        let mut columns = vec![
            Column::new("tick".into(), ticks),
            steamids.finish().into_column(),
        ];
        let finish = |(name, parts): (&String, Vec<TickColumn>)| {
            TickColumn::concat(parts).into_column(name.as_str())
        };
        if workers > 1 && props.len() > 1 {
            columns.par_extend(
                props
                    .into_par_iter()
                    .zip(col_parts.into_par_iter())
                    .with_min_len(props.len().div_ceil(workers))
                    .map(finish),
            );
        } else {
            columns.extend(props.iter().zip(col_parts).map(finish));
        }
        let df = df_from_columns(columns).map_err(polars_err)?;
        Ok(PyDataFrame(df))
    }

    fn has_frame(&self, key: &str) -> bool {
        self.frames_cache
            .lock()
            .expect("dataset cache poisoned")
            .contains_key(key)
    }

    /// Fetch a dataset from the cache, building (and caching) it on a miss.
    fn cached_frame(
        &self,
        py: Python<'_>,
        key: &'static str,
        build: impl FnOnce() -> PyResult<DataFrame> + Send,
    ) -> PyResult<Py<PyAny>> {
        if let Some(df) = self
            .frames_cache
            .lock()
            .expect("dataset cache poisoned")
            .get(key)
        {
            return Ok(df.clone_ref(py));
        }

        let built = if self.parts.is_empty() {
            py.detach(build)?
        } else {
            self.multipart_frame(py, key)?
        };
        self.store_frame(py, key, built)
    }

    fn store_frame(
        &self,
        py: Python<'_>,
        key: &'static str,
        built: DataFrame,
    ) -> PyResult<Py<PyAny>> {
        let obj = PyDataFrame(built).into_pyobject(py)?.unbind();
        let mut cache = self.frames_cache.lock().expect("dataset cache poisoned");
        if let Some(existing) = cache.get(key) {
            return Ok(existing.clone_ref(py));
        }
        cache.insert(key, obj.clone_ref(py));
        Ok(obj)
    }

    /// Frame one enriched event dataset. Rows come from the dataset cache, else
    /// from a fused stats pass that enriched them in full, else from a fresh
    /// pass over the default dataset group (`load()` plans its own union).
    fn event_frame<T: Rows>(
        &self,
        py: Python<'_>,
        key: &'static str,
        cached: fn(&EventDatasetCache) -> &OnceLock<Vec<T>>,
        fused: fn(&PlayerStatsInputs) -> Option<&[T]>,
    ) -> PyResult<Py<PyAny>> {
        let cache = &self.recording.event_datasets_cache;
        let rows = match cached(cache).get() {
            Some(rows) => rows.as_slice(),
            None => match self
                .recording
                .player_stats_inputs_cache
                .get()
                .and_then(fused)
            {
                Some(rows) => rows,
                None => {
                    self.ensure_default_event_group(py)?;
                    cached(cache).get().expect("event dataset cached")
                }
            },
        };
        self.cached_frame(py, key, move || T::frame(rows).map_err(polars_err))
    }

    /// Frame one projectile dataset, decoding all three together on a miss
    /// (`load()` plans its own union).
    fn projectile_frame<T: Rows>(
        &self,
        py: Python<'_>,
        key: &'static str,
        cached: fn(&ProjectileCache) -> &OnceLock<Vec<T>>,
    ) -> PyResult<Py<PyAny>> {
        let cache = &self.recording.projectiles_cache;
        if cached(cache).get().is_none() {
            self.ensure_projectiles(py, ProjectileSelection::ALL)?;
        }
        let rows = cached(cache).get().expect("projectile dataset cached");
        self.cached_frame(py, key, move || T::frame(rows).map_err(polars_err))
    }
}

/// Keep original coordinates and allow schema differences across recordings.
fn combine_frames(py: Python<'_>, frames: Vec<(usize, DataFrame)>) -> PyResult<DataFrame> {
    let frames = frames
        .into_iter()
        .map(|(index, mut frame)| {
            let height = frame.height();
            frame
                .with_column(Column::new_scalar(
                    "part".into(),
                    Scalar::new(DataType::UInt32, AnyValue::UInt32(index as u32)),
                    height,
                ))
                .map_err(polars_err)?;
            Ok(PyDataFrame(frame).into_pyobject(py)?.unbind())
        })
        .collect::<PyResult<Vec<_>>>()?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("how", "diagonal_relaxed")?;
    Ok(py
        .import("polars")?
        .getattr("concat")?
        .call((frames,), Some(&kwargs))?
        .extract::<PyDataFrame>()?
        .0)
}

fn validate_rounds(
    previous: Option<i32>,
    rounds: &[Round],
    coverage: (Option<bool>, Option<bool>),
) -> std::result::Result<i32, &'static str> {
    if coverage != (Some(true), Some(true)) {
        return Err("has incomplete or unknown live-round boundaries");
    }
    let mut last = previous;
    let mut found = false;
    for round in rounds.iter().filter(|r| !r.is_knife_round) {
        if round.freeze_end_tick.is_none() {
            return Err("has incomplete round-start evidence");
        }
        if last.is_some_and(|number| number.checked_add(1) != Some(round.round_num)) {
            return Err("has overlapping, unordered, or missing rounds");
        }
        last = Some(round.round_num);
        found = true;
    }
    if !found {
        return Err("has no completed match rounds");
    }
    Ok(last.expect("nonempty round list"))
}

#[doc = stub_doc!("Events")]
#[pyclass]
struct Events {
    /// The parser's single shared copy of the decoded event stream.
    events: Vec<Arc<[GameEvent]>>,
    /// (part, event) indices grouped by name, in recording order.
    groups: BTreeMap<String, Vec<(usize, usize)>>,
    /// Frames already built, by event name.
    frames: Mutex<HashMap<String, Py<PyAny>>>,
}

impl Events {
    /// Return the cached DataFrame for one event, or build it.
    ///
    /// Return `None` if the event is not in the demo.
    fn frame(&self, py: Python<'_>, name: &str) -> PyResult<Option<Py<PyAny>>> {
        let Some(group) = self.groups.get(name) else {
            return Ok(None);
        };
        if let Some(frame) = self.frames.lock().expect("events cache poisoned").get(name) {
            return Ok(Some(frame.clone_ref(py)));
        }
        let events: Vec<&GameEvent> = group
            .iter()
            .map(|&(part, index)| &self.events[part][index])
            .collect();
        let frame = py.detach(|| {
            let mut frame = events_to_frame(&events).map_err(polars_err)?;
            if self.events.len() > 1 {
                frame
                    .with_column(Column::new(
                        "part".into(),
                        group
                            .iter()
                            .map(|&(part, _)| part as u32)
                            .collect::<Vec<_>>(),
                    ))
                    .map_err(polars_err)?;
            }
            Ok::<_, PyErr>(frame)
        })?;
        let object = PyDataFrame(frame).into_pyobject(py)?.unbind();
        let mut cache = self.frames.lock().expect("events cache poisoned");
        if let Some(existing) = cache.get(name) {
            return Ok(Some(existing.clone_ref(py)));
        }
        cache.insert(name.to_owned(), object.clone_ref(py));
        Ok(Some(object))
    }
}

#[pymethods]
impl Events {
    #[doc = stub_doc!("Events.names")]
    #[getter]
    fn names(&self) -> Vec<String> {
        self.groups.keys().cloned().collect()
    }

    #[doc = stub_doc!("Events.counts")]
    #[getter]
    fn counts(&self) -> BTreeMap<String, usize> {
        self.groups
            .iter()
            .map(|(name, group)| (name.clone(), group.len()))
            .collect()
    }

    #[doc = stub_doc!("Events.__repr__")]
    fn __repr__(&self) -> String {
        let names: Vec<&str> = self.groups.keys().map(String::as_str).collect();
        format!("Events([{}])", names.join(", "))
    }

    #[doc = stub_doc!("Events.__len__")]
    fn __len__(&self) -> usize {
        self.groups.len()
    }

    #[doc = stub_doc!("Events.__contains__")]
    fn __contains__(&self, name: &str) -> bool {
        self.groups.contains_key(name)
    }

    #[doc = stub_doc!("Events.__iter__")]
    fn __iter__(slf: PyRef<'_, Self>) -> PyResult<Py<PyIterator>> {
        let names = PyList::new(slf.py(), slf.names())?;
        Ok(names.try_iter()?.unbind())
    }

    #[doc = stub_doc!("Events.__getitem__")]
    fn __getitem__(&self, py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
        self.frame(py, name)?
            .ok_or_else(|| PyKeyError::new_err(format!("no event '{name}' in this demo")))
    }

    #[doc = stub_doc!("Events.__getattr__")]
    fn __getattr__(&self, py: Python<'_>, name: &str) -> PyResult<Py<PyAny>> {
        self.frame(py, name)?.ok_or_else(|| {
            PyAttributeError::new_err(format!(
                "no event '{name}' in this demo; `.names` lists the {} available",
                self.groups.len()
            ))
        })
    }
}

fn mesh_to_py_err(e: awpy::Error) -> PyErr {
    match e {
        awpy::Error::Io(io_err) => PyErr::from(io_err),
        other => PyValueError::new_err(format!("{other}")),
    }
}

/// Resolve a map-data `source` to a local file with the specified `suffix`.
///
/// A string without a path separator or suffix is a map name. Resolve this
/// name with `awpy.data.<resolver>`. Use other strings and `Path` objects as
/// file paths. The `version` argument is valid only for a map name.
fn resolve_asset_source(
    py: Python<'_>,
    source: &Bound<'_, PyAny>,
    version: Option<&Bound<'_, PyAny>>,
    suffix: &str,
    resolver: &str,
) -> PyResult<PathBuf> {
    let map_name = asset_map_name(source, suffix)?;

    if let Some(map) = map_name {
        return py
            .import("awpy.data")?
            .call_method1(resolver, (map, version))?
            .extract();
    }
    if version.is_some() {
        return Err(PyValueError::new_err(format!(
            "version= applies only when source is a map name like 'de_inferno', \
             not a {suffix} file path"
        )));
    }
    let path: PathBuf = source.extract()?;
    if !path.exists() {
        return Err(PyFileNotFoundError::new_err(format!(
            "no such file: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn asset_map_name(source: &Bound<'_, PyAny>, suffix: &str) -> PyResult<Option<String>> {
    Ok(source
        .cast::<PyString>()
        .ok()
        .map(|s| s.to_cow())
        .transpose()?
        .filter(|s| !s.ends_with(suffix) && !s.contains(['/', '\\']))
        .map(|s| s.into_owned()))
}

#[doc = stub_doc!("VisibilityChecker")]
#[pyclass]
struct VisibilityChecker {
    mesh: VisibilityMesh,
    #[pyo3(get)]
    path: PathBuf,
}

#[pymethods]
impl VisibilityChecker {
    #[new]
    #[pyo3(signature = (source, *, version=None))]
    #[pyo3(text_signature = "(source, *, version=None)")]
    #[doc = stub_doc!("VisibilityChecker.__init__")]
    fn new(
        py: Python<'_>,
        source: &Bound<'_, PyAny>,
        version: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let path = resolve_asset_source(py, source, version, ".mesh", "mesh_path")?;
        let mesh = VisibilityMesh::from_file(&path).map_err(mesh_to_py_err)?;
        Ok(Self { mesh, path })
    }

    #[doc = stub_doc!("VisibilityChecker.__repr__")]
    fn __repr__(&self) -> String {
        format!(
            "VisibilityChecker(path={:?}, triangles={})",
            self.path,
            self.mesh.triangle_count()
        )
    }

    /// Number of triangles in the loaded mesh.
    #[getter]
    fn triangle_count(&self) -> usize {
        self.mesh.triangle_count()
    }

    #[doc = stub_doc!("VisibilityChecker.is_visible")]
    #[pyo3(text_signature = "($self, a, b)")]
    fn is_visible(&self, a: [f32; 3], b: [f32; 3]) -> bool {
        self.mesh.is_visible(a, b)
    }

    #[doc = stub_doc!("VisibilityChecker.is_occluded")]
    #[pyo3(text_signature = "($self, a, b)")]
    fn is_occluded(&self, a: [f32; 3], b: [f32; 3]) -> bool {
        self.mesh.is_occluded(a, b)
    }

    #[doc = stub_doc!("VisibilityChecker.is_visible_many")]
    #[pyo3(signature = (a, b, *, threads=None))]
    #[pyo3(text_signature = "($self, a, b, *, threads=None)")]
    fn is_visible_many(
        &self,
        py: Python<'_>,
        a: &Bound<'_, PyAny>,
        b: &Bound<'_, PyAny>,
        threads: Option<i64>,
    ) -> PyResult<PySeries> {
        let mut out = self.occluded_many(py, a, b, threads)?;
        out.iter_mut().for_each(|o| *o = !*o);
        Ok(PySeries(Series::new("visible".into(), out)))
    }

    #[doc = stub_doc!("VisibilityChecker.is_occluded_many")]
    #[pyo3(signature = (a, b, *, threads=None))]
    #[pyo3(text_signature = "($self, a, b, *, threads=None)")]
    fn is_occluded_many(
        &self,
        py: Python<'_>,
        a: &Bound<'_, PyAny>,
        b: &Bound<'_, PyAny>,
        threads: Option<i64>,
    ) -> PyResult<PySeries> {
        let out = self.occluded_many(py, a, b, threads)?;
        Ok(PySeries(Series::new("occluded".into(), out)))
    }
}

impl VisibilityChecker {
    /// Shared body of the batch queries: whether each segment from `a` to
    /// `b[i]` is blocked, computed on up to `threads` threads without the GIL.
    fn occluded_many(
        &self,
        py: Python<'_>,
        a: &Bound<'_, PyAny>,
        b: &Bound<'_, PyAny>,
        threads: Option<i64>,
    ) -> PyResult<Vec<bool>> {
        let a = read_points(a, "a", true)?;
        let b = read_points(b, "b", false)?;
        if a.len() != 1 && a.len() != b.len() {
            return Err(PyValueError::new_err(format!(
                "a must hold 1 or {} points, got {}",
                b.len(),
                a.len()
            )));
        }
        let threads = threads
            .map(|t| {
                usize::try_from(t)
                    .ok()
                    .and_then(NonZeroUsize::new)
                    .ok_or_else(|| {
                        PyValueError::new_err(format!("threads must be at least 1, got {t}"))
                    })
            })
            .transpose()?;
        // Small batches and `threads == 1` stay on the calling thread. The pool
        // is picked while the GIL is held, so one that cannot start its threads
        // raises instead of the batch quietly running on the global pool.
        let parallel = threads != Some(NonZeroUsize::MIN) && b.len() >= POOL_MIN_RAYS;
        let pool = match threads {
            Some(t) if parallel => visibility_pool(t.get())?,
            _ => None,
        };
        let mut out = vec![false; b.len()];
        py.detach(|| self.occluded_in_pool(&a, &b, &mut out, parallel, pool.as_deref()));
        Ok(out)
    }

    /// [`VisibilityMesh::occluded_into`], split into chunks across `pool` (rayon's
    /// global pool when `None`) if `parallel`, else on the calling thread.
    fn occluded_in_pool(
        &self,
        a: &[[f32; 3]],
        b: &[[f32; 3]],
        out: &mut [bool],
        parallel: bool,
        pool: Option<&rayon::ThreadPool>,
    ) {
        if !parallel {
            self.mesh.occluded_into(a, b, out);
            return;
        }
        let mut job = || {
            out.par_chunks_mut(POOL_CHUNK)
                .zip(b.par_chunks(POOL_CHUNK))
                .enumerate()
                .for_each(|(i, (o, q))| {
                    let p = if a.len() == 1 {
                        a
                    } else {
                        &a[i * POOL_CHUNK..i * POOL_CHUNK + q.len()]
                    };
                    self.mesh.occluded_into(p, q, o);
                });
        };
        match pool {
            Some(pool) => pool.install(job),
            None => job(),
        }
    }
}

/// Segments a pool thread takes at a time in the batch visibility queries.
/// Small chunks keep the threads evenly loaded to the end of a batch: on
/// recorded batches of 1–15k segments (6 cores / 12 threads), 32 and 64 tied
/// for fastest, 256 was 14% slower and 512 29%.
const POOL_CHUNK: usize = 32;
/// Batches below this many segments run on the calling thread, where handing
/// them to the pool would cost about as much as it saves. Measured alongside
/// `POOL_CHUNK`: 64 and 256 within 2% of each other, 1024 8% slower.
const POOL_MIN_RAYS: usize = 64;

/// The rayon pool for a budget of `threads`: `None` when the global pool is no
/// bigger anyway. A smaller budget gets a pool of its own, built on first use
/// and kept for later calls; a pool whose threads cannot start raises
/// `RuntimeError` and is not kept.
fn visibility_pool(threads: usize) -> PyResult<Option<Arc<rayon::ThreadPool>>> {
    if threads >= rayon::current_num_threads() {
        return Ok(None);
    }
    static POOLS: OnceLock<Mutex<HashMap<usize, Arc<rayon::ThreadPool>>>> = OnceLock::new();
    let mut pools = POOLS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(pool) = pools.get(&threads) {
        return Ok(Some(Arc::clone(pool)));
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|i| format!("awpy-visibility-{i}"))
        .build()
        .map_err(|error| {
            PyRuntimeError::new_err(format!(
                "cannot create a visibility pool with {threads} threads: {error}"
            ))
        })?;
    let pool = Arc::new(pool);
    pools.insert(threads, Arc::clone(&pool));
    Ok(Some(pool))
}

/// Copy points for batch visibility and navigation queries from a `float32` or
/// `float64` buffer of shape `(N, 3)` (or `(3,)` when `single_ok`), else a
/// sequence read by [`read_point_sequence`].
fn read_points(obj: &Bound<'_, PyAny>, name: &str, single_ok: bool) -> PyResult<Vec<[f32; 3]>> {
    let py = obj.py();
    let (shape, flat) = match PyBuffer::<f32>::get(obj) {
        Ok(buf) => (buf.shape().to_vec(), buf.to_vec(py)?),
        Err(f32_err) => match PyBuffer::<f64>::get(obj) {
            Ok(buf) => {
                let flat = buf.to_vec(py)?;
                // `as` rounds to nearest, as pyo3 does for `is_visible` floats.
                (
                    buf.shape().to_vec(),
                    flat.into_iter().map(|c| c as f32).collect(),
                )
            }
            Err(_) if PyMemoryView::from(obj).is_ok() => {
                return Err(PyTypeError::new_err(format!(
                    "{name} must hold float32 or float64 values: {f32_err}"
                )));
            }
            Err(_) => return read_point_sequence(obj, name, single_ok),
        },
    };
    match shape.as_slice() {
        [3] if single_ok => {}
        [_, 3] => {}
        _ => {
            return Err(PyValueError::new_err(format!(
                "{name} must have shape (N, 3){}, got {shape:?}",
                if single_ok { " or (3,)" } else { "" }
            )));
        }
    }
    Ok(flat.as_chunks::<3>().0.to_vec())
}

/// The non-buffer fallback of [`read_points`]: one `(x, y, z)` point (when
/// `single_ok`) or a sequence of them, extracted as `is_visible` extracts its
/// arguments.
fn read_point_sequence(
    obj: &Bound<'_, PyAny>,
    name: &str,
    single_ok: bool,
) -> PyResult<Vec<[f32; 3]>> {
    if single_ok && let Ok(point) = obj.extract::<[f32; 3]>() {
        return Ok(vec![point]);
    }
    obj.extract::<Vec<[f32; 3]>>().map_err(|_| {
        PyTypeError::new_err(format!(
            "{name} must be an (N, 3) float array or a sequence of (x, y, z) points"
        ))
    })
}

/// Parse a `weight` string into a [`PathWeight`].
fn parse_path_weight(weight: &str) -> PyResult<PathWeight> {
    match weight.to_ascii_lowercase().as_str() {
        "distance" | "dist" => Ok(PathWeight::Distance),
        "hops" | "hop" => Ok(PathWeight::Hops),
        "size" => Ok(PathWeight::Size),
        "travel_time" => Ok(PathWeight::TravelTime),
        other => Err(PyValueError::new_err(format!(
            "unknown weight {other:?}; expected 'distance', 'hops', 'size', or 'travel_time'"
        ))),
    }
}

#[doc = stub_doc!("NavMesh")]
#[pyclass]
struct NavMesh {
    nav: IndexedNav,
    #[pyo3(get)]
    path: PathBuf,
}

impl NavMesh {
    /// Resolve a Python argument that is either an area ID (int) or a world
    /// point (3-tuple) to an area ID, returning `None` when it maps to no area.
    fn resolve_area_arg(&self, arg: &Bound<'_, PyAny>) -> PyResult<Option<u32>> {
        if let Ok(id) = arg.extract::<u32>() {
            return Ok(self.nav.area(id).map(|_| id));
        }
        let point: [f32; 3] = arg.extract().map_err(|_| {
            PyValueError::new_err("expected an area id (int) or a point (x, y, z) tuple of floats")
        })?;
        Ok(self.nav.find_area(point))
    }
}

#[pymethods]
impl NavMesh {
    #[new]
    #[pyo3(signature = (source, *, version=None, jumps=false))]
    #[doc = stub_doc!("NavMesh.__init__")]
    fn new(
        py: Python<'_>,
        source: &Bound<'_, PyAny>,
        version: Option<&Bound<'_, PyAny>>,
        jumps: bool,
    ) -> PyResult<Self> {
        let (path, movement) = if jumps && let Some(map) = asset_map_name(source, ".nav")? {
            let (path, movement): (PathBuf, PathBuf) = py
                .import("awpy.data")?
                .call_method1("_nav_jump_paths", (map, version))?
                .extract()?;
            (path, Some(movement))
        } else {
            let path = resolve_asset_source(py, source, version, ".nav", "nav_path")?;
            let movement = jumps.then(|| path.with_extension("movement"));
            (path, movement)
        };
        let mut nav = Nav::from_file(&path).map_err(mesh_to_py_err)?;
        if let Some(file) = movement {
            if !file.is_file() {
                return Err(PyFileNotFoundError::new_err(format!(
                    "missing player collision: {}",
                    file.display()
                )));
            }
            py.detach(|| nav.infer_jumps(&file))
                .map_err(mesh_to_py_err)?;
        }
        Ok(Self {
            nav: nav.into_indexed(),
            path,
        })
    }

    #[doc = stub_doc!("NavMesh.__repr__")]
    fn __repr__(&self) -> String {
        format!(
            "NavMesh(path={:?}, areas={}, version={}.{})",
            self.path,
            self.nav.area_count(),
            self.nav.version,
            self.nav.sub_version
        )
    }

    #[doc = stub_doc!("NavMesh.__len__")]
    fn __len__(&self) -> usize {
        self.nav.area_count()
    }

    /// Nav-mesh major version (CS2 currently ships 36).
    #[getter]
    fn version(&self) -> u32 {
        self.nav.version
    }

    /// Nav-mesh sub-version.
    #[getter]
    fn sub_version(&self) -> u32 {
        self.nav.sub_version
    }

    /// Whether the mesh has been analyzed (bot-navigation data generated).
    #[getter]
    fn is_analyzed(&self) -> bool {
        self.nav.is_analyzed
    }

    /// Number of areas in the mesh.
    #[getter]
    fn area_count(&self) -> usize {
        self.nav.area_count()
    }

    #[doc = stub_doc!("NavMesh.areas")]
    #[getter]
    fn areas(&self) -> PyResult<PyDataFrame> {
        let areas = &self.nav.areas;
        let mut area_id = Vec::with_capacity(areas.len());
        let mut hull_index = Vec::with_capacity(areas.len());
        let mut flags = Vec::with_capacity(areas.len());
        let mut n_corners = Vec::with_capacity(areas.len());
        let mut cx = Vec::with_capacity(areas.len());
        let mut cy = Vec::with_capacity(areas.len());
        let mut cz = Vec::with_capacity(areas.len());
        let mut size = Vec::with_capacity(areas.len());
        let mut n_conn = Vec::with_capacity(areas.len());
        for a in areas {
            let c = a.centroid();
            area_id.push(a.area_id);
            hull_index.push(a.hull_index as u32);
            flags.push(a.dynamic_attribute_flags);
            n_corners.push(a.corners.len() as u32);
            cx.push(c[0]);
            cy.push(c[1]);
            cz.push(c[2]);
            size.push(a.size());
            n_conn.push(self.nav.neighbors(a.area_id).len() as u32);
        }
        let df = df_from_columns(vec![
            Column::new("area_id".into(), area_id),
            Column::new("hull_index".into(), hull_index),
            Column::new("dynamic_attribute_flags".into(), flags),
            Column::new("n_corners".into(), n_corners),
            Column::new("centroid_x".into(), cx),
            Column::new("centroid_y".into(), cy),
            Column::new("centroid_z".into(), cz),
            Column::new("size".into(), size),
            Column::new("n_connections".into(), n_conn),
        ])
        .map_err(polars_err)?;
        Ok(PyDataFrame(df))
    }

    #[doc = stub_doc!("NavMesh.area")]
    #[pyo3(text_signature = "($self, area_id)")]
    fn area(&self, py: Python<'_>, area_id: u32) -> PyResult<Option<Py<PyDict>>> {
        let Some(a) = self.nav.area(area_id) else {
            return Ok(None);
        };
        let d = PyDict::new(py);
        d.set_item("area_id", a.area_id)?;
        d.set_item("hull_index", a.hull_index)?;
        d.set_item("dynamic_attribute_flags", a.dynamic_attribute_flags)?;
        let corners: Vec<(f32, f32, f32)> = a.corners.iter().map(|c| (c[0], c[1], c[2])).collect();
        d.set_item("corners", corners)?;
        d.set_item("connections", self.nav.neighbors(area_id))?;
        d.set_item("ladders_above", &a.ladders_above)?;
        d.set_item("ladders_below", &a.ladders_below)?;
        let c = a.centroid();
        d.set_item("centroid", (c[0], c[1], c[2]))?;
        d.set_item("size", a.size())?;
        Ok(Some(d.unbind()))
    }

    #[doc = stub_doc!("NavMesh.find_area")]
    #[pyo3(text_signature = "($self, point)")]
    fn find_area(&self, point: [f32; 3]) -> Option<u32> {
        self.nav.find_area(point)
    }

    #[doc = stub_doc!("NavMesh.find_areas")]
    fn find_areas(&self, py: Python<'_>, points: &Bound<'_, PyAny>) -> PyResult<Vec<Option<u32>>> {
        let points = read_points(points, "points", false)?;
        Ok(py.detach(|| self.nav.find_areas(&points)))
    }

    #[doc = stub_doc!("NavMesh.neighbors")]
    #[pyo3(text_signature = "($self, area_id)")]
    fn neighbors(&self, area_id: u32) -> Vec<u32> {
        self.nav.neighbors(area_id)
    }

    #[doc = stub_doc!("NavMesh.jump_connections")]
    fn jump_connections(&self, py: Python<'_>, area_id: u32) -> PyResult<Vec<Py<PyDict>>> {
        self.nav
            .jump_connections(area_id)
            .iter()
            .map(|jump| {
                let d = PyDict::new(py);
                d.set_item("target", jump.target)?;
                let [x, y, z] = jump.takeoff;
                d.set_item("takeoff", (x, y, z))?;
                let [x, y, z] = jump.landing;
                d.set_item("landing", (x, y, z))?;
                d.set_item("airtime", jump.airtime)?;
                d.set_item("seconds", jump.seconds)?;
                Ok(d.unbind())
            })
            .collect()
    }

    #[doc = stub_doc!("NavMesh.travel_time")]
    fn travel_time(
        &self,
        start: &Bound<'_, PyAny>,
        end: &Bound<'_, PyAny>,
    ) -> PyResult<Option<f64>> {
        let (Some(s), Some(e)) = (self.resolve_area_arg(start)?, self.resolve_area_arg(end)?)
        else {
            return Ok(None);
        };
        Ok(self.nav.travel_time(s, e))
    }

    #[doc = stub_doc!("NavMesh.find_path")]
    #[pyo3(signature = (start, end, *, weight="distance"))]
    #[pyo3(text_signature = "($self, start, end, *, weight='distance')")]
    fn find_path(
        &self,
        start: &Bound<'_, PyAny>,
        end: &Bound<'_, PyAny>,
        weight: &str,
    ) -> PyResult<Vec<u32>> {
        let w = parse_path_weight(weight)?;
        let (Some(s), Some(e)) = (self.resolve_area_arg(start)?, self.resolve_area_arg(end)?)
        else {
            return Ok(Vec::new());
        };
        Ok(self.nav.find_path(s, e, w))
    }
}

/// One living player for [`compute_map_control`]:
/// `(x, y, z, side, crouched, blind, yaw)`. `side` is `"terrorist"` /
/// `"counter-terrorist"` (or `"t"` / `"ct"`); other sides are dropped. `yaw` is
/// the eye-angle yaw in degrees and may be `None`; only `method="vision"` reads it.
type PlayerObs = (f32, f32, f32, String, bool, bool, Option<f32>);
/// A sphere occluder for [`compute_map_control`]: `(x, y, z, radius)`.
type Sphere = (f32, f32, f32, f32);

/// Map a side string to a [`Team`], or `None` for a side that holds no control
/// (unassigned / spectator).
fn parse_team(side: &str) -> Option<Team> {
    match side.to_ascii_lowercase().as_str() {
        "t" | "terrorist" => Some(Team::T),
        "ct" | "counter-terrorist" => Some(Team::Ct),
        _ => None,
    }
}

#[doc = stub_doc!("compute_map_control")]
#[pyfunction]
#[pyo3(signature = (
    nav,
    players,
    *,
    visibility=None,
    method="vision",
    smokes=Vec::new(),
    fires=Vec::new(),
    detail=true,
    eye_height=64.0,
    crouch_eye_height=46.0,
    target_height=46.0,
    max_distance=None,
    contest_margin=200.0,
    fov=90.0,
))]
#[pyo3(
    text_signature = "(nav, players, *, visibility=None, method='vision', smokes=[], fires=[], \
                       detail=True, eye_height=64.0, crouch_eye_height=46.0, target_height=46.0, \
                       max_distance=None, contest_margin=200.0, fov=90.0)"
)]
#[allow(clippy::too_many_arguments)]
fn compute_map_control(
    py: Python<'_>,
    nav: PyRef<'_, NavMesh>,
    players: Vec<PlayerObs>,
    visibility: Option<PyRef<'_, VisibilityChecker>>,
    method: &str,
    smokes: Vec<Sphere>,
    fires: Vec<Sphere>,
    detail: bool,
    eye_height: f32,
    crouch_eye_height: f32,
    target_height: f32,
    max_distance: Option<f32>,
    contest_margin: f64,
    fov: f32,
) -> PyResult<Py<PyDict>> {
    let observers: Vec<Observer> = players
        .iter()
        .filter_map(|(x, y, z, side, crouched, blind, yaw)| {
            parse_team(side).map(|team| Observer {
                pos: [*x, *y, *z],
                team,
                crouched: *crouched,
                blind: *blind,
                yaw: *yaw,
            })
        })
        .collect();

    let params = McParams {
        eye_height,
        crouch_eye_height,
        target_height,
        max_distance,
        contest_margin,
        fov,
    };
    let to_occluders = |spheres: &[Sphere]| {
        spheres
            .iter()
            .map(|(x, y, z, r)| Occluder {
                center: [*x, *y, *z],
                radius: *r,
            })
            .collect::<Vec<_>>()
    };

    let result = match method.to_ascii_lowercase().as_str() {
        line_of_sight @ ("vision" | "raycast") => {
            let vc = visibility.as_ref().ok_or_else(|| {
                PyValueError::new_err(format!(
                    "method={line_of_sight:?} requires a VisibilityChecker (pass visibility=...)"
                ))
            })?;
            // The two share everything but the field-of-view cone.
            let model = if line_of_sight == "vision" {
                vision_control
            } else {
                raycast_control
            };
            model(
                &nav.nav,
                &vc.mesh,
                &observers,
                &to_occluders(&smokes),
                &params,
            )
        }
        "reachability" | "reach" => {
            reachability_control(&nav.nav, &observers, &to_occluders(&fires), &params)
        }
        other => {
            return Err(PyValueError::new_err(format!(
                "unknown method {other:?}; expected 'vision', 'raycast' or 'reachability'"
            )));
        }
    };

    let d = PyDict::new(py);
    d.set_item("ct_fraction", result.ct_fraction)?;
    d.set_item("t_fraction", result.t_fraction)?;
    d.set_item("contested_fraction", result.contested_fraction)?;
    d.set_item("neutral_fraction", result.neutral_fraction)?;
    d.set_item("net_control", result.net_control)?;
    if detail {
        let n = result.areas.len();
        let (mut ids, mut control, mut ct, mut t) = (
            Vec::with_capacity(n),
            Vec::with_capacity(n),
            Vec::with_capacity(n),
            Vec::with_capacity(n),
        );
        for a in &result.areas {
            ids.push(a.area_id);
            control.push(a.control.as_str());
            ct.push(a.ct);
            t.push(a.t);
        }
        d.set_item("area_ids", ids)?;
        d.set_item("control", control)?;
        d.set_item("ct", ct)?;
        d.set_item("t", t)?;
    }
    Ok(d.unbind())
}

/// A row field type and the Polars column its values become.
trait ColumnValue {
    fn column<'a>(name: &str, values: impl Iterator<Item = &'a Self>) -> Column
    where
        Self: 'a;
}

macro_rules! copied_columns {
    ($($ty:ty),+ $(,)?) => {$(
        impl ColumnValue for $ty {
            fn column<'a>(name: &str, values: impl Iterator<Item = &'a Self>) -> Column
            where
                Self: 'a,
            {
                Column::new(name.into(), values.copied().collect::<Vec<_>>())
            }
        }
    )+};
}

copied_columns!(
    bool,
    i32,
    u32,
    u64,
    f32,
    &'static str,
    Option<bool>,
    Option<i32>,
    Option<u32>,
    Option<f32>,
);

impl ColumnValue for Option<u64> {
    fn column<'a>(name: &str, values: impl Iterator<Item = &'a Self>) -> Column {
        nullable_u64_column(name, values.copied())
    }
}

impl ColumnValue for String {
    fn column<'a>(name: &str, values: impl Iterator<Item = &'a Self>) -> Column {
        Column::new(name.into(), values.map(String::as_str).collect::<Vec<_>>())
    }
}

impl ColumnValue for Option<String> {
    fn column<'a>(name: &str, values: impl Iterator<Item = &'a Self>) -> Column {
        Column::new(
            name.into(),
            values.map(Option::as_deref).collect::<Vec<_>>(),
        )
    }
}

/// A dataset row type that becomes one DataFrame column per listed field.
trait Rows: Sized + Sync {
    fn frame(rows: &[Self]) -> PolarsResult<DataFrame>;
}

/// Implement [`Rows`] from a column list in output order. `column = field`
/// names a column after something other than its field.
macro_rules! rows {
    (@field $row:ident, $column:ident) => { &$row.$column };
    (@field $row:ident, $column:ident, $field:ident) => { &$row.$field };
    ($($ty:ty { $($column:ident $(= $field:ident)?),+ $(,)? })+) => {$(
        impl Rows for $ty {
            fn frame(rows: &[Self]) -> PolarsResult<DataFrame> {
                df_from_columns(vec![$(
                    ColumnValue::column(
                        stringify!($column),
                        rows.iter().map(|row| rows!(@field row, $column $(, $field)?)),
                    ),
                )+])
            }
        }
    )+};
}

struct KillAssist {
    tick: i32,
    attacker_steamid: Option<u64>,
    victim_steamid: Option<u64>,
    steamid: u64,
    flash: bool,
}

rows! {
    KillAssist { tick, attacker_steamid, victim_steamid, steamid, flash }
    Round {
        round_num, start_tick, freeze_end_tick, end_tick, official_end_tick, winner,
        winner_side, reason, reason_name, is_knife_round,
    }
    RoundEconomy { round_num, side, equipment_value, buy_type, n_players }
    Kill {
        attacker_entity_id, attacker_entity_serial, attacker_steamid, attacker_name,
        attacker_side, attacker_x, attacker_y, attacker_z,
        victim_entity_id, victim_entity_serial, victim_steamid, victim_name,
        victim_side, victim_x, victim_y, victim_z,
        assister_entity_id, assister_entity_serial, assister_steamid, assister_name,
        assister_side, assister_x, assister_y, assister_z,
        weapon, headshot, assist_flash, dominated, noscope, penetrated, revenge, thrusmoke,
        hitgroup, hitgroup_name, is_trade, victim_traded, traded_death_tick, traded_steamid, tick,
    }
    Damage {
        attacker_entity_id, attacker_entity_serial, attacker_steamid, attacker_name,
        attacker_side, attacker_x, attacker_y, attacker_z,
        victim_entity_id, victim_entity_serial, victim_steamid, victim_name,
        victim_side, victim_x, victim_y, victim_z,
        weapon, dmg_health, dmg_armor, hitgroup, hitgroup_name,
        health_pre, health_post, armor_pre, armor_post, tick,
    }
    BombEvent { tick, event, entity_id, entity_serial, steamid, name, bombsite, x, y, z }
    Grenade {
        tick, thrower_name, thrower_steamid, thrower_side, type = grenade_type,
        entity_id, entity_serial, x, y, z, start_tick, end_tick,
    }
    Fire {
        start_tick, end_tick, thrower_name, thrower_steamid, thrower_side, type = fire_type,
        entity_id, entity_serial, x, y, z,
    }
    Smoke {
        start_tick, end_tick, thrower_name, thrower_steamid, thrower_side,
        entity_id, entity_serial, x, y, z,
    }
    Shot {
        tick, entity_id, entity_serial, steamid, name, side, x, y, z, pitch, yaw,
        weapon, scoped, inaccuracy, num_bullets_remaining,
    }
    Player { steamid, name, side, team_clan_name }
    ItemEvent {
        tick, entity_id, entity_serial, action, steamid, name, side, item, x, y, z,
        original_owner_steamid, cost, near_buy_zone,
    }
    Blind {
        tick,
        attacker_entity_id, attacker_entity_serial, attacker_steamid, attacker_name,
        attacker_side, attacker_x, attacker_y, attacker_z,
        victim_entity_id, victim_entity_serial, victim_steamid, victim_name,
        victim_side, victim_x, victim_y, victim_z,
        duration,
    }
    ChatMessage { tick, entity_index, name, message, channel }
    PlayerStats {
        steamid, name, rounds_played, kills, deaths, assists, flash_assists,
        headshot_kills, headshot_pct, opening_kills, opening_deaths, traded_deaths,
        multikill_2k, multikill_3k, multikill_4k, multikill_5k, kast, adr,
        clutches_played, clutches_won, clutch_1v1, clutch_1v2, clutch_1v3, clutch_1v4,
        clutch_1v5, utility_damage, flashes_thrown, enemies_flashed, flash_duration_dealt,
    }
}

/// Resolve each prop name to a packed field key for a given serializer.
fn resolve_keys(serializer: &Serializer, props: &[String]) -> Vec<Option<u64>> {
    props
        .iter()
        .map(|p| serializer.resolve_field_key(p))
        .collect()
}

/// Read a resolved field from an entity (borrowed; not formatted).
fn read_field(entity: &Entity, key: Option<u64>) -> Option<&FieldValue> {
    key.and_then(|k| entity.fields.get(&k))
}

/// Convert an integer field to `u64`.
///
/// Return `None` if the value is negative or is not an integer.
fn field_u64(value: &FieldValue) -> Option<u64> {
    match value {
        FieldValue::U64(number) => Some(*number),
        FieldValue::U32(number) => Some(u64::from(*number)),
        FieldValue::I64(number) => u64::try_from(*number).ok(),
        FieldValue::I32(number) => u64::try_from(*number).ok(),
        _ => None,
    }
}

/// Field-path prefix of a pawn's networked origin (cell index + in-cell offset).
const ORIGIN_PATH: &str = "CBodyComponent.m_skeletonInstance.m_vecOrigin";
const VELOCITY_PATHS: [&str; 3] = [
    "m_vecVelocity.m_vecX",
    "m_vecVelocity.m_vecY",
    "m_vecVelocity.m_vecZ",
];

/// Default player properties for `ticks()` when none are given: world position
/// plus the common scalar state.
fn default_tick_props() -> Vec<String> {
    ["X", "Y", "Z", "health", "armor", "team_num"]
        .into_iter()
        .map(String::from)
        .collect()
}

/// A resolved `ticks` property: either a computed world-position axis or a raw
/// field key on the pawn and/or controller serializer.
#[derive(Clone, Copy)]
enum ResolvedProp {
    /// World position axis (0 = X, 1 = Y, 2 = Z), computed from cell + offset.
    Position(usize),
    /// Three-dimensional magnitude of the pawn's networked velocity vector.
    VelocityMagnitude,
    Field {
        pawn: Option<u64>,
        ctrl: Option<u64>,
    },
}

/// Map a (possibly friendly) property name to its raw network path, then resolve
/// it against the pawn and controller serializers. `X`/`Y`/`Z` are computed
/// world position; unrecognized names pass through as raw field paths.
fn resolve_prop(
    name: &str,
    pawn_ser: Option<&Serializer>,
    ctrl_ser: Option<&Serializer>,
) -> ResolvedProp {
    match name {
        "X" | "x" => return ResolvedProp::Position(0),
        "Y" | "y" => return ResolvedProp::Position(1),
        "Z" | "z" => return ResolvedProp::Position(2),
        "velocity" | "speed" => return ResolvedProp::VelocityMagnitude,
        _ => {}
    }
    let path = raw_player_path(name);
    ResolvedProp::Field {
        pawn: pawn_ser.and_then(|s| s.resolve_field_key(path)),
        ctrl: ctrl_ser.and_then(|s| s.resolve_field_key(path)),
    }
}

fn raw_player_path(name: &str) -> &str {
    match name {
        "health" | "hp" => "m_iHealth",
        "armor" => "m_ArmorValue",
        "team" | "team_num" => "m_iTeamNum",
        "name" => "m_iszPlayerName",
        "money" => "m_pInGameMoneyServices.m_iAccount",
        "score" => "m_iScore",
        "velocity_x" | "vx" => "m_vecVelocity.m_vecX",
        "velocity_y" | "vy" => "m_vecVelocity.m_vecY",
        "velocity_z" | "vz" => "m_vecVelocity.m_vecZ",
        other => other,
    }
}

/// Player field keys and resolved props for one `ticks` pass, resolved once (the
/// pawn/controller serializers are stable across the demo).
struct PlayerTickKeys {
    pawn_id: i32,
    /// Pawn's `m_hController` handle and the controller's `m_steamID`.
    controller: Option<u64>,
    original_controller: Option<u64>,
    steamid: Option<u64>,
    /// Cell index and in-cell offset keys per axis, for computed position.
    cell: [Option<u64>; 3],
    offset: [Option<u64>; 3],
    velocity: [Option<u64>; 3],
    props: Vec<ResolvedProp>,
}

impl PlayerTickKeys {
    fn property_paths(&self, props: &[String]) -> Vec<(&'static str, Vec<String>)> {
        let mut pawn = vec!["m_hController".into(), "m_hOriginalController".into()];
        let mut controller = vec!["m_steamID".into()];
        for (name, prop) in props.iter().zip(&self.props) {
            match *prop {
                ResolvedProp::Position(axis) => {
                    let axis = ["X", "Y", "Z"][axis];
                    pawn.extend(
                        ["m_cell", "m_vec"].map(|field| format!("{ORIGIN_PATH}.{field}{axis}")),
                    );
                }
                ResolvedProp::VelocityMagnitude => pawn.extend(VELOCITY_PATHS.map(str::to_owned)),
                ResolvedProp::Field { pawn: pk, ctrl: ck } => {
                    let path = raw_player_path(name);
                    if pk.is_some() {
                        pawn.push(path.to_owned());
                    }
                    if ck.is_some() {
                        controller.push(path.to_owned());
                    }
                }
            }
        }
        vec![(PLAYER_CLASSES[0], pawn), (PLAYER_CLASSES[1], controller)]
    }

    fn resolve(ctx: &Context, props: &[String]) -> Self {
        let pawn_ser = ctx.serializers().get(PLAYER_CLASSES[0]);
        let ctrl_ser = ctx.serializers().get(PLAYER_CLASSES[1]);
        let axis = |name: &str| {
            pawn_ser.and_then(|s| s.resolve_field_key(&format!("{ORIGIN_PATH}.{name}")))
        };
        PlayerTickKeys {
            pawn_id: ctx.class_info().id_of(PLAYER_CLASSES[0]).unwrap_or(-1),
            controller: pawn_ser.and_then(|s| s.resolve_field_key("m_hController")),
            original_controller: pawn_ser
                .and_then(|s| s.resolve_field_key("m_hOriginalController")),
            steamid: ctrl_ser.and_then(|s| s.resolve_field_key("m_steamID")),
            cell: [axis("m_cellX"), axis("m_cellY"), axis("m_cellZ")],
            offset: [axis("m_vecX"), axis("m_vecY"), axis("m_vecZ")],
            velocity: VELOCITY_PATHS
                .map(|path| pawn_ser.and_then(|serializer| serializer.resolve_field_key(path))),
            props: props
                .iter()
                .map(|p| resolve_prop(p, pawn_ser, ctrl_ser))
                .collect(),
        }
    }
}

/// Compute a pawn's world position on one axis from its cell index and in-cell
/// offset, or `None` if either is absent this tick.
fn read_position(pawn: &Entity, cell_key: Option<u64>, off_key: Option<u64>) -> Option<f32> {
    let cell = i32::try_from(field_as_int(read_field(pawn, cell_key)?)?).ok()?;
    let offset = field_as_f32(read_field(pawn, off_key)?)?;
    Some(cell_to_world(cell, offset))
}

/// Resolve a current or remembered controller, then the recorded original.
/// Cache full identities so neither a reused pawn nor controller slot inherits
/// another player's fields. The original is needed for dead pawns at keyframes.
#[inline]
fn tick_controller<'a, S: std::hash::BuildHasher>(
    pawn: &Entity,
    entities: &'a EntityContainer,
    current_key: Option<u64>,
    original_key: Option<u64>,
    remembered: &mut HashMap<EntityId, EntityId, S>,
    on_missing: impl FnOnce(Option<EntityId>),
) -> Option<&'a Entity> {
    let resolve = |key| {
        pawn.get_handle(key)
            .and_then(|handle| entities.get_by_handle(handle))
            .filter(|entity| entity.class_name.as_ref() == PLAYER_CLASSES[1])
    };
    if let Some(controller) = pawn
        .get_handle(current_key)
        .and_then(|handle| entities.get_by_handle(handle))
    {
        remembered.insert(pawn.id(), controller.id());
        return Some(controller);
    }
    if let Some(controller) = remembered
        .get(&pawn.id())
        .and_then(|id| entities.get(id.index).filter(|entity| entity.id() == *id))
    {
        return Some(controller);
    }
    let original = resolve(original_key);
    if !remembered.contains_key(&pawn.id()) {
        on_missing(original.map(Entity::id));
    }
    let controller = original?;
    remembered.insert(pawn.id(), controller.id());
    Some(controller)
}

/// Decode player rows in tick order, retrying a failed restart from signon.
fn player_tick_parts(parser: &Parser, props: &[String]) -> Result<Vec<TickSegment>, awpy::Error> {
    let filter: HashSet<&str> = HashSet::from(PLAYER_CLASSES);

    let ctx = parser.parse_init()?;
    let keys = PlayerTickKeys::resolve(&ctx, props);
    let selection = parser.tick_property_filter(keys.property_paths(props))?;
    let run = |segment: Option<awpy::demo::Segment>| {
        let (start, end) = segment.unwrap_or((None, i32::MAX));
        let mut part = PlayerPart::new(props.len());
        let mut runtime_keys = None;
        parser.decode_segment_with_properties(start, end, &filter, selection.as_ref(), |ctx| {
            let k = if selection.is_some() {
                &keys
            } else {
                runtime_keys.get_or_insert_with(|| PlayerTickKeys::resolve(ctx, props))
            };
            part.players
                .visit(ctx.tick(), ctx.entities(), k, &mut part.rows);
        })?;
        Ok(part)
    };
    let controller = keys
        .props
        .iter()
        .any(|p| matches!(p, ResolvedProp::Field { ctrl: Some(_), .. }));
    let parts = if let Some(properties) = selection.as_ref().filter(|_| controller) {
        parser.collect_player_snapshots(
            &filter,
            properties,
            || PlayerPart::new(props.len()),
            |part, tick, entities| part.players.visit(tick, entities, &keys, &mut part.rows),
            PlayerPart::continuous,
        )?
    } else {
        parser.map_segments(selection.is_some(), run)?
    };
    Ok(parts.into_iter().map(|part| part.rows).collect())
}

/// One keyframe segment's accumulated tick rows, merged with its peers afterward.
struct TickSegment {
    ticks: Vec<i64>,
    /// Pawn identity per row. A cold-restarted segment lacks the sticky
    /// pawn→controller link at its first ticks, so `steamid` is resolved after
    /// the merge from a global identity→steamid map.
    pawn_ids: Vec<EntityId>,
    /// Steam id seen for each pawn identity anywhere in this segment.
    identity_steamid: FxHashMap<EntityId, u64>,
    cols: Vec<TickColumn>,
}

impl TickSegment {
    fn new(num_props: usize) -> Self {
        Self {
            ticks: Vec::new(),
            pawn_ids: Vec::new(),
            identity_steamid: FxHashMap::default(),
            cols: (0..num_props).map(|_| TickColumn::new()).collect(),
        }
    }
}

struct PlayerPart {
    rows: TickSegment,
    players: TickPlayers,
}

impl PlayerPart {
    fn new(num_props: usize) -> Self {
        Self {
            rows: TickSegment::new(num_props),
            players: TickPlayers::default(),
        }
    }

    /// Validate each worker's inferred controller links against earlier workers.
    fn continuous(parts: &[Self]) -> bool {
        let mut links = FxHashMap::default();
        parts.windows(2).all(|pair| {
            let (left, right) = (&pair[0], &pair[1]);
            links.extend(left.players.pawn_to_ctrl.iter().map(|(&p, &c)| (p, c)));
            right.players.missing_links.iter().all(|(pawn, inferred)| {
                links
                    .get(pawn)
                    .is_none_or(|prior| Some(prior) == inferred.as_ref())
            })
        })
    }
}

#[derive(Default)]
struct TickPlayers {
    pawn_slots: Option<Vec<i32>>,
    pawn_to_ctrl: FxHashMap<EntityId, EntityId>,
    // First fallback used before this worker learned a controller for the pawn.
    missing_links: FxHashMap<EntityId, Option<EntityId>>,
}

impl TickPlayers {
    fn visit(
        &mut self,
        tick: i32,
        entities: &EntityContainer,
        k: &PlayerTickKeys,
        seg: &mut TickSegment,
    ) {
        let slots = self.pawn_slots.get_or_insert_with(|| {
            entities
                .iter()
                .filter_map(|(i, e)| (e.class_id == k.pawn_id).then_some(i))
                .collect()
        });
        for change in entities.entity_changes() {
            if change.class_id == k.pawn_id
                && matches!(
                    change.kind,
                    awpy::EntityChangeKind::Created | awpy::EntityChangeKind::Reactivated
                )
                && let Err(pos) = slots.binary_search(&change.index)
            {
                slots.insert(pos, change.index);
            }
        }
        for pawn in slots.iter().filter_map(|&i| entities.get(i)) {
            if !pawn.active || pawn.class_id != k.pawn_id {
                continue;
            }
            let pawn_id = pawn.id();
            let controller = tick_controller(
                pawn,
                entities,
                k.controller,
                k.original_controller,
                &mut self.pawn_to_ctrl,
                |id| {
                    self.missing_links.entry(pawn_id).or_insert(id);
                },
            );
            seg.ticks.push(i64::from(tick));
            seg.pawn_ids.push(pawn_id);
            if let Some(sid) = controller
                .and_then(|c| read_field(c, k.steamid))
                .and_then(field_u64)
            {
                seg.identity_steamid.insert(pawn_id, sid);
            }
            for (i, prop) in k.props.iter().enumerate() {
                match *prop {
                    ResolvedProp::Position(axis) => {
                        match read_position(pawn, k.cell[axis], k.offset[axis]) {
                            Some(f) => seg.cols[i].push(Some(&FieldValue::F32(f))),
                            None => seg.cols[i].push(None),
                        }
                    }
                    ResolvedProp::VelocityMagnitude => {
                        let velocity = k
                            .velocity
                            .map(|key| read_field(pawn, key).and_then(field_as_f32));
                        if let [Some(x), Some(y), Some(z)] = velocity {
                            let speed = FieldValue::F32(x.mul_add(x, y.mul_add(y, z * z)).sqrt());
                            seg.cols[i].push(Some(&speed));
                        } else {
                            seg.cols[i].push(None);
                        }
                    }
                    ResolvedProp::Field { pawn: pk, ctrl: ck } => {
                        let val = read_field(pawn, pk)
                            .or_else(|| controller.and_then(|c| read_field(c, ck)));
                        seg.cols[i].push(val);
                    }
                }
            }
        }
    }
}

/// String values stored while a tick column is built.
///
/// Network strings often stay unchanged for many ticks. Share equal values in
/// each segment to avoid one allocation for every output row.
struct InternedStrings {
    values: Vec<Option<Arc<str>>>,
    interned: HashMap<String, Arc<str>>,
}

impl InternedStrings {
    fn with_nulls(n: usize) -> Self {
        Self {
            values: vec![None; n],
            interned: HashMap::new(),
        }
    }

    fn from_strings(values: Vec<Option<String>>) -> Self {
        let mut output = Self {
            values: Vec::with_capacity(values.len()),
            interned: HashMap::new(),
        };
        for value in values {
            match value {
                Some(value) => output.push_str(&value),
                None => output.push_null(),
            }
        }
        output
    }

    fn push_null(&mut self) {
        self.values.push(None);
    }

    fn push_value(&mut self, value: &FieldValue) {
        if let FieldValue::String(bytes) = value {
            let text = String::from_utf8_lossy(bytes);
            self.push_str(text.as_ref());
        } else {
            self.push_str(&format!("{value}"));
        }
    }

    fn push_str(&mut self, value: &str) {
        let value = match self.interned.get(value) {
            Some(value) => Arc::clone(value),
            None => {
                let interned: Arc<str> = Arc::from(value);
                self.interned
                    .insert(value.to_owned(), Arc::clone(&interned));
                interned
            }
        };
        self.values.push(Some(value));
    }

    fn append(mut self, other: Self) -> Self {
        self.values.extend(other.values);
        self.interned.extend(other.interned);
        self
    }

    fn pad_front(mut self, n: usize) -> Self {
        self.values = std::iter::repeat_n(None, n).chain(self.values).collect();
        self
    }

    fn pad_back(&mut self, n: usize) {
        self.values.extend(std::iter::repeat_n(None, n));
    }

    fn into_column(self, name: &str) -> Column {
        StringChunked::from_iter_options(
            name.into(),
            self.values.iter().map(|value| value.as_deref()),
        )
        .into_column()
    }

    fn into_strings(self) -> Vec<Option<String>> {
        self.values
            .into_iter()
            .map(|value| value.map(|value| value.to_string()))
            .collect()
    }
}

/// Accumulates one [`Demo::ticks`] output column, picking a native Polars dtype
/// from the values it sees rather than stringifying everything: integer fields
/// become Int64, floats Float64, bools Boolean, and strings/vectors Utf8. A
/// column that mixes integers and floats widens to Float64; any other mix falls
/// back to Utf8 (best-effort — such a column is pathological). A column that is
/// only ever absent stays all-null Utf8, as before.
enum TickColumn {
    /// No concrete value yet — a run of `n` leading nulls.
    Empty(usize),
    Bool(Vec<Option<bool>>),
    Int(Vec<Option<i64>>),
    Float(Vec<Option<f64>>),
    Str(InternedStrings),
}

impl TickColumn {
    fn new() -> Self {
        TickColumn::Empty(0)
    }

    fn push(&mut self, value: Option<&FieldValue>) {
        match value {
            None => self.push_null(),
            Some(v) => self.push_value(v),
        }
    }

    fn push_null(&mut self) {
        match self {
            TickColumn::Empty(n) => *n += 1,
            TickColumn::Bool(v) => v.push(None),
            TickColumn::Int(v) => v.push(None),
            TickColumn::Float(v) => v.push(None),
            TickColumn::Str(v) => v.push_null(),
        }
    }

    fn push_value(&mut self, v: &FieldValue) {
        // Establish the column's dtype from the first concrete value, back-filling
        // the leading nulls; thereafter coerce/promote to keep it consistent.
        if let TickColumn::Empty(n) = self {
            *self = TickColumn::seed(*n, v);
            return;
        }
        match (self, field_as_int(v), field_as_float(v), field_as_bool(v)) {
            (TickColumn::Int(col), Some(i), _, _) => col.push(Some(i)),
            (TickColumn::Float(col), _, Some(f), _) => col.push(Some(f)),
            // An integer arriving in a float column just widens to f64.
            (TickColumn::Float(col), Some(i), None, _) => col.push(Some(i as f64)),
            (TickColumn::Bool(col), _, _, Some(b)) => col.push(Some(b)),
            (this @ TickColumn::Int(_), None, Some(f), _) => {
                // A float arriving in an int column widens the whole column.
                this.widen_int_to_float();
                if let TickColumn::Float(col) = this {
                    col.push(Some(f));
                }
            }
            (this, ..) => {
                // Any other mix (e.g. string vs number) falls back to strings.
                this.widen_to_str();
                if let TickColumn::Str(col) = this {
                    col.push_value(v);
                }
            }
        }
    }

    /// A fresh column seeded with `nulls` leading nulls then the first value.
    fn seed(nulls: usize, v: &FieldValue) -> TickColumn {
        if let Some(i) = field_as_int(v) {
            let mut col = vec![None; nulls];
            col.push(Some(i));
            TickColumn::Int(col)
        } else if let Some(f) = field_as_float(v) {
            let mut col = vec![None; nulls];
            col.push(Some(f));
            TickColumn::Float(col)
        } else if let FieldValue::Bool(b) = v {
            let mut col = vec![None; nulls];
            col.push(Some(*b));
            TickColumn::Bool(col)
        } else {
            let mut col = InternedStrings::with_nulls(nulls);
            col.push_value(v);
            TickColumn::Str(col)
        }
    }

    fn widen_int_to_float(&mut self) {
        if let TickColumn::Int(col) = self {
            let floats = col.iter().map(|o| o.map(|i| i as f64)).collect();
            *self = TickColumn::Float(floats);
        }
    }

    fn widen_to_str(&mut self) {
        let strs: Vec<Option<String>> = match self {
            TickColumn::Empty(n) => vec![None; *n],
            TickColumn::Bool(v) => v.iter().map(|o| o.map(|b| b.to_string())).collect(),
            TickColumn::Int(v) => v.iter().map(|o| o.map(|i| i.to_string())).collect(),
            TickColumn::Float(v) => v.iter().map(|o| o.map(|f| f.to_string())).collect(),
            TickColumn::Str(_) => return,
        };
        *self = TickColumn::Str(InternedStrings::from_strings(strs));
    }

    fn into_column(self, name: &str) -> Column {
        match self {
            TickColumn::Empty(n) => Column::new(name.into(), vec![None::<String>; n]),
            TickColumn::Bool(v) => Column::new(name.into(), v),
            TickColumn::Int(v) => Column::new(name.into(), v),
            TickColumn::Float(v) => Column::new(name.into(), v),
            TickColumn::Str(v) => v.into_column(name),
        }
    }

    /// Concatenate per-segment columns into one (parallel `ticks` merges the
    /// segments' columns), reconciling dtypes exactly as `push` does: int + float
    /// widen to float, incompatible mixes fall back to strings, and an all-absent
    /// column stays null.
    fn concat(parts: Vec<TickColumn>) -> TickColumn {
        parts
            .into_iter()
            .reduce(Self::append)
            .unwrap_or(Self::Empty(0))
    }

    fn append(self, other: TickColumn) -> TickColumn {
        use TickColumn::*;
        match (self, other) {
            (Empty(a), other) => other.pad_front(a),
            (this, Empty(b)) => this.pad_back(b),
            (Bool(mut a), Bool(b)) => {
                a.extend(b);
                Bool(a)
            }
            (Int(mut a), Int(b)) => {
                a.extend(b);
                Int(a)
            }
            (Float(mut a), Float(b)) => {
                a.extend(b);
                Float(a)
            }
            (Str(a), Str(b)) => Str(a.append(b)),
            // An int/float mix widens the whole column to float.
            (Int(a), Float(b)) => {
                let mut f: Vec<_> = a
                    .into_iter()
                    .map(|value| value.map(|value| value as f64))
                    .collect();
                f.extend(b);
                Float(f)
            }
            (Float(mut a), Int(b)) => {
                a.extend(b.into_iter().map(|value| value.map(|value| value as f64)));
                Float(a)
            }
            // Anything else falls back to strings.
            (a, b) => {
                let mut s = a.into_strs();
                s.extend(b.into_strs());
                Str(InternedStrings::from_strings(s))
            }
        }
    }

    /// Prepend `n` leading nulls, adopting this column's own dtype.
    fn pad_front(self, n: usize) -> TickColumn {
        use TickColumn::*;
        match self {
            Empty(m) => Empty(m + n),
            Bool(v) => Bool(std::iter::repeat_n(None, n).chain(v).collect()),
            Int(v) => Int(std::iter::repeat_n(None, n).chain(v).collect()),
            Float(v) => Float(std::iter::repeat_n(None, n).chain(v).collect()),
            Str(v) => Str(v.pad_front(n)),
        }
    }

    /// Append `n` trailing nulls.
    fn pad_back(mut self, n: usize) -> TickColumn {
        use TickColumn::*;
        match &mut self {
            Empty(m) => *m += n,
            Bool(v) => v.extend(std::iter::repeat_n(None, n)),
            Int(v) => v.extend(std::iter::repeat_n(None, n)),
            Float(v) => v.extend(std::iter::repeat_n(None, n)),
            Str(v) => v.pad_back(n),
        }
        self
    }

    fn into_strs(self) -> Vec<Option<String>> {
        match self {
            TickColumn::Empty(n) => vec![None; n],
            TickColumn::Bool(v) => v.into_iter().map(|o| o.map(|b| b.to_string())).collect(),
            TickColumn::Int(v) => v.into_iter().map(|o| o.map(|i| i.to_string())).collect(),
            TickColumn::Float(v) => v.into_iter().map(|o| o.map(|f| f.to_string())).collect(),
            TickColumn::Str(v) => v.into_strings(),
        }
    }
}

/// Convert an integer field to `i64`.
///
/// Return `None` if an unsigned value is too large.
fn field_as_int(value: &FieldValue) -> Option<i64> {
    match value {
        FieldValue::I32(number) => Some(i64::from(*number)),
        FieldValue::I64(number) => Some(*number),
        FieldValue::U32(number) => Some(i64::from(*number)),
        FieldValue::U64(number) => i64::try_from(*number).ok(),
        _ => None,
    }
}

fn field_as_f32(value: &FieldValue) -> Option<f32> {
    match value {
        FieldValue::F32(number) => Some(*number),
        _ => None,
    }
}

fn field_as_float(value: &FieldValue) -> Option<f64> {
    field_as_f32(value).map(f64::from)
}

fn field_as_bool(v: &FieldValue) -> Option<bool> {
    match v {
        FieldValue::Bool(x) => Some(*x),
        _ => None,
    }
}

/// Build a `tick` + per-key DataFrame from a set of game events.
fn events_to_frame(events: &[&GameEvent]) -> PolarsResult<DataFrame> {
    // Collect each key name once. Keep the order in which each name first occurs.
    let mut seen = HashSet::new();
    let mut key_order: Vec<&str> = Vec::new();
    for event in events {
        for (key, _) in &event.keys {
            if seen.insert(key.as_str()) {
                key_order.push(key);
            }
        }
    }

    let ticks: Vec<i64> = events.iter().map(|event| i64::from(event.tick)).collect();
    let mut columns: Vec<Column> = vec![Column::new("tick".into(), ticks)];

    for key in key_order {
        let values: Vec<Option<&str>> = events
            .iter()
            .map(|e| {
                e.keys
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.as_str())
            })
            .collect();
        columns.push(Column::new(key.into(), values));
    }

    df_from_columns(columns)
}

fn polars_err(e: PolarsError) -> PyErr {
    InvalidDemoError::new_err(format!("dataframe error: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_entity(index: i32, serial: u32, class: &str) -> Entity {
        Entity::from_fields(index, serial, 0, class, true, Default::default()).unwrap()
    }

    fn handle(entity: &Entity) -> FieldValue {
        FieldValue::U32(entity.serial * (awpy::ENTITY_HANDLE_INDEX_MASK + 1) + entity.index as u32)
    }

    fn adjacent_parts() -> [PlayerPart; 2] {
        [(); 2].map(|_| PlayerPart::new(0))
    }

    #[test]
    fn matching_controller_restarts_pass_validation() {
        assert!(PlayerPart::continuous(&adjacent_parts()));
    }

    #[test]
    #[ignore = "requires FURIA-BetBoom Mirage in AWPY_TEST_DEMO and AWPY_TICK_SEGMENTS=4"]
    fn score_uses_all_four_verified_mirage_segments() {
        let path = PathBuf::from(std::env::var_os("AWPY_TEST_DEMO").unwrap());
        let parser = Parser::from_file(&path).unwrap();
        assert_eq!(
            player_tick_parts(&parser, &["score".into()]).unwrap().len(),
            4
        );
    }

    #[test]
    fn a_sticky_link_from_an_earlier_segment_rejects_a_conflicting_original() {
        let [mut left, middle] = adjacent_parts();
        let [_, mut right] = adjacent_parts();
        let pawn = EntityId::new(8, 1);
        left.players.pawn_to_ctrl.insert(pawn, EntityId::new(2, 1));
        right
            .players
            .missing_links
            .insert(pawn, Some(EntityId::new(3, 1)));
        assert!(!PlayerPart::continuous(&[left, middle, right]));
    }

    #[test]
    fn tick_controller_prefers_the_current_handle() {
        let mut entities = EntityContainer::new();
        let current = identity_entity(1, 1, PLAYER_CLASSES[1]);
        let original = identity_entity(2, 1, PLAYER_CLASSES[1]);
        let mut pawn = identity_entity(3, 1, PLAYER_CLASSES[0]);
        pawn.fields.insert(0, handle(&current));
        pawn.fields.insert(1, handle(&original));
        entities.insert(current).unwrap();
        entities.insert(original).unwrap();
        let controller = tick_controller(
            &pawn,
            &entities,
            Some(0),
            Some(1),
            &mut HashMap::new(),
            |_| {},
        );
        assert_eq!(controller.unwrap().index, 1);
    }

    #[test]
    fn tick_controller_uses_original_after_a_cold_start() {
        let mut entities = EntityContainer::new();
        let original = identity_entity(1, 1, PLAYER_CLASSES[1]);
        let mut pawn = identity_entity(2, 1, PLAYER_CLASSES[0]);
        pawn.fields.insert(1, handle(&original));
        entities.insert(original).unwrap();
        let controller = tick_controller(
            &pawn,
            &entities,
            Some(0),
            Some(1),
            &mut HashMap::new(),
            |_| {},
        );
        assert_eq!(controller.unwrap().id(), EntityId::new(1, 1));
    }

    #[test]
    fn tick_controller_keeps_a_verified_link_when_the_field_clears() {
        let mut entities = EntityContainer::new();
        entities
            .insert(identity_entity(1, 1, PLAYER_CLASSES[1]))
            .unwrap();
        let pawn = identity_entity(2, 1, PLAYER_CLASSES[0]);
        let mut remembered = HashMap::from([(pawn.id(), EntityId::new(1, 1))]);
        let controller = tick_controller(&pawn, &entities, None, None, &mut remembered, |_| {});
        assert_eq!(controller.unwrap().id(), EntityId::new(1, 1));
    }

    #[test]
    fn tick_controller_rejects_a_reused_controller_slot() {
        let mut entities = EntityContainer::new();
        let old = identity_entity(1, 1, PLAYER_CLASSES[1]);
        let mut pawn = identity_entity(2, 1, PLAYER_CLASSES[0]);
        pawn.fields.insert(1, handle(&old));
        entities
            .insert(identity_entity(1, 2, PLAYER_CLASSES[1]))
            .unwrap();
        let mut remembered = HashMap::from([(pawn.id(), old.id())]);
        assert!(
            tick_controller(&pawn, &entities, None, Some(1), &mut remembered, |_| {}).is_none()
        );
    }

    #[test]
    fn tick_controller_rejects_the_wrong_entity_class() {
        let mut entities = EntityContainer::new();
        let wrong = identity_entity(1, 1, "CAK47");
        let mut pawn = identity_entity(2, 1, PLAYER_CLASSES[0]);
        pawn.fields.insert(1, handle(&wrong));
        entities.insert(wrong).unwrap();
        assert!(
            tick_controller(&pawn, &entities, None, Some(1), &mut HashMap::new(), |_| {}).is_none()
        );
    }

    #[test]
    fn tick_controller_does_not_reuse_a_previous_pawn_identity() {
        let mut entities = EntityContainer::new();
        entities
            .insert(identity_entity(1, 1, PLAYER_CLASSES[1]))
            .unwrap();
        let pawn = identity_entity(2, 2, PLAYER_CLASSES[0]);
        let mut remembered = HashMap::from([(EntityId::new(2, 1), EntityId::new(1, 1))]);
        assert!(tick_controller(&pawn, &entities, None, None, &mut remembered, |_| {}).is_none());
    }

    #[test]
    fn unsigned_conversion_rejects_negative_values() {
        assert_eq!(field_u64(&FieldValue::I32(-1)), None);
        assert_eq!(field_u64(&FieldValue::I64(-1)), None);
    }

    #[test]
    fn signed_conversion_rejects_large_unsigned_values() {
        assert_eq!(field_as_int(&FieldValue::U64(u64::MAX)), None);
    }
    #[test]
    fn nullable_u64_columns_keep_their_type_without_values() {
        let empty: [Option<u64>; 0] = [];
        let all_null = [None::<u64>, None];

        for values in [&empty[..], &all_null[..]] {
            let column = nullable_u64_column("steamid", values.iter().copied());

            assert_eq!(column.dtype(), &DataType::UInt64);
        }
    }
}

#[pymodule]
fn _awpy(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let guns = awpy::weapons::weapon_classes()
        .filter_map(awpy::weapon_info)
        .filter(|info| {
            matches!(
                info.slot,
                awpy::WeaponSlot::Primary | awpy::WeaponSlot::Secondary
            )
        })
        .map(|info| info.name);
    m.add("WEAPONS", PyTuple::new(m.py(), guns.collect::<Vec<_>>())?)?;
    m.add_class::<Demo>()?;
    m.add_class::<Events>()?;
    m.add_class::<VisibilityChecker>()?;
    m.add_class::<NavMesh>()?;
    m.add_function(wrap_pyfunction!(compute_map_control, m)?)?;
    m.add("InvalidDemoError", m.py().get_type::<InvalidDemoError>())?;
    Ok(())
}

#[cfg(test)]
mod multipart_tests {
    use super::*;

    fn round(number: i32) -> Round {
        Round {
            round_num: number,
            freeze_end_tick: Some(10),
            ..Default::default()
        }
    }

    #[test]
    fn rounds_must_continue_the_previous_recording() {
        let complete = (Some(true), Some(true));
        let mut no_start = round(1);
        no_start.freeze_end_tick = None;
        let mut knife = round(23);
        knife.is_knife_round = true;
        for (previous, rounds, coverage, expected) in [
            (Some(22), vec![round(23), round(24)], complete, Some(24)),
            (Some(22), vec![knife, round(23)], complete, Some(23)),
            (None, vec![round(1)], (None, None), None),
            (None, vec![round(1)], (Some(true), Some(false)), None),
            (None, vec![no_start], complete, None),
            (None, vec![], complete, None),
            (Some(22), vec![round(22)], complete, None),
            (Some(22), vec![round(24)], complete, None),
            (None, vec![round(1), round(3)], complete, None),
        ] {
            assert_eq!(validate_rounds(previous, &rounds, coverage).ok(), expected);
        }
    }
}
