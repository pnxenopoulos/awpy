# Round win probability and player WPA

Awpy estimates the probability that the Counter-Terrorists (CTs) or Terrorists (Ts) will win a round.
Win Probability Added (WPA) is a player's share of a change in team win probability.
A change from 60% to 70% gives the team +10 percentage points of WPA.

## Get a prediction

Install the model dependencies.

```sh
pip install 'awpy[win-prob]'
```

Load the model once. Select a tick from a completed round.

```python
from awpy import Demo, win_prob

demo = Demo("match.dem")
model = win_prob.load_model()
round_num, tick = demo.rounds.select("round_num", "freeze_end_tick").drop_nulls().row(0)
print(model.predict(demo, ticks=tick))
```

Use one tick, a sequence of ticks, or a Polars Series. For a multipart demo, set `part` to the recording index, starting at zero.
Each tick must have a CT or T snapshot between `freeze_end_tick` and `end_tick`, inclusive.
The result contains one row per requested tick, in input order.

The default is `catboost-round-win/v3.0.0`. Predictions, WPA and round plots use this CPU model.
Awpy downloads the model and its companion round-end classifier on first use, verifies their SHA-256
checksums and caches them in `~/.awpy/models/`. Run `awpy models get` to download both in advance.
Set `AWPY_DATA_DIR` to change the cache root.

To reproduce predictions from the previous default, use `win_prob.load_model("kumo-round-end/v1.0.0")`.
Kumo uses the released context and its pretrained checkpoint from Hugging Face.

(round-probability)=
## How Awpy calculates team win probability

The round-win model predicts `ct_win_probability`. The complement is `t_win_probability`. With
other inputs fixed, giving a CT a defuse kit cannot decrease the CT win estimate. When all Ts are
dead and a live CT is defusing with time to finish, the release uses its empirical CT win
estimate of 99.58%. [Round-win model release](https://github.com/pnxenopoulos/cs2-win-prob/releases/tag/model%2Fcatboost-round-win%2Fv3.0.0)

The round-end model supplies the relative likelihood of the reasons **within each side's wins**.
For example, if CT has a 60% chance to win and defusals account for half the CT outcomes in the
round-end model, `bomb_defusal` is 30%. Defusal, T elimination and time expiry sum to the CT
probability. Explosion and CT elimination sum to the T probability. The largest of the five
probabilities determines `predicted_round_end_reason`. [Round-end model release](https://github.com/pnxenopoulos/cs2-win-prob/releases/tag/model%2Fcatboost-round-end%2Fv2.0.0)

`predict()` returns model estimates through the recorded end tick. WPA uses the observed winner when an event decides the round.

### Model inputs

The default release uses 54 inputs. Awpy one-hot encodes map, phase and bombsite in the release's
feature order. Unknown or missing categories are all zeros. Missing numerical inputs are encoded as −1.

**Round and bomb inputs**

| Input | Value at the requested tick |
| --- | --- |
| `map` | Map name from the demo header. Awpy uses `other` for an unknown map. |
| `phase` | `bomb_not_planted` before the first completed plant. `bomb_planted` from the plant tick. |
| `time_since_phase_start` | Seconds since freeze end before the plant. Seconds since plant completion after the plant. |

Awpy calculates seconds as `(tick − phase_start_tick) / tick_rate`.
The default model has map indicators for Ancient, Anubis, Cache, Dust II, Inferno, Mirage and Nuke.

**Team inputs**

Each suffix below has a `ct_` column and a `t_` column. For example, `ct_dead` counts dead CT players.
A live player has more than zero health points (HP). All counts and sums except `dead` use live players.

| Column suffix | Value for one team |
| --- | --- |
| `dead` | Number of players with zero HP or less. |
| `health_0_24`, `health_25_49`, `health_50_74`, `health_75_100` | Number of players in each HP range. The first range includes live players with 1 to 24 HP. |
| `armor_0_24`, `armor_25_49`, `armor_50_74`, `armor_75_100` | Number of players in each armor range. Both limits are inclusive. |
| `helmets` | Number of players with a helmet. |
| `fire_grenades`, `smoke_grenades`, `he_grenades` | Number of grenades of each type that the team holds. Fire grenades include Molotov cocktails and incendiary grenades. |
| `equipment_value` | Sum of the current equipment values. |
| `rifles`, `smgs`, `awps` | Number of players with each type of primary weapon. |

One more base input, `ct_defuse_kits`, counts live CTs with a defuse kit.
The rifle count includes the AK-47, AUG, FAMAS, Galil AR, M4A4, M4A1-S, and SG 553.
The submachine gun count includes the Bizon, MAC-10, MP5-SD, MP7, MP9, P90, and UMP-45.
The AWP has its own count.

**Additional inputs**

| Input | Value at the requested tick |
| --- | --- |
| `ct_live_hp`, `t_live_hp` | Total HP of live players on each side. |
| `ct_flashbangs`, `t_flashbangs` | Total flashbangs held by live players on each side. |
| `bombsite` | Site from the completed plant event. The value is null before the plant or if the site is unknown. |
| `defuse_in_progress` | True if the bomb is planted and at least one live CT is defusing it. The phase clock continues from the plant. |
| `ct_distance_to_bomb`, `t_distance_to_bomb` | Shortest straight-line distance in three dimensions from a live player on each side to the bomb. |

Awpy uses the planter's position at plant completion as the bomb position. Distance is in Hammer units.
The distance is null before the plant or when the side has no live player with a valid distance.

After the plant, Awpy also reads the C4 fuse, active defuse duration and deadline. These yield the
bomb and defuse seconds remaining and the time margin for an active defuse. Every half second, Awpy
estimates the fastest new defuse from each live CT's position and kit, and measures how quickly
the nearest CT and the fastest potential defuser have closed on the bomb over the last two seconds.
Travel estimates use a cached map navigation mesh when a route exists, with straight-line distance
as the fallback. The model receives both the new defuse margin and whether the estimate used a route.

(player-wpa)=
## How Awpy calculates player WPA

```python
players = model.wpa(demo, round_num=round_num)
events = model.wpa_events(demo, round_num=round_num)
print(players)
print(events.select("tick", "event", "steamid", "role", "category", "related_tick", "wpa"))
```

Omit `round_num` to include all completed rounds. Use `steamid` to join player totals to the scoreboard.

For each scored event, Awpy calculates `CT WPA = 100 × (CT probability after − CT probability before)`.
T WPA is the opposite value. For example, a CT probability change from 0.42 to 0.57 gives CT +15 points and T −15.

| Event | Probability before | Probability after |
| --- | --- | --- |
| Damage, a kill that leaves the round live, or a completed plant | Model estimate one tick before the event | Model estimate on the event tick |
| Round-winning kill, completed defuse, or explosion | Model estimate one tick before the event | 1 for the winner and 0 for the loser |
| Clock expiry before a plant | Model estimate **after** the last scored WPA event in the round | 1 for CT and 0 for T |

If a round has no earlier scored event, clock expiry uses the estimate at freeze end.
Awpy skips an event if a required estimate is missing. A deciding event receives the change on its tick once. Attribution stops on that tick.
The model can change its estimate between events. Player totals include only the changes that Awpy assigns to events.

| Player component | What it includes |
| --- | --- |
| `damage_wpa` | Damage dealt and taken, ordinary kills, and ordinary deaths. A lethal hit counts once. |
| `trade_wpa` | The trade killer's credit, the traded teammate's recovery, and the trade victim's loss. |
| `flash_wpa` | The flash assister's share of a kill, including a trade kill. |
| `bomb_wpa` | Shares from completed plants, defuses, and explosions. |
| `clock_wpa` | Shares from a CT win when time expires before a plant. |

The five components sum to each player's `wpa`. Player totals across both teams sum to zero before rounding.
An individual player's match total can exceed 100 points.

### Damage, kills, and trades

An eligible attack has two distinct, identified players on opposite sides.
On one tick, each distinct attacker and victim pair on the side that gains probability gets an equal share.
Pairs on the other side get zero. Each victim loses the full share for that pair.

For a kill, Awpy divides the pair's credit in this order.

1. **Flash assist.** If the kill has flash assisters, they share 25% of the pair's credit equally.
   Awpy counts each assister once. A recorded flash assist or an active flash on the victim can qualify. See the {ref}`kill assist table <kill-assists>`.
2. **Trade recovery.** A trade kill avenges a teammate's death within 5.25 seconds. Each trade matches the earliest eligible death on an earlier tick.
   Awpy compares the loss on that death with the credit left after flash assists. The teammate recovers half the smaller amount.
   Recovery requires a measured loss in the same round. See the {ref}`trade rules <kill-trades>`.
3. **Killer.** The killer receives the rest. An ordinary kill contributes to `damage_wpa`. A trade kill contributes to `trade_wpa`.

**Example.** A teammate loses 12 points on entry. A trade kill gains 10 points and has one flash assister.
The assister gets 2.50 points. The traded teammate recovers 3.75 points. The killer gets 3.75 points. The victim loses 10 points.
The trade and flash shares together sum to zero.

**Round-winning kill.** In an elimination round, Awpy checks the last death on the losing side.
A confirmed enemy kill gets the full change from the previous tick to the win.
If the kill precedes the recorded round end, the snapshot must show that all players on the losing side are dead.
If CT kills the last T while the bomb remains active, Awpy continues to use the model estimate.
For example, an unassisted, untraded kill that wins a round from 70% gives the killer +30 and the victim −30.

### Bomb plants

For a plant on a tick without combat, Awpy uses the signed change in T win probability.
The planter gets the entire T share if no teammate qualifies for support. Otherwise, the planter gets half.
The helpers divide the other half in proportion to their weights.
Each identified CT at plant completion gets an equal share of the opposite change, including dead CTs.

| Evidence for a helper | Rule |
| --- | --- |
| Damage, kill, trade, or flash | A teammate hits, kills, or blinds a CT with a positive site weight in the 5.25 seconds before completion. |
| Traded teammate | A qualifying trade avenges a teammate who died in the same interval. Both teammates can qualify. |
| Cover | A live teammate holds a firearm and aims within 3° of exactly one visible site defender's eyes. |

Awpy checks cover one tick before the plant and at one-second intervals up to three seconds earlier.
A blinded teammate cannot give cover. Both checks start no earlier than freeze end.

The weight is `max(0, 1 − route_distance / 1200)`. Awpy measures the defender's route to the bomb on the navigation mesh in Hammer units.
Within one area, Awpy uses the direct distance. Across areas, it includes the endpoints and the area centers.
A missing route or navigation mesh gives zero weight. Awpy uses the static collision mesh to check sight for cover.
For an off-mesh position, Awpy checks visible area centers within 64 units and 32 vertical units.
Awpy uses each helper's highest weight. For equal weights, it uses the later observation.

(bomb-defuses)=
(bomb-explosions-and-clock-expiries)=
### Bomb defuses, explosions, and clock expiries

| Event | Who shares the gain | Who shares the loss |
| --- | --- | --- |
| Completed defuse | All identified CTs at completion, including the defuser and dead CTs | All identified Ts at completion, including dead Ts |
| Bomb explosion | Ts alive one tick before the blast | CTs alive on that same tick |
| Clock expiry | CTs alive at expiry | Ts alive at expiry |

Each group divides its share equally. A defuse attempt earns bomb WPA only on completion.
For example, a defuse from 90% gives CT +10 points. With five identified players per side, each CT gets +2 and each T gets −2.
For a clock expiry, `related_tick` identifies the tick of the starting estimate.

**Example.** After the last scored hit, CT has a 70% chance to win. Three CTs and two Ts survive until time expires.
Each CT gets +10 `clock_wpa`. Each T gets −15 `clock_wpa`.

### Event rows and team shares

`wpa_events()` returns one row per share. The `round_num`, `tick`, and `event` columns locate the event.
Combat rows also identify the attacker and victim. The `side`, `steamid`, and `role` columns identify the recipient.
The `category` column identifies the WPA component. For plant support, `evidence` and `related_tick` identify the action.
For trade recovery, `related_tick` identifies the earlier death.

A team share has a null `steamid`. Team shares appear in `wpa_events()`. The player report sums only identified players.
Awpy records opposite team shares in these cases.

| Condition | Event and category |
| --- | --- |
| Combat and a plant occur on the same tick, including friendly or unidentified combat. | `plant_combat`, null category |
| On a scored combat tick, the side that gains has no eligible attacker. | `combat`, null category |
| The planter is unknown, or the plant snapshot has no identified CTs. | `plant`, category `bomb` |
| Either roster has no identified player at defuse completion. | `defuse`, category `bomb` |
| Either side has no identified survivor at the applicable tick. | `explosion`, category `bomb`, or `clock_expiry`, category `clock` |

Use `model.wpa(demo, method="legacy")` for the original attack-only calculation.
It uses model estimates on the attack tick and the preceding tick. The trade killer receives the full trade credit.
Flash, bomb, and clock WPA are zero.

## Plot CT win probability

Install `awpy[win-prob,plot]`. Use the same demo, round number, and model as above.

```python
from awpy import plot

fig, _ = plot.round_win_probability(demo, round_num, model=model)
fig.savefig("round-win.png")
```

The plot starts at freeze end. It shows the model estimate once per second and at each kill, completed plant, and recorded round end.
The line holds each estimate until the next sample. Set `step_seconds` to change the interval.
Blue shows a CT probability above 50%. Gold shows a CT probability below 50%.
A red line marks a plant. A dot shows the victim's side. A two-color dot marks enemy deaths on both sides.
