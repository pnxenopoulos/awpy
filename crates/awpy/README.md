# awpy

```rust
use std::path::Path;
use awpy::Parser;

fn main() -> awpy::Result<()> {
    let parser = Parser::from_file(Path::new("match.dem"))?;
    let header = parser.file_header()?;
    println!("map: {:?}", header.map_name);
    Ok(())
}
```

Core library for parsing **Counter-Strike 2** demo (`.dem`) files.



<a id="what-it-does"></a>

## Read CS2 data with the Awpy Rust crate

- Uses [pbdems2](https://docs.rs/pbdems2/latest/pbdems2/) for shared Source 2 decoding.
- Adds CS2 field decoders, datasets, and name tables.
- Returns game events and per-tick entity state.

<a id="entry-points"></a>

## Select Awpy Rust parser methods

- [`Parser::file_header`] / [`Parser::file_info`] — metadata.
- [`Parser::messages`] — enumerate the command stream.
- [`Parser::events`] — collect game events.
- `Parser::events_with_players` — read legacy events with player data.
- [`Parser::parse_init`] — serializers, classes, string tables.
- [`Parser::parse_to_tick`] — game state snapshot at a tick.
- [`Parser::run_to_end`] — a callback per tick with the live entity set.
- Structured datasets: [`Parser::rounds`], [`Parser::kills`],
  [`Parser::damages`], [`Parser::bomb`], [`Parser::blinds`], [`Parser::shots`],
  [`Parser::grenades`], [`Parser::fires`], [`Parser::smokes`],
  [`Parser::item_events`], [`Parser::players`], [`Parser::chat`],
  [`Parser::player_stats`].
- [`Parser::snapshot`] reads one tick. [`Parser::snapshots_query`] reads a
  range, a stride, or specific ticks. Both restore earlier string tables
  when a keyframe omits unchanged weapon defaults.

## Collect several datasets in one replay

`Parser::collect_datasets` shares the selected entity fields and event stream.
Unrequested tables stay empty. To compute player statistics from the same
replay, include the rounds and the combat events used by the stats aggregator.

```rust
use std::path::Path;
use awpy::{DatasetSelection, EventDatasetSelection, Parser, ProjectileSelection};

fn main() -> awpy::Result<()> {
    let parser = Parser::from_file(Path::new("match.dem"))?;
    let rows = parser.collect_datasets(DatasetSelection {
        events: EventDatasetSelection::PLAYER_STATS,
        projectiles: ProjectileSelection::ALL,
        rounds: true,
        item_events: true,
        snapshot_every: Some(64),
        ..Default::default()
    })?;
    let stats = parser.player_stats_from(&rows.events, &rows.rounds, true);
    println!("{} players, {} snapshots", stats.len(), rows.snapshots.len());
    Ok(())
}
```

Full-match requests decode independent keyframe segments in parallel. The
sampling stride is global. Awpy combines the segments in tick order and
resolves cross-segment trades, spending and projectile lifetimes. The default
segment limit is the available CPU count. Set `AWPY_TICK_SEGMENTS=1` to use
continuous playback. Ineligible recordings and failed segment decodes fall
back to continuous playback.

For combat alone, use `event_datasets_selected`. Standalone combat, rounds and
economy queries share the batch collectors. The parser applies game rule
changes in match order to handle round restores. Economy queries sample
equipment at round boundaries independently of the snapshot interval.

For consecutive recordings, `Parser::rounds_with_coverage()` returns rounds
and the first and last known indicators of whether play was outside a live
round. A missing indicator means the boundary is unknown. To classify
pistol rounds across files, create one `awpy::datasets::MatchEconomy` per
match with `Default::default()`. Call `collect_part(&parser, selection)` in
recording order. This includes round economy alongside the selected tables
and carries the first side switch across files.

Use `snapshots_query` for windows and explicit ticks. Sparse queries skip
intervals with no requested ticks. Workers restore keyframe metadata prepared
in file order, including string-table updates between full packets. A clock
rewind or a schema change switches these queries to continuous playback.

## Look up navigation areas in a batch

Use `nav.indexed()` to borrow the current mesh or `nav.into_indexed()` to
move it into a read-only index. Reuse the index for subsequent points.
Both preserve the height and file-order rules of `Nav::find_area`.

```rust
use awpy::Nav;
use std::path::Path;

fn main() -> awpy::Result<()> {
    let nav = Nav::from_file(Path::new("de_dust2.nav"))?;
    let index = nav.indexed();
    let points = [[-1500.0, 900.0, 60.0], [1200.0, 2400.0, 100.0]];
    let areas = index.find_areas(&points);
    assert_eq!(areas[0], nav.find_area(points[0]));
    Ok(())
}
```

## Read legacy CS2 events with Awpy player data

```rust
use std::collections::HashSet;
use std::path::Path;

use awpy::Parser;

fn main() -> awpy::Result<()> {
    let parser = Parser::from_file(Path::new("match.dem"))?;
    let names = HashSet::from(["player_death", "bomb_pickup"]);
    let events = parser.events_with_players(&names)?;
    println!("Read {} events", events.len());
    Ok(())
}
```

Awpy resolves participants from entity and `userinfo` data at the end of the
event tick. It uses the event's pawn handle when available. The slot fallback
requires a full user ID match and checks the Steam ID when recorded. If Awpy
cannot identify a participant, its player fields can be `None`.

Part of the [Awpy](https://github.com/pnxenopoulos/awpy) workspace.

## License

MIT
