# Predict CS2 round outcomes with Awpy

Awpy estimates each side's probability of winning a round. Win Probability Added (WPA)
measures a player's share of a change in that probability. WPA uses percentage points.

## Install Kumo inference for Awpy

```sh
pip install 'awpy[win-prob]'
```

For a uv project, use `uv add 'awpy[win-prob]'`.

## Download a versioned Awpy win probability model

`load_model()` downloads the model context on first use. To download it in advance, run this command.

```sh
awpy models get kumo-round-end/v1.0.0
```

Awpy checks the downloaded file against the release checksum and stores it in `~/.awpy/models/`.
Set `AWPY_DATA_DIR` to change the cache location. Kumo also needs its pretrained checkpoint
from Hugging Face. [Model release](https://github.com/pnxenopoulos/cs2-win-prob/releases/tag/model%2Fkumo-round-end%2Fv1.0.0)

## Score exact CS2 replay ticks with Awpy

```python
from awpy import Demo, win_prob

demo = Demo("match.dem")
model = win_prob.load_model()
round_num, tick = demo.rounds.select("round_num", "freeze_end_tick").drop_nulls().row(0)
print(model.predict(demo, ticks=tick))
```

Reuse the model for subsequent queries. To use the CPU, set `device="cpu"` in `load_model()`.
For a multipart demo, set `part` to the recording index in each query. The first index is 0.

Supply one tick, a sequence of ticks, or a Polars Series. Each tick must have a player snapshot
between the end of freeze time and the round decision, inclusive. The result has one row per
tick in input order. Each row gives the round number, the most probable end reason,
and a probability from 0 to 1 for each reason.

| Side probability | Sum of end-reason probabilities |
| --- | --- |
| `ct_win_probability` | `bomb_defusal`, `t_eliminated`, `time_ran_out` |
| `t_win_probability` | `ct_eliminated`, `bomb_exploded` |

## Plot CT win probability through a CS2 round

Install `awpy[win-prob,plot]`. Use the model and round number from the example above.

```python
from awpy import plot

fig, _ = plot.round_win_probability(demo, round_num, model=model)
fig.savefig("round-win.png")
```

The plot samples once per second, at each kill, at each completed plant, and at the round decision.
Set `step_seconds` to change the interval. The probability line is blue above 50% and gold below 50%.
A red line marks a plant.
A dot shows the victim's side for an enemy kill. A two-color dot marks deaths on both sides.

(player-wpa)=
## Calculate player Win Probability Added with Awpy

```python
players = model.wpa(demo, round_num=round_num)
print(players)
events = model.wpa_events(demo, round_num=round_num)
print(events.select("tick", "steamid", "category", "role", "related_tick", "wpa"))
```

Omit `round_num` for all completed rounds. Use `steamid` to join player totals to the scoreboard.
Each player's five components sum to `wpa` before rounding. A match total can exceed 100 percentage points.

| Component | Player shares |
| --- | --- |
| `damage_wpa` | Gains and losses from nonlethal damage. |
| `kill_wpa` | The killer's remaining credit and the victim's loss on an ordinary kill. |
| `trade_wpa` | The revenge killer's remaining credit, the traded teammate's recovery, and the revenge victim's loss. |
| `flash_wpa` | The assister's share of a kill, including a revenge kill. |
| `plant_wpa` | The planter's share and the share of each teammate who helped. |

### Damage, kills, and trades

Awpy compares each attack tick with the preceding tick. Both snapshots must exist in the same live round.
On the side that gains, enemy attacker–victim pairs with known Steam IDs share the gain equally.
Each victim loses the full value of that pair's share. A lethal hit counts once, as a kill.

1. If the kill has flash assists, the players who made them share 25% of the kill credit equally.
2. For a trade, Awpy compares the earlier death loss with the remaining credit on the revenge kill.
   The teammate who died recovers half the smaller amount. Recovery requires a measured loss on the earlier death.
3. The killer receives the remaining credit.

For example, an entry player loses 12 points. A teammate trades the death for a gain of 10 points.
A flash assister receives 2.5. The entry player recovers 3.75, and the revenge killer receives 3.75.
The revenge victim loses 10. Awpy matches each revenge kill to one death within 5.25 seconds.
See the {ref}`kill assist table <kill-assists>` for the recorded and inferred assists.

### Bomb plants

At plant completion, Awpy assigns the signed change in T win probability. The CT team receives the opposite amount.
The planter receives the full T share if no teammate qualifies. Otherwise, the planter receives half.
Teammates divide the other half in proportion to their weights.

- Awpy checks the last 5.25 seconds before the plant for damage, kills, trades, and flashes against site defenders.
  A teammate whose death led to a trade in this interval can qualify.
- Awpy also checks up to four snapshots, one second apart. The last snapshot is one tick before plant completion.
  A teammate can qualify with a firearm if they can see and aim within three degrees of one site defender.
  A blind teammate cannot qualify for cover. The sight test uses static map geometry.
- Each teammate's highest weight determines their share. The weight decreases linearly with the defender's navigation distance
  to the bomb. At 1,200 Hammer units, the weight reaches zero. For a position outside the mesh,
  Awpy checks for a visible area center within 64 units and 32 vertical units. A missing navigation mesh prevents support credit.
  A missing collision mesh prevents cover credit and connections from positions outside the navigation mesh.

### Check the event report

`event` identifies what happened. `category` identifies the WPA component, and `role` identifies the recipient's part in the event.
For trade recovery, `related_tick` identifies the earlier death. For plant support, `evidence` and `related_tick` identify the observation.

A null `steamid` identifies a team share. Include team shares to account for the full change on each tick.
If combat and a plant occur on the same tick, both teams receive a `plant_combat` entry.
If the planter is unknown, the T team receives the plant share.
If the side that gains has no eligible attacker, both teams receive a `combat` entry.
The `combat` and `plant_combat` entries have a null `category`.

Use `model.wpa(demo, method="legacy")` for the original attack-only totals. The report has the same five components.
The revenge killer receives the full trade credit. Flash and plant WPA are zero.
