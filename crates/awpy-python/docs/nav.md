# Navigation meshes

```python
from awpy import NavMesh

nav = NavMesh("de_dust2")
route = nav.find_path((-680.0, 1500.0, 0.0), (1200.0, 2400.0, 0.0))
print(route)
print(nav.areas)
```

A navigation mesh divides walkable space into connected polygonal areas.
Use `NavMesh` to locate a point or find a route.
[awpy-data](https://github.com/pnxenopoulos/awpy-data) supplies CS2 `.nav` files.

```{figure} img/nav-mesh.webp
:alt: Dust 2's navigation mesh drawn over its radar image, with 2242 walkable areas outlined in amber
:width: 100%

Dust 2 nav areas, drawn with {func}`awpy.plot.nav`.
```

<a id="navmesh"></a>

## Load CS2 navigation meshes with Awpy NavMesh

```python
from awpy import NavMesh

nav = NavMesh("de_dust2")
print(nav.find_area((-1500.0, 900.0, 60.0)))
print(nav.find_path((-680.0, 1500.0, 0.0), (1200.0, 2400.0, 0.0)))
```

The constructor takes a map name or a `.nav` file:

```python
NavMesh("de_dust2")                  # newest release cached under ~/.awpy
                                     # (downloads the latest if none is cached)
NavMesh("de_dust2", version=2000873) # pin an awpy-data release
NavMesh("path/to/de_dust2.nav")      # load a specific .nav file
```

A string counts as a file path when it ends in `.nav` or contains a path
separator; a `pathlib.Path` always does. Anything else is treated as a map name
and resolved through `awpy.data.nav_path`.

Points use `(x, y, z)` in Hammer units, with Z vertical.
`find_area` returns a numeric `area_id`.

<a id="areas"></a>

### Read Awpy navigation area geometry

`nav.areas` has one row per area:

```python
nav.areas
# shape: (2_248, 9)
# ┌─────────┬────────────┬─────────────────────────┬───────────┬───┬──────┬───────────────┐
# │ area_id ┆ hull_index ┆ dynamic_attribute_flags ┆ n_corners ┆ … ┆ size ┆ n_connections │
# ╞═════════╪════════════╪═════════════════════════╪═══════════╪═══╪══════╪═══════════════╡
# │ 1       ┆ 0          ┆ 0                       ┆ 4         ┆ … ┆ 520… ┆ 1             │
# │ …       ┆ …          ┆ …                       ┆ …         ┆ … ┆ …    ┆ …             │
```

| Column | Description |
| --- | --- |
| `area_id` | Unique id of the area. |
| `hull_index` | Collision hull the area was generated for. |
| `dynamic_attribute_flags` | Engine attribute bitset (bomb-target, defuse, …). |
| `n_corners` | Number of polygon corners. |
| `centroid_x` / `_y` / `_z` | Geometric center of the polygon. |
| `size` | 2D area of the polygon (Hammer units²). |
| `n_connections` | Distinct neighbouring areas. |

For the full geometry of a single area — its corners and neighbour ids — use
`nav.area(area_id)`:

```python
nav.area(1)
# {'area_id': 1, 'hull_index': 0, 'dynamic_attribute_flags': 0,
#  'corners': [(150.5, 10.5, 12.0), (185.0, 21.0, 10.0), ...],
#  'connections': [3], 'ladders_above': [], 'ladders_below': [],
#  'centroid': (162.5, 25.1, 11.0), 'size': 520.9}
```

<a id="queries"></a>

### Find CS2 areas and paths with Awpy NavMesh

```python
start = (-680.0, 1500.0, 0.0)
end = (1200.0, 2400.0, 0.0)
area = nav.find_area(start)
if area is not None:
    print(nav.neighbors(area))
print(nav.find_path(start, end))
```

`find_area` handles overlapping floors: when several areas cover the same
`(x, y)` (a bridge over a tunnel, stacked levels), it returns the one whose
height is closest to the point's `z`.

`find_path` accepts **either** an area id **or** a point for each endpoint (a
point is resolved with `find_area` first), and returns the list of area ids from
`start` to `end` inclusive — or an empty list if either endpoint maps to no area
or no route connects them. Connections are directional, matching the mesh.

Routes can cross polygon edges and use ladders. An area can lead up or down a ladder
when the map records that direction. Each area at the opposite end is a possible exit.
`neighbors()` includes these exits. With `weight="distance"`, a ladder connection uses
the 3D distance between area centers.

Select a route weight with `weight`.

```python
nav.find_path(start, end, weight="distance")  # default: 3D distance between centroids
nav.find_path(start, end, weight="hops")      # fewest areas
nav.find_path(start, end, weight="size")      # sum of area sizes; routes away from large areas
nav.find_path(start, end, weight="travel_time")  # least estimated time
seconds = nav.travel_time(start, end)
```

### Estimate travel time

`travel_time` measures travel between area centers. It returns zero for two points
in the same area and `None` when a route or an endpoint is missing.
The model uses 250 Hammer units per second for running, 130 for walking, 85 for
crouching or crawling, and 200 on a ladder. For a ground connection, each area
accounts for half of the distance. Nav formats 35 and 36 identify areas that
require a lower speed. Older formats use running speed on the ground.
Ladder times include the approach, climb, and exit when the file contains ladder geometry.
These estimates assume constant speed and static map conditions.

### Include jump connections

```python
nav = NavMesh("de_mirage", jumps=True)
route = nav.find_path(869, 1074, weight="travel_time")
jumps = nav.jump_connections(869)
```

Awpy tests each direction separately. It samples takeoff and landing positions
inside nearby areas, checks floor support, and checks a standing player's full
width and height along the flight path. It skips existing connections and
continuous walkable ground. At full running speed, a level jump can cover up to
189 Hammer units. The maximum rise is 57 units. The model limits drops to 128 units.
It covers standing jumps on static world geometry. Crouch jumps, boosts, movable
props, and changes to breakable surfaces are outside this model.

Each jump record gives the target area, takeoff and landing positions, flight time
(`airtime`), and time between area centers (`seconds`). Reuse the mesh after construction.
For a map name, jump inference requires an awpy-data release with `movement.zip`.
For a local file such as `de_mirage.nav`, put `de_mirage.movement` from the same
game build in the same directory. Leave `jumps` at its default of `False` to use
only the connections in the nav file.

On Mirage build `2000952`, areas 869 and 1074 are in Palace Alley.
The estimated route takes 5.70 seconds with the map connections and
0.80 seconds with the direct jump. The jump includes 0.686 seconds in the air.
In round 4 of B8–Vitality, s1zzi crossed the same two areas in a jump.
The demo shows 44 ticks (0.688 seconds) from tick 33283 to tick 33327.

Draw a route with {func}`awpy.plot.nav`:

```python
from awpy.plot import nav as plot_nav

route = nav.find_path((-680.0, 1500.0, 0.0), (1200.0, 2400.0, 0.0))
fig, ax = plot_nav("de_dust2", highlight=route)
```

```{figure} img/nav-path.webp
:alt: The same Dust 2 nav mesh with a 70-area route highlighted in cyan, running from T spawn through mid toward the A site
:width: 100%

Use `highlight=` to draw a route or another set of area IDs.
```

| Member | Type | Description |
| --- | --- | --- |
| `NavMesh(source, *, version=None, jumps=False)` | | Load a map name or a local `.nav` file. |
| `areas` | `polars.DataFrame` | One row per area (see above). |
| `area(area_id)` | `dict \| None` | Full detail for one area, including `corners` and `connections`. |
| `find_area(point)` | `int \| None` | Area containing an `(x, y, z)` point. |
| `find_areas(points)` | `list[int \| None]` | One area ID or `None` for each point, in input order. |
| `neighbors(area_id)` | `list[int]` | Distinct areas reachable directly. |
| `jump_connections(area_id)` | `list[JumpConnection]` | Inferred outgoing jumps. |
| `travel_time(start, end)` | `float \| None` | Estimated seconds on the fastest route. |
| `find_path(start, end, *, weight="distance")` | `list[int]` | Shortest area path; endpoints are ids or points. |
| `version` / `sub_version` | `int` | Nav-mesh format version (CS2 ships 36). |
| `is_analyzed` | `bool` | Whether bot-navigation data was generated. |
| `area_count` / `len(nav)` | `int` | Number of areas. |
| `path` | `Path \| None` | The file the nav was loaded from. |

<a id="example-tag-every-kill-with-its-area"></a>

### Assign CS2 kills to Awpy navigation areas

For many positions, pass a sequence of XYZ triples or an `(N, 3)` array of
`float32` or `float64` values to `find_areas()`. Reuse the same mesh across
queries. On larger maps a spatial grid narrows the search to nearby polygons.
Both methods use the same polygon test and select the closest floor by height.

This example keeps kills with known victim coordinates. Points outside the
mesh produce a null area ID.

```python
import polars as pl
from awpy import Demo, NavMesh

demo = Demo("match.dem")
nav = NavMesh(demo.header["map_name"])
xyz = ["victim_x", "victim_y", "victim_z"]
kills = demo.kills.drop_nulls(xyz)
ids = nav.find_areas(kills.select(xyz).rows())
kills = kills.with_columns(pl.Series("victim_area", ids, dtype=pl.UInt32))
```

See {doc}`visibility` for assets and cache management.

(map-callouts)=
## Find the place name at a position

`Callouts` uses the named volumes in the CS2 map. It preserves each in-game name, including its capitalization.
Supply a world position in Hammer units.

```python
from awpy import Callouts

places = Callouts("de_anubis")
print(places.place_name((-125, 416, 64)))  # Bridge

boxes = {"Bridge corner": ((-130, 410, 60), (-120, 420, 70))}
places = Callouts("de_anubis", boxes=boxes)
print(places.place_name((-125, 416, 64)))   # Bridge corner
print(places.place_name((264, 176, -125)))  # Canal
```

Each box has a minimum corner and a maximum corner in X, Y, Z order. Its faces count as inside.
The first matching custom box takes priority. Outside the custom boxes, Awpy tests the in-game volumes in map order.
The result is `None` outside all volumes. Use `Callouts(boxes=boxes)` to use only your boxes.

Reuse the same `Callouts` object for multiple positions. The first lookup that needs in-game names loads `callouts.json` from awpy-data.
Use `version=` to select a CS2 ClientVersion. Older asset releases can lack this file.
