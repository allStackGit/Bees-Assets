# Bees unified native rewrite

This directory is the beginning of the Unity-independent replacement platform,
created from the current `feat/experiment-queue-ui` branch.

## Standalone native gameplay scenes

`native/examples/native-duel.scene.json` is a complete game scene authored
without a Unity scene export: it declares its own map bounds, two opposing
ships, actual turret/projectile parameters, sight, squad membership,
command timings and a static box obstacle. Run it using
`native/examples/native-duel.run.json`, which also supplies an authored
32-layer collision matrix and asteroid prefab palette through
`native_stage` instead of the two legacy Stage-export files.

```sh
cargo build --release --manifest-path native/Cargo.toml -p bees-host --features client --bin bees
native/target/release/bees play native/examples/native-duel.run.json --output-dir native-duel-output
```

On Windows run the corresponding `bees.exe`. All relative scene paths
resolve against the run configuration. Create an empty/new output directory
per run. The sample's collision matrix and ship/weapon values are
**native-authored gameplay choices**, not a claim to reproduce a particular
legacy Unity match. Game and headless runs both use the existing
`NativePhysicalScene` -> `NativeAuthoredLevel` -> `CombatWorld`
pipeline, including identical collision and weapon implementations.

### Author a new native battle without Unity

The stdlib-only authoring tool constructs real playable scenes from the
repository's native ship archetypes. It copies each ship's actual weapon,
collision-type, sight and special definitions rather than guessing stats.
The selected native map, collision matrix and immutable physics assets are
shared with the normal playable game and headless simulator:

```sh
python3 native/tools/author-battle.py custom-fleet \
  --title "Custom Fleet Battle" --bees 21:6,18:2,2:1 \
  --humans 13:6,10:2,22:2 --control bees --seed 42
bees library custom-fleet/library.json --output-dir custom-fleet-saves
# The same battle without a window or separate simulator:
bees run custom-fleet/battle.run.json --output-dir custom-fleet-headless
```

The author produces `battle.scene.json`, `battle.run.json`, and
`library.json` in a **new directory**, with stable nonoverlapping ship,
weapon and squad IDs, complete typed AI command queues, and initial
spawn spacing. It refuses unrepresentable fleet sizes, missing ship
archetypes, or orphaned Carrier children. `--control both` creates
two independently controllable sides for the existing authenticated native
multiplayer host; `--host-side 1|2` chooses the host window's faction.
`--control none` runs both factions under the same authored native
scripted-order director. Its `aggressive_nearest` order selects the
nearest live enemy squad at command start, then retargets after that
exact enemy squad retires. This replaces quadratic authored enemy-ID
lists in large battles; physical targeting and movement remain in the
ordinary native Aggressive command. Uncontrolled Carpenter Bee/Factory
squads with source mining asteroids execute real `mining_nearest`
commands and select another asteroid after depletion. When an allied
Beehive is authored, scripted combat squads attempt `heal_available`
between attacks using the original capacity-reserved healing command.
Resource scarcity does not create synthetic ore or healing: an unavailable
auto-mining queue retries after one simulated second. Native Barge (type 0)
and Fire Barge/Fire Tank (types 10/22) fleets issue authentic Charge and
BombingRun special-weapon orders against live nearest opposing squads. They
share the actual Bomb targeting, reservation, movement, contact and cooldown
logic used by the player and headless learner, without generic projectiles.
An unavailable nearest-target special retries after one simulated second.
Conventional armed AI squads can also execute authentic source CircleSquad,
RightSwipe, LeftSwipe and InAndOut maneuvers against the nearest currently
living enemy, then reselect an enemy when their original command ends.
Use `--ai-tactics circle|right-swipe|left-swipe|in-and-out|mixed` (the
default remains `aggressive`). Mixed tactics assign one of the five
source maneuvers in stable authored squad order, with no extra gameplay
randomness. Bomb/Charge specialists, Scouts, miners and Carriers retain
their dedicated physical abilities instead of receiving inappropriate
generic movement commands.
Source Scouts now issue genuine Scouting commands with their captured
Squad.MaxSight, making reconnaissance, discovery and eligible Beacon drops
part of native AI battles. A live Carrier remains a rearming platform while
its authored Striker children run the shared BombingRun; stationary Queens
remain protected while their original wave/minion timers keep spawning.
In standalone AI battles, each newly spawned, non-player Queen YellowJacket
squad now receives the existing native `bombing_nearest` command queue,
following its physical spawn and source formation registration. This uses the
same BombingRun, damage and squad retirement as gameplay rather than a
special minion combat simulator. Player squads, live HiveMind stages and
Queen waves whose exact child Bomb observation is enrolled by a same-side
policy retain their corresponding authority. An unrelated enemy model can
never take over the Queen's minions. Queen control measurements count
policy, group-free playable policy and ordinary-AI minion admissions.
These roles also carry into the matching headless MA-POCA scenario: ships
with source-supported policy actors use policy input, while the remaining
non-policy squads retain the same authored native script ownership. `--fog`, `--empty-map`, `--minutes`,
and `--spacing` are supported. Add `--empty-map --arena-size 512` to
create a square physical arena with Unity's actual four map-border triggers
(24 units thick, 48 units of overlap) instead of merely stretching the
rendered map. The same exact collider geometry and bounds are authored into
the playable and optional `--trainable` policy scenes; native navigation,
projectiles, asteroid contacts, and reinforcement spawns use that Level.
Map sizes use four-unit steps from 64 to 4000; resizing a populated source
map is refused rather than guessing where its authored resources should go.
Nonlethal resized arenas use the source's rotation-safe whole-hull clamp
and outward-velocity guard. Use `--lethal-borders` with `--arena-size`
to replace confinement with authentic contact-triggered health damage,
in both normal gameplay and the corresponding trainable episode.
Native final run metrics report border entries, stops, lethal deaths and
actual confinement corrections across completed episodes. `--source-scene` and
`--source-run` allow a larger native-authored arena or other verified
archetypes without Unity. The default catalogue uses the existing
native Queen example and skirmish stage: types are available only on
their original authored side to preserve layer/weapon contracts.
For playback with no original Unity authoring tools, both the game and
headless executable need only the compiled native assets and generated
JSON. Authoring Python is not a runtime dependency.

The native tactical command strip also exposes **Circle**, **Right Swipe**,
**Left Swipe** and **In & Out** for an existing player-selected squad:
choose the maneuver, then click a visible enemy ship. The host binds the
original enemy SquadLifetime and executes the source maneuver through the
same movement, weapon, timer and navigation code as scripted/HiveMind
commands. These authenticated player inputs are eligible for normal
LAN transport and deterministic player-action recording, without a
second player combat simulation. The remote native commander can issue
the same command through **I** (Circle), **U** (Right Swipe), **O**
(Left Swipe), or **N** (In & Out), followed by clicking a visible enemy
ship. Remote authority and fog filtering are enforced by the host.

The same battle author also exposes the real native game objective rules:

```sh
# Hold a defensible base until the timer completes:
python3 native/tools/author-battle.py defend-base \
  --bees 21:4,2:1 --humans 13:8 --control bees \
  --objective survival --protect-type 2 --survive-seconds 90

# Reach the enemy-side extraction zone with your surviving mobile fleet:
python3 native/tools/author-battle.py escape-route \
  --bees 21:4,18:1 --humans 13:6 --control bees \
  --objective extraction --extraction-center 95 0
```

To transport a particular live ship into a real exit collider rather
than escape with any squad, use `--objective escort`. For example:

```sh
python3 native/tools/author-battle.py convoy-mission \
  --bees 21:4,18:1 --humans 13:6 --control bees \
  --objective escort --escort-type 18 --escort-seconds 90 \
  --extraction-center 95 0 --trainable
```

The escorting ship must initially exist and be mobile; the chosen ship
and deadline are part of the same native Level in gameplay and training.
Only its physical collider can complete the extraction. Autonomous
`--control none` missions send the original target squad toward the exit
using native movement and Guard commands, while specialist squads retain
their normal actions. The bundled playable example
`native/examples/native-escort-convoy.run.json` escorts side-1 Scout
13 to the real exit at (115, 0). Its 90-second objective and exact target
are visible in the native HUD; a death before delivery fails the mission.

Demolition missions can end immediately when the specified **physical**
MapObject is destroyed, without waiting for elimination of the entire enemy
fleet. For a scene with an authored Fire Tank, use
`--objective demolition --objective-side 1 --demolition-target 250`
(where `250` is its actual scene entity ID). The deadline defaults to the
battle duration; `--demolition-seconds` overrides it. Actual projectile
contacts, object retirement, same-tick target destruction, attacker losses
and future-wave reservations all use the ordinary CombatWorld/episode
terminal, including in an optional `--trainable` run. For a ready-to-play, Unity-free defense scenario, use
`bees play native/examples/native-fire-tank-defense.run.json --output-dir native-defense-save`.
Side 1 commands the original fleet and protects the genuine Fire Tank
(MapObject 31). Side 2's authored Gunship squad advances and fires its
physical turrets at the target; destroying every attacking mobile hull or
surviving the 90-second objective clock defends it. The HUD labels attack
and defense from the local viewer's actual side.

With `--control none`, the battle author now selects actual deployed
mobile turret squads, issues ordinary pathfinding approach orders, then
executes `bombard_map_object` using those same mounted turrets and real
projectile contacts. This is an explicit demolition-only scripted order,
not global automatic targeting or separate AI damage logic. A player can
still point-fire manually, and the trainable scene transfers any enrolled
squad's authority to its normal policy controller.

`--objective-side` selects the defending/extracting/demolishing faction, and
`--extraction-radius` configures the authored activation trigger.
These write the normal `levels[0].survival` or `levels[0].extraction`
contracts consumed by the *same* native combat and terminal rules.
They work as standalone battles or missions in an authored campaign.
With `--control none`, the existing native scripted AI directs the real
defending/extracting faction: ordinary survival defenders guard the
protected hull, while specialist bombers, miners, Scouts, Carriers and Queens
retain their original physical abilities. Mobile extraction squads are
selected from the existing deployed fleet using Scout suitability and
authored speed, avoiding dedicated Carrier/Queen platforms when other
mobile ships exist. Those squads navigate toward the real exit while
combat escorts retain their source attack commands. `--trainable` assigns policy controllers to
source-backed active ships without inventing another combat engine.

Mission authors can also reuse the native campaign dialogue, tactical
orders and reinforcement event stream. Add
`--campaign-dialogue titania-minesweeper` to a native source containing
a real `fire_tank` MapObject, or use
`--campaign-dialogue titania-beenoculars --objective survival --protect-type 23`
with a source-authored player HumanTarget (ship type 23). Beenoculars
supports `--under-heavy-fire`. For a matching native event, add
`--reinforcement-on-cue upload_fifty:2:13:4` to reserve four real
enemy Gunships until the 50% upload cue, or
`--activate-on-cue fire_tank_destroyed:2:13` to start an already-deployed
enemy squad's existing scripted orders when a Fire Tank is destroyed.
`--activate-on-death 1:21:2:13` similarly starts side-2 Gunship orders
after the first initially deployed side-1 Wasp dies. Activation options
cannot replace a player command owner or override a deferred squad's
on-deployment activation. All three event forms use the same native
Level cue and command director, not a separate mission simulator.

Timed multi-wave battles also use the native Level's existing
reinforcement scheduler and source command director:

```sh
python3 native/tools/author-battle.py defend-waves \
  --bees 21:4,2:1 --humans 13:12,10:1 --control bees \
  --objective survival --protect-type 2 --survive-seconds 90 \
  --reinforcement 30:2:13:4 --reinforcement 60:2:13:4
```

Each `SECONDS:SIDE:TYPE:COUNT` allocation reserves exactly that many
already-authored physical ships for a later arrival, splitting them into
separate squads without mixing deployed and deferred members. The source
Level owns deployment and starts each deferred enemy's scripted command
only after it actually arrives. Ordinary elimination now distinguishes reinforcements by their
authored owning faction: a defeated side with its own reserved hulls
waits for deployment, but the other faction's pending waves cannot
block the winner. The shared combat terminal rechecks the actual
living roster once reinforcements arrive. Survival still uses its
explicit protected-target/deadline condition, and extraction still
wins immediately on its real trigger.
Waves retain unique stable physical IDs, the existing formation and
collision rules, and the same headless gameplay result as windowed play. Both factions need some initially
deployed ships; wave times must precede the battle end.

A wave can also be triggered by the death of an initially deployed
physical ship, using its side and source ship type:

```sh
python3 native/tools/author-battle.py flagship-defense \
  --bees 21:4,2:1 --humans 13:10 --control bees \
  --objective survival --protect-type 2 \
  --reinforcement-on-death 1:2:2:13:5
```

The five-part format is
`TRIGGER_SIDE:TRIGGER_TYPE:ARRIVING_SIDE:ARRIVING_TYPE:COUNT`.
The author maps the trigger to the real initially deployed ship ID; a
source-type trigger with no active ship is rejected. Ordinary waves
of more than ten members become separate same-trigger native wave
records, because one native reinforcement wave can contain multiple
squads only for an actual Carrier-child group. Linked Carrier children
are not independently deferred. Source-authored waves do not invent
obstacle navigation at an off-map spawn: delayed hulls use their
distinct original authored slots. Trainable elimination, survival,
extraction and reinforcement battles use the same physical Level.
Native source-authored training Levels can now defer *real* policy
squads as reinforcement waves. Their already authenticated model routes,
physical capabilities and MA-POCA identities remain dormant until the
specified Level trigger deploys their ships. Enrollment and inference begin
on subsequent fixed steps using the same CombatWorld, group rewards and
trajectory capture as the initial fleet. Authored scripted reinforcements
remain available independently.
A trainable survival deadline must fit the episode safety timeout;
without `--survive-seconds` the author chooses the latest achievable
fixed-step deadline automatically.

To turn an authored battle into a **real native MA-POCA training session**,
add `--trainable` when generating it. This writes a second source scene/run
with real policy controller identities, known Bomb observation metadata,
and reward/discovery baselines calculated from the immutable scene assets:

```sh
python3 native/tools/author-battle.py native-trainable \
  --bees 21:6,18:2 --humans 13:6,10:2 --trainable --seed 42
python3 native/tools/bootstrap_policy.py native-new-model \
  --scenario custom \
  --source-scene native-trainable/battle.policy.scene.json \
  --source-run native-trainable/battle.policy.run.json \
  --seed 42 --train-rounds 3 --learner-slot 0 \
  --rollout-worlds 16 --holdout-worlds 8 --evaluation-side 1
```

The new policy scene uses the **same physical hulls and CombatWorld** as
the playable `battle.run.json`. Only ship classes with checked-in native
policy observations are assigned a controller; ordinary AI-controlled
support squads retain the original scripted-command owner. The default
policy archetype also includes the verified Queen/YellowJacket pair. For
example, a trainable Queen fleet is authored without a second combat engine:

```sh
python3 native/tools/author-battle.py native-queen-training \
  --bees 21:4 --humans 13:4,17:1 --trainable --seed 42
```

The child's physical Bomb, spawning geometry, timers and optional side
population cap stay identical in the generated playable and policy scenes;
only the source-authenticated YellowJacket observation metadata is added.
If a custom Queen's child hull or Bomb differs from the chosen archetype,
authoring rejects it rather than inventing policy weapon data. A trained
opponent can also spawn live policy minions without opening an MA-POCA
reward group. Similarly, a delayed policy reinforcement in a normal native
game starts receiving model actions on its physical arrival, without
requiring a training reward group; actual training still enrolls its
authenticated source participant when the wave arrives.

To train source-authored reinforcement waves as policy agents instead of
scripted AI, add `--policy-reinforcements` alongside `--trainable`:

```sh
python3 native/tools/author-battle.py native-policy-waves \
  --bees 21:4 --humans 13:5 --reinforcement 45:2:13:2 \
  --trainable --policy-reinforcements --seed 42
```

Only ships with matching policy archetypes become policy participants;
other reinforcements retain their existing scripted commands. Both factions
must still have a deploy-time independent policy participant at tick zero.
Each deferred agent preserves its authored model/team identity, remains
absent from the reward group until physical arrival, and joins the ordinary
fixed-step training/trajectory pipeline afterward. The native journal
records each real late enrollment and retirement. The shared runtime also
captures genuine first-spawn observations (only the new agents on a birth-only
tick), so the MA-POCA learner reconstructs independently phased decision
intervals and groupmate state without pretending future ships existed at
tick zero. Authenticated short episodes that finish before any neural
decision retain their real terminal outcome but contribute no invented PPO
experience. The original fixed-cohort learner path remains optimized.
Retired Queen child inference routes are reclaimed after their terminal
boundary is delivered, while their episode group/reward identities remain
durable. Policy admission and retirement snapshot counts and observation
build time are exposed as rollout measurements.
Without the flag,
trainable authoring continues to leave all reinforcements scripted. The initializer
uses the existing checkpoint serializer, pinned holdout evaluation,
multi-round optimizer, resumable lineage and optional Experiment Hub
distributed-collector controls. Custom scenario inputs are hash-pinned;
resume rejects changed originals. A native binary, Rust toolchain and
compatible MA-POCA Python environment remain required for training;
a generated configuration alone is not evidence of policy quality or
Unity gameplay parity.

### Train a fleet assembled inside the native game

The native game's **Fleet Skirmish** builder saves a
`replay-source-run.json` beside its recorded battle. In the game library,
choose **Train Saved Fleet** to select an elimination, extraction or
fixed-roster survival battle, choose which faction learns, optimizer rounds,
parallel arenas, CPU physics workers, and
CPU or PyTorch GPU optimization. Survival training uses the identical
fixed-step survival deadline and protected physical ship as gameplay, while
extraction uses the real side-owned extraction trigger. Authored survival
reinforcements retain their real physical deployment clock. The game
offers **Scripted reinforcement AI** (the historical default), or **Train
reinforcement policies on arrival** for ships with verified native policy
archetypes. In the latter mode, the genuine MA-POCA model and group
identities are activated only when their reinforcement wave deploys. Other
ships remain scripted; the initial fleet still supplies live learner
participants on both sides. Deferred hulls count toward their faction's
frozen physical fleet value in either mode. The choice is recorded in the
immutable training invocation and preserved when a job is resumed. To reduce process
and model reload costs,
choose 1–16 episodes per persistent native arena. Long experiments can
evaluate the same fixed-seed holdout every 1, 2, 5 or 10 optimizer rounds,
rather than paying evaluation overhead after every round. Local optimizers
can target CPU or CUDA/ROCm device indices 0–3. Model inference may stay
on CPU or share the selected accelerator; two independent jobs can use
separate visible GPUs. PyTorch resolves the actual available device count,
including any CUDA/HIP visibility restrictions. Hub collectors default to
portable CPU inference. These choices are pinned for
continuation, and the progress view distinguishes useful end-to-end SPS
from summed collector-local simulation efficiency.
You can select a saved PPO configuration from
`<save-root>/training/configurations/*.yaml` or `*.yml`; the chosen
file is copied and SHA-256 pinned to that experiment before model creation.
Existing native environment curricula can be selected from
`<save-root>/training/curricula/*.json`. Each curriculum JSON follows
`{"schema_version":1,"stages":[{"start_round":5,"run_config":"hard.run.json"}]}`,
where the positional fleet battle is Stage 1 and later Stage run files must
already be complete native policy-enabled Levels using the same interpreter,
policy worker and model slots. Stage run paths are relative to the curriculum
file. The canonical learner validates and pins each stage's authored scene,
run and complete physical simulation task before training; the game's chosen
plan digest also remains fixed across restarts. A curriculum switches worlds
only between completed optimizer rounds, never during active episodes.
A Stage is not a separate Unity or training-only simulator.
When a compiled `policy_rollout` executable is available, the menu also
offers independent persistent rollout processes for faster multi-core
collection. Set `BEES_NATIVE_ROLLOUT_BINARY` to an explicit executable if
auto-discovery does not find the intended build; the executable is hashed and
reverified on resume. Each process gets its own specified physics workers.
The native game starts the existing trainer outside the window
and returns to the library immediately. The menu can optionally
enable MA-POCA self-play, promoting the learner's verified checkpoint to
the opposing policy every 1, 3 or 5 completed rounds. Longer experiments
can opt into the trainer's existing fixed-seed holdout plateau stopping;
early-stopped runs retain their best verified playable checkpoint rather
than being automatically restarted.
**Fleet Training Progress** shows
completed rounds, measured training SPS, and the path to each job's logs;
newly published models appear in the same game library. Each job has its
own `<save-root>/training/fleet-skirmish/training-NNNNNN/` directory
with the original immutable invocation and separate process logs.
While the game remains open, completed child processes are reaped and their
actual exit status is appended to the current attempt's diagnostic log.
Selecting
a job in **Fleet Training Progress** also offers **Resume Training Job**:
the original bootstrap receipt, checkpoint, scene and optimizer receipts
are reverified by the existing learner before continuing. Completed jobs
are not restarted, and a partially initialized model is never overwritten.
This local menu uses the existing trainer and is not a replacement for Hub
multi-machine resource allocation. The Python MA-POCA environment and
native Rust tooling must be installed. Set `BEES_NATIVE_PYTHON` to the
interpreter path and, for packaged installations without nearby sources,
`BEES_NATIVE_TOOLS` to the existing `native/tools` directory.

To use **Experiment Hub machines** instead of local physics workers, set
`BEES_NATIVE_HUB_PLAN` to an existing `native_hub_round_dispatch` JSON
plan with explicit unattended Start approval, `BEES_NATIVE_BUNDLE_LISTEN`
to the learner's reachable private-network listener (HOST:PORT), and
`BEES_NATIVE_BUNDLE_TOKEN` to the same 32–256-character secret configured
for authenticated collector uploads. `BEES_NATIVE_HUB_PORT` optionally
selects the local Hub operator API port (default 7148). Use a private
network or a secure reverse proxy; the bundle receiver itself is HTTP, not
Internet-facing TLS. The game presents a local/Hub choice only when
`BEES_NATIVE_HUB_PLAN` is configured, and never invents a machine lease,
queue approval, or Start authorization. Hub continues to own all remote
allocations and remote worker execution. The learner rechecks the pinned
dispatch-plan hash when resuming, and verified collector bundles, round
receipts and measured per-machine throughput remain in the existing native
training artifacts. The Node dispatch bridge and the configured Hub must
be installed on the learner host.

For explicit Hub distribution, resource flags, or automated scheduling,
run the same underlying converter and learner from a terminal:

```sh
python3 native/tools/prepare_fleet_training.py \
  /path/to/replay-source-run.json my-fleet-source \
  --bootstrap-output my-fleet-source/model \
  --policy-reinforcements \
  --bootstrap-args --seed 42 --train-rounds 3 --learner-slot 0 \
  --rollout-worlds 16 --physics-workers 6 \
  --holdout-worlds 8 --evaluation-side 1 \
  --library-save-root /path/to/native-saves \
  --library-game-id my-fleet --library-game-title "My Trained Fleet"
```

The player save directory must already exist; open the native game library
using that same save root to see the published model. The prepared directory
contains both the original playable battle and the fixed-roster MA-POCA
version. Training and evaluation use the same native `CombatWorld` and
physical assets, with policy-only authority changed as required. The bridge
materializes the game's clone offsets into explicit identities because native
MA-POCA does not permit changing squad membership through run-time layout.
New in-game fleet-builder skirmishes explicitly count every built combat
ship toward initial fleet value and reward attribution, including cloned
fighter and support hulls. Legacy native-layout clones remain temporary and
non-valued unless their source order opted in. The prepared-source receipt
records per-side valued ship counts, TSV and controller coverage and verifies
unchanged physical battle configuration before bootstrap.
Only ordinary fixed-roster elimination skirmishes are accepted; survival,
extraction, benchmark runs and deferred reinforcement waves must not become
training episodes silently. Trainer, CPU/GPU, Hub distributed collector and
evaluation options after `--bootstrap-args` go unchanged to
`bootstrap_policy.py`. Omit `--bootstrap-output` to prepare inputs only,
or omit `--train-rounds` to initialize a policy without optimizing it.

The converter atomically publishes the complete source scene/run pair and
source identities. Model bootstrap and round continuation retain their
existing distinct pinned receipts. To continue interrupted optimizer rounds,
use `bootstrap_policy.py --resume` against the existing
`my-fleet-source/model` with the same custom scene/run paths, seed, slots
and training settings. An existing prepared source is deliberately never
overwritten.

### Play against the actual trained native policy

Training's verified `best-evaluated.json` and `latest-playable.json`
receipts contain genuine checkpoints, but their default runs still use
training-controlled factions. Publish a **human-versus-trained-policy**
version of the identical scene with no exported Unity content:

```sh
python3 native/tools/challenge_policy.py \
  native-new-model/session/best-evaluated.json challenge-best --player-side 1
bees play challenge-best/challenge.run.json --output-dir challenge-best-play
```

`--player-side 2` lets a human command the opposite side. For a
multi-arena training run, add `--level-index N` (1-based) to choose
which physical arena to challenge; the native game library presents the
same Level choices after selecting a trained checkpoint. Both interactive
play and AI-vs-AI viewing use one complete original episode, reducing
the source `episode_seeds` list to its first real seed so native episode
validation, deterministic replay, and stage ownership remain correct.
The publisher verifies the pinned checkpoint, manifest, selected run,
and learner model slot before changing player ownership and policy
routing. The publisher also copies the selected model weights, native
inference worker, matching actor sources, and any external collision
matrix/Stage palette into the output, with exact SHA-256 provenance.
The resulting `challenge-best` directory can be moved between Windows
and Linux without the original training checkout, then played using
its `challenge.run.json` or `library.json`. The native game resolves
`python: "auto"` through PATH (`python3` on Linux, `python` on
Windows); Python, NumPy and the selected model backend must be installed
on the target machine. Use `BEES_NATIVE_INFERENCE_DEVICE_OVERRIDE=cpu`
for CPU-only inference, including ONNX.

The authentic physical hulls, physics, authored map, special weapons,
policy observation contract and selected opponent weights are unchanged. The trained checkpoint is mapped to the *actual*
remaining opponent team, rather than assuming the learner always trained
on the same physical faction. It removes player-owned scripted orders
and stale two-sided policy participant declarations. The game runs one authored battle using normal victory/draw rules,
not training rewards or an unattended multi-round PPO batch.
The directory includes `challenge.scene.json`, `challenge.run.json`,
`library.json`, a rebased model manifest, content-addressed artifacts,
and a provenance receipt. The verified source selection is needed to
*publish* the package, but not to *play* it on a second machine.
For the most recent checkpoint rather than highest fixed-holdout wins,
pass `latest-playable.json` instead.

### Build a native campaign from authored fleet battles

Multiple new native scenarios can be published as one persistent game
campaign using the existing (not duplicated) mission/fleet/career system:

```sh
python3 native/tools/author-battle.py mission-one \
  --bees 21:4,18:1,4:1 --humans 13:3 --control bees --seed 11
python3 native/tools/author-battle.py mission-two \
  --bees 21:4,18:1,4:1 --humans 13:7 --control bees --seed 12
python3 native/tools/author_campaign.py my-native-campaign \
  --title "Native Fleet Campaign" \
  --mission mission-one/battle.run.json \
  --mission mission-two/battle.run.json \
  --shop-types 21,18 --player-side 1 \
  --victory-grant 1:21:1:20000
bees library my-native-campaign/library.json --output-dir my-native-saves
```

By default, mission order creates a linear campaign: each mission
requires victory in the previous one. The same publisher also supports
nonlinear mission graphs using the runtime's existing prerequisites and
completion rules. For four authored missions, these options create two
branches after mission 1, then a final mission requiring both:

```sh
python3 native/tools/author_campaign.py my-branching-campaign \
  --mission mission-one/battle.run.json \
  --mission mission-two/battle.run.json \
  --mission mission-three/battle.run.json \
  --mission mission-four/battle.run.json \
  --shop-types 21,18 \
  --mission-requires 3:1 --mission-requires 4:2,3 \
  --mission-advance 2:finished \
  --shop-unlock 21:none --shop-unlock 18:3
```

Here mission 2 completes after a finished battle even without victory;
mission 3 requires mission 1, and mission 4 requires missions 2 and 3.
Ship type 21 can be purchased immediately, while type 18 becomes
purchasable after mission 3. A mission can also change its battle
configuration after a victory in a required earlier mission, without
changing its original fleet, squad membership or source-priced ship
classes. For example, supply an independently authored third-mission
run and add `--mission-variant 3:1:alternate-third/battle.run.json`;
the runtime selects that scenario when mission 1's latest result was a
victory. The publisher checks and copies both complete native scenes.

Verified trained-opponent challenge runs can also be used for ordinary
and alternate missions. The publisher packages the selected model weights,
rebased manifests, inference worker, and matching native actor modules
together with their SHA-256 provenance; the game no longer depends on the
training checkout's absolute paths. The published run uses a portable
`python: "auto"` setting, resolving to `python3` through PATH on Linux
and `python` through PATH on Windows. Install compatible Python, NumPy, and the
model backend dependencies (PyTorch/ML-Agents for an ML-Agents actor, or the
appropriate ONNX runtime) on the target machine; no virtual environment
or interpreter binary is copied. To run a portable trained opponent on a
CPU-only Windows or Linux machine, set
`BEES_NATIVE_INFERENCE_DEVICE_OVERRIDE=cpu` before launching the native
game. This selects CPU for PyTorch and ML-Agents models and
`CPUExecutionProvider` for ONNX, without rewriting the pinned model
manifest or silently falling back from a requested GPU.

These battles keep the learned opponent's authentic policy actions and
authored battle time limit, but use ordinary native game victory/draw rules,
not frozen training reward denominators. Saved player fleet losses,
purchases, formations, and tactics therefore carry through even when the
opponent is controlled by a real model.

Authoring rejects cyclic/forward references, missing missions,
duplicate overrides, and non-shop unlock types.
`bees status my-branching-campaign/campaign.json --output-dir my-branching-save` exposes each mission's `requires`,
`waiting_for`, `advance_on`, `selected_config`, the active
`victory_route`, and the resulting class unlock states.

The campaign publisher accepts native-authored scenes with either inline
`native_stage` or source-authored external collision-matrix and Stage
palette files. External Stage assets are copied once by SHA-256 identity,
including for alternate victory routes. The resulting campaign does not
need the original Stage-authoring directory to play.

The publisher retains the complete source-authored physical map,
ships and scripted opponents, while assigning
stable persistent SavedSquad identities. Generated battle IDs are
partitioned by faction, so either side's player fleet and SavedSquads
stay stable even when the opposing force changes between missions.
For a side-2 campaign use `--control humans` on the battle author and
`--player-side 2` on the campaign publisher. It rejects player fleet ID,
ship-class or squad-membership changes between missions rather than
quietly resetting a player's losses or purchased-ship authority. All
missions publish real native combat/fleet statistics, bank mined minerals
and preserve player casualties through the game's existing durable
campaign ledger. The optional ship shop prices are taken from the
physical authored MaxTSV, not a separate guessed economy; unlocks
start after the first victory. The shop's source-backed hull types must
already be in the stable player fleet, and the native campaign editor
continues validating construction against every destination scene.
For an earned ship class that should **not** be purchasable or deployed
at the start, add a fully authored inactive template to **each** battle.
The base native source scene must actually contain that side/class with
its original collider, weapons and special ability; no ship statistics
are inferred:

```sh
python3 native/tools/author-battle.py mission-one \
  --bees 21:4,18:1,4:1 --humans 13:3 --control bees \
  --fleet-template 1:20 --seed 11
python3 native/tools/author-battle.py mission-two \
  --bees 21:4,18:1,4:1 --humans 13:7 --control bees \
  --fleet-template 1:20 --seed 12
python3 native/tools/author_campaign.py my-earned-fleet \
  --title "Earned Native Fleet" \
  --mission mission-one/battle.run.json \
  --mission mission-two/battle.run.json \
  --shop-types 21,18 --grant-only-types 20 \
  --victory-squad 1:40000:20000 \
  --victory-grant 1:20:1:40000
```

Here side 1's authentic type-20 hull becomes owned after the first
mission's victory but is not an active initial game ship or purchasable
shop item. `20000` is the first authored SavedSquad identity in the
generated scenes. The `--victory-squad` option first awards a new
persistent SavedSquad `40000` using squad `20000` as its source
command template. The ship is awarded into that new formation in the
same winning receipt. Later missions instantiate its squad and FleetShip
through the ordinary native installer; replay and repeat wins cannot
grant another copy. Different sources should use their actual authored
persistent IDs.
Both mission scenes carry the complete source template. The native
loader verifies it with the same full ship parser used for gameplay,
removes it from the active simulation, and only instantiates a live
physical ship on subsequent battles through the existing FleetShip
installer. The campaign publisher checks the class's MaxTSV and
presence across every mission. No inactive template incurs gameplay or
training physics work.

Omit `--shop-types` for a campaign without ship purchases; for
reward-only progression use `--grant-only-types` and a corresponding
`--victory-grant` instead. The optional
`--victory-grant MISSION:TYPE:COUNT:SQUAD` awards genuine
persistent FleetShips the first time the specified mission is won.
`TYPE` must be a source-priced `--shop-types` or `--grant-only-types` class and `SQUAD`
must be an existing player SavedSquad ID; the example uses the first
native-authored side-1 SavedSquad. These ships cost **zero minerals** but
retain their verified source MaxTSV for scene instantiation. Awarded ships
follow ordinary loss, squad-transfer, tactics, and future-mission rules.
The original battle's immutable summary owns the award receipt, so
rematches and replay cannot pay it twice. Native campaign status reports
`victory_squads`, `victory_grants` and their claimed state, while
`created_squads[].acquisition` distinguishes earned squads from
player-created squads. Manual squad creation reserves the IDs already
assigned to future story rewards, preventing accidental collisions.
The resulting directory holds a `campaign.json`, a `library.json`,
independent mission scenes/run files and a source-hash provenance receipt.

A campaign mission may also be a previously published
`challenge_policy.py` `challenge.run.json`: the campaign publisher
verifies that challenge's original selected checkpoint, manifest, human
ownership and immutable selection receipt before accepting a learned
opponent into campaign play. The same physical player FleetShip IDs and
SavedSquad membership must appear in *every* mission, whether scripted
or learned. Trained-opponent campaigns retain absolute references to the
existing verified model manifest/weights and Python inference runtime;
keep those source artifacts accessible on the playing machine. No network
learner, second combat engine or re-training happens during campaign play.
This is source authoring, not a substitute for live runtime qualification.

In an ordinary native scene with exactly one player-controlled side, the
local camera/input owner now follows that actual squad side, regardless
of whether it is the historically named `bee_side` or `human_side`.
For two-sided scenes, `local_player_side` explicitly selects the host
window; existing two-sided scenes without it retain the previous host-side
default. This is solely local view/targeting authority, not a change to
network authentication or the source-side terminal winner.

A larger authored gameplay configuration is
`native/examples/native-skirmish.run.json` with its companion
`native-skirmish.scene.json`. It uses the same launcher as the duel,
but additionally authors a Carrier/Striker relationship, Barge and Fire
Barge charges, Yellow Jacket, Scout/Beacon spawns, Beehive and Warp Gate
child trigger colliders, a CarpenterBee mining an authored mineral asteroid,
and a destructible Fire Tank linked to a static obstacle. No Unity export
is needed. The ship/weapon values are deliberate example inputs, not
measured parity claims. Native `special` and `special_weapon` data
must agree on Bomb power; all special weapon IDs, collider ranges and
Carrier links are validated. `support_zone` takes an exact circle, box
or polygon for a Beehive/Warp Gate, while `mining_asteroids` and
`map_objects` provide their own physical collider, health and identity.
Damage, mining, child spawns and static-wall destruction use the same
CombatWorld shared with headless training. Native policy Bomb specialists
also require an explicit `special_weapon.observation` with `range`,
`rate_of_fire`, `rotation_rate` and `projectile_value`; optional
`projectile_speed` and `has_target_ship` retain their source semantics.
Those numbers are not guessed from the physical charge/proximity trigger.
The observation's weapon position comes from the live shared CombatWorld
mount, so movement and hull rotation update the v26 policy input.

Native scene files use `"native_game_schema": 1` instead of the Unity
snapshot's `schema_version`. Weapon range colliders, aiming modes,
projectile speeds, health, formation offsets, vision and command timings are
explicit inputs, not inferred from visual ship classes. The immutable
`native/assets` geometry and projectiles are still shared by all worlds.
The optional embedded `layout` supports additional static geometry and
squad instantiation/omission exactly like a run's `native_layout` field.
A run may use the legacy `collision_matrix` and `stage_palette` paths, a
native `native_stage` object, or omit both to use checked-in project defaults.
The native object accepts
`collision_matrix_rows` (32 symmetric bitmasks) and
`asteroid_prefab_numbers` (ordered verified prefab IDs). Those fields and the
optional shard/piece prefab lists may be omitted to use the checked-in Unity
Physics2D matrix and Stage prefab lists imported by
`native/tools/import-unity-freeplay-environment.mjs`; explicit fields retain
custom Stage overrides. Legacy and native Stage assets cannot be supplied
together. The source Stage `asteroid_max_speed_exclusive` may also be omitted
when that imported project palette supplies the Stage defaults.

For native MA-POCA training, see
`native/examples/native-duel.policy.scene.json`: it defines actual
`policy` agent IDs, initial team indices, distinct quarter-turn frames,
per-team movement restrictions and an explicit `policy_episode` with
starting TSV, timeout and all four source-style discovery denominators per
side (enemy ships, mining asteroids, static obstacles, map objects). This
file exercises the same v26 observation encoder, physical action path,
group reward stream and model-slot routing as imported RL Levels. To run
its PPO rollouts, copy the duel run configuration, point `levels[0].scene`
at this policy scene, remove the scripted opponent queue, and supply your
real `python`, `policy_worker`, `model_manifest` and
`levels[0].model_slots` model identities. No fake model manifest or
training checkpoint is shipped with the example. The normal native PPO
round/session tooling also accepts `native_stage` now.

`native/examples/native-skirmish.policy.scene.json` combines eight actual
policy agents with the existing ordinary native fleet: policy Scout/Beacon,
Fire Barge, Striker/Carrier, Wasp healing, CarpenterBee and Factory mining,
Gunship Warp Gate use, and an explicitly parented policy Drone. Its mineral asteroid,
destructible Fire Tank and Beehive/WarpGate trigger colliders use the same
CombatWorld as the unbound gameplay skirmish. Use the skirmish run
configuration as a starting point, change the scene path, remove its
scripted queues, and supply genuine model/learner settings and per-team model
slots as for the policy duel. Example ship values and reward baselines are
authored demonstration inputs, not measured Unity parity.

Native mission learning uses the 16 previously reserved v26 observation
scalars without changing the policy input width. Only authored survival,
demolition, escorted-ship, and extraction missions activate them. They
encode mission kind, objective faction, visible target health/relative
direction, authored extraction direction and remaining episode fraction.
The target coordinates obey actual HiveMind discovery: an enemy not yet
discovered never appears as a feature merely because the Level knows its
ID. Normal elimination and legacy Unity v26 episodes keep the reserved
block zero. Native rollout receipts identify objective-encoded policy
rows, and the training launcher refuses native missions whose collector
did not emit any objective observations.

To initialize a native MA-POCA learner without an existing Unity
checkpoint, use the repository's existing Python learner environment:

```sh
python native/tools/bootstrap_policy.py native-initial-model --seed 42 --slots 0 1 --scenario skirmish
```

This creates a fresh structured-v26 policy and group critic using
`Training/rl_1v1_config.yaml`, a loadable `checkpoint.pt`, and a
SHA-256-pinned `manifest.json` generated by the Rust policy ABI example.
It also copies the exact chosen native policy scene and a fully configured
`run.json` with both team model slots, interpreter and resident policy worker.
Native policy starting TSV and discovery denominators are checked against
the initial persistent fleet: transient Carrier children are excluded, as
in Unity's LevelConstructor.
Use `--scenario duel` (the default) for the small two-ship case or
`--scenario skirmish` for the combined fleet/resources/ability case.
The completion `receipt.json` appears only after both model slots have
passed the resident policy worker's strict load. It refuses to overwrite
an existing output directory. The two slots start with the same weights:
for a learner against a frozen opponent, specify `--learner-slot 0` to
`train_policy_round.py` and pin slot 1 until explicitly replaced.
Run `bees run native-initial-model/run.json --output-dir native-first-run`
with the compiled native binary, or use that `run.json`, `checkpoint.pt`
and `trainer-config.yaml` with `train_policy_round.py`. Absolute
interpreter/worker paths in the generated run file are local to the
bootstrap machine and must be updated after copying it elsewhere.
Initial random weights are not a trained or qualified Bees policy.

For a **fresh, multi-round native training session without Unity**, the
same initializer can hand verified weights and a pinned scene to the
existing resumable MA-POCA session controller:

```sh
python native/tools/bootstrap_policy.py native-first --scenario duel --seed 42 \
  --train-rounds 3 --episodes-per-world 4 --rollout-worlds 16 \
  --learner-slot 0 --holdout-worlds 8 --evaluation-side 1
```

This runs sixteen independent training arenas with four source-numbered
episodes each, followed by native MA-POCA updates. Eight separate
fixed-seed native holdout arenas first measure the initial untrained model
and then each updated checkpoint with identical gameplay and seeds.
The session reports win-rate change against that starting baseline, while
training seeds advance independently between rounds. The holdout evaluator
accepts embedded `native_stage` assets without Unity exports.
`native-first/session` stores resumable round receipts, model lineage,
throughput and both baseline and per-round holdout results.
The default single collector uses `cargo run --release`; pass a compiled
`policy_rollout` via `--rollout-binary` for multiple local processes.
An existing distributed plan can be supplied with `--distributed-plan`
and `--bundle-inbox`, or an existing evaluation run with
`--evaluation-run-config` and `--evaluation-side` instead of generated
`--holdout-worlds`.

For local multi-GPU collection, select physical GPU ordinals and enough
independent processes to use them. The same gameplay/MA-POCA world runs on
each process; Python inference workers receive one isolated GPU apiece,
while the optimizer retains its separately selected device. For example,
append `--rollout-binary /path/to/policy_rollout --rollout-worlds 16
--rollout-workers 2 --physics-workers 8 --rollout-gpus 0,1
--rollout-gpu-mask ROCR_VISIBLE_DEVICES` to the bootstrap/session command
on ROCm Linux (use `CUDA_VISIBLE_DEVICES` on CUDA/Windows). The worker
reports completed GPU model forwards and agent rows, and the native round
rejects an allocated process if no GPU actions were actually executed.
These counts confirm device use, not a measured SPS improvement. An
Experiment Hub GPU lease uses the supervisor's verified PCI/UUID binding
instead of local numeric GPU flags; CPU-configured PyTorch checkpoints
can run on that leased GPU without changing signed model bytes.
On ROCm Linux, a machine may lease **two exclusive GPUs** to a native
Bees rollout/collector job. The Hub's installed native adapter advertises
that capability explicitly, verifies both physical PCI identities and device
access before Start, and automatically assigns at least one persistent rollout
actor to each GPU. Every actor reports its physical HIP device after a
completed model forward. A two-GPU receipt is refused unless real inference
used **both** distinct leased PCI devices; no assumption of doubled SPS is
made. A bundle-only learner cannot claim dual-GPU rollout capability.
For distributed machine plans, at least two Worlds and two rollout workers
must be issued per two-GPU collector; the Hub resource-plan derivation supplies
that worker minimum automatically. GPU starts still require explicit approval.
Windows CUDA remains on its existing single-GPU verified path.

Fixed holdouts can independently use `--evaluation-inference-device cpu`
(or `cuda:0`). The selected device is pinned in resumable session
configuration and evaluation receipts. This allows a GPU-trained PyTorch
model to be compared on a CPU-only host without rewriting its manifest;
an ONNX model requiring a GPU provider cannot be relocated that way.

To train against a progressing opponent rather than a permanently frozen
initial policy, start a **new** session with
`--self-play-opponent-slot 1 --self-play-refresh-every 3`. Every third
completed PPO round then publishes that round's checkpoint into opponent
slot 1 for subsequent native rollouts. The learner stays on slot 0, and
the existing distributed collector receives the updated immutable model
manifest. The fixed-seed holdout keeps opponent slot 1 pinned to its
*original* model, so win-rate comparisons still use the same reference.
The session records which rounds promoted the opponent. Frozen-opponent
training remains the default when these options are omitted.

Resume the same configuration without reinitializing actor/critic weights:

```sh
python native/tools/bootstrap_policy.py native-first --scenario duel --seed 42 \
  --train-rounds 3 --episodes-per-world 4 --rollout-worlds 16 \
  --learner-slot 0 --holdout-worlds 8 --evaluation-side 1 --resume
```

Resume verifies the original model, scene, trainer settings, manifest
and holdout configuration against the immutable bootstrap receipt before
the existing session controller verifies round receipts and checkpoints.
It also works when bootstrap completed but the first training session
never started. Keep the resource options identical to the initial run.

A bootstrap receipt means only that the initial actor/critic and
manifest passed their artifact checks. Training, native gameplay
qualification and actual throughput still require an executable Rust
runner and compatible ML-Agents Python runtime.

### Play or host a trained checkpoint in the native game library

The native session controller publishes `latest-playable.json` after
each verified checkpoint, including sessions without a holdout suite.
Native policy worker protocol v3 distinguishes recorded MA-POCA rollouts
from live games and fixed-seed holdouts: training capture still returns
full raw action samples and log probabilities, whereas gameplay and
evaluation request only applied actions. This avoids unnecessary
GPU-to-CPU statistics transfers and pipe bytes without changing the
sampled policy, action masks, policy weights, or native simulation.
The worker reports action-only batch/row counts and avoided behavior
payload bytes in its existing inference-efficiency diagnostics.
When fixed-reference evaluations are configured, `best-evaluated.json`
selects the strongest verified holdout candidate separately. Both receipts
identify a directly playable native `run.json`; neither copies model
weights into the game.

To show one or both in the normal native game library, create
`trained-models.json` inside the **player save root**, not the packaged
game library. For example:

```json
{
  "schema_version": 1,
  "models": [
    {
      "id": "my-policy-latest",
      "title": "My Latest Native Policy",
      "receipt": "/absolute/path/to/training/session/latest-playable.json"
    },
    {
      "id": "my-policy-best",
      "title": "My Best Holdout Policy",
      "receipt": "/absolute/path/to/training/session/best-evaluated.json"
    }
  ]
}
```

Alternatively, register directly from the learning job, avoiding any
manual shared catalog edits:

```sh
# Add to a normal train_policy_session.py invocation:
--library-save-root /path/to/player-save-root \
--library-game-id experiment-01 --library-game-title "Experiment 01"

# For an already completed Experiment Hub learner round:
python3 native/tools/publish_round_playable.py source-run.json \
  hub-artifacts/round-result.json hub-artifacts/playable-export \
  --library-save-root /path/to/player-save-root \
  --library-game-id hub-01 --library-title "Hub model 01"
```

Each job owns one atomic `trained-models.d/<id>.json` in the player
save root, preventing independent jobs from overwriting each other's
registrations. A session with fixed holdout evaluations also registers
`<id>-best`. The library refreshes registrations and checkpoint status
after each menu selection, while learning continues separately. The
existing manually maintained `trained-models.json` remains supported;
IDs must be unique across both sources.

Then run `bees library native/examples/native-library.json --output-dir
/path/to/player-save-root`. Each registered checkpoint appears alongside
the existing campaigns and battles. Selecting one now offers three modes:
fight its verified learner checkpoint as side 1, fight as side 2, or watch
the original policy-vs-policy battle. The native menu archives the
human challenge's exact scene and run beside the replay, so future training
does not alter an already played game. The original AI battle mode now
also freezes all authored scenes; both modes resolve the model manifest,
worker and optional source assets from the *verified training run's*
original directory before moving the replay config into player saves.
Relative paths cannot silently retarget a different model or scene in
the player's save folder. Only player authority and the remaining AI's
model slot change; physical gameplay still uses the same Rust
CombatWorld as headless training. On launch the
library verifies the published run, manifest and checkpoint digests,
rejects changed artifacts and creates an independent numbered battle
output under the player's save root. The training session stays untouched.
A registration can use a path relative to the save root or an absolute
path to a training directory on another disk.

The existing saved `multiplayer-host.json` may also name a trained model
using `"game_id": "trained-my-policy-latest"` (or its registered ID
prefixed with `trained-`). This starts the **same** authoritative,
authenticated native multiplayer host using that checkpoint. Only
authored scenes granting human player control permit multiplayer orders;
registering a model never changes game permissions.

The gallery is opt-in and read-only. Remove `trained-models.json` to
return to the original game library. Neither the gallery nor the
headless learner scans unrelated directories for model weights.

**Single-round Experiment Hub native learners** also produce usable
checkpoints without a full multi-round session. Publish one using the
*original physical source run* from the issued collector, the completed
`round-result.json`, and a **new** export directory:

```sh
python native/tools/publish_round_playable.py \
  /absolute/path/to/source-run.json \
  /absolute/path/to/hub-round/round-result.json \
  /absolute/path/to/hub-model-playable
```

The command checks that the source run's raw SHA-256 matches the learner
receipt, validates the checkpoint/manifest, and delegates to the same
`publish_latest_playable` used by continuous sessions. The output's
`latest-playable.json` can be registered directly in the native library.
This does not alter the Hub's artifact or checkpoint lineage; model and
scene paths must be accessible on the game machine.

Native Bees checkpoints from separate Experiment Hub jobs can now be
independently ranked and continued, rather than selected from training
reward metrics. Compile a native `policy_rollout` executable for the
evaluation machine, then freeze a one-scene benchmark against the initial
reference weights:

```sh
cargo build --release --manifest-path native/Cargo.toml -p bees-host --example policy_rollout
python Training/experiment_hub_native_bees_evaluate.py create-suite \
  --suite-id bees_native_duel --run-config native-first/holdout-run.json \
  --reference-manifest native-first/manifest.json \
  --rollout-binary native/target/release/examples/policy_rollout \
  --learner-slot 0 --learner-side 1 \
  --output /absolute/path/to/evaluation-suites/bees_native_duel.json
```

For an independently evaluated GPU learner, add `--inference-device cuda:0`
on a machine with an explicitly allocated CUDA or ROCm GPU. The default is
CPU; CPU-only ONNX opponents remain on their pinned CPU provider. Add
`--physics-workers N` to freeze the evaluator's native physics CPU budget.
Both selections become part of the suite fingerprint and remain fixed across
candidates. GPU validation uses completed resident-worker forward evidence,
not just the requested device.

Configure the native Bees Hub adapter's `evaluationRoot` to an independent
receipt directory and `evaluationSuites` to `["bees_native_duel"]`.
To make a completed `bees_native` Hub learner available to the native
game library on the *same machine*, set
`gameLibrarySaveRoot` in its trusted
`createNativeBeesAdapter({...})` setup to an **existing absolute player
save directory** (for example `~/.local/share/bees-native` expanded to
an absolute path). The adapter then publishes the completed, SHA-verified
checkpoint and original physical Level selection through the same
`latest-playable.json` and `trained-models.d` contracts as standalone
native training. Entries are named `hub-<job UUID>`; multi-arena jobs
offer a Level chooser in the game. Collection-only and bundle-only
learners cannot opt into this local scene gallery, and no Hub job
configuration can choose a different save path. Publication errors
are logged by the machine agent and can be retried on Inspect; a
player-save permission problem does not invalidate the Hub's
already verified, resumable learner checkpoint. A separate scheduled
invocation on the enrolled evaluation machine runs:

```sh
python Training/experiment_hub_native_bees_eval_poll.py \
  --machine halifax --port 7148 \
  --suite /absolute/path/to/evaluation-suites/bees_native_duel.json \
  --rollout-binary native/target/release/examples/policy_rollout \
  --artifact-root /absolute/path/to/hub-artifacts \
  --scratch /absolute/path/to/evaluation-scratch \
  --receipt-root /absolute/path/to/evaluation-receipts
```

The suite pins the run, physical scene, policy worker, native executable
and original opponent weights. Each candidate replaces only the learner
slot; independent native battles produce the Hub's verified suite receipts
for checkpoint continuation and candidate comparison. The candidate jobs
must specify the same approved evaluation suite, trial count and
checkpoint-compatible `config_sha256`. For Windows, use its compiled
`policy_rollout.exe` and the corresponding platform-specific suite.
These commands describe an execution workflow, not a claim that native
gameplay or learning has passed release qualification.

Native PPO ships require explicitly authored group/reward inputs; the
runtime rejects missing group agents, inconsistent team/frame/authority,
or policy scene edits that change fixed initial membership after its
baselines are supplied. Initial static level obstacles can be authored in
the scene before those baselines are installed. Native-authored policy
specials, healing, mining, warp and Carrier child relationships now use the
shared live combat rules. Factory/other unported ship behaviors, exact source
reward parity, end-to-end learner qualification and complete campaign parity
remain open work. Legacy exported scenes and training models still load
through the same launcher;
no second training-only combat implementation is introduced.

## Native tactical view (development)

To display source ship and projectile artwork without Unity, run this
one-time, platform-independent asset conversion from the repository root:

```sh
python3 -m pip install Pillow
python3 native/tools/import-ship-sprites.py
```

The converter reads the tracked source PNGs, Unity texture metadata and
`ConfigData.ChangeableShipColors` palettes and writes `native/assets/ship-sprites.rgba`,
`native/assets/projectile-sprites.rgba`,
`native/assets/asteroid-sprites.rgba`,
`native/assets/ship-animations.rgba` and
`native/assets/ship-remains.rgba`. The living animation atlas includes the
original 12 FPS Carpenter mining, 10 FPS Factory mining, 8 FPS WarpGate
opening and 10 FPS WarpGate ready-loop sprites, including their original
recolorable-pixel masks. The renderer uses actual Mining command collider
enrollment and the CombatWorld-owned WarpGate activation/readiness clock,
so opening the gate visually cannot accelerate a real warp. The native LAN
multiplayer host supplies the same authenticated animation phase only for
already visible ships; remote players do not simulate independent timers.
These compact, per-type native atlases retain the source pixels-per-world-unit scale; available projectile
animation slices advance from each projectile's first visible tick without
changing combat physics or training clocks. Rocket and Fire Barge explosion
atlases are included; their 1024-pixel source frames are reduced with
corresponding pixels-per-unit scaling to preserve visual world size without
excessive memory use on older computers.
For a manual deployment, copy all five atlases into an `assets/`
directory beside `bees` or `bees.exe`, or point `BEES_NATIVE_ASSETS`
at their directory. Older deployments without optional living-animation
or remains atlases still render static ship art and physical hulls.
The native renderer recolors only the same source-matched ship pixels for
squads with authored custom colors, preserving original alpha and unaffected
details. Source-numbered collision asteroids, spawned shards and fading
pieces draw the corresponding Asteroid 1..28 art through the same physical
bodies. Mining rocks and other obstacles still use their real hull outlines.
Recolored sprites are cached per ship type/color and measured in
`presentation_final`; no recoloring or art loading happens in headless
training. The visible native game also projects genuine `ShipDied`
combat events into short explosion flashes and five-second source
ShipRemains animations; these are renderer-owned images at the actual
last ship pose, not physical colliders or extra training actors. The
source's 20-frame wreck animations hold their final sprite until the
five-second retirement time, using the original recolor masks and
frame rates. The remains atlas loads lazily on the first graphical
death, not during gameplay startup or headless training. The same
effect renderer is used for LAN play: the host attaches visible
ship-death identities to its already-buffered, side-filtered audio/event
cues, preserving deaths between five-tick network snapshots without
revealing enemies hidden by fog. Effects have a fixed 512-record limit
and expire on simulation time; counts of captured, drawn and evicted
effects appear in presentation measurements. If an older build lacks the source remains atlas, the renderer uses
a fading ordinary ship sprite or geometric marker instead. Existing BSS1 atlases remain readable without color overrides.
Neither Python nor Pillow is needed to run the compiled game; headless
simulation/inference never loads art. Absent or invalid optional artwork
falls back to the real physical hulls. The Queen's living hull, authored
crown/eye mounts and four-layer death animation use their source artwork;
projectile effects without imported source clips retain their geometry
fallback rather than displaying an arbitrary whole sprite sheet.
`presentation_final` distinguishes
sprite draws, fallback hulls and the number of art types loaded.

The `bees` executable opens a native Windows/Linux-X11 window around the
same `NativeHostRuntime`, model inference, and fixed-step Levels used
headlessly. Build it with the client feature:

```sh
cargo build --release --manifest-path native/Cargo.toml -p bees-host --features client --bin bees
bees play /absolute/path/to/run.json --output-dir /path/to/new-run
```

### Native cooperative remote play (one shared Level)

The native host can accept up to four authenticated cooperative TCP
controllers without creating a second gameplay simulation. Remote commands
are the exact `NativePlayerInput` variants used by the local window and
offline traces; the same authority and squad/episode checks apply. Use a
long random token and bind to loopback unless a secure private network or
SSH tunnel is available. This protocol uses **unencrypted TCP**: do not
publish the port on the public Internet.

For a dedicated server without a graphical window, build the ordinary
headless `bees` executable and run `bees serve <run.json> --output-dir
<new-directory>` with the same `BEES_NATIVE_REMOTE_LISTEN` and token
environment variables documented below. The server uses the identical
fixed-step CombatWorld, player authorization and side-filtered snapshots.
It requires one offline Level/episode, no asynchronous navigation or
mid-battle model reload, and a new output directory. It records authenticated
player inputs and periodic/final physical and gameplay fingerprints to
`player-inputs.jsonl`. With a trained opponent, the trace also records the
model's real applied actions in `policy-actions.bin`. The server sends the
same multiplayer feedback and battle-state snapshots as the local host,
without initializing a renderer or audio output.

For a persistent campaign mission, use `bees campaign <catalog.json>
--output-dir <campaign-save-root> --mission <mission-id> --serve` with the
same protected remote-listening environment. This keeps the original
campaign's unlocks, saved squads, minerals, purchased ships, casualties and
completion receipts. The newly created `battle-####/run/` directory contains
the command/fingerprint recording; its adjacent
`battle-####/campaign-replay-setup.json` freezes the pre-battle fleet and
tactics so later career changes do not alter the recorded encounter.
Without `--serve`, the existing campaign command remains a fast headless
mission run. A recorded campaign can be reproduced without a GUI using
`bees replay-campaign <battle-####/campaign-replay-setup.json> --output-dir
<new-replay-dir> --replay-inputs <battle-####/run/player-inputs.jsonl>`.
This replays the original career roster and action stream but never
commits another campaign outcome, purchase, or casualty.

To deterministically replay a standalone match later, stop/unset the remote-listening
environment and run `bees run <same-run.json> --output-dir <new-replay-dir>
--replay-inputs <server-output>/player-inputs.jsonl`. Keep the exact
original run/scene and policy artifacts; playback verifies their identities,
the recorded action sequence and world fingerprints, rather than
reconstructing opponent decisions from live network input.

With a built native `bees` executable and a real player-controlled Level,
set these environment variables on the **host** (shown in POSIX shell;
PowerShell can set the same names with `$env:`):

```sh
export BEES_NATIVE_REMOTE_TOKEN="$(python3 -c 'import secrets; print(secrets.token_hex(24))')"
export BEES_NATIVE_REMOTE_LISTEN=127.0.0.1:7284
bees play /absolute/path/to/run.json --output-dir /path/to/new-run
```

From another terminal or machine, use the **compiled native desktop**
multiplayer client. Put only that player's token in a private UTF-8 file
(`chmod 600` on Linux), and connect over SSH tunneling or a private
authenticated overlay. The host must bind its private interface for
direct LAN/VPN connections:

```sh
# Use the same token the host generated, without putting it in argv.
mkdir -p ~/.config/bees
printf '%s\n' "$BEES_NATIVE_REMOTE_TOKEN" > ~/.config/bees/player.token
chmod 600 ~/.config/bees/player.token
bees connect 127.0.0.1:7284 --token-file ~/.config/bees/player.token --side 1
```

This opens the built-in cross-platform minifb tactical window; **Python
and Tkinter are not required**. Select one or multiple owned squads by
clicking/dragging (Shift adds), right-click to move, attack, guard or mine,
or use F point fire, **hold J to aim continuous manual fire**, T attack,
G guard, M mine, H hold, Z cease fire,
C chase, L lock on, V speed match, A select all, E heal, W retreat,
P two-corner patrol, B beacon, D detonate, Q charge, and Page Up/Down
to choose shooting strategy 1–40. Mouse wheel/arrow keys adjust the
camera. The **1–0 keys** select the original authored squad number
(with the same dead-squad gap and modulo wrapping as local play); Tab
cycles surviving numbered squads and focuses the camera. Friendly AI
ships remain visibly allied but are not player-commandable. Esc first
cancels a pending tactical target, then disconnects. In supported
campaign missions, the same authored dialogue cues appear in the remote
window; Enter advances the visible line and Backspace reviews the
previous line without changing the host's campaign progression. Native
mission views also report the authoritative survival/evacuation clock,
reinforcement arrivals, and actual win, draw or extraction result. Only
the compact cue identity crosses the network; both game builds use
the same authored dialogue table.
The remote window plays the original weapon, death, warp and Striker Bomb
sounds and the authored Level soundtrack through the same bounded native
audio mixer as local play. The server buffers short-lived event cues between
snapshot intervals and filters them by each player's real fog before sending.
F7 mutes audio; Space pauses or resumes the soundtrack. F8 toggles
the native game's live one-second performance readout: actual rendered
FPS, committed simulation steps/second, realtime factor, measured
software-render and display/pacing costs, and dropped clock-debt resets.
These values use completed frames and fixed ticks rather than requested
steps or nominal 60 FPS, and the overlay does no work when disabled.
Missing audio assets or an output device do not block play. Client audio measurements
appear in the multiplayer session summary; headless simulation and PPO
never initialize this audio path.
The remote window now uses the **same native ship, projectile and asteroid
sprite atlases** as local play, interpolating the host's recent positions
for smooth display; click/drag selection follows those displayed poses.
Press **F6** to switch instantly to fast geometric rendering on older
machines. Missing optional sprites fall back to triangles or markers.
Only the ships, obstacles, projectiles, health, orders and fog-limited
coordinates that the authoritative host transmitted can be drawn.
No client-side combat, physics or learned-policy state is created.
Session statistics include received bytes, interpolation coverage and
source sprite draw counts. Host statistics include exact fog candidate
checks and sparse-grid usage. These measures do not add work to headless
training.

Existing Python clients remain available for a terminal or Tk alternative:

```sh
python3 native/tools/remote_play_client.py 127.0.0.1 7284
python3 native/tools/remote_play_window.py 127.0.0.1 7284
```

The graphical client renders the authoritative host's visible ships,
projectiles, map obstacles, active squad orders and health at the native
snapshot cadence. It offers selection, drag selection, right-click
attack/guard/mining/move, an editable tactical toolbar, Lock On,
shooting strategies 1-40 and middle-drag / wheel camera controls.
It is a lightweight 2D **remote view**, not a separate physics engine or
the source-art native local renderer. The optional Python/Tk implementation
requires Python and Tkinter (`python3-tk` on Debian); the new built-in
native window, compiled local game and headless learner do not.
Each authenticated controller can hold manual fire on its own selected
ships simultaneously with other players (including the local host window).
Press and hold J with a selected squad, move the pointer within the
battlefield to aim, and release J to stop. Two controllers cannot take
over the same ship's manual weapons, even using a point-fire command.
The host releases that controller's live weapon targets on disconnect,
when its last held weapon dies, or at an episode change. Begin/aim/end
requests use the same native weapon dispatcher and are recorded in native
player traces with the server-assigned peer ID; old local traces default
to controller zero. The remote summary records gesture claims, rejections,
concurrent peak, disconnect cleanup and no-live-weapon cleanup. Up to
four connections may share one player side cooperatively or use
independently authenticated sides where the scene permits.

#### Independent two-player native battles

The native Level can also accept **one independently authenticated player per
side**, provided its authored scene explicitly marks the squads/ships of both
sides `user_controlled` with `can_accept_input` enabled. No AI or
policy-controlled unit is implicitly transferred to a remote player.
`native/examples/native-two-player.run.json` and
`native/examples/native-two-player.scene.json` supply a concrete native
duel with two user-controlled opposing squads and no competing scripted
orders. The host retains the normal local human-side window; either side
can also connect remotely.

Host (POSIX shell; use the equivalent environment variables on Windows):

```sh
export BEES_NATIVE_REMOTE_LISTEN=127.0.0.1:7284
export BEES_NATIVE_REMOTE_SIDE_TOKENS="$(python3 -c 'import json,secrets; print(json.dumps({str(side):secrets.token_hex(24) for side in (1,2)}))')"
# Save each side's token securely before starting the game.
bees play native/examples/native-two-player.run.json --output-dir /path/to/new-run
```

Give each remote player **only their own token** from the host-side map.
Each player saves only their own token to a private file and opens
the native desktop remote client:

```sh
bees connect 127.0.0.1:7284 --token-file ~/.config/bees/side1.token --side 1
# Optional Python alternative:
python3 native/tools/remote_play_window.py 127.0.0.1 7284 --side 1
```

Select **Join Multiplayer** on the packaged game's home screen and enter
the server address with its port, the path to your private token file,
and your side or spectator role. An optional `multiplayer.json` in the
player's save directory (`~/.local/share/bees-native` on Linux or
`%LOCALAPPDATA%\\BeesNative` on Windows) supplies the initial values. The
game remembers edits while the library is open. Select **Remember settings**
to keep them for future launches. The settings file stores the token path:

```json
{
  "address": "127.0.0.1:7284",
  "side": 1,
  "token_file": "/absolute/private/path/to/side1.token"
}
```

On Windows, use an absolute Windows path for `token_file` (with
backslashes escaped as `\\\\` inside JSON). Relative token paths are
resolved inside the player's save directory. Keep the token file private;
on Linux the native client requires its permissions to be owner-only.
The packaged multiplayer option returns to the game library on disconnect
or battle completion. A missing configuration never blocks offline play.

Select **Host Multiplayer** in the packaged game library, pick an
available game, and enter the listen address. Leave the token map field
blank to create individual invitation files in `multiplayer-invites`
under your save folder. Give each player only their matching side's
`.token` file and the server address. The host reuses these credentials so
players can reconnect after a restart. To use an existing private token map,
enter its path. **Remember settings** saves those selections in
`multiplayer-host.json` in the same save directory:

```json
{
  "game_id": "two-player",
  "listen": "127.0.0.1:7284",
  "tokens_file": "/absolute/private/path/to/host-side-tokens.json"
}
```

Keep a separate private `host-side-tokens.json` (mode 0600 on Linux),
whose contents are the host's usual
`{"1":"<unique-long-secret>","2":"<different-long-secret>"}` mapping.
Only the host reads both secrets; each player receives **only their
individual** secret in their own private token file. The library's
**Host Multiplayer** action launches the existing native dedicated host
in a separate child process and returns to the library when the battle
ends. Select **Build Fleet Skirmish** to choose
independent fleet sizes through the same native builder before hosting;
both factions then retain their real player-controlled squads and the
ordinary authenticated remote commands. The source run and scene are
frozen beside that hosted battle for replay. The child process avoids
mutating the parent game's environment. No game state, model or simulated
physics is duplicated. The multiplayer server remains plain TCP, so bind
only to a private network/VPN interface or use a secured tunnel.

The host selects the player's side from the authenticated token; `--side`
is a client-side check that the server selected the intended side, not a
claim of authority. Each client should set only its own
`BEES_NATIVE_REMOTE_TOKEN`, never distribute the host's full token map.
The host validates every submitted squad lifetime against the current Level, live player
permissions, and episode identity. The other player's hidden positions are
filtered from that recipient's snapshots using their own source fog radius;
same-side peers share their side's state. Accepted remotely issued orders
include their authenticated side in the existing native input trace, so
replay runs through the same gameplay authority. Without separate side
tokens the original one-token shared-side co-op behavior remains unchanged.
The two-player example is a functional **native battle scenario**, not
automated matchmaking, Internet-grade encrypted transport, or a port of
every Unity multiplayer feature.

The terminal client provides `status`, `ships`, `squads`,
`select ID`, `move X Y`, `attack ID`, `guard ID`, `fire X Y`,
`cease on|off`, `chase on|off`, `special` and other shared gameplay
orders. The host publishes current ship positions/health and their real
squad lifetime identities, with enemy coordinates restricted by source
player fog. A headless `bees run` host also supports this mode and paces
its single Level at the authored game clock instead of executing training
rollout windows as quickly as possible. All network work is opt-in and
off the training hot path. `run_final.remote_play` reports session
connections, orders, frame and byte counts.

Single-token mode controls one host-owned player side. With explicitly
authored opposing human squads and separate side tokens, the host also
supports two-sided player commands, but not source-art graphical streaming,
matchmaking or Internet-hardened multiplayer. Local play and headless simulation without
these environment variables are unchanged. Remote commands accepted in
a recorded interactive offline battle also enter the authoritative player
input trace.

The graphical client now plays the original Bees weapon, explosion and
warp MP3 clips from the real live projectile and combat events, and the
source Pluto/Neptune/Uranus intro and layered loops selected by each
Level's authored `music_location`. Titania uses the original recording
and its authored intro/loop boundaries. Audio is client-only, limited
to 16 simultaneous effects, and disabled gracefully when no playback
device or original files exist; it never runs in headless gameplay or
native PPO. `F7` mutes audio; Space pauses and resumes the soundtrack.
`presentation_final.audio` reports sound coverage, missed presentation
ticks and dropped voices. In a source checkout the game finds
`Music/` automatically; deployed clients use `assets/audio/` beside
the executable or `BEES_NATIVE_AUDIO` as the containing music directory.
Linux graphical builds using the audio backend may need
`sudo apt install libasound2-dev pkg-config`.

To create a complete portable Windows/Linux game bundle with the
compiled executable, converted source sprites, original MP3s, a playable
native campaign, quick battles and checksum manifest, run from the repository root:

```sh
python3 native/tools/package-native-game.py \
  --binary native/target/release/bees --output dist/bees-native

# Ship an authored Unity-free campaign (or one custom battle) instead:
python3 native/tools/package-native-game.py \
  --binary native/target/release/bees --output dist/my-fleet \
  --library my-native-campaign/library.json

# Ship a trained-policy challenge/campaign with its verified model weights:
python3 native/tools/package-native-game.py \
  --binary native/target/release/bees --output dist/my-trained-battle \
  --library challenge-best/library.json --include-policies \
  --policy-device cpu

# Ship the actual native game AND the training system, not just gameplay.
# The binaries must have been compiled for the same target OS as bees.
python3 native/tools/package-native-game.py \
  --binary /path/to/bees --output dist/bees-native-trainer \
  --include-training \
  --rollout-binary /path/to/policy_rollout \
  --manifest-binary /path/to/policy_manifest
```

A game-only package continues to run without Python. **Train Saved
Fleet** is selectable when the canonical native training tools are
present, either in a developer checkout or a release created with
`--include-training`; otherwise the library marks that action unavailable.
A training-enabled release includes the same native Rust source, authored
collider metadata, policy templates, Python MA-POCA learner and Experiment
Hub Node dispatch bridge. It does not copy local user saves, training results,
package caches, or model checkpoints unless separately requested with
`--include-policies`.

For local training, install a compatible Python environment with NumPy,
PyTorch and ML-Agents; use `BEES_NATIVE_PYTHON` to select it. With both
`--manifest-binary` and `--rollout-binary`, the release starts native
training without requiring Cargo: the packaged policy ABI generator creates
the exact Rust manifest, and the existing compiled native rollout worker
simulates arenas. Without the prebuilt binaries, the included native Rust
workspace allows the same training tools to build the manifest or rollout
using Cargo and the platform's Rust toolchain. For Experiment Hub collection
also provide a running Hub, Node.js, an approved resource plan and an
authenticated receiver as documented above. No Unity installation is
required for either gameplay or training.

Use the corresponding `bees.exe` binary on Windows. Trained-policy
packages copy source-hash-verified weights, the native worker and its
actor-compatibility modules into the distribution, and rewrite game
configs to point to these internal assets, not to the training machine's
directories. They still require a compatible Python 3 environment with
NumPy and the selected backend (ML-Agents/PyTorch or ONNX Runtime) on the
target machine; **they do not require Unity**. The packager computes
manifest/worker locations relative to each packaged run, including
runs inside nested folders, verifies the source manifest hash through
model export, and retains any explicitly referenced source collision
matrix and Stage palette JSON assets. `--policy-device cpu` is
portable across supported Windows/Linux CPUs, while `cuda` requires a
compatible Torch accelerator and source ONNX GPU providers are not
automatically reconfigured. `--python-command` selects the bare target
Python executable (`python3` on Linux or `python` on Windows by default).
The finished native release manifest includes every copied file,
including the nested model manifests and frozen external authored
scenes. On the destination computer, verify the complete transfer with
`python3 native/tools/package-native-game.py --verify .` from inside
the extracted distribution (use `py` on Windows). This checks file
hashes, scene/mission routes, and each portable model's actual weight
digests without Unity or the original training workspace. The manifest
is a transfer-integrity receipt, not an authenticity signature.
The packager requires Pillow only during asset preparation, refuses to
overwrite an existing release, and creates `play-bees.sh` on Linux or
`play-bees.cmd` on Windows as the main desktop entry point. The former
battle-specific `play-native-duel`, `play-native-skirmish` and
`play-native-two-player` launchers remain available.
The primary launcher opens the selected Unity-free game library:
the default includes the persistent Frontier fleet campaign and four
quick battles, including **Hold the Beehive**: an authored 110-second
survival defense against two genuine deferred enemy waves (35s, 70s).
**Build Fleet Skirmish** is also available in the native game library,
including packaged custom libraries. Pick either player faction, two
local commanders, or **Watch AI vs AI battle** to spectate the original
physical fleets for 1, 4, 16 or 64 consecutive native episodes. Spectator
sessions retain recorded battles, checkpoint recovery and selectable
tactical doctrines; they are not the headless CPU benchmark. The same
archived physical spectator fleets can be converted into MA-POCA training
sources (with learner-owned episode scheduling). Choose 1, 2, 4, 8, 16,
32, 64 or 128 ships independently for either side. The builder now offers source-matched Bee Scouts
and their real Beacons, independent Human Barges, Fire Barges and Yellow
Jackets with separately registered physical weapons, and Queens with
actual timed offspring waves on large maps. Fighters can share real
2-, 4- or 8-ship command squads; original 1-9/0 selection works on
player-controlled squads. The same saved physical roster is used for
campaign packaging and MA-POCA training.

For a **live HiveMind opponent**, put `hivemind-fleet.json` at the
player save root (or set `BEES_NATIVE_HIVEMIND_FLEET_CONFIG` to its
path). For example:

```json
{
  "opponent_id": 123,
  "initial_command_delay_seconds": 0,
  "hivemind": {
    "endpoint": "wss://your-bees-server.example/socket",
    "user_id": 1,
    "version": 1.5,
    "auth_ticket_env": "BEES_HIVEMIND_TICKET"
  }
}
```

Replace the example server, credentials, source opponent ID and version
with actual BeesServer-issued values. Keep the ticket itself exclusively
in the named environment variable, never in this profile or the recorded
battle. Local play offers player-vs-HiveMind choices; a LAN host offers
the same mode if exactly one player-side token is configured. The native
host uses the ordinary durable network session, command scheduler and
saved World recovery. When the same battle is converted for training,
the external HiveMind command owner is replaced by model decisions on
the *unchanged* physical game. Large-map fleets now deploy at their
side's authored Stage home; extraction targets and scripted movement
orders scale together with the selected arena. The dense 128-ship layout admits only original
6x6 Wasp/Gunship fighters; mixed fleets up to 64 ships still offer
all-fighter, balanced, support-heavy or specialist
fleets for each faction, and open, classic, flanking-cover or dense-cover
terrain. A separate arena choice preserves the original 320×200 geometry
or offers 512×512, 1024×1024, and 2048×2048 physical battlefields.
The larger maps include the original MapBorder trigger collision profile,
not an independent graphical-only edge, and carry unchanged into recorded
battles, saved-fleet MA-POCA training and native CPU benchmarks.
The 512×512 and 1024×1024 arenas also offer explicitly lethal-border
variants. Ordinary game borders stop source directional orders; lethal
variants instead use the shared physical death and reward-event pipeline. The one-player skirmish and CPU-only native benchmark creators
also offer a tactical-doctrine selector: aggressive, circling, left or
right swipe, strike-and-withdraw, or mixed source maneuvers. Every
selection uses the same native Squad command director as headless
training and authored scenes; an out-of-range or destroyed target is
resolved against the next living squad rather than a baked target list.
Specialist formations include multiple genuine Bee Scouts and their
physical Beacons, Human Barges with Charge, Fire Barges with source-authored
explosive weapons, and Yellow Jackets with their real detonations. Human
Carriers can carry one, two or four free armed Drones and the same number
of bomb-carrying Strikers per Carrier. Each physically independent squad
shares its real Carrier's persistent fleet ownership and deploys with it
during reinforcement waves. Deck counts are selected explicitly when
building a fleet; all children remain real units in saved battles,
multiplayer games and native training.
Carrier deaths retain the shared native child's original rehoming lifecycle.
Beehives, WarpGates and Queens retain their own game abilities.
Mixed fleets use original source hulls; physical metadata, weapons,
fleet/roster identity and support effects all come from the same native
asset import and shared CombatWorld as training. At
least one armed fighter remains per side. Single-player commanders
can choose elimination, a 90-second protected
command-ship defense with genuinely reserved enemy waves at 25 and 55
seconds, or extraction at the far end of the map. Elimination and extraction
also offer independent Bee, Human or two-sided reinforcement plans: timed
waves at 25/55 seconds, or immediate reserves triggered by destruction of
that faction's original command ship. The first squad of each faction
always enters at tick zero. These are the actual native Level survival,
reinforcement and extraction rules; the same objectives run unchanged in
headless simulation. Two local commanders and remote multiplayer hosts can
also choose survival or extraction, with an independently selected
defending/extracting faction. CPU-only headless benchmarks use the same
elimination and optional wave modes, and report actual source admissions,
work avoided by the fixed-tick wave scheduler, and measured world SPS. In **Two local commanders** mode,
press **F9** to switch between the two real player factions in one
window. The source-owned fog, selectable squads and command permissions
switch together; selections and partial pointer gestures are cleared.
The switch itself does not change physics. Issued commands are recorded
with their actual side identity, so a replay authoritatively reapplies
both factions' moves through the existing authenticated-side dispatcher.
The performance summary reports the number of hot-seat switches. Cover is made of the real
source-authored obstacle prefabs; its collisions, health, visibility and
navigation all use the same native CombatWorld as training.
This uses verified native squad cloning and the same physical
Level, real AI commands and player controls as any other game. Each
custom battle saves its starting scene and replay configuration alongside
its input trace; completed games appear under **Watch Recorded Battles**.
**Benchmark Fleet Simulation** uses the identical saved scene with real
scripted opponents on both sides, runs it without a graphical window,
and displays actual world steps per execution second. Choose 1–32
concurrent, independent physical arenas and 1–32 persistent CPU physics
workers (bounded by arena count), with separate deterministic RNG seeds.
The shared native host automatically remaps squad identities across
arenas; no additional game or training engine is created. The complete
sampled CPU/physics, navigation, and aggregate throughput counters
remain in the numbered
`battles/fleet-benchmark/battle-NNNNNN/run/rollout-summary.json`
file for comparing machine allocations and fleet sizes.
No Unity, editor, authoring script or separate simulation is involved.
With `--library` the packager copies that authored library's
campaign configs, mission runs and native scene dependencies into the
same portable layout, without requiring Unity or the authoring Python
tools on the playing machine. Optional quick-battle launchers are
created only for actual packaged example runs. Campaigns use the same
mission unlock, saved-squad, ship-purchase, tactics and fleet-loss
implementation as `bees menu`; battles use the same native simulation
and renderer as training. Closing a campaign or battle returns to the
library. Launching the packaged `bees` / `bees.exe` executable with no
arguments opens this library too, provided the packaged
`examples/native-library.json` is installed beside it.

Career saves and battle journals are stored outside the release directory:
`$XDG_DATA_HOME/bees-native` (or `~/.local/share/bees-native`) on
Linux, `%LOCALAPPDATA%\\BeesNative` on Windows. Existing native command-line
usage is unchanged. For custom libraries, run
`bees library /path/to/native-library.json --output-dir /path/to/saves`.
The library lists explicit `campaign` and `battle` entries with stable
IDs and relative JSON configuration paths; it does not scan arbitrary
installed files or copy Unity scenes.

After a deterministic game records a completed input trace, the home screen
offers **Watch Recorded Battles**. This lists finished quick battles and
campaign missions from the current player's save directory, newest battle
number first; abandoned/incomplete traces are excluded. Selecting one runs
the existing verified native replay engine, not a second approximation of
the game. Each new campaign mission also saves its battle-start purchases,
squad assignments, tactics and losses alongside the trace, so watching
an earlier mission does not depend on today's fleet. When opening a
verified trained model, the launcher freezes that exact small playable
run configuration alongside the battle. Future training rounds can update
`latest-playable-run.json` without changing the recorded game's scene
or policy identity; the original immutable model manifests and checkpoint
files must still remain accessible. Replay outputs have their own numbered
save folders and never advance campaign progress. Replays fail explicitly
if the recorded source scenes, configuration or required policy artifacts
have changed. Battles using asynchronous
navigation or other non-deterministic external sources do not advertise
unsupported recordings.

The package also includes `clients/remote_play_client.py` and
`clients/remote_play_window.py` for optional remote players. The packaged
game requires neither Python nor Unity to run. The current audio
projection follows visible gameplay events at render boundaries, so a
very large skipped-tick interval can omit transient sound cues without
changing combat or replay outcomes.

Run the built executable from `native/target/release` or add it to your
PATH. For fresh runs, `--output-dir` creates a new
directory for the connection checkpoint, journal, and summary. If the
template enables policy capture, the capture also goes in that directory.
Scene and model paths still resolve relative to the configuration file.
HiveMind recovery and reconnection use their original configured checkpoint
and journal paths. A fresh HiveMind run with `--output-dir` owns its own
checkpoint and journal in that directory.

For headless multi-arena policy rollouts, set `"physics_workers": 4` in
the run configuration to fan out independent physical Levels **after**
one batched model inference. The default is one worker, which preserves
the original serial/client path. Model-step physics threads are created lazily and retained across inference
rounds, then released when the Simulation is dropped. Their arena work
queue remains dynamic so larger worlds can consume more worker time.
Compare `world_steps_per_execution_second` at fixed worker allocations
and representative arena sizes before keeping
it enabled. The `interval` and `run_final` reports include worker
counts, total worker elapsed time, and rounds serialized to preserve
source Stage squad IDs when living Scouts could spawn Beacon children.
Only arenas with a living Scout enter the source-ordered Stage-ID lane;
other arenas still execute concurrently. Model inference, recording, and
HiveMind outcome persistence are never performed by worker threads. Use the same run config, seeds, and model
manifest when comparing the serial and parallel settings.

To choose among local battle configurations in a window, create a catalog:

```json
{
  "battles": [
    {"title": "Training arena", "config": "arena/run.json"},
    {"title": "Fire Tank practice", "config": "fire-tank/run.json"}
  ]
}
```

Run `bees menu catalog.json --output-dir battle-runs`. Config paths are
relative to the catalog. Click a battle or use the arrow keys and Enter.
Closing the battle returns to the picker. Each launch stores its journal
and any recording under a new `battle-NNNN/run` directory. A configuration
with `hivemind` starts a fresh connection and uses the same output layout.

To enable mission progression, give the catalog a stable `campaign_id` and
add `mission` to each campaign entry. For example:

```json
{
  "campaign_id": "titania",
  "battles": [
    {"title": "Minesweeper", "config": "minesweeper/run.json",
     "mission": {"id": "minesweeper", "player_side": 1, "advance_on": "finished"}},
    {"title": "Beenoculars", "config": "beenoculars/480-seconds.json",
     "mission": {"id": "beenoculars", "player_side": 1, "requires": ["minesweeper"],
                 "on_victory": {"mission": "minesweeper", "config": "beenoculars/330-seconds.json"}}}
  ]
}
```

Each mission runs one Level and one episode. Prerequisites must appear
earlier in the catalog. By default a mission advances on victory. Use
`"advance_on": "finished"` for a mission that advances after any finalized
battle outcome. Closing early and watching recordings grant no progress.
The picker restores progress from completed run summaries in the same
output directory. Keep those summaries to keep the unlocks.

A Unity-free two-mission fleet campaign is available without any scene
export or model checkpoint:

```sh
bees menu native/examples/native-frontier-campaign.json --output-dir native-frontier-save
bees status native/examples/native-frontier-campaign.json --output-dir native-frontier-save
```

The same campaign runtime can execute a selected unlocked mission
without the graphical client or a separate training simulation:

```sh
bees campaign native/examples/native-frontier-campaign.json --output-dir native-frontier-save --mission frontier
bees campaign native/examples/native-frontier-campaign.json --output-dir native-frontier-save --mission assault
bees campaign native/examples/native-frontier-campaign.json --output-dir native-frontier-save --all
```

The `--all` variant runs incomplete missions in catalog order, enforcing
their prerequisites and victory/finished advancement rules. It stops on
the first failed advancement and prints a structured, measured
`native_campaign_batch_mission` record per attempt, followed by a
completion or stalled summary with total world steps, episodes and wall
time. It never fabricates progress, replay results or training rewards.
Already completed missions are skipped. This is a headless full-campaign
qualification path using the identical gameplay, not an alternate AI.

Native campaign missions may set `bank_player_minerals: true` to bank
surviving player-fleet mining at their winning ending, following the
source campaign's explicit CollectMinedMineralsForPlayer action. Failed
attempts bank zero. The shared Level owns the mining tally and removes
unbanked cargo on lethal death. `bees status` shows banked, spent and
available TSV. The bundled example awards one type-21 ship to SavedSquad 1 and one
type-2 ship to SavedSquad 2 on Frontier's first verified victory;
`bees status` distinguishes these one-time grants from paid purchases.
The bundled example exposes hull types 21
(TSV 100), 2 (TSV 250), and the real source-authored Scout special
(type 18, TSV 100) after source verification. After winning and
earning enough mined TSV, build into a saved squad with **B** in the
battle picker, or without a window:

```sh
bees build native/examples/native-frontier-campaign.json --output-dir native-frontier-save --side 1 --ship-type 21 --squad 1
bees transfer native/examples/native-frontier-campaign.json --output-dir native-frontier-save --ship 18 --squad 2
bees transfer native/examples/native-frontier-campaign.json --output-dir native-frontier-save --ship 18 --squad 0
bees reassign native/examples/native-frontier-campaign.json --output-dir native-frontier-save --side 1 --ship 11 --from 1 --squad 2
bees squad-create native/examples/native-frontier-campaign.json --output-dir native-frontier-save --side 1 --template 1
bees tactics native/examples/native-frontier-campaign.json --output-dir native-frontier-save --side 1 --squad 1 --shooting 9 --chase true --cease-fire false --match-speed true --color 62B9FF
```

Use **P** in the campaign battle picker to change a persistent player
SavedSquad's shooting strategy (Left/Right across the 40 source strategy
IDs), chase behavior (**C**), cease-fire preference (**V**) and
slowest-ship speed matching (**M**) and sprite color presets (**R**),
then **Enter** to save.
The headless `--color` flag accepts any six-digit RGB hex, `inherit`
(the source-authored squad color), or `clear` (original untinted art).
Colors persist in the same immutable save receipt as the squad's other
preferences and affect presentation only.
A matched fleet recomputes its common speed from the final mission's
surviving and purchased ships; a vacant SavedSquad matches at zero
speed until it has members. `bees tactics` performs the same operation without a
window. These are zero-cost, atomic `tactics-NNNN/tactics.json` edits.
Every authored campaign mission route is preflighted before publication,
and saved preferences apply to the *same* Squad/CombatWorld used by
interactive and headless battles. `bees status` reports current
`saved_squad_tactics` and their edit count. Prior battle histories are
never rewritten; newly created empty squads can be edited before deployment.

Press **N** in the native battle picker (or use `bees squad-create`
headlessly) to create an additional persistent player SavedSquad.
The new squad inherits the selected original squad's source-authored
command permissions, starts with no ships, and receives a durable
`squad-NNNN/squad.json` receipt. Its saved ID is distinct from every
Level's transient squad ItemId. Select the new saved ID when purchasing
or transferring ships to deploy them. The shared game builder restores
new squads before fleet edits, registers only nonempty squads with the
combat roster, and uses the Stage's authentic faction home coordinate
to place a ship joining an empty squad. Even when every member has left
a previously existing squad, that squad's saved identity remains
available for future assignments. No invented zero-ship battle statistics
are awarded to vacant squads.

Here `18` is an example purchased FleetShip ID; use the real
`fleet_ship_id` shown by `bees status`. The `--squad 0` destination
places a surviving purchased hull in the reserve fleet. It remains
owned, keeps its career and purchase cost, does not deploy in battles,
and can later rejoin any available same-faction saved squad. Press
**T** in the native battle picker for the same squad/reserve editing
workflow. Every assignment is an immutable, zero-TSV-cost
`transfer-NNNN/transfer.json` receipt, applied in sequence to the
original purchase. The original FleetShip ID never changes.

Native-authored player FleetShips can also be moved between saved
squads or placed in reserve, using **T** in the picker or `bees
reassign` headlessly. The `--from` value is the ship's **current**
SavedSquad ID (zero when already in reserve). For example, authored
FleetShip 11 in the bundled scene starts in SavedSquad 1. The operation
preserves its original fleet identity, lifetime stats, and owned hull
without spending minerals. These `squad-edit-NNNN/assignment.json`
receipts record ownership changes independently from purchase
transactions and replay before the shared Level is constructed.
Original non-policy hulls with self-contained special weapons remain
movable. A carrier with attached Drones/Strikers can now move or enter
reserve as **one family** when all dependents are stationary, on the
same player SavedSquad, and free of policy or nested carrier ownership.
The shared scene installer moves the physical hulls, their formation
offsets and command ownership together while preserving their real
parent-child references. Cross-squad and active-policy families are
rejected rather than silently detached. Dead hulls remain lost;
future missions skip their historical reassignment receipts.
Scene preflight rejects formations that do not fit the authored map.

A purchase is one immutable, atomic `build-NNNN/purchase.json`
receipt. Its FleetShip ID persists between missions and its TSV cost
is deducted exactly once. `buildable_ships` can supply `unlocked_after`
mission IDs, and a catalog with a shop must also supply
`max_squad_ships` matching the source's Configuration.MaxSquadSize.
The example unlocks both hull classes after Frontier and uses a
ten-ship maximum. The shop owns one player faction.

Before charging minerals, the *same native scene builder* preflights
every upcoming mission route with the actual authored Stage assets,
native layout, surviving prior purchases and casualty restoration.
The full-health source ship must cost its exact
`max_tsv`, the target `saved_squad_id` must exist, enough map space
must be available and its squad must remain within its authored size.
Source-authored independent specials (Scout, Queen, Barge,
FireBarge, YellowJacket, and unparented Striker, where authentic
templates exist) retain their native special behavior. Purchased
Bomb/Charge source weapon contacts receive distinct physical IDs;
the original game templates remain unchanged. Carrier purchases recreate
the route's source-authored free Drone and Striker squads with their carrier
references, physical hulls, formations and player command ownership. A
purchase is rejected during preflight if an upcoming mission route lacks a
complete, stationary source Carrier complement to serve as its immutable
template. The career receipt stores only the persistent Carrier FleetShip;
each mission rebuilds its free child groups from that route's source.
No fake purchased collider, special ability or extra training
simulator is constructed. Each battle uses the same installer to
create the bought ship's physics, turret mounts, sight, formation,
movement and perception. When a purchased hull matches a permanently
lost member of its assigned SavedSquad by ship type, it takes that
member's authored formation offset and starting position (one
replacement per vacancy), consistent with Unity's dead-ship
replacement behavior. Otherwise, the installer finds a free nearby
formation position. Previously killed bought ships remain in career
records but are not redeployed. A failed preflight never
charges minerals. When all missions are complete, the editor checks
the authored rematch routes instead, so owned ships can still be
reorganized. Only actual completed battle summaries award banked TSV,
and the saved account's receipt totals reject overdrafts.
The shop supports authenticated ordinary and independent specialist
source hulls. Custom authoring of entirely new specials, carrier
families and the complete Unity fleet-management screens remain
separate work.
Campaign execution and fleet edits share an exclusive per-save
`campaign-writer.lock`. On Windows and Linux, another writer fails
rather than using stale funds or roster IDs; if a process crashes and
leaves the file behind, first verify that no game/editor process is
still running, then manually remove the stale lock.

Use a compiled headless `bees` binary for automated native campaign
qualification. Each invocation loads mission unlocks and saved player
fleet losses, reserves a fresh battle directory, runs the ordinary
shared physics/command/outcome implementation, and commits the same
career summary as interactive play. Locked missions are rejected.
The scripted source orders still determine non-player movement; this
is not a substitute for replaying real player actions.

After winning the first mission, the second becomes available with a
different authored enemy formation. Press **F** in the battle picker to
view FleetShip careers or **S** to view saved-squad careers. The native
skirmish scene assigns stable `saved_squad_id` values to two player
squads; these are not transient Stage `item_id` values. A scenario
clone never inherits an original saved-squad identity. Per-squad
battle counts, wins, losses of individual ships, damage and kills are
derived from the same completed battle's FleetShip records.

The `status` command prints the same campaign unlocks and machine-readable
FleetShip and SavedSquad career statistics. Besides victories, mined
minerals and permanent losses, each FleetShip reports observed turret
fire, direct enemy TSV damage, received TSV damage and physically
attributed enemy kills. These event-derived figures share the gameplay
and training combat event stream. Career accounting is enabled only
on campaign Levels with `record_fleet_stats`, and its event ledger is
disabled by default in parallel native training worlds; PPO collectors
do not pay to accumulate unused long-term career counters. The native career ledger also credits an external Fire Barge killer's
friendly-fire chain damage and records physical specialist deployments
and detonations. Other source-only visual, audio and career effects
remain unported. Earlier
receipts without the observations remain usable and report incomplete
combat history instead of fabricating counters.

To persist those statistics, a mission must explicitly set
`"record_fleet_stats": true`, matching its source Unity
`Stage.RecordStats` setting. Missions that omit it still persist
completion but do not write ship statistics. A mission may additionally
enable `"persist_fleet_losses": true` to omit permanently lost
player-side FleetShips from later authored Levels. The bundled two-mission
campaign enables both: surviving players and their original squad
identities carry forward, permanently lost members do not respawn,
and surviving Strikers/Drones detach from carriers destroyed in a prior
mission. Saved enemy scenario forces remain unaffected.

Only successfully completed campaign battles contribute persistent
fleet outcomes. A lethal `ShipDied` marks the FleetShip lost; a
`ShipExtracted` or `ShipWarped` return in that same tick does not.
The Level-owned mining inventory first provides its original values to
the ordinary reward/economic consumer, then clears credit on lethal
death. Temporary minions, aborted runs, training rollouts and watched
recordings never create career entries.

Each durable battle summary is the transaction, so reopening cannot
double-credit fleet data. A new campaign battle must return to the
picker and reload the committed save first; in-result Enter no longer
silently replays a pre-battle fleet. A game with no surviving
player-controlled squad refuses to start its next mission rather
than resurrecting missing units. Earlier summaries without death
evidence still unlock missions and contribute known statistics, but
a mission opting into permanent loss persistence refuses unknown
historical deaths. Use `bees status` to see saved deaths and whether
the loss history is complete.

This now covers native fleet battles, victories, mining, permanent
losses, basic TSV-priced hull purchases, physical combat observations
and saved-squad careers. Full fleet editing, more ship/purchase types,
special-weapon attribution, source campaign unlocks/mission rewards,
and broader account progression remain parity work.

Use `on_victory` to select an alternate run configuration when the named
prerequisite's latest completed attempt was a victory. Both paths keep the
same mission ID. The example uses Titania II's 330-second defense after a
Titania I victory and its 480-second defense after a defeat. The two run
files supply the corresponding `survival.seconds` values.

For an extraction mission, add `extraction` to the run configuration's
Level entry. Titania I's exit-zone geometry is:

```json
{"player_side": 1, "center": [-32, 55], "half_extents": [20, 20],
 "activation_radius": 50, "layer": 20}
```

Set `player_side` to the side the scene grants player control. A ship on
that side activates the zone when it approaches. Player hulls that enter
the active zone through the configured collision layer return safely.
Extracting the final mobile player ship wins the mission. The journal
records each departure and distinguishes an extraction victory.

A defense mission can add `"survival": {"defending_side": 2,
"protected_ship_id": 123, "seconds": 330}` to its Level entry.
Use the protected ship's exported entity ID. The mission ends in defeat
if the target or the last mobile defender dies. It ends in victory when
the defense clock expires with both still alive. Enemy elimination alone
leaves the defense clock running. Survival requires a scene without an
RL episode and cannot be combined with extraction.

Add `"campaign_dialogue": {"titania_minesweeper": {"player_side": 1}}`
to the Level entry for Titania I dialogue. The briefing waits for input
before the battle starts. Fire Tank discovery, destruction of that tank,
and the mission outcome select the later sections. Press L to advance a
line or K to dismiss the section. The same cues appear in headless journals.

Use `"campaign_dialogue": {"titania_beenoculars": {"player_side": 1}}`
with a defense objective for Titania II. Its briefing gates the clock and
reinforcements in the client. The upload milestones and ending use the
shared defense clock and result. The protected ship must be the imported
HumanTarget; native scene setup applies the source mission's 10,000
current/maximum/original HP before play, anchors it at the source
Titania center, and shows its live Planetary Shield health beside the
defense clock. An unstaged, obstacle-free source scene also relocates
its original player squads around the base using the Unity ring order,
actual sprite sizes, and authored formation offsets. A source scene
already staged by Unity is not moved again. Obstacle-bearing missions
must supply the player fleet after Unity's collider-aware placement;
otherwise native setup fails rather than choosing an unsafe location.
Generic defense targets retain their imported health. Campaign
`max_rounds` must cover the full survival
duration at the scene's fixed step. Set `under_heavy_fire` to `true` in
the defeat-route configuration to include the evacuation warning.

To add either authored Titania obstacle field to an ordinary fleet
snapshot, run `python native/tools/import-titania-field.py Minesweeper
fleet.json scene.json` with PyYAML installed. Use `Bee-noculars` for
Titania II. The output preserves the fleet and imports the authored wall
and Fire Tank colliders. Set the Level's `scene` to the new file. The
input supplies the map bounds, ships, and squads.

To stage timed reinforcements, include the wave's real authored ships
and squads in the scene export (they are reserved rather than spawned
immediately). Add `reinforcements` to the Level entry. Each wave identifies
source squad item IDs. For source off-map approaches such as Titania II,
`spawn` places each complete formation at its authored starting center
before issuing the ordinary squad move to `entry`. For example, with
*illustrative* coordinates and IDs:

```json
[{"after_seconds": 90, "squad_item_ids": [51], "spawn": [280, -225], "entry": [200, -225]}]
```

Omitting `spawn` retains the imported ship positions. Omitting `entry`,
or setting it to Unity's zero-vector sentinel, places the wave without
a movement order. Both coordinates use the source scene's frame.
In obstacle-free levels, `spawn` reproduces Unity's two-pass
`PositionSquads` placement using source ship-type-adjusted offsets and
sprite bounds. A plan can group multiple squads from **one**
`AddReinforcementSquads` construction call, including Carrier child squads:
their `squad_item_ids` order determines alternating left/right placement
and the source 10-unit gaps. Independently spawned saved squads require
separate plans, even at the same time. Original unadjusted offsets remain
the source for movement orders. In obstacle-bearing levels, Unity may
move formation centers or individual ships with Pathfinder. Omit `spawn`
and supply authentic captured positions instead; synthesized spawning is
rejected. Captured-position waves preserve all physical positions and
deploy in `squad_item_ids` order, regardless of scene-array order.
Timed squads arrive on the first fixed tick after their scheduled time
while the battle is active. Use nondecreasing times among timed waves and
unique squad item IDs across all waves.
Same-time waves retain their authored order and distinct positions. All ship,
weapon and squad attributes must come from the authentic scene capture,
not synthesized from ship type. The battle journal records their arrival
tick and counts. A wave can alternatively omit `after_seconds` and use
`"on_campaign_cue":"fire_tank_spotted"` (or another valid live cue from
the Level's authored `campaign_dialogue`), or
`"on_ship_destroyed":527` where 527 is the authentic source ship ID
from this same Level. The ship-death gate uses the actual
`CombatEvent::ShipDied` event, not a missing-entity or proximity guess.
Death-triggered missions run only while their Level is active: a death
that simultaneously finalizes the episode cannot introduce a new
post-terminal wave. The same canonical Level
notification triggers deployment, without a second mission timer. Timed
and cue-triggered waves may be interleaved; same-tick admissions preserve
the wave configuration's original order. Terminal victory/defeat cues
cannot deploy new ships because the battle is already complete.

A fresh authored Level can also carry `scripted_queues` to drive initial
mission orders through the same CombatWorld, movement and command timers
used by AI and player squads. These queues do **not** restore an already
running Unity command or infer mission triggers from a scene export.
For example, one initially deployed squad can move to a point, then
perform source-range random patrols, repeating until a real player order
cancels its queue:

```json
"scripted_queues": [{
  "squad_item_id": 51,
  "repeat": true,
  "orders": [
    {"kind": "move_to_point", "destination": [70, -30]},
    {"kind": "move_to_random", "range": 16}
  ]
}]
```

A captured gameplay Level can also be edited natively without returning to
Unity to move entire squads or change static obstacle layouts. Add
`native_layout` to that Level entry in the run configuration:

```json
"native_layout": {
  "map_bounds": {"min":{"x":-140,"y":-110},"max":{"x":140,"y":110}},
  "remove_map_border_ids": [301, 302, 303, 304],
  "add_map_borders": [
    {"entity_id":9002,"prefab_name":"Top Border","position":[0,110],
     "rotation_degrees":0,"local_scale":[0.5,0.5]},
    {"entity_id":9003,"prefab_name":"Top Border","position":[0,-110],
     "rotation_degrees":0,"local_scale":[0.5,0.5]},
    {"entity_id":9004,"prefab_name":"Top Border","position":[140,0],
     "rotation_degrees":90,"local_scale":[0.39285713,0.5]},
    {"entity_id":9005,"prefab_name":"Top Border","position":[-140,0],
     "rotation_degrees":90,"local_scale":[0.39285713,0.5]}
  ],
  "remove_static_ids": [300],
  "add_static_boxes": [
    {"entity_id": 9000, "prefab_name": "Big Wall",
     "position": [12, -16], "rotation_degrees": 0}
  ],
  "add_static_polygons": [
    {"entity_id": 9001, "position": [-20, 18], "rotation_degrees": 30}
  ],
  "translate_squads": [
    {"squad_item_id": 51, "by": [16, 0]}
  ],
  "clone_squads": [
    {"source_squad_item_id": 51, "new_squad_item_id": 8000,
     "ship_ids": [9100, 9101], "by": [24, 0]}
  ]
}
```

Added boxes and polygons use the verified native prefab catalogs;
optional `local_corners` supplies four exact box-local coordinates, and
optional `local_vertices` replaces the polygon's source collider outline
with an explicit valid local path. A new entity ID must be greater than
every captured entity ID and must be unique across both kinds.
Removal accepts only existing static box/polygon obstacles, never MapBorder,
ships, projectiles or mission objects. Squad shifts preserve the original
ship/weapon identity and formation offsets and require stationary initial
ships within the authored map bounds. To remove an entire original ordinary gameplay squad from the new
scenario, add `"remove_squads":[52]` alongside these layout fields.
Removing a squad also removes its ships' episode-local fleet, sight,
perception and formation records. Surviving carrier children or special
ship relationships cannot be orphaned; such changes fail setup. A layout
cannot remove the last squad unless it also creates replacement squads.
Mission triggers and reinforcement plans must reference squads that
remain in the authored scene.

Cloned squads instantiate exact ordinary hulls and Barge, Fire Barge,
Yellow Jacket, Scout, Queen and Striker specialists, including their
authored weapons, spawn prefabs, targeting, visibility and formation
templates, under *new* ship/squad IDs. Copied Bomb weapons receive fresh
identities, and Scout/Queen ability timers start fresh. Clones receive fresh
nonpersistent fleet records; the originals remain in the game. The
`ship_ids` array must match the number of source squad members, and all
new ship IDs must exceed the imported world's highest entity ID. New squad
IDs must exceed the imported highest Stage squad ID and stay below the
run's `next_squad_item_id`. Clones are unnumbered in the original fleet's
hotkey scheme. Cloned members must be stationary. Policy ships remain
excluded. Drone and Striker clones retain their source Carrier or link to a
uniquely cloned Carrier. If a source Carrier has multiple clones, add a
`carrier_links` entry to the child clone, mapping its new `child_ship_id` to
the selected original or cloned `carrier_ship_id`; ambiguous links and
removal of an unmapped parent are rejected. This is an actual initial
placement, not a mid-battle copy.

Validation is transactional at scene setup, and the same edits apply to
every restarted episode and gameplay fingerprint. An optional `map_bounds`
object replaces the local playable AABB and resizes the navigation grid with
it. Every captured MapBorder collider must be listed in
`remove_map_border_ids`; replacements can be supplied through
`add_map_borders` using exact corners or explicit prefab scale. New bounds
must contain both authored starting positions and every surviving ship.
Frozen training scenes cannot change bounds because that would alter their
discovery geometry. Layouts still start from a verified source scene and
prefab catalog, rather than inventing missing ship or weapon data.

An explicit opposing target permits
`{"kind":"aggressive","enemy_squad_item_id":52}`,
`{"kind":"target_enemy","enemy_squad_item_id":52}`,
`{"kind":"retreat","enemy_squad_item_id":52}`,
`{"kind":"circle_squad","enemy_squad_item_id":52}`,
`{"kind":"right_swipe","enemy_squad_item_id":52}`,
`{"kind":"left_swipe","enemy_squad_item_id":52}`,
`{"kind":"in_and_out","enemy_squad_item_id":52}`,
`{"kind":"bombing_run","enemy_squad_item_id":52}` or
`{"kind":"charge","enemy_squad_item_id":52}`.
BombingRun and Charge require the actual source weapon specs, eligible
bomber/Barge hulls, carrier-squad flag and live target metadata; they
never substitute generic fire for a missing special weapon.
Other source-authored orders include `{"kind":"hold"}`,
`{"kind":"patrol","top_left":[-20,20],"bottom_right":[20,-20]}`,
`{"kind":"guard","friendly_squad_item_id":53}`,
`{"kind":"closest_friendly"}`,
`{"kind":"scouting","max_sight":40,"human_side":1}`,
`{"kind":"mining","asteroid_id":100}`,
`{"kind":"heal","beehive_ids":[102,103]}` and
`{"kind":"full_retreat","warp_gate_id":101}`.
Scouting requires the real source squad maximum sight and human side,
not an inferred or zero-filled default.
The enemy/guard references must identify actual opposite/allied
source squads, respectively. No nearest-enemy or arbitrary friendly
substitution is used. Invalid references fail scene setup; targets retired
before execution are skipped without fabricating new identities.
Without an `activation` field the first scripted command starts on the
first completed fixed tick. The optional field selects an authentic
source gate, for example:
`"activation":{"kind":"after_seconds","seconds":90}`,
`"activation":{"kind":"on_deployment"}` for deferred source squads,
`"activation":{"kind":"on_arrival"}` to preserve their real entry
movement until every member reaches its destination, or
`"activation":{"kind":"on_campaign_cue","cue":"upload_fifty"}`,
or `"activation":{"kind":"on_ship_destroyed","ship_id":527}`.
Ship-death triggers require a real authored squad member and latch
that exact death event, including if the receiving squad deploys later.
A cue is latched exactly once, even if the squad arrives afterward.
The `on_arrival` gate requires a deferred squad with a nonzero `entry`
in its reinforcement plan. Fire Tank and upload cues are validated against
the imported campaign type; cues emitted only after battle completion
are not accepted as movement or reinforcement activation sources.
Subsequent orders start after the previous native command finishes,
including its timer completion. Source HiveMind requests continue while a delayed mission trigger is
dormant. When the gate fires, the script takes authority immediately,
supersedes any existing HiveMind command, and retires delayed strategy
or targeting replies without misattributing their reservation IDs.
An `on_arrival` queue claims authority at deployment while preserving
the authentic incoming movement. A player replacement cancels
remaining scripted orders. Events not actually emitted by the native mission
cannot be synthesized by an authored configuration. The source's
dialogue/mission-triggered queue arming is not otherwise inferred from
a static scene. An actual native mission callback can instead call
`NativePolicyOnlyMetadata::enqueue_live_scripted_queue(roster, plan)`
after the original trigger fires (including after a deferred wave's squads
have entered the real roster). This public entry point validates the live
squad lifetime, source formation and any opposing Aggressive target before
arming orders for the next completed fixed tick. The mission adapter owns
when to invoke it; the native engine does not guess Unity cutscene/dialogue
timing. Existing live Unity command/queue histories still cannot be
resumed from an exported initial scene. `NativeHostGauges.scripted_queues`
reports current active queues, pending orders, per-gate waiting states,
and episode-local starts, repeats, completions, cancellations,
vanished-target skips and unavailable source orders. Reinforcement gauges separately expose the
remaining timed, campaign-cue and ship-death wave counts.


For Titania II's *obstacle-free* mission, the authored approach lanes
can be generated instead of transcribed. Unity selects reinforcement squads
from the saved fleet *when the timer fires*: they are normally absent from
the starting physical scene. Capture each wave in the **same Unity Stage
run**, after Unity issues its entry order but before the first movement
FixedUpdate. Mobile ships must have `has_target_coordinates=true` and
`is_moving=false`; immobile members retain their physical formation slots
without point orders. Later captures are not equivalent initial spawn records. Give
`waves.json` the actual spawned squad item IDs, source-normalized directions,
and paths to those later scene captures (illustrative IDs):

```json
{"waves": [
  {"after_seconds": 60, "direction": [1, -0.7],
   "squad_item_ids": [51, 52], "capture": "captures/60.json"},
  {"after_seconds": 120, "direction": [-1, -0.85],
   "squad_item_ids": [53, 54], "capture": "captures/120.json"}
]}
```

Run from the repository root with actual file paths:

```sh
python3 native/tools/author-titania2-waves.py run.json waves.json \
  run-with-waves.json --scene-output scene-with-deferred-waves.json
```

The command copies **only** real Unity ship and squad records from
later captures into a new native scene. Each manifest ID names an original
SavedSquad slot; when it spawned a Carrier, the tool also imports its
source-linked Drone/Striker child squads in Unity's construction order.
Those children share their parent's approach lane and arrive in the
same native wave, not as additional saved-squad lanes. The tool validates
the full two-pass physical placement and every child's entry order.
It retains actual off-map positions and physical attributes, clears
the already-issued Unity point order (which native cannot restore), and
schedules a new equivalent `entry` order on deployment. Captured waves
therefore have `spawn: null`: their live positions are authoritative.
Waves present in the initial scene instead use computed `spawn` and
`entry` coordinates. Both paths preserve Unity's 0.16 tangent offsets.
When a Unity `GetSquadByComposition` lookup returns null, retain its original
list position using `null` in `squad_item_ids` (for example
`[null, 52]`). The missing squad is skipped but the surviving squad keeps
its source lane offset; do not collapse the list to `[52]`.
It reconstructs both Unity formation-placement passes using
the captured ship sprite dimensions and authored offsets, then requires
each ship's captured position and point order to match the same scanned
source entry lane. A later shifted formation is not a valid spawn capture. It rejects incompatible scene metadata
and persistent ship identities, live policy-controlled ships, missing
members and insufficient configured `next_squad_item_id`. The latter must reflect the *real Stage pool* after
all captured squads, not an inferred substitute. Original scenes and run
configs are left intact, and both new files must reside beside the run
config (captures resolve relative to the manifest). Only one Level is
supported. Snapshots lack a reliable run-session ID: the operator must
ensure all captures came from the same Stage run and recorded the intended
wave composition. Obstacle-bearing variants require explicit routes
validated against their physical colliders. If wave squads already exist
in the initial scene, omit their `capture` entries and `--scene-output`;
the command will only author their routes.

Space pauses all worlds; N advances one fixed round while paused; Tab changes
the inspected world without replaying input from the previous one. Each
Level uses its authored fixed timestep for physics, timers, and presentation.
A multi-world round still advances each active Level by one tick. Arrow
keys pan and the mouse wheel zooms around the pointer.
F fits the imported bounds; window resizing preserves camera zoom while
revealing more or less world. Left-click inspects a ship using its authored
collider and selects its source-authorized player squad. Ctrl-click adds squads;
left-drag selects squads whose real hulls overlap the box, and Ctrl-drag
extends that selection. C stops Aggressive chase, V enables Cease Fire,
and A restores Attack on Sight (except during Heal). These update the same
squad/weapon state as headless play. Releasing right-click issues an attack,
retreat, heal, or mining order when it hits the corresponding target. On open
ground it moves selected squads. Hold right-click to update movement as the
pointer moves, at most once every 250 ms. Locked or
unavailable squads are skipped. Move requests carry
world/episode identity, finalize prior commands through the normal outcome outbox,
and invalidate pending AI request authority before shared formation/path movement.
Escape or closing the window cancels unfinished episodes through the existing
durable abort/delivery boundary. The configured step duration
is preserved; a slow model slows playback rather than skipping battle ticks.
Status intervals still include all elapsed host time, including pauses.
When a `bees play` run completes its configured episodes, it writes the
final outputs and keeps the completed battle open. The battle view shows the
selected Level's result, end reason, and duration. Tab inspects other Levels and Escape
closes the window. The existing `--view` diagnostic invocation exits
automatically at the run boundary.
With `--output-dir`, press Enter on the result screen to play a fresh battle
with the same configuration and seeds. Press W to watch the completed
recording when available. In the viewer, Enter watches the recording again.
Each new window saves its own journal and summary in a numbered directory
under the first run.
For offline battles with no scheduled model changes, `bees play --output-dir` also
saves `player-inputs.jsonl`. It records the scene digests and seed plans,
then each submitted order with its
global round, world tick, and squad lifetime. These are input attempts.
The gameplay journal and summary record the resulting battle outcomes.
Replay a completed offline input trace using the original run configuration.
For a battle with a neural policy, keep the original model manifest at the
path in the run configuration and keep `policy-actions.bin` beside
`player-inputs.jsonl`. Playback verifies each observation batch and uses the
saved actions without starting a model worker or producing learner capture data.

```sh
bees run run.json --replay-inputs first-run/player-inputs.jsonl --output-dir new-playback
```

Playback checks the run and scene digests, applies orders at their recorded
round and tick, and stops at the trace's final round. It uses the same
player command admission as live play. Use `bees play` with the same
arguments to watch the recording. The viewer supports pause, stepping,
and camera controls while gameplay follows the recorded orders. Playback
parity across platforms remains unverified.

The view draws authored primary collider outlines, current health, live
projectiles, obstacles and fading debris directly from borrowed combat bodies.
Selecting a Striker or parented Drone shows its live Carrier ID (or orphaned
status) after canonical Carrier-death reassignment.
Press B to toggle weapon-range and obstruction diagnostics for selected
ships. The overlay uses the same authored hull bounds to reject distant
targets before exact geometry and obstacle linecasts; the window title and
`presentation_final` report both exact queries and candidates prefiltered.
The final event also separates software rendering, inspection/title
formatting and display-transfer wall time, and counts offscreen
hull/fragment skips; headless operation incurs none of this cost.
It is a tactical development view, **not** the finished sprite/UI/audio game.
No window-system dependency is enabled in the default headless build. Linux
interactive builds require X11 development libraries and a display; the native
simulation and offscreen renderer do not.

Either mode accepts `--capture final.ppm` to save the final inspected world's
pixels (world zero when headless). This path is relative to the launch directory,
must not already exist, and is reported with world/episode/tick identity.
Capture failure is reported after live episodes are stopped; it cannot bypass
their cleanup. Captures fit the original imported bounds independently of the
interactive camera.

Windows GNU compilation of all targets with/without the window feature and the
existing 106 simulation tests have been exercised. A local eight-ship,
collision-disabled presentation fixture opened a window, rendered 65 frames,
advanced 56 shared simulation ticks, checked picking and captured its frame
without rendering altering the world tick/RNG. This is presentation evidence,
not imported-policy-run, physics-parity, Linux, training or game qualification.
See `HANDOFF.md` for the remaining integration boundary and local evidence.

## Headless policy-only execution (development)

The same executable connects the exported
physical scenes to the **same** shared `CombatWorld`, multi-Level driver,
resident v26 TorchScript/ONNX inference, durable HiveMind identity and
notification delivery, and interval throughput counters:

```sh
cargo run --release --manifest-path native/Cargo.toml -p bees-host \
  --bin bees -- run /absolute/path/to/run.json
```

The `policy_rollout` example and direct `bees run.json` invocation still
accept the existing training command line.

The single JSON configuration file requires:

- `run_id` (unique run incarnation); `stage_name`; paths
  `collision_matrix` and `stage_palette` to **actual** Unity exports.
- `fragment_spawn`: source `map_bounds: {min: [x,y], max: [x,y]}`,
  `half_map_extents: [x,y]`, `asteroid_max_speed_exclusive`, and
  `training_health_ratio` (number or null). These values come from the
  real Stage, not a guessed training scenario.
- `python` (Python executable path), `policy_worker` (normally
  `native/tools/policy_worker.py`), `model_manifest` (generated using
  the `policy_manifest` example), `connection_checkpoint`, and
  `notifications` (a new nonexisting JSONL path, separate per run).
  Relative paths are resolved against the configuration file's directory.
- `next_squad_item_id`: the source Stage's next unique
  `Pool.ItemCount` identity, strictly above all imported squads.
  The same monotonic allocator services every Level in this run.
- `broadphase_cell_size`, `decision_period`,
  `max_rounds`, optional `episodes_per_world` (default 1),
  `rounds_per_window`, `delivery_every`, and optional
  `timing_sample_period` (all step counts are positive).
- Optional `status_every_rounds` sets the reporting cadence independently
  of the simulation window. Final `throughput` reports successful world
  steps and policy rows and wall time for startup, execution, and finalization.
- Terminal journal records include scene and gameplay configuration hashes,
  actual seeds, model provenance, authored controller routes by side, and
  MA-POCA group assignments when present. Compare two
  stopped journals using `python native/tools/compare_evaluation.py reference.jsonl candidate.jsonl --focus-side bee`.
  To aggregate multiple completed shard journals per side, repeat
  `--reference-extra other-reference.jsonl` or `--candidate-extra other-candidate.jsonl`.
  Each shard is validated independently; repeated evaluation inputs are rejected
  rather than counted as additional matches. The report counts matching input
  prefixes to identify the first disagreement when episodes do not pair.
  Each report also contains `by_scene_sha256` with paired outcome, score,
  timeout and duration differences plus unpaired counts for each authored scene;
  a scene without valid pairs retains null score/duration differences.
  For changing-policy comparisons, pass both original manifests to verify the
  opposing artifacts and model settings. This mode requires recorded policy
  controllers on both sides with disjoint model slots. The recorded configuration covers
  source asset bytes, physics and decision settings, and HiveMind setup.
  Remote service state and player inputs can still differ across runs.
- Optional `model_updates`: an ordered array of
  `{"at_round": 1000, "manifest": "next-model.json"}` entries.
  Rounds must be strictly increasing and less than `max_rounds`.
  Each round is the **earliest eligibility threshold** for a switch, not
  permission to change policies mid-episode. The runner splits its
  rollout at that threshold, pauses arenas as they finish, waits for
  all live episodes to complete and deliver their notifications, then
  changes models **before** recycling any world. It records both the
  requested and effective round, previous/new generation, exact model
  manifest SHA-256, and the cumulative evaluation at the boundary.
  A switch without remaining episodes, one that overruns the next
  threshold, or a run ending before a requested switch fails explicitly
  rather than reporting invalid mixed-policy benchmark outcomes.
  Each successful switch emits a `policy_segment` with the previous
  checkpoint's standalone evaluation; `run_final.active_policy_segment`
  covers the final model generation. These are differences of counters
  acknowledged by the durable notification sink, not estimates based
  on unfinished or partially stepped episodes.
  Each target manifest must have verified artifacts and the same
  model slot IDs. Failed changes abort the unfinished run.
- `levels`: a nonempty array of `{scene, world_id, level_id, seed,
  model_slots, decision_period_by_model_slot?, groups?}`. Each scene is an exported **initial** Level;
  both IDs must be unique and positive, and `model_slots` maps exact
  Unity policy-team IDs (`"0"`/`"1"`) to verified manifest slots.
  `decision_period_by_model_slot` optionally maps verified model slot IDs to
  positive fixed-step periods, overriding the run-wide `decision_period` for
  every controller using that slot, including later admissions. For example,
  `{ "3": 1, "7": 5 }` keeps slot 3 on every step and runs slot 7 every
  fifth step. Omitted slots use `decision_period`.
  Current schema-23 exports record actual participating Unity Agent instance
  IDs, source ship bindings and episode number; the runner derives `groups`
  automatically. If supplied, `groups` must match that source record exactly.
  Participants are never inferred from hull IDs. Scripted opponents may have
  no group participants on their side. A source controller whose initial team
  disagrees with the configured episode rejects the run. Subsequent episodes
  advance the episode number, alternate team routes and source movement limits,
  and select fresh source-equivalent distinct policy coordinate frames from a
  world-specific reproducible seed. Earlier schemas require a fresh export.
  Omit `groups` for non-group gameplay. Replace `seed` with
  `episode_seeds` to supply exactly `episodes_per_world` unsigned 64-bit
  seeds in execution order. Game-only scenes can omit `model_slots` and
  the run's `python`, `policy_worker`, and `model_manifest`.


The runner checks source identities, model routing, collision settings and
Stage consistency **before starting**. It emits run-tagged JSON interval
measurements on stdout, including completed episodes, wins by source side,
draws, timeouts, mean episode duration, and real group rewards. Evaluation
counts advance only after their notifications have been synchronized and
acknowledged, not when an unfinished physical world merely becomes idle. Group-reward and terminal diagnostics include typed
numeric fields; ELO markers remain separate from PPO reward. This diagnostic
log is **not** the complete observation/action/value/log-probability data
needed to train a policy. Its durable sink synchronizes bounded ordered event
chunks (up to 128 records or 256 KiB) and acknowledges only the actually
committed source prefix; a previously created output path is never overwritten.

For an opt-in decision capture, set `"policy_capture": "decisions.bin"`.
This separate binary file records only successfully dispatched policy
batches, with observations, allowed masks, actions, policy generation and
controller identities. The notification journal still owns rewards and
terminal events. Match rows using world ID and episode revision. A row
records the observation tick immediately before its action is applied.
Create a separate learner environment with Python 3.10 or 3.11 on x86-64:

```sh
python native/tools/install-native-learner.py --backend cpu --venv .venv-native
```

Select `cuda` for the pinned CUDA build or `rocm` for the pinned Linux ROCm
build. Add `--wheelhouse PATH` to install entirely from local wheels. The
installer checks the Torch backend without starting training. Activate the
new environment before running learner commands.

Use `python native/tools/read_policy_capture.py decisions.bin events.jsonl`
to check the pairing and count completed rows. The reader rejects captures
without the completion footer, including interrupted runs. The ML-Agents
backend also records raw continuous samples and per-action log probabilities.
Completed worlds record final observations for surviving group controllers.
Individual deaths also capture the retiring controller and its surviving
teammates at the death tick. To run one MA-POCA update from a completed
capture with synchronized decisions, use
`python native/tools/train_policy_capture.py decisions.bin events.jsonl manifest.json checkpoint.pt Training/rl_1v1_config.yaml new-checkpoint-dir`.
The optimizer defaults to CPU; `--device cuda` or `--device cuda:N` selects
a supported CUDA/ROCm PyTorch device. Results include optimizer throughput
and elapsed time. A successful update writes `checkpoint.pt` and an updated
`manifest.json` inside the new output directory, preserving non-learner
model slots with paths rebased to that manifest's location. It also
writes synchronized `metrics.json` containing measured steps, update time
and checkpoint/manifest hashes. Subsequent rollouts can load the new
manifest at an episode boundary.
For mixed-checkpoint self-play, pass `--learner-slot 0` (or the actual
learner slot). The learner verifies that slot against the input checkpoint
and excludes opponent decisions from optimization. Repeat
`--rollout CAPTURE JOURNAL MANIFEST` to combine independent captures of
the same learner checkpoint in one update. If a completed capture contains
scheduled model switches, the learner selects only episodes whose recorded
manifest digest matches its supplied manifest and verifies the generation
on each captured decision. Supply enough learner decisions for a configured
minibatch. The learner uses the native group's terminal rewards. For an individual death, it closes that
controller's trajectory and bootstraps using surviving teammates. Controllers
lost when their side is eliminated receive the source's inactive faction
observation and final group reward. Recycled source Agents are split into
authenticated physical binding lifetimes for PPO trajectory reconstruction;
group rewards remain attributed to the original MA-POCA Agent and team.

For one operator- or Experiment Hub-owned rollout followed by one optimizer
update, run
`python native/tools/train_policy_round.py run.json checkpoint.pt Training/rl_1v1_config.yaml fresh-round-directory`.
For model-only training, use `--rollout-worlds N` (or `"rollout_worlds": N`
in the training template) to run N independent native worlds from the
authored Levels without copying their scene JSON. `--rollout-world-start S`
(or `"rollout_world_start": S`) selects global world indices [S, S+N)
for independent machine collectors, without duplicating seeds or IDs
between disjoint windows of the same run template. Source world indices
retain their original seeds and IDs; replicas receive deterministic derived
seeds and unique world/Level IDs. Use one consistent source `run_id` and
nonoverlapping windows across collectors; the receipt identifies its
source run and window for duplicate-partition detection on import. Use `--rollout-workers M` to partition these worlds
across M native rollout processes, with a compiled `--rollout-binary` for
parallel processes. `--physics-workers K` sets the maximum CPU physics
workers **inside each rollout process**, after its single model inference
batch. A collector running M processes can request up to M × K physics
workers; choose K from that machine's actual Experiment Hub CPU allocation,
not its unrestricted host logical-core count. Shards balance Level counts and spread repeated
source Levels across workers to reduce scene-dependent stragglers.
Both counts remain operator-owned; the wrapper does
not claim to auto-tune CPU/RAM or distributed placement. Completed
multi-process receipts include per-worker execution SPS for measured
capacity assignment. Every rollout process is supervised with its
resident inference child: a failed worker or invalid completion stops
other workers, retains their diagnostic files, and prevents publication
of a successful collection receipt.
The native launcher remaps duplicate squad pool identities inside each process.
When importing distributed collections, the optimizer rejects
overlapping world-index ranges from the same source run. Earlier bundle
receipts without partition metadata cannot be checked for such overlaps
and still rely on their original episode-identity validation.
Use `--learner-slot N` for mixed-checkpoint opponents, `--device cuda`
for a supported GPU optimizer, `--seed-offset N` to vary source episode
seeds reproducibly, and `--rollout-binary PATH` if the Rust runner is
precompiled. The tool invokes the existing `policy_rollout` and
`train_policy_capture.py` executables, generates a new run identity and
unique notification/capture paths, and does not train after a failed
rollout. Model-only rounds get their own durable connection checkpoint;
network/recovery rounds continue using the configured original checkpoint,
which requires exclusive operator ownership. The wrapper intentionally
rejects `model_updates`: a training round uses one behavior manifest.
A successful round synchronizes `learner/checkpoint.pt`,
`learner/manifest.json`, `learner/metrics.json`, then writes
`round-result.json` with verified input/output hashes and training
measurements. The result file is the completion handoff; absent results
are not successful rounds. Use its new checkpoint and `--model-manifest`
path for the next invocation. Model-only runs with a precompiled binary
can set `rollout_workers` in the run template to split its Levels across
concurrent local processes. Each Level runs once with its original identity
and seed. The learner waits for every shard to complete, then performs one
update on the combined capture. The receipt lists each shard and reports
elapsed rollout wall time. Sampled backend seconds sum work across workers.

To train continuously without manually handing off a checkpoint after each
round, use the native session controller over the same collector and learner:

```sh
python native/tools/train_policy_session.py run.json checkpoint.pt Training/rl_1v1_config.yaml native-session --rounds 100 --rollout-binary path/to/policy_rollout --rollout-worlds 16 --rollout-workers 4 --physics-workers 2 --device cuda
```

To advance through authored environments in one checkpoint lineage, add
`--curriculum-plan curriculum.json`. The positional `run.json` is the first
stage; the plan names **complete** replacement native run configurations
relative to the plan file:

```json
{"schema_version":1,"stages":[
  {"start_round":10,"run_config":"intermediate.run.json"},
  {"start_round":30,"run_config":"fleet.run.json"}
]}
```

A stage begins **between** optimizer rounds, never during an episode. Each
run's scenes and Stage assets are pinned for the session; local and distributed
collectors use that same selected source. Stage runs must keep the session
Python and policy worker, and must route both model slots if self-play is
enabled. The independent fixed holdout evaluation remains unchanged, so
victory measurements across curriculum stages use one consistent reference.
When early stopping is enabled, plateau patience begins anew at the final
curriculum stage; an easy-stage plateau cannot cancel later authored stages.
The progress snapshot groups successful world steps, learner updates and
receipt-matched fleet throughput by stage. The best-evaluated checkpoint
continues to be selected using the unchanged fixed holdout; its generated
playable run uses the *currently active* curriculum scene, including when
the stage changes between scheduled holdout evaluations.

After each verified checkpoint, the session also publishes
`native-session/latest-playable-run.json` and its SHA-256-bound
`latest-playable.json` receipt, even when no evaluation suite was supplied.
It uses the active authored environment and the learner's **current**
manifest (including the current self-play opponent). Launch it with
`bees play native-session/latest-playable-run.json --output-dir new-native-battle`.
This is the latest trained checkpoint, **not** a quality-ranked selection.

After interruption or a failed round, repeat the command with `--resume`;
`--rounds` counts the total desired successful rounds and may be increased
without changing the pinned run, trainer, model, or resource allocation.
Each round advances its seed offset, writes a fresh checkpoint and model
manifest, and records its own output and diagnostics. Incomplete attempts
are retained, never silently reused as learning data. The atomic
`native-session/session-progress.json` combines simulation throughput,
optimizer steps, and learning outcomes across verified rounds. Original
round receipts and checkpoint hashes, not that derived progress snapshot,
are the source of truth for safe resumption.

With a fixed-seed `--evaluation-run-config` and `--evaluation-side`,
the session also publishes `best-evaluated.json` and
`best-evaluated-run.json`. These rank the initial checkpoint and every
completed, verified holdout checkpoint by *victories on the same pinned
evaluation Levels*, retaining the earliest model on a tie. The runnable
configuration points to the exact evaluated manifest (including the
original fixed opponent during self-play) and uses the same shared
`CombatWorld` as the learner. Its scene, policy worker and Stage asset
paths are resolved independently of the session directory. Play a selected
model using:

```sh
bees play native-session/best-evaluated-run.json --output-dir new-native-battle
```

The selected checkpoint's full path, SHA-256, observed win counts and
selection criterion remain in `best-evaluated.json`. No model weights are
rewritten and an unevaluated/incomplete round cannot become the selection.
A best score on fixed holdout seeds is **not** proof of generalization,
Unity parity or a release-qualified policy.

Additional independent holdouts can be specified at session creation
with repeated `--monitor-evaluation-run-config path/to/other-run.json`.
Each suite retains its own source SHA-256, fixed policy RNG seed, baseline,
per-checkpoint evaluation receipts, and interrupted-attempt recovery. The
`session-progress.json` `monitoring_suites` array reports wins, draws,
latest change from baseline, and every verified round. Monitoring suites
use the primary holdout's evaluation side and cadence. By default they
do **not** change early stopping or best-checkpoint selection. With
`--checkpoint-selection mean` or `--checkpoint-selection worst` at
session creation, the best playable checkpoint instead maximizes the
equal-weight mean win rate or the weakest win rate across **all** pinned
suites. For multi-scene holdouts, `--checkpoint-selection mean-scene` or
`worst-scene` instead ranks by individual physical-scene win rates, equal
weight per scene and suite. These modes require at least two distinct
source scene digests, but no extra suite if the primary holdout contains
multiple authored battles. Only fully evaluated checkpoints qualify, and
ties retain the earlier checkpoint. Early stopping still observes the primary holdout,
regardless of the optional best-model ranking.

For missions with a physical objective (survival, demolition, escort, or
extraction), use `--checkpoint-selection mission` to choose the checkpoint
with the most **role-adjusted physical goal successes** on the pinned
primary holdout, rather than the most ordinary faction wins. Escorting
a ship, destroying a target and defending a target are distinct goals;
preventing the opponent's goal counts as an interception success.
`mission-mean-scene` and `mission-worst-scene` instead rank the mean or
weakest mission success rate across independent authored scenes. All
episodes of every participating suite must have durable, side-attributed
physical mission outcomes; older or elimination-only evaluation receipts
are rejected rather than counted as failed goals. With these modes,
`--early-stop-patience` measures improvements in primary holdout physical
goal successes (with `--early-stop-minimum-extra-victories` as the
existing threshold parameter), while the other ranking modes retain
victory-based stopping.
A monitoring suite is pinned for the entire training session and must be
specified again, unchanged and in the same order, when resuming. Source
run configurations and all referenced scenes/assets are hash-pinned. This
supports comparing different experiments against identical independent
suites without mixing training observations with held-out performance.

Compare the independently monitored suites from two completed or ongoing
training sessions using only the shared SHA-pinned source suites:

```sh
python3 native/tools/compare_training_sessions.py   first-session/session-progress.json second-session/session-progress.json
```

This reports each suite's baseline and per-checkpoint win/draw rates,
the latest model difference, and whether the actual reference-opponent
weights and runtime settings can be verified identical across sessions.
Use `--require-fixed-opponent` when a comparison must fail unless opponent
weights can be verified from the original pinned model manifests.
Comparisons use aggregate finished episode results; they do not claim
episode-by-episode statistical pairing or generalization from a single
holdout.


Independent fixed holdouts can use the same persistent native multi-core
physics implementation as the playable game and headless training. Pass
`--evaluation-physics-workers 8` to the bootstrap or training session,
or `--physics-workers 8` to `evaluate_policy.py`. This allocation is
pinned across every evaluated checkpoint, so measured gains cannot be
confused with a different holdout resource configuration. The native game
training picker reuses the selected local CPU-worker allocation, capped at
the eight authored holdout arenas; a Hub-selected collector plan does
not silently consume local evaluation CPU resources. Receipts expose the
requested and observed worker counts and actual parallel physics rounds.

To reduce fixed-holdout overhead on high-SPS training, optionally
add `--evaluation-every 4` alongside the pinned holdout suite. The
session still evaluates the initial model and its final checkpoint, but
only every fourth intermediate optimizer round. Previously issued
holdout attempts are recovered and verified after interruption or a
target-round extension; absent intervals are not treated as failures.
The progress report identifies the last *actually evaluated* round
rather than presenting a missing holdout as zero.

To avoid spending an entire scheduled native training session on an
unchanging checkpoint, optionally add `--early-stop-patience 6
--early-stop-minimum-rounds 8` when supplying a pinned evaluation
suite. Stopping is disabled by default. The controller waits for at
least eight completed optimizer updates, then stops only after six
consecutive **verified** fixed-reference holdouts without an improvement
in the learner's side-victory count. Patience counts evaluations, not
skipped optimizer rounds when `--evaluation-every` is greater than 1. Use
`--early-stop-minimum-extra-victories N` (default 1) to require
at least N additional wins over the last meaningful improvement
before resetting patience. The episode count and seeds remain identical
across rounds; a changing self-play opponent is never the stopping
reference. The setting is pinned in the session recipe, so resuming an
already-stopped session cannot start extra collectors or train a new
checkpoint. `session-progress.json` reports the stop decision and its
observed victory counts; `best-evaluated-run.json` remains the
playable model chosen from all evaluated checkpoints. This option
works with both the direct session controller and
`bootstrap_policy.py --train-rounds`, including distributed native
collection. It prevents waste on a fixed benchmark, not independent
overfitting or generalization.

For distributed training, the same session now accepts a fixed collector
allocation (Experiment Hub retains machine/CPU/GPU/RAM ownership):

```json
{"collectors":[
  {"id":"halifax","world_start":0,"world_count":64,"rollout_workers":8,"physics_workers":2},
  {"id":"exeter","world_start":64,"world_count":32,"rollout_workers":4,"physics_workers":2}
]}
```

```sh
python native/tools/train_policy_session.py run.json checkpoint.pt Training/rl_1v1_config.yaml native-session --rounds 100 --distributed-plan collectors.json --bundle-inbox /shared/native-inbox --device cuda
```

Add `--auto-balance-collectors` to that command (or the equivalent
`bootstrap_policy.py --train-rounds` invocation) to opt into measured
between-round allocation of **arena worlds**, keeping each machine's
assigned rollout processes and physics CPU workers unchanged. The plan
must cover one contiguous range of world indices. After at least three
completed rounds with stable, nontrivial collector measurements, the
session evaluates a possible transfer every fourth round, capped at 10%
of either collector's worlds and requiring at least 2% predicted reduction
in the longest collection duration. An issued work order is immutable
even after interruption and resume. The new per-round
`native_distributed_allocation_selected` record states the allocations
and why they did or did not change. Actual useful SPS and optimizer
performance still need measurement; this option does not rebalance the
Hub's CPU/GPU/RAM leases or the per-collector rollout process counts.

The session progress report also separates each collector's *summed*
independent wall time from genuine distributed fleet SPS. Its
`distributed_collection_wall_time` section uses only completed,
receipt-matched `collection-round-NNNNN-window.json` records measured
from work-order issuance through the last collector receipt, including
dispatch and transfer. It reports missing or rejected historical windows
without claiming that their worker-time averages are fleet throughput.
The `useful_training_throughput` section adds the verified collection
elapsed time to actual optimizer wall time. Its meaningful training SPS
is available for local sessions and for distributed sessions with
complete receipt-matched collection windows; incomplete distributed
history returns a null SPS instead of inventing a fleet speed from
overlapping worker times. Holdout evaluation and bootstrap/setup are
measured separately, not folded into that denominator.

The session publishes `collection-round-NNNNN.json` each round, naming
the exact learner checkpoint, manifest, seed offset, source run fingerprint,
nonoverlapping World windows, optional per-process physics CPU allocations,
and collector-specific SHA-256 work-order IDs. The standalone collector
passes each requested `physics_workers` to its native rollout processes
and the learner verifies the number reported in each collection receipt.
The Experiment Hub or operator starts this command on each allocated machine,
mapping its local source/config/model paths while retaining the pinned hashes:

```sh
python native/tools/run_distributed_collector.py collection-round-00001.json halifax run.json checkpoint.pt manifest.json trainer.yaml /local/scratch /shared/native-inbox --rollout-binary /path/to/policy_rollout
```

### Direct cross-machine native collection delivery

Distributed native sessions can publish the issued round's shared
model/scenario inputs and receive each collector's finished rollouts over the
**same authenticated streaming HTTP endpoint**, without shared file mounts,
manual checkpoint/archive copies or another training implementation. The learner owns the
existing immutable round orders, validated collector receipts and checkpoint
lineage. Create an existing writable collector inbox, generate a long
random token, and start the learner:

```sh
# Learner machine: use a private VPN/SSH tunnel or bind to loopback.
export BEES_NATIVE_BUNDLE_TOKEN="$(python3 -c 'import secrets; print(secrets.token_urlsafe(36))')"
python3 native/tools/train_policy_session.py run.json checkpoint.pt trainer.yaml native-session \
  --rounds 100 --distributed-plan collectors.json \
  --bundle-inbox /learner/native-inbox \
  --collector-input-outbox /learner/outbox \
  --bundle-receiver-listen 127.0.0.1:7391 --device cuda
```

The inbox and outbox must already exist. After issuing each round's
`collection-round-NNNNN.json`, the learner exports one immutable
`collection-round-NNNNN.inputs.tar` archive shared by all assigned
collectors. It contains the exact issued work order, physical Level
scenes, Stage assets, pinned model manifest and all referenced model
weights. This avoids one full checkpoint/archive copy per worker.
Publication and resumed reuse are SHA-256 checked. Only collectors
listed in the active round may download its source archive.

On each allocated worker (with the matching native policy-worker source and
compiled `policy_rollout` binary), run one command over a private tunnel or
authenticated overlay. This downloads its unique allocation, imports and
verifies all source files, reconstructs local Python/scene paths without
changing the physical source identity, runs the existing collector and
uploads its verified output to the same learner endpoint:

```sh
export BEES_NATIVE_BUNDLE_TOKEN="<same private transport token>"
python3 native/tools/run_portable_distributed_collector.py \
  --input-url http://127.0.0.1:7391 --collector-id halifax \
  --scratch /local/scratch --rollout-binary /path/to/policy_rollout
```

`--input-url` also accepts HTTPS; a private tunnel must be configured if the
learner listens on loopback. The remote worker retains failed attempts for
diagnosis, but discards disposable input copies after a successfully
delivered collector run. Old self-play manifests may refer to earlier
round directories or Windows-only absolute paths; native collectors carry
the original SHA-256-pinned manifest and load frozen model files by their
verified content hash instead of interpreting those machine-specific paths.
The original manifest digest still gates Rust's resident inference
handshake. New MA-POCA learner rounds also snapshot frozen opponents
beside their published manifest with content-addressed hard links
(falling back to verified copies when linking is unavailable).
The same `--collector-input-outbox` option is available from the native
`bootstrap_policy.py --train-rounds` entry point. For disconnected sites,
`transfer_policy_inputs.py export --collector-id @round`,
`transfer_policy_inputs.py import --collector-id <issued-id>` and
`run_portable_distributed_collector.py --input-archive <archive> --collector-id <issued-id>`
provide the identical verified work without an HTTP endpoint. Single
collector input archives from earlier sessions remain importable.

The listener accepts uploads **only after** that round's
`collection-round-NNNNN.json` work order is issued, and publishes
a collector only after validating its issued identity, source contract,
checkpoint/manifest digests and every streamed capture. Files arrive in
bounded-memory temporary storage and are atomically committed to the
same collector inbox used by MA-POCA. Interrupted or invalid uploads do not
become learner input. The receiver reports archive bytes, checksums and
receive/verify wall time; the session continues reporting useful world SPS.

Distribute the issued round's work order and its pinned run, checkpoint,
manifest and trainer settings to each allocated machine as usual. On a
collector, set only the shared upload token and specify the learner's
private-network/tunneled address:

```sh
export BEES_NATIVE_BUNDLE_TOKEN="<same private transport token>"
python3 native/tools/run_distributed_collector.py \
  collection-round-00001.json halifax run.json checkpoint.pt manifest.json trainer.yaml \
  /local/scratch --rollout-binary /path/to/policy_rollout \
  --upload-url http://127.0.0.1:7391
```

This archives locally and uploads on successful collection; there is no
remote simulator instance on the learner. An existing Hub-managed collector
can instead upload its completed archive without launching new work:

```sh
python3 native/tools/transfer_policy_bundle.py upload \
  --orders collection-round-00001.json --collector-id halifax \
  --archive /local/outgoing/halifax.tar --url http://127.0.0.1:7391
```

The token and transport endpoint are operational settings, not training
recipe or policy-identity inputs, so a resumed session may change machine
or bind port. The receiver is plain HTTP: **never expose it to the public
Internet**, send the token over untrusted networks, or bypass a private
overlay/SSH tunnel or TLS-terminating reverse proxy. The uploader also
supports an HTTPS URL with ordinary certificate verification.

Machine leases and execution remain owned by Experiment Hub. With an
explicitly preapproved `--hub-dispatch-plan`, the learner submits each
issued native collection round to the Hub's existing atomic resource bundle
and scheduled-Start APIs, including restart-safe duplicate detection.
Add `--hub-auto-worlds N` and omit `--distributed-plan` to derive the
initial physical World partitions from the Hub plan's fixed CPU budgets.
The total N is the number of arenas per collection round; the learner pins
that initial allocation and rebalances conservatively from three stable
measurements, without reallocating machines, CPUs, GPUs or RAM.
See `Training/EXPERIMENT_HUB.md` for machine allocation JSON and GPU
approval requirements. Without that option, collectors remain manually
queued or externally orchestrated. Both inputs and outputs can transfer
directly through the authenticated endpoint, without manual copies.

For collectors on a machine without a mounted learner inbox, omit the
last positional `bundle_inbox` argument from the collector command and add
`--archive-output /local/outgoing/halifax.tar`. This writes an archive
directly from the collector's own completed output, without copying another
full capture set into a local inbox. Passing both an inbox and
`--archive-output` deliberately publishes both forms. The archive contains
the completed receipt and its SHA-256-verified captures, not model weights
or another training implementation. Transfer it by SSH/SFTP, SMB or another
file transport to the learner's archive inbox, naming the finished file
`<bundle_directory>.tar` where `bundle_directory` is recorded in that
round's `collection-round-NNNNN.json`. Upload as `.tar.pending` and
rename after the copy completes so the learner never reads a partial file.

On the learner, add `--bundle-archive-inbox /learner/uploads` to
`train_policy_session.py` alongside the ordinary
`--bundle-inbox /learner/native-inbox`. The same option is available when
starting a fresh `bootstrap_policy.py --train-rounds` session. Both directories
must already exist. The waiting session verifies each newly arrived archive against
its issued work order, extracts all captures with content verification,
and atomically publishes the familiar `rollout-bundle.json` directory
to the normal inbox. It then proceeds with the **existing** MA-POCA
aggregation and checkpoint lineage; resume reuses completed imports.

An operator may import an archive before starting or resuming the
learner instead:

```sh
python native/tools/transfer_policy_bundle.py import --orders native-session/collection-round-00001.json --collector-id halifax --archive /learner/uploads/halifax.tar --inbox /learner/native-inbox
```

The worker-side equivalent `transfer_policy_bundle.py export` accepts
`--orders`, `--collector-id`, `--receipt`, and `--archive`; it can
package a Hub-owned completed bundle without starting another collector.
Archives never overwrite published output and contain no unapproved paths.

When a worker is **already managed by Experiment Hub**, use its
installed `createNativeBeesAdapter({collectOnly:true,bundleInbox:...})`
(`bees_native_collect`) instead of launching a second collector
process. Copy the pending work order's `collection_id`,
`world_start`, `world_count`, `rollout_workers`, `seed_offset` and
`bundle_directory` into that Hub job's immutable `frozen_parameters`
as `collection_id`, `rollout_world_start`, `rollout_worlds`,
`rollout_workers`, `seed_offset` and `bundle_directory` alongside
the adapter's already approved `config_sha256`. For newly issued portable
work orders, also copy the top-level `source_run_contract_sha256` into
the collector's frozen parameter of the same name. The Hub adapter verifies
this value using the shared Python source-contract implementation **before**
launching the collector; preexisting jobs can omit it. Hub still owns the
actual job UUID, native process, resource lease, Stop and checkpoints.
The collector writes its local artifacts under that UUID and publishes
the pinned bundle under `bundle_directory` in the shared inbox; no
extra scheduler or process owner is created. A `bees_native_collect`
job with the old parameters remains unchanged. Hub's read-only log
mirroring is **not** the rollout-bundle transport. A shared inbox is
unnecessary when the Hub owner's completed local bundle is exported
with `transfer_policy_bundle.py export`, transferred, and imported by the
learner's archive inbox as described above. A Hub-managed job may now stream its completed archive with
`transfer_policy_bundle.py upload` rather than using a shared archive inbox;
Experiment Hub still owns when it launches that step and how it distributes
source inputs.

Use the actual `trainer.yaml` file required by the standalone collector
CLI; it is not consumed by a collect-only run. Each collector reuses
the same compiled native simulator and resident policy inference process
as local training.
The collector copies completed captures and their durable receipt to a
unique shared-inbox directory; it never overwrites an earlier delivery.
The session accepts only matching receipt IDs, a portable physical
source digest, model SHA-256, seed offset, partition and process
allocation. The digest binds source run properties, model routing, seeded
Levels, scene and Stage JSON values, and the normalized policy-worker
source, but allows machine-local interpreter, model and output paths to
differ between Windows and Linux. New version-2 work orders also exclude
per-machine rollout Worlds, process count and physics-worker allocations
from the shared source digest; those resources are pinned separately in
each collector's work order. Previously issued portable version-1 orders
and older byte-pinned orders retain their exact original checks.
Receipts include both portable digests for in-flight compatibility.
The receipt also records each
native executable's SHA-256 for cross-platform diagnostics and rejects
mixed policy-worker source implementations (with Git CRLF/LF differences
normalized). These fingerprints do not certify runtime-library parity.
When every collector has delivered, the original MA-POCA learner imports
the pinned captures,
rejects duplicate episode/partition identities, and publishes the next
checkpoint. A failed learner update retains the collected bundles so
`--resume` can optimize them without re-simulating; the next round gets
new collection IDs and the updated checkpoint.

Rollout metrics retain individual collector SPS and a capacity-weighted
aggregate: `wall_seconds_scope=sum_of_independent_collector_wall_seconds`
means summed host-seconds, **not** a measured fleet-wide elapsed SPS.
Newly published work orders additionally create a small
`collection-round-NNNNN-window.json` measuring useful world steps and
policy rows per elapsed second from order publication to the last
verified collector delivery. Restarted sessions do not invent such a
rate from a short recovery wait. Stage equivalent run configuration
values, exact model/checkpoint bytes and the corresponding physical
scene/Stage assets on each machine. Hub resource bundles reserve and start individual native jobs; they
do **not** perform model synchronization or optimizer updates. The
native session owns the **one** optimizer for its collected bundles;
do not also Start a second Hub learner against the same work order.
The Hub still owns physical resource enforcement and native dispatch,
not this checkpoint-lineage controller. `--collector-timeout-seconds` optionally caps the wait;
zero waits until a collector delivers or the session is interrupted.

To measure learning separately from training episodes, add
`--evaluation-run-config fixed-holdout.json --evaluation-side 1` to
the session command. The holdout config supplies explicit, unchanging
environment seeds, authentic source scenes and model-only Levels. By
default the native policy worker also seeds its stochastic action sampler
to zero **after model loading**; `--evaluation-policy-seed N` pins a
different value for the whole session. A standalone evaluation accepts
`--policy-seed N`. This controls the action-sampling random stream, not
GPU kernel determinism or a promise of bit-for-bit cross-platform parity. Each completed
checkpoint is run through the same native headless game and durable
episode outcome sink, without optimizer updates or training captures.
The session records side-specific victory/draw rates, physical episode
counts and evaluation SPS next to its training metrics. The evaluation
is a source-side outcome measurement; it measures policy improvement
only when the opponent and scenario distribution are comparable.
A failed evaluation does not invalidate or repeat the already completed
training round: `--resume` retries that evaluation first and retains
all earlier attempts. For a one-off model benchmark use
`python native/tools/evaluate_policy.py fixed-holdout.json learner/manifest.json fresh-eval --learner-side 1 --rollout-binary PATH`.
This makes both gameplay and training use the identical simulation and
outcome implementation, not a Python training-only mock.

Add `--collect-only` to the round command on a model-only worker to stop
after publishing `rollout-bundle.json`. Transfer the receipt and its listed
capture and journal files together, preserving relative paths. Use the same
manifest bytes, checkpoint and learner slot on each worker and learner.
The learner verifies those inputs and the transferred file digests before
processing trajectories. Repeat `--rollout-bundle` to combine worker bundles:

```text
python native/tools/train_policy_capture.py manifest.json checkpoint.pt trainer.yaml learner-out --rollout-bundle incoming/rollout-bundle.json
```

To queue this round in Experiment Hub, register a separate `bees_native`
project and expose `createNativeBeesAdapter` from the worker's trusted
local adapter map under that ID. Configure absolute `pythonPath`,
`rolloutBinary`, `runConfig`, `trainerConfig`, `checkpoint` and
`artifactRoot` paths, plus `learnerSlot` for a mixed manifest.
The job's frozen parameters are `config_sha256` (the adapter's
exported digest) and a nonnegative integer `seed_offset`.
To queue an update from transferred captures, use a template with
`run_id`, `python`, `model_manifest`, and `rollout_bundles`, a list of
`{path, sha256}` receipt records, in place of live Levels. These jobs use
`seed_offset: 0` and require only the learner runtime. Bundle paths are
relative to the template or absolute. The job verifies the approved
receipt digests and publishes the same checkpoint completion record as
a local rollout round.

Register `bees_native_collect` with `createNativeBeesAdapter` and
`collectOnly: true` on collection hosts. Use an independent job with
the collector's own configuration digest and seed offset. Its output is
`<artifactRoot>/<job_id>/rollout-bundle.json` and the files it lists.
Collection progress counts policy rows. The bundle can feed a separate
`bees_native` learner job after transfer and receipt approval.
Set the collector's optional `bundleInbox` to an existing shared
directory to deliver bundles automatically. Each bundle becomes visible at
`<bundleInbox>/<job_id>/rollout-bundle.json` after its files are copied and
verified. Use that receipt path and digest in the learner job. The
collector reports copy duration and bytes delivered.

To reuse one learner installation for successive bundle jobs, set
`bundleInbox` on the learner adapter and use `"rollout_bundles": []`
in its template. Each job supplies `rollout_bundles` as a list of
`{job_id, sha256}` records in its saved configuration, along with the
configuration digest and zero seed offset. The adapter resolves each
collector job ID inside the configured inbox. The learner verifies the
approved receipt and its checkpoint, manifest, and capture digests.

Completed learner jobs report capture processing time, optimizer throughput,
and training combat outcomes to Experiment Hub. Faction totals cover the
whole batch. Learner and opponent totals cover episodes with only one
learner side. Compare these as training observations, since each batch
can use different opponents, seats, and scenarios.
The adapter reports completed-round metrics from the receipt and uses
the Hub's process-group stop. Each job runs one CPU update. A checkpoint
pipeline keeps the approved configuration digest and uses each predecessor's
verified checkpoint and manifest on the same worker. Capacity must be released
before the successor can start.

Completed worlds can be recycled up to `episodes_per_world` times through
`NativeHostRuntime::reset_world`, with fresh monotonic squad lifetimes and
per-episode deterministic seeds. Each replay uses the exact initial exported
scene bytes cached once per canonical source file at run startup, not
a newly randomized Unity scene or a training-only variant. Multiple arenas
may share the same immutable template, but each arena has independent mutable
state and duplicate source Squad ItemIds are reassigned from the verified
Stage-wide allocator. The global `max_rounds` budget bounds the run, and
unfinished episodes are explicitly canceled with `episode_aborted` rather
than awarded invented terminal outcomes. The event
`payload_debug` is **diagnostic text**, not an optimizer or training-data
wire format. This harness deliberately does not connect to live HiveMind
WebSocket gameplay or provide PPO/MA-POCA updates, checkpoints, graphical
rendering, full parity or production durability of all app-side effects.
Do not use its partial trajectories as valid learner data. Native
Windows/Linux execution and throughput are not yet verified.

### Resident policy updates

`ResidentPolicyProcess::reload_manifest(path)` updates the real policy
weights **between complete inference calls**, without restarting a native
Level or respawning the Python worker. Version 2 of the binary worker
protocol accepts one explicit `BMOD` manifest-load request, returns
`MACK` only after SHA-256 verification and successful loading of ALL
model slots, and rejects incompatible signatures or slot sets with
`MNOK`. The startup handshake returns the exact source manifest digest;
reload requests carry the expected manifest SHA-256, which is checked
**before** loading weights, and successful receipts echo that digest.
The runner emits both the manifest digest and process-local policy
generation for every model transition. A rejected update keeps the existing policy live; a malformed
or incomplete protocol response poisons the worker and requires explicit
restart. Reloads are **not** triggered by filesystem polling: the caller
explicitly requests them or configures the headless runner's
`model_updates` schedule. The caller must retain model artifact hashes,
run/episode identities and policy generation for scientific attribution. The initial model
generation is zero and each accepted replacement increments it. The
status interval reports the last validated generation and exact
authenticated MA-POCA actor rows. Its `vision_step_work` is a reset-safe
delta of successful fixed-step HiveMind vision checks across all worlds;
the final `vision_completed_step_totals` persists across episode resets.
Neither includes tick-zero source-scene discovery; the separate
`vision_current_episodes` gauge includes those observations but resets
with each new episode. This is not yet a native PPO learner;
the inference-only TorchScript/ONNX model manifest does not provide
action log probabilities or a group critic. Loading a replacement model
can temporarily require space for both the old and new weights.

## Ordinary manual weapon control

Imported `NativeAuthoredShip` owns its real turret slots and cease-fire state;
`NativeAuthoredPolicy` supplies only an actual agent frame/movement binding.
Ordinary game ships retain mounts without becoming policy agents. The historical
schema20 `policy_cease_fire` field already records Ship.IsCeaseFire for every ship.

`NativeHostRuntime::player_fire_squads` accepts world/revision, selected squad
lifetimes and an optional point. A point sets continuous manual fire; None releases
it without resetting targeting cadence or ending the current squad command.
Hold J to fire toward the cursor with the ships selected at key-down.
Releasing J, pressing X, or switching focus releases those weapons. T then
left-click sets a fixed firing point and X releases it for the current selection.
Permissions, pooled identities and policy ownership are preflighted; duplicate
squads execute once. Ordinary Single, DualCannon, BeamCannon, LaserBuilder and
FullShipTurret use the same mounted scheduler. Game LaserBuilder charges directly
from manual aim and cancels its clip on release; the flagship pauses/resumes its
clip while unaligned and rotates its true hull/all attached mounts only when
stopped. Moving flagship aim does not steer the ship. Its source targeting timer
can deactivate the animation; no substituted cooldown is introduced.

`CombatWorld::weapon_charge` returns NativeWeaponCharge (elapsed_seconds,
event_seconds, paused), replacing the policy-only tuple getter. Selected ships
show world-owned charge progress, blue while advancing and orange while paused.
These are simulation-clock phases using the authored 0.8s and 2.75s Fire events;
actual Unity render-frame timing and physical T/X interaction remain unqualified.

Manual cooldown uses the source game targeting passes, including missed unaligned
opportunities; it does not inherit RL readiness latching. The shared scheduler,
projectile allocator, geometry, beam lifecycle and damage path execute every shot.
GameWeaponFired is separate from PolicyWeaponFired, and manual shots do not enter
policy root-outcome tracking. The Level resolves current command attribution only
when a game shot launches, preserving its ID for the projectile's remaining life.
Schema23 ordinary weapons now select and fire through this same mounted scheduler.
Game firing statistics/combat timers and full-game visual/weapon parity remain incomplete.

The same runtime now supports `NativeSocketWorker` and `poll_network`: bounded
wire queues and a dedicated I/O thread keep DNS/TLS/socket waits off the gameplay
thread. Request preparation validates the one durable connection's ownership;
only its original checkpointed StoreCommands payloads enter the wire queue.
One host event is returned at a time, including the request hash; unrelated
server features retain their exact unhandled bytes. Caller-owned targeting and
ban application are not silently consumed. Retired strategy/targeting replies
already queue their explicit discard in the durable connection before returning;
callers must not submit those reservation IDs again. A failed discard checkpoint
returns `UnsettledReservations` with the original IDs and persistence cause.

Optional run-config `hivemind` enables this path in both ordinary `policy_rollout`
and `--view`: supply `endpoint`, `user_id`, `version`, optional `auth_ticket_env`
(environment variable name, never ticket contents), optional `reconnect_game_id`,
`allow_insecure_loopback` (default false), and `shutdown_flush_seconds` (default5).
The runner sets up all configured Levels serially on one server Game, polls before
view pacing/input, submits pending outcomes, and reports socket/queue measurements.
Set `issue_source_commands` to enable the source-timed targeting and strategy
cycle for authored HiveMind squads. Schema-27 exports allow player, HiveMind,
neural and controller-free squads in the same Level; simultaneous player and
HiveMind control remains invalid. The native quarter-second pulse retains
fractional intervals across fixed ticks, without issuing duplicate requests
after delayed ticks. Unity's Update-based timer execution order still needs
live parity qualification. In headless mode, simulation windows stop at
the next command pulse. Unowned feature replies fail explicitly. Shutdown drains
outstanding replies within the configured budget and reports WebSocket close
confirmation separately. Unacknowledged durable outcomes stay in the checkpoint. Nonterminal server failures retain the same payload/hash; the
worker's explicit `retry_store(hash)` admits a retry without inventing a per-frame
resend loop. A new worker replays pending requests after setup; terminal409 batches
stay in reconciliation. Production uses certificate-verified WSS and source setup
authentication; plaintext requires explicit loopback-only opt-in.

Source first-sighting strategic TSV uses the actual target value and canonical
squad/MotherSquad command, independently of PPO shaping. Structured sighting and
Fire Barge secondary credit feed the same episode-owned command ledger. Episode
finalization durably prepares the existing StoreCommands batch and checkpoints its
retry payload; queued outcomes still require real server acknowledgement.
Schema2 journal identity, append position and prefix checksum enter the same
connection checkpoint as the retry request and survive acknowledgement. The
optional run-config `recover_notifications` list replays stopped journals into the
original checkpoint before starting the new model/world. Standalone recovery is:

```sh
cargo run --manifest-path native/Cargo.toml --offline -p bees-host \
  --example recover_outcomes -- checkpoint.json journal.jsonl
```

Both paths require the original existing checkpoint and exclusive file ownership.
Replay ignores a torn final line, rejects altered accepted prefixes or invalid
outcome rows, and never requeues already imported batches. It recovers completed
outcomes, not an interrupted world. Incoming schema1 journals can instead use
`recover_outcome_journals: [{"run_id": "original-run", "path": "old.jsonl"}]`.
Their run must already be registered in the original connection checkpoint;
the saved per-world acknowledgement frontier is retained. Unregistered runs
are rejected. Both readers require authoritative terminal boundaries and use
the same retry ledger. New journals remain schema2. See HANDOFF.md for scope.

New schema-28 Unity exports preserve the original `CarrierShip.Carrier`
relationship for ordinary as well as neural Drone children. The combat
world installs links after all ships are spawned and reassigns them, along
with Striker links, at the actual Carrier-death boundary. Older exports
retain their prior policy-only Carrier metadata and cannot reconstruct
ordinary Drone links that were never captured.

## Unity scene import (schema 25)

Schema25 additionally exports source `targeting_context` and each ship's real
`combat_activity` timer. Targeting replies select and install an enemy using the
shared 40-way matchup selector, ordered learned sightings and authored metrics.
Commands capture the installed reservation and actual enemy; final episodes
aggregate strategic TSV for selections used against an enemy and discard unused
reservations. Retreat eligibility is independent of shooting credit. These fields
are required for schema25; older scenes cannot invent missing source state.

Schema23 captures Time.frameCount, each actual Ship's ranking inputs and shared
FleetShip reference alias. Ordinary mounts use all40 shooting strategies, preferred
commanded enemy squads, source targeting passes, readiness, alignment, cease-fire,
and outgoing-damage reservations. Policy mounts keep explicit policy control;
manual point fire takes priority and releases back to automatic selection.
DamageDone tracks actual TSV loss with source int32 arithmetic; LastKilled belongs
to the physical killer. The common native fixed clock advances captured frame
history; exact Unity render-frame ordering remains unqualified.

Only target IDs persist per mount; ranking and optional collider-distance scratch
are reused across the world. Stable caches consume no further sorting/RNG work.
Status reports target queries, queue builds, distance queries and actual shots.
Scout prefab exports include genuine letter/front/firepower inputs; the shared
spawn transaction installs newborn geometry/history before range discovery,
sharing current parent fleet damage while resetting the newborn kill clock.
Missing schema23 clock/rank/prefab inputs are rejected. Schemas20–22 retain their
previous manual/policy behavior without invented automatic-targeting data.
The source-authored Level now supplies live Aggressive/Circle/Swipe/InAndOut
snapshots from the canonical roster and mounted weapon eligibility. Command
callbacks borrow the mutable physical world because querying bounds can latch
state. Exact enemy lifetimes travel through activation and every timer poll;
retired targets never resolve to a newer squad with the same numeric ID.
Ordinary turrets, Beam Cannons, and Laser Builders can fall back to nearby
collision asteroids. They use the ship's ordered proximity contacts and wait
for the asteroid to enter the map. Some BombingRun/Charge adapters remain
incomplete.
Exports also capture actual `source_sight`: Scouting uses Ship.Sight, whereas
HiveMind vision substitutes weapon range when Sight is zero. Older captures
without this field cannot supply Scouting context.

**Bees > Native > Export Selected Level Physical Scene** captures a
source-authored initial Unity Level, not a resumable match checkpoint. Schema 21
adds the actual turret child range circle, offset, collision layer and enabled
state. Schema 20 remains usable for manual/policy fire; range queries reject
missing geometry rather than deriving it from nominal weapon range.

Authored range triggers now maintain ordered enemy entry/exit history after
shared physics, with revisions for target-cache invalidation. Continuing contacts
keep their order; simultaneous new contacts use native entity creation order.
Owned projectiles that previously overlapped their range trigger end on exit,
including split children, through the existing reservation/beam/root cleanup.
Shooter death preserves surviving shots; rocket/fire-tank explosions are excluded.
Nominal projectile-distance expiry still operates independently. Host status counts
grid rebuilds, candidates, ship/projectile hull checks, entries/exits and ended shots.
For MapObject visibility, `weapon_range_map_object_candidates` counts obstacle-grid
candidates (including non-MapObjects), `weapon_range_map_object_exact_tests`
counts actual primary-collider checks on previously unseen MapObjects, and
`weapon_range_map_object_grid_rebuilds` reports whether the physics grid
had to be rebound. The same measurements apply in rendered and headless runs.

Schema 22 additionally records each ship's existing bounds latch and exact
front-of-ship aim offset, plus each turret's front/center aiming choice. Shared
NativeLevelGeometry owns actual bounds/HasObstacles. Movement and
is_weapon_ship_target_valid use the same lazily acquired, monotonic body latch;
weapon_target_point implements source range/hull/inside-hull fallback. Legacy
20/21 scenes still run their previous supported mechanics, but missing target
geometry is an explicit error for these new target queries. Newly spawned units
start with a fresh false latch; front aiming needs their authored offset.

In the client, B toggles selected weapons' range/obstruction inspection. Blue
lines reach overlapping enemy hulls with no primary obstacle in the way; orange
lines are obstructed. Yellow crosses show source aim points, distinct from the
obstruction lines. The title counts queries, contacts, obstructions, aim points
and missing source data, plus current automatic targets borrowed from the actual
mounted controller. Inspection is disabled by default and adds no headless query work.

The scene captures the active self-play episode, both team-specific
movement settings and registered Unity Agent instance group membership,
including its exact currently bound ship (if any). Schemas before 20 require
a fresh export to supply the additional authored collision and movement data.
It records original ship/weapon, squad, obstacle, mining and destructible
MapObject identities and live collider geometry, plus real policy
controller/frame/capability inputs, episode starting TSV, discovery
baselines, navigation frame and Stage damage settings. Unsupported
geometry, missing source identity and partial active combat state fail
closed rather than generating plausible replacement values.

The scene additionally records actual `Ship.SizeClass`, configured ship and
Beehive pixel sizes, faction IDs, and active Beehive HealCollider / WarpGate
WarpCollider geometry in the owning ship's body frame. Boxes, single-path
polygons and isotropically transformed circles use one exporter shared with
MapObjects. Older scene exports must be re-exported; missing inputs are not
estimated from health, hull radius or old capability-observation bits.

Schema 18 also carries the actual turning radius, sprite half-extents and
`Level.ActivateCollisionAsteroids`. The builder installs shared game movement
profiles for all ships (including stationary squad members). Before each fixed
step, queued navigation uses live world colliders and the Level's reusable search
workspace; quiet steps do no raster/search work. Completions retain ship/request
lifecycle validation. Current-episode job totals appear in host status gauges.
Active non-policy routes are rejected: a target position alone cannot restore
their waypoint, retry and command history. Export a fresh scene.

Schema 19 adds exact squad user-control/input/lock permissions, stored formation
offsets, path clearances and Level.HasObstacles. Survivor offsets update after
casualties through the shared Level rules. The fresh-scene exporter rejects
existing commands and scripted queues; this format does not restore that history.
Fresh scripted plans in the native run configuration are separate authored
inputs, not replay of the rejected live Unity queue state.

Schema 20 adds the loaded command timing/distance settings and each squad's
actual chosen shooting strategy. `NativeHostRuntime::player_command` accepts
chosen Guard, Patrol, Mining, Heal and FullRetreat actions, scoped to the current
world/episode and a live controllable squad. Movement and support commands share
one permission/membership preflight; pending AI requests retire before activation.
Source Hold cancels only an active Aggressive chase; pressing C in the window
leaves other commands and pending requests unchanged. Cease Fire and Attack on
Sight change the actual mounted-weapon flags without superseding commands.
The canonical director handles replacement, unavailable targets and settlement.
`Attack { target }` now accepts a live enemy lifetime for ordinary ranged squads,
preflights the real Aggressive snapshot, and uses the same local command director.
In the window, right-clicking an enemy hull issues Attack; other right-clicks
issue movement. Friendly/stale targets are rejected. All-bomber and all-Barge
player attacks use the same authored BombingRun/Charge adapters as HiveMind
strategies; missing special-weapon configuration fails explicitly.
G/P/M/H/R arm Guard/Patrol/Mining/Heal/retreat;
left-click chooses a target, or left-drag supplies the Patrol rectangle.
Backspace or right-click cancels targeting without issuing a move. Commands
preserve selected squad order, deduplicate lifetimes and skip unavailable owners.
Heal uses all Beehives in the clicked squad in source member order. Non-miners
move to the clicked asteroid through ordinary movement; all-WarpGate squads skip
retreat. The host returns a distinct Move outcome for that source fallback.
Selected ships display their canonical installed movement endpoint.

The shared scene builder installs every ship's original-health collision
profile and support zones, then binds real policy mining/healing/warp
eligibility. Readiness comes from the world-owned contact/cooldown state.
The source eligibility bits are checked against the exported faction, type
and size inputs. New ship hull geometry is ready at tick zero, so initial
observations and masks do not require an artificial warm-up physics step.
Signed FleetShip identities are preserved: negative training/campaign/minion
IDs remain transient; positive IDs alone do not replace the separate
`persistent_fleet` flag used for reward/economic accounting.

Schema 17 connects all five supported ship specials to the same scene builder:
actual bomb/charge power, optional Striker carrier relation and Scout Beacon
prefab/Create/Setup inputs. Forward carrier references are configured only after
all ships exist. Standalone Strikers are represented without an invented Carrier;
their observation parent follows the world's live carrier-death reassignment.
The exporter rejects consumed bombs, charges or Scout cooldown/resource history:
this remains an initial scene, not a resumable checkpoint.

Beacon templates retain real source durability, TSV, motion, size class, sight,
registration and optional side-population cap. Both game and policy Scouts spawn
through CombatWorld. The Level registers the new Beacon's transient fleet value,
perception and vision before vision/reward/observation consumers run; the ordinary
event processor registers its actual minion Squad. Beacon hulls and original-health
collision profiles exist immediately, and their zero setup rotation matches
`Pool.CreatePooledBeacon` / `Ship.Setup`. No model route is fabricated for minions.
Hosts providing custom Level metadata must implement `register_scout_beacons`
when enabling Scouts; missing spawn data fails the Level step explicitly.

Read through `NativePhysicalScene::read`; launch actual policy-only
Levels with `NativeSceneAssets::build_imported_policy_runtime`.
The host supplies loaded learner/opponent model slots, an authentic
minion-lifetime allocator, and a durable event sink. It runs all imported
Levels through the same `CombatWorld`, game rules and batched inference
interface. Each Level keeps its own actual navigation frame, observation
memory and asteroid spawn map geometry; only immutable Stage assets and
model weights are shared. Mixing physics fixed-step durations or using snapshots from a
different Stage than the loaded asteroid palette is rejected.

This still does not restore prior projectiles, learned discovery or
command/reward history. Full native game presentation, optimizer and
distributed learner remain incomplete. Native Windows/Linux runtime
qualification has not been performed.

## Non-negotiable boundaries

- Exactly one authoritative set of gameplay rules must power both the rendered
  game and every headless/training/evaluation world. Do not create a simplified
  training ruleset.
- Gameplay state, clock, RNG, and entity ownership are per-world, never process
  globals. Keep presentation, server I/O and ML libraries outside `bees-sim`.
- Optimize the measured bottleneck. Do not replace mature native inference or
  physics libraries merely to reduce the dependency count.
- A failed update must not silently continue from a partially mutated world.
- Preserve existing user data, Hive Mind outcomes, policy ABI, scenarios,
  curriculum, metrics, deployment, authentication and experiment semantics
  until a deliberate compatibility migration is established.
- Linux, Windows and macOS are required targets for both the game and headless
  workers. Native development must work without the Unity editor.

## Native Level and inference integration (development status)

An ordinary game-only Level may use `bees_gameplay::inference::NoPolicyInference`
with `NativeSceneAssets::build_runtime` to run the identical fixed-step
CombatWorld and command lifecycle **without starting a neural-model worker**.
The batch driver skips model execution when no policy agents are due; if a
policy agent actually requires an action, the no-model backend fails instead
of generating fake actions. This does not itself provide a graphical game.

`bees-gameplay::level_rules::NativeLevelRules` is the current canonical
gameplay-to-simulator adapter. A `NativeLevelState` owns the real
`CombatWorld`, one `NativeLevelEventProcessor`, and Level-supplied
persistent FleetShip metadata and minion SquadLifetime allocation.
`NativeLevelRewardMetadata` supplies actual fleet values; the separate
`NativeLevelCommandContext` supplies fresh, Level-order squad snapshots
and authored navigation when live Hive Mind commands need scaled timer
callbacks. Never construct these inputs from guessed hull sizes.

For each native Level episode, register real squad membership before
stepping. Each successful fixed step runs one policy/combat transaction,
reconciles ordered ship deaths and Scout minions, computes hit/mining/shot
rewards and termination, then advances any surviving timed commands.
The world remains failed on partial event/metadata errors; no sample
may be exported from a failed step. A native Beehive healing capability
now accepts the actual Beehive child HealCollider and authored ship-size
eligibility; a touching eligible Bee can restore up to 50 health per
successful action with a one-second cooldown. That action emits its
real TSV improvement through the same episode shaping budget. Policy and
game-command healing now share the physical health/TSV mutation and
capability event. Four-slot Beehive reservations are globally owned by
CombatWorld, released on ship/Beehive retirement and queried through the
authored healing-zone index. The game-command entry
`heal_reserved_command_ship` enforces reservation ownership. HiveMind
Heal now selects live same-side Beehives in source distance order, sorts
damaged ships by the original (not training-adjusted maximum) health,
reserves shared slots, moves each waiting ship to its assigned hive,
starts 1-second healing on exact authored HealCollider contact, and
reassigns waiting ships when slots open. Command completion, timeout,
replacement and squad retirement release their reservations. The Level
adapter **must** call `configure_game_ship_original_health` with each
ship's true `Ship.OriginalHealth` before Heal is requested; missing
metadata fails command activation rather than guessing from MaxHealth.
Render/Level integration and native runtime qualification remain pending. WarpGate
returns now require the real WarpGate child collider supplied through
`configure_warp_gate_zone` and a living non-WarpGate Human policy
controller registered with `configure_policy_warp` using the authored
HumanSide ID. A successful overlapping return emits `ShipWarped` before
`ShipDied`, credits preserved live ShipVitals TSV to the same bounded
shaping stream, and lets the separate economic ledger retain mined cargo.
Policy masks reject warp actions without an authored active gate contact;
the rendered Level still owns any WarpGate sound/presentation.
Native Factory and CarpenterBee policy mining uses the actual
MiningAsteroid collider, its authored health, a five-unit extraction rate
and a five-second cooldown. Depleted asteroids retire from the shared
physics/discovery registry, with an event for the Level's presentation and
mining-command lifecycle. Before tick rewards are processed, the Level
must implement `NativeLevelRewardMetadata::credit_mined_minerals` to
update its persistent FleetShip value. Missing or inconsistent metadata
fails the Level step rather than crediting fictitious minerals. Mining
contributes to economic accounting, not an additional immediate tactical
capability reward. The same world-owned extraction routine can
distribute a five-mineral-per-ship command yield with the exact integer
remainder order, and indexed nearest-target/contact reads expose the live
asteroids. The native HiveMind Mining command now uses that same extraction
routine. It selects the nearest live asteroid, samples a seeded approach
point from the authored collider bounds, registers miners on real contact,
uses three-second movement and five-second mining timers, stops moving
five seconds after all miners arrive, and uses the source 600-second
HiveMind timeout. Actual mined minerals are preserved in the finished
command's TSV and in fleet economic accounting. Mining events created
after the combat reward pass are persisted and queued through the same
Level outbox; no separate mining simulation or tactical double-credit.
Cumulative mining workload counters require no per-step logging.
The rendered fleet/command adapter and physical Windows/Linux
qualification still require integration.

HiveMind Scouting now uses source five-second movement polls, the
authoritative squad sprite-extents center, ten-second Scout beacon polls,
a 300-second timeout, and five-second completion after first verified
side-wide enemy-ship discovery. The owning Level must supply
`NativeScoutingContext` with actual source `Ship.Sight` and
`ConfigData.Configuration.HumanSide`, configure each game Scout's
authored Beacon via `configure_game_scout`, and call
the full verified-vision path with the actual observer, target TSV and reward
squad lifecycle (including a Beacon's MotherSquad). Game Scouts retain Beacon charges and
cooldowns when commands change; both game and RL Scouts use the same
world-owned physical Beacon spawn. `ScoutBeaconDropped` is durably
published after immediate native minion-squad registration using the
same `NativeSquadRoster.register_scout_beacon` path as policy spawns.
The graphical Level must still construct the rendered minion squad from
that change before acknowledging it; runtime qualification remains pending.
Command TSV vision credit must come from the
actual Level observer/outcome, not from guessed sight-range polls.

`NativeGroupRewardDelivery` is an optional per-episode MA-POCA delivery
adapter. The runner registers participating agents, consumes side-wide
immediate and per-step group events once, sends the separate ELO marker
as transport-only metadata (not PPO reward), then ends both participating
side groups on terminal completion. `pending_notifications()` retains
sparse, tick-stamped rewards, group events, completed commands, squad
changes, and `Gameplay(CombatEvent)` capability outcomes across many
fixed steps. Only mining, depletion, Beehive healing, Scout Beacon spawns and
WarpGate returns are forwarded through this gameplay channel;
high-volume shot events
are not duplicated. The Level adapter must apply depletion cleanup,
healing presentation and warp sounds before acknowledging those events;
it must not credit capability rewards twice. The host durably consumes
and `acknowledge_notifications` only for the delivered prefix. Drain promptly
after `record_verified_discovery` to preserve Unity's immediate timing.
Do **not** separately deliver an event returned by another path.

The *connection*, not each Level, owns `HiveMindSession`. After parallel
rollout windows, inspect the persistent `pending_session_retirements`
outbox on each world and call `flush_retirements_to_connection` through
`Simulation::world_mut`. This prevents squad deaths on earlier ticks
from losing their pending-request invalidations. Pending OutcomeIds
still require ordinary persistent StoreCommands settlement. Before
episode reset, use `reset_level_after_delivery` to reject a discarded
notification, unflushed retirement or unresolved active command. Normal
terminal episodes finalize surviving HiveMind commands and queue the
remaining squad lifetimes for shared-session retirement before emitting
the final episode notification; this never fabricates physical ship deaths.
For a failed world, call `abort_failed_level` before reset: it publishes
`AbortedCommand` notifications carrying the exact unresolved primary and
shooting reservations for explicit discard/reconciliation, not TSV credit,
and queues all surviving session lifetimes. Persist/acknowledge those
notifications and flush the connection retirements before resetting.
The same `cancel_level` boundary deliberately stops a live episode;
both paths emit one `EpisodeAborted` marker even with no active commands.
The learner must reject the partial PPO trajectory on that marker, not
treat the canceled episode as a normal terminal outcome. A live world
with unretired squad lifetimes cannot be reset just because it has no
active command: cancel it first and flush the shared session.
Normal terminal episodes are reported as completed, not failed steps.

`NativeLevelInferenceBatch` shares the full v26
`PolicyPerceptionSnapshot` encoder and live CombatWorld action masks;
every model output must match world ID, episode revision and tick.
`NativeWorldPerceptionAssembler` reuses the world's true self/parent,
allied and VisionCache projections, with Level-only weapon, map and
economic values required from the caller. `step_batched_levels`
combines multiple world observations into one validated model call.
`NativePolicyInference` is the backend contract, not an implemented
neural network. `NativeLevelBatchDriver` now owns per-world v26 observation
assemblers, genuine batched model inference/step dispatch and guarded episode
reset, and routes BeesServer strategy replies through the shared
`HiveMindSession` by exact source SquadLifetime. Retired replies return
explicit StoreCommands discards; accepted targeting selections are installed
in their authentic Level and retained by its episode credit owner.
`deliver_all_level_notifications` acknowledges only
the durable, source-ordered prefix accepted by the user's output sink.
The rendered game and headless worker must provide the SAME
`NativeLevelCommandContext`, `NativeLevelObservationContext` and
`NativeLevelActivationContext` game-derived values; no alternative
training-only simulation is created. After any MemberLost event, the Level
updates source Ship.OffsetFromCenter and composition bans using the
authoritative sprite catalog, and in-flight command member snapshots
rebase without restarting timers or server reservations.

A native client or worker initializes a `Simulation<NativeLevelState,
NativeLevelRules>`, registers its worlds with
`NativeLevelBatchDriver::from_simulation`, then calls
`run_window` with a real `NativePolicyInference` backend, the one
connection-owned `NativeHiveMindConnection` (which owns the shared
`HiveMindSession` and StoreCommands retry ledger), and its durable
`NativeLevelNotificationSink`. The explicit delivery interval can be
1 for rendered gameplay or larger for bounded headless windows. Incoming
strategy/targeting replies use `receive_strategy_response` and
`receive_targeting_response` to route by the original Squad lifetime;
the latter returns the installed selection's actual enemy to its caller.
On a failed step or intentional stop, call
`stop_world_and_deliver` with the proper failed/normal stop kind,
then `reset_world_after_delivery` only after every notification and
connection retirement has been handled. No method retries an ambiguous
partial world update, fabricates a model action, or commits unearned
training outcomes.

`NativeLevelInferenceBatch::poca_dimension_activity`
exports the source PPO's 22 activity weights from the *same* validated
observations, masks and selected actions, requiring live POCA groupmate
counts. `poca_normalize_advantages` separately normalizes genuine
trainer-computed advantages using inverse live group-size weights; it does
not construct them from rewards or actions. Its returned moments and
effective sample weight support learner diagnostics. Native code does not
generate old log-probabilities, policy versions or centralized group-critic
estimates; those must come from the real trainer/model. The native `bees play`
client and campaign picker can run development battles using the same
world, commands and inference interfaces as headless mode. They are **not
yet a complete Unity game replacement or a distributed RL training
replacement**. Remaining authored gameplay and presentation coverage,
GPU/model backend qualification, policy optimization/checkpoints, and
cross-engine/Windows/Linux parity still need work and measured validation.

The OS host now includes a **blocking, certificate-verified WSS client**
(`bees-host::socket::NativeHiveMindSocket`) for the production
`game` WebSocket subprotocol. It requires an authentic Steam
`AuthTicket` in `setup-level`/`reconnect-level` and uses the single
connection's durably committed request-hash allocator. One socket can
register multiple Levels against the same server Game. Only a explicitly
opted-in **loopback** `ws://` endpoint is permitted without TLS for
development; no insecure TLS certificate bypass is supported. The socket
validates setup acknowledgements, authenticates before issuing strategy
or StoreCommands requests, checks current request ownership, and refuses
to send a StoreCommands payload different from the saved retry ledger.
Its read API returns every unrelated server frame for the
`NativeHostRuntime::receive_frame` and remaining feature owners.
After reconnect and setup ACK, call
`NativeHiveMindSocket::replay_pending_stores` to send exactly the durable
pending original StoreCommands requests (not 409 reconciliations). The
socket exposes small cumulative counts of frames/bytes, setup successes
and transport/protocol errors, suitable for sampling between rollout
windows without expensive per-frame traces. Incoming frames are bounded
to the deployed server's 8 MiB limit and redirects are not followed,
preventing WSS downgrade.

The rendered host must run its blocking socket I/O on a separate
network thread; only the gameplay/Level driver runs in the game loop.
On disconnection, call `DurableHiveMindConnection::retire_socket`,
reconnect/authenticate, then inspect pending StoreCommands for safe
original-hash retries. Connection transport does not replace server
outcome persistence or claim a completed gameplay runner.

CombatHit's optional `fire_barge_killer_credit` preserves the separate source
chain-reaction command reward: the killer's command captured at Barge death,
with impact-time fallback only when that captured outcome was zero. It carries
positive physical TSV loss alongside the original friendly-fire penalty and
defender attribution, through the same durable notification journal. The native
command-credit ledger accrues these and ordinary hit/sighting/capability credits
until a trustworthy episode boundary, then journals the prepared final batch.
The durable connection checkpoints the exact StoreCommands payload before send
and retains pending hashes or stale 409 reservations for recovery. This closes
the game-owned accrual and transport-settlement path; complete Unity gameplay,
campaign persistence and production service parity remain open work.

## Hive Mind / server migration boundary

The native workspace now also contains `bees-hivemind`, a separate,
network-independent protocol and outcome-ownership crate. It preserves the
deployed `get-matchup-strategy`, `get-strategy` and
`store-commands` JSON fields, server command IDs **1–15**, shooting
IDs **1–40** and distinct targeting IDs **1–40**, exact 53-bit request
hashes, and unsigned matchup identities. Request hashes are allocated once by the client
transport for **all** message types. The transport-neutral
`NativeHiveMindConnection` now owns Unity-compatible 53-bit hash
allocation, the single shared `HiveMindSession`, and the existing
`PendingStoreCommands` retry/409-reconciliation ledger. Its
`NativeConnectionCheckpoint` contains only durable retry ownership and
the monotonic allocator (not socket credentials or transient Level
lifetimes). Persist a checkpoint before transmitting a newly created
request, and after acknowledging/reconciling a stored outcome; otherwise
a process crash can cause replay or Hash reuse. The actual WebSocket and authentication remain client work.

The connection checkpoint now initializes its 21-bit client request-hash
prefix from operating-system cryptographic entropy on first creation.
Subsequent launches restore precisely the persisted prefix and counter;
no application or shell script must invent a shared static prefix.

For production-style file-backed clients, use
`bees-host::durable_connection::DurableHiveMindConnection`: it wraps the
shared session and checkpoint with a fail-closed send boundary. Request
hashes, strategy/targeting requests and StoreCommands batches are returned
to the socket owner only after checkpoint persistence succeeds. Server
StoreCommands acknowledgements and 409 reconciliation changes are also
checkpointed. After a write failure the instance stops issuing requests
until restored, rather than returning an unsafe sendable payload. Pending
StoreCommands hashes and terminal 409 reconciliation hashes are exposed
without duplicating the retry ledger, enabling deterministic reconnect
scans. The adapter assumes exclusive ownership of the checkpoint path.

The native host adapter `bees-host::checkpoint_file` provides optional,
cross-platform, file-backed persistence for this exact connection checkpoint:
it streams JSON to a unique same-directory temporary file, flushes and syncs
the file, replaces the checkpoint atomically, and syncs the directory on Unix.
Call `ConnectionCheckpointFile::persist` before transmitting any newly
allocated request and after a StoreCommands acknowledgement or reconciliation.
`load` fails closed on corrupt or incompatible state rather than silently
resetting request IDs. The host must ensure a **single writer** per checkpoint
path; the adapter does not implement network delivery, authentication, locking,
or a durable Level-notification sink. On Windows, replacement is atomic when
the filesystem permits it, but the standard library does not expose a portable
parent-directory sync; sudden-power-loss persistence must be qualified on the
actual filesystem.


Multiple Levels may share one WebSocket
and one server Hive Mind Game. Each strategy request captures both the requesting Squad lifetime and
its original targeted enemy lifetime, so a late response cannot adopt
a replacement pooled squad with the same ItemId. Target-dependent
commands reject that stale lifetime and preserve their returned
OutcomeIds for explicit discard; no new server wire field is needed.

For completed commands, the game must settle every issued primary/shooting
OutcomeId, independently decide whether a targeting reservation earned TSV,
and persist a StoreCommands submission before sending it. Native
`PendingStoreCommands` holds submissions until the authoritative server
responds. Status 200 acknowledges durable commit. A status-409 response
with `StaleOutcomeIds` is **partially committed** in the deployed server:
valid siblings have been written, so the native ledger retires that batch
but persists the unresolved stale IDs in a separate reconciliation record
rather than retrying already-committed outcomes. Only explicit reconciliation
retires that record. Other failures retain their pending submission. Transport authentication, reconnection, durable
client retry storage, the native squad-command executor, and the server-side
learning/persistence implementation remain separate work. **The existing
BeesServer production behavior has not been replaced in this increment.**

## Game command integration

`bees-gameplay` connects validated `bees-hivemind` selections to the
`bees-sim` combat world's single native movement implementation. It
preserves the server's learned strategy ID separately from the executable
Unity command (e.g., Aggressive/Circle/Swipe/In-and-Out become BombingRun
for bomber-only squads or Charge for barge-only squads). Ordinary squad
Move and Stop use authored ship offsets, 20-step formation compression,
nearest walkable-center fallback and each ship's shared A* path queue.

The source-matched movement phases of HiveMind **Hold**, **Random**,
**Patrol**, **Retreat**, **Closest Friendly**, and **Guard** are now wired.
**CircleSquad** now shares the same director and canonical movement engine:
the Unity initial three-second immediate poll, tracked approach, quarter-second
circling after contact and authored angle/destination-spacing rules are ported.
Its Level adapter must implement `NativeLevelCommandContext::circle_command_snapshot`
with actual squad bounds centers, MaxRange and the exact
`Ship.IsShipWithinRange` / per-weapon target-validity result. The default
deliberately fails the episode rather than treating center distance as weapon
eligibility. Unity's `Weapon.IsShipValidTarget` specifically checks the
RangeCollider-maintained `ShipsWithinRange` contacts and line of fire
(Physics2D.Linecast to the enemy collider's closest point), plus any subclass
override. A center-distance test would change command behavior.
`assemble_circle_snapshot_from_live_weapons` implements the source's
per-ship/target-squad predicate over the authoritative live roster, while
the host supplies actual authored weapon validity and squad geometry.
The source-authored host now supplies that adapter from actual mounted range
contacts, bounds and LOS, with bounded Windows executable qualification.

**RightSwipe** and **LeftSwipe** also use the canonical command timer, shared
tracked movement and the source command's ranked target FIFO. The Level's
`swipe_command_snapshot` provides authored enemy-squad range, live squad
bounds, and GetShips-ordered targeting metadata only when a swipe timer fires.
`assemble_swipe_snapshot_from_live_weapons` reuses CircleSquad's exact
per-weapon range predicate. This port deliberately rejects missing adapter
data rather than fabricating a shooting target. The source-authored host now
connects this adapter, ranked approach and automatic fire through real strategy
requests/replies; bounded Windows fixtures exercise both Swipe directions.

**InAndOut** uses the same source-backed target FIFO and tracked approach as
Swipe, with no duplicate targeting algorithm. It chooses Unity's random
return point at activation, using the near-enemy conditional range. After
every living squad member has a valid weapon target, it issues one ordinary
formation Move back to that requested point and completes when all squad
members have reached their destination. It shares the existing
`swipe_command_snapshot` Level adapter because both commands require
identical live enemy membership, weapon validity and targeting metadata.
The source-authored host supplies this adapter; missing physical weapon subclass
inputs still fail explicitly rather than treating distance as eligibility.

Commands now carry `NativeCommandOrigin::HiveMind` or a Level-owned local
player/scripted identity through the same director, timers and completion/abort
outbox. Local activation through `activate_local_command` queues pending AI
authority retirement before inbound replies can apply. Server IDs remain solely
in HiveMind origins. `FinishedNativeCommand::settle` returns a typed
`NativeCommandSettlement`; local records retain their value and any independently
issued targeting reservation without inventing command/shooting reservations.
`NativeLocalCommandAction` carries exact local inputs: guarded squad lifetime,
patrol corners, mining asteroid, ordered Beehive IDs or chosen WarpGate. Attacks
and scripted Hold use the same director as before. Local replacement finalizes
the old command first, including when the new target is unavailable. Local Guard,
Patrol, Mining and Heal omit the source's AI-only timeout. Friendly projections
use the canonical roster's registration order and director state for every origin.
Host/player routing supports movement, chosen support actions and ranged Attack.
Fresh authored scripted movement, Hold, Patrol, Guard, Scouting, targeted
Aggressive, BombingRun, Charge, Mining, Heal and FullRetreat orders execute
through the same canonical director;
dialogue-triggered queue enrollment and arbitrary prepared Unity command
histories remain outside the static Level-config contract.

**Aggressive** uses the shared ranked target queue and authoritative
tracked ship orders, but unlike Swipe or InAndOut advances its attack
orders one ship per native simulation step, matching the command's
frame-spread coroutine *order*. Its 3s-to-0.25s scaled timer transition,
three consecutive per-ship weapon-range confirmations, position hold
and timeout behavior are implemented in the same command director.
The `aggressive_command_snapshot` adapter must supply actual weapon
validity, both some/all enemy-target range predicates, real live enemy
defenselessness, and current GetShips-ordered target metadata while an
approach coroutine is active. Its `need_all_target_range` argument
permits skipping the expensive all-target/defenseless checks until a
due timer enters the position-hold phase; the snapshot uses `None`
for unrequested values, never invented `false` results. The helper
`assemble_aggressive_snapshot_from_live_weapons` computes the stronger
all-target range predicate using the original Level roster and authoritative
per-weapon validity. The source-authored host now supplies that adapter. Unity's coroutine
resumes on *render frames* rather than simulation fixed steps; exact timing
parity across variable render rates is not established by this port.

Random finishes at arrival or command timeout; Patrol samples Unity's four-corner
route, rotates waypoints on its 3-second scaled callback, and uses the
separate configured patrol timeout. Retreat uses the Level's live target
squad position and weapon range to move directly away from a nearby enemy;
when already sufficiently far away it stops and finalizes after 3 seconds.
Unlike the other strategies, moving Retreat has no general timeout in Unity,
and its timer ends when all squad ships arrive. Delayed server responses must
still match the originally targeted enemy squad before activation.

Closest Friendly selects the nearest eligible living same-side squad in
Level registry order, excluding itself and squads already running Closest
Friendly. It retains the selected squad's full lifecycle identity and
rechecks the live target on each three-second scaled command callback
(the first callback is delayed, unlike Patrol). It issues
`MoveToTrackedPoint` formation orders instead of blindly invalidating
pathfinding: active search and failed-search retries keep ownership, and
endpoint drift less than Unity's eight-unit threshold does not restart
navigation. Following ends when the original squad disappears or the
configured follow time elapses. The three-second polling interval makes
Unity's additional one-second path-replan throttle redundant for this
specific command; the shared tracked-movement method is not yet suitable
for arbitrary faster-following callers. Missing eligible targets leave
both server OutcomeId reservations for explicit discard rather than
recording invented command rewards.
Guard picks the nearest eligible non-guarding same-side squad once and
retains its exact lifecycle identity. It assigns one of four guarding slots
(up, left, right, down) based on the number of current guards of that target,
then tracks the protected squad's center plus the guard's live bounds width
or height and four units. Its timer starts immediately and expires at the
configured guard duration; death of the protected squad ends guarding early.
Within 1.5 units of the guard destination, the native command sets speed to
the protected squad's slowest authored ship speed, clamped per ship to its own
base speed. Guard finalization, replacement and retirement restore the
surviving ships to their authored speed cap. The Level's current squad
registry supplies the active command, protected target, bounds, and speed;
this includes user/scripted Guard commands, not only native HiveMind orders.
When no eligible protected squad exists, the host must both discard the
server reservations and ban Guard for subsequent strategy requests. These
live relationships are not inferred from ship proximity or invented by the
training simulator. Unity's per-fixed-step movement speed reset and
Squad.IsMatchingSpeed behavior still need end-to-end parity work when the
full native Level update loop is implemented; the command's speed-setting
and restoration paths alone do not prove full Guard parity.

FullRetreat now selects the nearest live same-side WarpGate, registers
all non-gate squad members in the shared world-owned WarpGate session,
follows the gate every three seconds, queues physical WarpCollider
contacts and waits for the authored 2.375-second opening readiness.
An arrival at an already-ready gate immediately commits the waiting
group; the two-second poll handles earlier waiting ships when the gate
first becomes ready. The next canonical fixed step performs
ShipWarped/EndKill and normal roster, economic and terminal accounting. Actual Striker/Drone warp outcomes subtract their
preserved TSV from command credit before squad death can finalize the
command. Replacement, timeout and squad retirement release only the
command's participants, retaining same-gate registrations transferred
to a replacement. FullRetreat is source-integrated but still requires
runtime parity and transport qualification.

Commands update squads in stable lifecycle-ID order so independent worlds
do not depend on randomized hash-table traversal.
The game must supply real squad bounds, membership, configured speeds,
live enemy squad identity/position/range where required, shooting/targeting
state and scaled update time; the director does not invent missing game state.
The ship asset catalog now retains all 24 Unity ConfigData.ShipSizes values
in world units, separate from collision hulls; the Level's geometry
helpers use those source sizes for squad centers and widths. Command
activation must reuse each ship's actual saved OffsetFromCenter rather
than deriving new offsets from its current pose; source SetOffsets only
refreshes them at explicit formation/membership boundaries. Pathfinder
clearance is requested only for mobile ships on obstacle-bearing maps.
Squad movement and command polling use the world's canonical indexed ship
lookups instead of rescanning every ship for each member.
Unported command types return an explicit Unsupported result with their
server reservations intact. Command reward
totals and unused shooting/targeting settlement still belong to gameplay
attribution, then the separate HiveMind durable StoreCommands pipeline.
The shared native Level step/observation/command/notification driver is
wired, but no runnable full-game client, model backend, authenticated server
adapter or executable game/training binary exists yet.

The `bees-host::runtime::NativeHostRuntime` now unifies the
simulation, real model backend, multi-Level inference driver, durable
connection, source-ordered notification sink, stop/reset and sampled
throughput reporting under one cross-platform rendered/headless API.
This does **not** provide the missing source-authored Level adapter,
loaded neural model, WebSocket implementation or rendering frontend.

## Low-overhead performance and command measurements

The same host crate exposes `status::NativeStatusSampler` for
allocation-free, per-window telemetry: it samples the authoritative
`NativeRuntimeStatus`, uses monotonic wall time to compute actual completed
world-steps/s and inferred policy rows/s, and exports low-cardinality JSON
records with physics-work deltas, request backlogs, model-forward timing
denominators and an explicitly approximate, *sample-only* physics latency p95.
The sampler rejects counter resets rather than producing false throughput
spikes. Sampling runs between rollout windows, never per ship or per tick,
and does not claim to measure GPU execution time when the model backend
does not synchronize.
`gauges.observation_candidates` reports per-episode source observation
index builds, live and learned enemy records indexed, and the number of
nearest-ship candidates eligible, examined and selected. Divide
`examined_candidates` by `eligible_candidates` to measure indexed
selection pruning, not end-to-end SPS. One-ship and 1v1 worlds use the
original source scan without an index; `direct_scan_queries` counts
those calls separately. These episode-local gauges reset on world recycle. The same intervals include attributed enemy/friendly
HitEvent counts and actual ship TSV loss, plus completed/contact/near-missed
policy projectile roots. A split shot is counted only on root completion;
unattributed collisions are excluded from attributed hit TSV. These are
observations, not command/shooting StoreCommands credits.



`Simulation.measurements()` provides cumulative cross-world
per-fixed-step counters (ticks, decisions, events, active-body snapshots),
plus integrated body counts, broadphase candidates, narrowphase tests and
contact entries already counted by the shared physics core. Each
`World.measurements()` also exposes the same bounded counters for its
current episode; `reset_episode` clears only that world's measurements,
not the simulation's cumulative totals. Wall-clock timings are collected
**only** when the caller enables a nonzero sample period; the fixed-size
log2-nanosecond histogram provides bounded-memory approximate latency
percentiles via `sampled_step_percentile_upper_nanos`. Failed updates
track sampled elapsed time separately so they cannot bias successful-step
throughput. When `Simulation::set_timing_sample_period` is enabled, selected
successful batched gameplay steps also measure host time separately for
observation assembly, inference/validation and world stepping.
`NativeBatchedStepCounts.phase_timing_sampled` distinguishes genuine
samples from zero-valued unmeasured calls. Rollout model-forward timing
applies the configured period to actual model calls independently of tick
sampling. Completed native training rounds carry sampled call counts, row
counts, and backend wall time into Experiment Hub progress.
`NativeInferenceMeasurements.model_forward_timed_calls` and
`model_forward_timed_rows` provide denominators for sampled wall times.
Standalone `NativeLevelInferenceBatch::infer` continues to time every
model call. Accelerator work is included only when the backend
synchronizes. Snapshots can be
subtracted for experiment windows; the histogram can be aggregated without
storing every frame. Sampled timing does not yet include an attached native
HiveMind command update or an end-to-end PPO training pass.

`NativeSquadCommandDirector.measurements()` independently reports update
calls, active commands examined, recurring and timeout callbacks, started,
completed, superseded and retired command counts, and peak active commands.
The director uses a lifecycle-ordered map so command iteration is
deterministic and does not allocate or sort an owner list every frame.
The tradeoff is logarithmic command insertion and removal; the relative
performance needs profiling at 1v1 and large-battle sizes. These are
**instrumentation and algorithmic changes**, not measured speedups:
runtime comparisons remain necessary once a native executable loop exists. The shared simulation
stays platform-independent for Windows and Linux.

## Resident neural inference backend

`bees-host::policy_process::ResidentPolicyProcess` now implements the
actual `NativePolicyInference` model boundary, not a fake policy. One
resident Python model worker holds TorchScript or ONNX model weights on
CPU or a configured GPU provider (`cuda` is PyTorch's ROCm device
name on supported Linux builds);
it receives one dense, little-endian binary v26 batch, groups rows by
model slot, applies the real discrete masks through the model, and returns
exactly sixteen continuous and six discrete actions per row. Headers bind
replies to a monotonically increasing batch sequence. The worker
handshakes the **entire** frozen `POLICY_SIGNATURE` and version 26
before accepting a single observation. Rust sends zero-copy float slices
on little-endian CPUs; the model process never receives or mutates game
world state. A malformed/incomplete response poisons the stream and the
simulator rejects the entire batch before advancing physics.

Launch with
`ResidentPolicyProcess::python_worker("python", "native/tools/policy_worker.py", "native-models.json")`.
The manifest must contain `format: "bees-native-model-v1"`,
`abi_version: 26`, the *exact* `policy_signature` from
`bees_sim::policy::POLICY_SIGNATURE`, and a `models` array. A
TorchScript slot uses
`{"slot":0, "backend":"torchscript", "path":"policy.pt", "device":"cpu"}`.
The loaded model must implement
`forward(observation[N,7743], allowed_mask[N,15])` returning
`(float32[N,16], integer[N,6])`, with the original trained action
sampling/masking and authentic weights.

For behavior sampling, a slot can use
`{"slot":0, "backend":"mlagents", "path":"checkpoint.pt", "device":"cpu"}`.
Use a feed-forward structured v26 ML-Agents trainer checkpoint containing
the `Policy` state dict and the repository's learner Python environment.
The worker loads the actor strictly and uses its native sampler. The
simulation receives clipped environment actions while decision capture
retains the unclipped continuous samples and selected action log
probabilities for the optimizer. Use ML-Agents checkpoints in all slots
of a behavior-sampling manifest.

Existing exported ONNX policies can instead use an explicit slot mapping,
for example
`{"slot":1, "backend":"onnx", "path":"policy.onnx",
"providers":["CPUExecutionProvider"],
"inputs":{"observations":"obs_0", "allowed_mask":"action_masks"},
"outputs":{"continuous":"continuous_actions", "discrete":"discrete_actions"}}`.
Names must match the actual exported model; if the model instead emits
one already-decoded 22-column action tensor, use `"outputs":{"combined":"actual_name"}`.
ML-Agents' feed-forward v26 export exposes
`deterministic_continuous_actions` and `deterministic_discrete_actions`
for frozen-policy evaluation. An optional positive `intra_op_threads`
limits ONNX Runtime's per-session CPU parallelism. Omit it to use the
runtime's default.
An exported ONNX policy needing additional recurrent/memory inputs or
unsupported output layouts is rejected rather than supplied fabricated
values. The model's own inference graph must honor the 15-column
allowed-action mask. The worker verifies masks again before returning.

A small Rust generator eliminates manual duplication of the long model
signature. Place only the `models` array entries (as a top-level JSON
array) in `model-slots.json`, then run:
`cargo run --manifest-path native/Cargo.toml -p bees-host --example
policy_manifest -- model-slots.json native-models.json`. The generated
manifest includes the single source-of-truth v26 signature. Slot-relative
model paths are resolved relative to the generated manifest.
The generator also hashes each loaded ONNX/TorchScript file with SHA-256
and writes that digest into its model entry; the persistent Python worker
checks every digest before loading weights or acknowledging its model
handshake. If a checkpoint is replaced in place after manifest creation,
the worker fails closed instead of silently evaluating another network.
Hashes are computed only on startup/manifest creation, not during rollout.

Both processes must use matching artifacts. Diagnostics go to stderr;
stdout is exclusively binary protocol. The resident worker emits sparse
`native_policy_inference_efficiency` JSON metrics on stderr: loaded model
slots versus distinct resident networks, inference agent rows, true model
forward calls versus per-slot calls, avoided forwards, and model reloads.
Unchanged SHA-256-pinned models are retained across accepted episode-boundary
updates, while superseded networks are released. Measure actual SPS
separately through the native rollout timing counters; model call savings
alone are not a measured throughput improvement.

**Boundary:** Existing ML-Agents checkpoints have NOT been
verified/exported into a matching model interface here. This backend is not yet an operating
replacement for the original training system. Native PPO still requires
the genuine stochastic-action log probabilities, value estimates,
centralized group critic and completed rollout delivery. Inference
latency includes process transfer and GPU synchronization. A larger
native shared-memory/GPU execution path can be selected by the same
`NativePolicyInference` trait without changing gameplay.

## v26 batched policy interface

`bees-sim::policy_batch::PolicyBatch` provides a reusable, row-major
inference boundary for the exact v26 policy shape: 7,743 observation
floats, 16 continuous outputs and six discrete branches per agent.
A game-side observation encoder can fill a row **directly** using
`push_encoded` without constructing an intermediate 7,743-float vector;
each unwritten feature remains NaN and invalidates the row. Batches
preserve insertion order and exact world/agent **episode revision and
fixed-tick identities**, so an inference backend can share one invocation
across many worlds. `PolicyAgentKey::from_world` captures the identity;
`is_current_for` rejects delayed responses from retired episodes, advanced
ticks, or failed worlds before an action reaches gameplay.

The batch exposes contiguous output buffers for the actual model backend
and validates **every** returned action before publishing decisions:
finite continuous values, discrete branch ranges, available weapon slots,
and current executable special-action masks. Missing/partial outputs are
never silently replaced with zero actions. Both observations and output
storage retain capacity across decisions, and all action choices must be
provided by an actual model or explicit user control.
`PolicyBatch::footprint` reports current observation/action payload bytes
and retained numeric-buffer capacity without timing or extra copies. A
backend that submits asynchronous inference work must retain the batch
buffers until completion; `clear` is only safe once that work has finished.

The exact Unity `RlPolicySchema.Signature` and ABI version are available
through `validate_model_abi`, to reject incompatible checkpoints even
when their tensor dimensions happen to match. The native policy module
also ports the source-defined episode progress, signed faction indicator
and 19 reserved observation features; inactive trajectories use zeros
except for the faction discriminator.

The perception encoder below covers all 7,722 source-defined
perception features but still requires real Level data. `CombatWorld`
applies policy movement, allied communication, and **registered rotating
turret** aim/fire through its normal gameplay and physics update.
`bind_policy_ship` establishes the episode frame; then
`configure_policy_turret` registers each source-authored weapon slot
(`NativeTurretSpec`: mount pose, weapon/projectile type, power, range,
rate, rotation, projectile speed). The real `TurretState` and
`ScaledTimer` implement latched firing readiness at three targeting
passes per shot, and fired shots enter the canonical projectile collision,
damage, attribution and event pipeline. `policy_self_weapons` and
observed-ship summaries read those same physical mounts.
`policy_action_mask` enables firing only for registered supported slots;
missing mounts and unported subclasses/specials fail the full decision
batch before any motion or communications are applied.
`PolicyAgentKey::is_current_for` is still required at the inference host.

**Supported:** rotating turrets (LightCannon, Turret,
RocketTurret, Eye, QueenEye), DualCannon, LaserBuilder/SplitShot,
FullShipTurret, and BeamCannon using their authored projectile types.
`NativeFirePattern::DualCannon` requires the two authored barrel offsets;
each volley launches two HumanSmall shots with integer `Power / 2`, both
aimed from the ship center, each with its own shot-root ID.
Under policy control, LaserBuilder/SplitShot and FullShipTurret use their actual Unity clip
`Fire` animation event times (Leaf Cutter Shot Form: 0.8 seconds;
Flagship Laser Charging: 2.75 seconds), after the normal three targeting
passes. Shots remain queued after the policy stops requesting fire;
cease-fire prevents actual launch. FullShipTurret never turns the hull on
the policy's behalf and samples the current physical cannon heading at
the Fire event, not the earlier aim command. `weapon_charge`
reports that same world-owned charge progress and pause state to a renderer.
BeamCannon creates just one active type-8 LaserBeam per mount. Its
authored prefab has Speed=0, a 2x2 BoxCollider2D and initial scale
(1, 0.5). After contact processing, each subsequent fixed update expands
the physical local-X half-width by 2, follows the real shooter/turret
heading and Rigidbody2D velocity, and ends once its previous half-width
reaches Range/2 or its shooter dies. The existing piercing contact ledger
spends half the contacted target's health as power budget, permits only
one accepted hit per ship, and releases BeamCannon ownership through
the common projectile-end path. A renderer and training worker both
observe the same projectile/weapon state.
**Striker Bomb policy special:** this is not a turret fire branch.
After `bind_policy_ship` and `set_ship_fleet_identity`,
`configure_policy_striker(striker_id, carrier_id, bomb_power)` binds the
real Striker (ShipTypes=19), its living same-side carrier, and authored
Bomb.Power. `policy_action_mask` enables ship-special choice 1 only
when loaded. A requested drop is resolved inside the shared fixed tick,
using actual authored ship collider overlap and the fixed-step collision
matrix; a distant enemy cannot be bombed. The created type-12
StrikerBomb uses the existing world-owned 1.5+0.5-second fuse,
target-lifecycle check, and snapshot shooter/fleet attribution. Loaded
state replenishes only on the recurring one-second check when the ship
returns within 15 units of its living carrier. Native contact tie-breaking
uses the lowest enemy runtime ID rather than Unity's last-entered
TouchingShip; the rendered bomb's random cosmetic attachment point also
remains a Level integration detail.

**Fire Barge explosion lifecycle:** gameplay setup registers source
Bomb.Power through `configure_fire_barge_bomb`, after assigning the
persistent FleetShip identity. Policy-controlled barges can also call
`configure_policy_fire_barge`, reusing the same registration.
`FireBarge.Kill` now creates the source-authored type-14 explosion
on either self-detonation or a lethal physical hit (projectile, Striker
bomb, contact bomber or asteroid). The one-shot registration is
consumed only after successful launch, preventing duplicate explosions;
the existing collider/timeline owns growth, friendly fire and expiry.
The two causes have separate counters, and the immutable projectile
owner preserves their correct RL source attribution. For gameplay
BombingRun, `queue_game_fire_barge_detonation(ship_id, command_outcome_id)`
records the actual command identity and applies the same explosion/death
transaction at the **next fixed combat step**; executing it inside the
command timer would bypass the completed tick's roster and rewards pass.
`select_native_game_bomb_target` now uses the real Bomb weapon ID and
`CombatWorld` damage-reservation ledger; its Closest/Furthest strategies
measure the imported target collider, not its center. A killed bomber's
weapon lease is released by the normal ship-retirement path.
The reusable `assign_initial_bombing_run_targets` operation now assigns
all squad Bomb targets in Unity member order. `NativeBombingRun` now coordinates authored Fire Barge, Yellow Jacket, and
Striker squads, including mixed squads. It preserves the original 2s/0.25s
polling, tracked pursuit, proximity-gated Fire Barge detonation, Striker
bomb drop/return/reload, and one shared Bomb reservation lifecycle.
The standard HiveMind director now installs this scoped controller via
`apply_strategy_receipt_with_bombing` when the owning Level supplies its
current roster, authored Bomb weapon IDs/power and GetShips-ordered enemies.
`NativeLevelCommandContext::bombing_command_snapshot` supplies actual
ProximityCollider membership only on due timer callbacks; the separate
`collect_bomber_contacts` callback supplies physical Yellow Jacket
trigger-enter contacts after the fixed combat step. Existing callers
without this input still explicitly discard unsupported BombingRun
reservations; no fictional range is substituted. Whole-squad initial
reservation assignments are atomic: failed replacement preserves the
outgoing command's leases. Completion, timeout, supersession and squad
retirement share the ordinary command lifecycle. Mixed squads and Charge are implemented in the command director but still
require a real Level adapter for authored carrier, weapon, eligibility and
contact inputs. Missing inputs fail closed. No measured throughput or
end-to-end gameplay-parity claim follows from these source ports.

`policy_special_measurements()` exposes bounded per-world counts of
validated special requests, Striker exact hull checks/contact misses,
real bombs/reloads, and Fire Barge detonations. Subtract snapshots to
profile expensive contact searches without per-frame logs or allocations.
The Striker contact path now rejects distant ship pairs using a
rotation-invariant bound computed from each ship's authored hull at spawn
or shape replacement, without suppressing close exact collider tests.
Separate distance-rejection and exact-test counters measure how much
polygon work this saves during real large-battle runs. A speedup has
not yet been benchmarked.

**Yellow Jacket ship special:** native ShipTypes=22 resolves a physical
enemy-hull contact and applies the authored Bomb.Power directly to the
enemy and reciprocally to itself. The two Bomb HitEvents carry zero
projectile/root IDs because Unity does not spawn a shot. The reciprocal
hit is marked self_inflicted for RL shaping, and the
YellowJacketDetonated event exposes the self-death cause even when
historical gameplay names the enemy as killer. Striker and Yellow Jacket
share the same exact, matrix-gated contact search and stable tie-breaking.
Their separate distance-rejection and exact-hull counters expose actual
collision work. Each agent now owns one tagged ship-special state rather
than independent optional Striker, Fire Barge and Yellow Jacket fields,
making unsupported combinations impossible by construction.
Scripted BombingRun shares this world-owned contact transaction; authentic
Level contact delivery, full command-stat persistence, and executable parity
qualification remain integration work.

**Barge v26 charge special:** a bound native Barge accepts a special only
when ready. The shared combat tick advances the authored 2-second windup,
1-second 80-speed forward charge and 10-second cooldown. Contact against
real enemy hulls applies immediate authored Charge.Power damage, 75%
reciprocal damage, and stops the active charge if the victim survives.
Charge completion inflicts the source's 200 self-damage through normal
unattributed health and death processing. The source's once-per-victim
charge contact memory is world-owned and cleared on cooldown or death.
Movement locks use the same ShipMotion, rather than a training-only
teleport or collision model. Active contact queries use the
same reusable physics grid and one buffer rather than scanning
the entire ship roster every tick. Since physics.step ends with its
obstacle query, the first active Barge lazily restores the ship grid
once for the tick; subsequent Barges share it. Zero Barges incur no
extra rebuild. A separate counter measures this rebuild overhead. Narrowphase checks still use exact
authored hulls and collision permissions in stable index order.
Separate broadphase/narrowphase counters measure candidate reduction;
no throughput improvement has yet been benchmarked. Charge damage
respects MakeShotsHarmless, matching Unity LogAttackingDamage.
The authored 13s cycle has a normalized time-until-ready observation.
Native Scout, Barge, Striker, Fire Barge and Yellow Jacket specials
now expose source-defined readiness, resource, cooldown and phase through
one world-owned observation snapshot. The self and capability projection
prefer this live state for native policy-bound agents, while non-policy
game controllers still supply their own authored fallback data. An
unconfigured native special remains masked instead of advertising
fictitious readiness. The native scripted Charge director shares these Barge phases, but still
requires authentic Level charging-range/visibility snapshots. Rendered
animation, presentation and executable parity qualification remain pending.

**Scout Beacon policy special:** the native policy Scout now supports
the source's five one-use Beacon drops with a ten-second scaled-game
cooldown and an optional RL per-side living-ship cap. The caller supplies
authored Beacon collider, health and motion (not guessed defaults).
Each temporary Beacon enters the *same* CombatWorld ship roster,
increments the live-side count, inherits the parent's persistent fleet
identity, and records its Scout parent for the Level/game adapter.
Special masks use an O(1) side count even in large battles; sorted policy
requests recheck the cap at execution so concurrent Scout requests
cannot exceed it. The same spawn/death boundary also maintains total
living-ship counts, eliminating the previous full-ship-array scan per
agent's v26 self-observation in large battles. Beacon spawning and cap denial have separate counters.
The graphical Level must still instantiate and register the Beacon's
minion Squad, presentation and autonomous orders using the spawn event;
these are not represented as magically complete in the native world.

**Not yet implemented:** a production Level adapter for the source command
snapshots and trigger events, complete Level-to-perception snapshot
collection, GPU inference, and an ML-Agents-compatible learner. Unity targeting timers
run on the Level's scaled update clock; this native implementation
currently advances the same timer semantics on the game fixed-step delta,
so live frame-scheduling parity still needs validation.

## Source-matched v26 perception encoder

`NativePerceptionWriter` now writes a **complete 7,743-float v26
observation row** into `PolicyBatch` with no intermediate row allocation.
Its sections follow `RlCombatPerception.cs`: self and capabilities,
parent carrier, 64 allies, 64 enemies, five self weapon mounts, eight mining
asteroids, 64 map objects, 48 moving collision asteroids, 16 reserved
objective channels, 21×21 local navigation occupancy, 16×16 team-shared
exploration freshness, and the episode/faction/reserved tail.
Per-world `EpisodeShipIdentities` generates stable permuted ship scalars;
`TeamExplorationGrid` tracks actual allied sight history; and
`LocalNavigationOccupancy` rasterizes Level borders and discovered
static obstacle bounds. Observation ordering, normalization, per-team
rotations, padding and weapon status channels follow the source code.
Reusable sorting scratch and compile-time grid rotations avoid per-feature
allocations. A few cumulative encoder counters describe how many source
entities actually occupied the policy slots. Failures are returned rather
than silently making a partial row usable for inference.

The `combat_perception_bridge` now reads live ship health, motion, side,
type and fleet identity directly from `CombatWorld`. It uses the world's
learned `LevelDiscovery` to select previously discovered enemies (including
those outside current sight), and real active static-collider bounds to
rasterize discovered obstacles. Learned collision asteroids also project
their current native collider bounds, rotation, velocity, and effective
health directly into v26 observations. Ordinary MapObjects are now
authoritative gameplay records paired with actual native obstacle colliders.
Projectile hits reduce their health, produce gameplay events and retire
their collider and faction discovery when destroyed. Learned MapObjects
use the primary Collider2D equivalent for vision and map-object observations.
Active authored weapon ranges also supply a current MapObject visibility
set, using the collision-layer matrix and exact primary collider overlap.
The tactical view highlights these objects and displays their live health.
Manual point-fire can hit them through the shared projectile path.
Fire Tanks require explicit authored `CanisterBomb.Power` and optional
linked static-obstacle ID. A fatal projectile hit spawns the existing
type-15 explosion with inherited shooter/root-shot/command attribution;
the blast uses normal explosion damage, including friendly fire. Linked
static obstacles leave the physical world and learned discovery cache;
the `FireTankObstacleBrokenApart` event carries the removed collider bounds
and blast origin. The tactical renderer uses the Fire Tank prefab's
original body damage stages, smoke frames, and scrap sprites. Live health
selects the damage stage, and the renderer uses its own debris random
stream. Regenerate the packed sprite data with
`python native/tools/import-fire-tank-sprites.py` and Pillow. The Level
refreshes static navigation. The breakup path supports
linked static obstacles.

Team exploration reads living allied ship positions and requires actual
effective sight ranges. First-use ship
identity order is preserved by sorting live candidates before assigning
permuted episode IDs. `CombatWorld::refresh_hivemind_vision` now performs
source-matched real-collider closest-point sight checks for live enemy
ships and environment obstacles, using a cheap bounding-box rejection,
then writes first sightings to its faction discovery memory. It keeps a
separate per-side flag for **currently** visible enemies. The game supplies
the actual enabled/registered Hive Mind observer roster, effective sight
ranges and setup-suppression state; these cannot be inferred from hull
geometry. Learned memory survives observer exit/death, but actual ship and
collision-asteroid retirement forgets those targets.

For reproducible CPU vision profiling with authored ship collider geometry
on Windows or Linux:

```sh
cargo run --release --manifest-path native/Cargo.toml -p bees-sim --example vision_throughput -- --ships-per-side 32 --sweeps 250 --range 60
```

The benchmark reports sweeps/second, candidate pairs, bounds rejections,
exact collider tests, and newly learned enemies. Its initial placements
and sight ranges are synthetic; it is not a training benchmark.

**Integration boundary:** the native game/Level adapter must supply
the actual MapObject prefab geometry/layer on registration and the real
observer/weapon/special data, mining and other authored metadata, and
episode reward state. Native movement, allied communications and
source-supported rotating turret firing are connected; the remaining
weapon classes, specials, GPU inference and learner are not. This is
**not yet a working or parity-certified training loop**.
Rust tests and benchmarks have not been executed in this environment.

## Independent CPU rollout windows

`Simulation::run_parallel_window` advances each world through the **same**
`GameRules::step` as `Simulation::step_world`. Worlds are assigned to disjoint
CPU shards for multiple fixed steps per call; their state, RNG and
episode-local measurements are never shared. The single-world path remains
inline without launching threads. The caller supplies a policy/decision
callback and controls the number of CPU workers and the window length. The
callback reuses one action buffer per worker instead of allocating every tick.
The returned `ParallelWindow` includes real host wall elapsed and observed
world-steps/s, worker failure details, and summed physics measurements.
Individual failed worlds remain stopped until explicitly reset; panicking
workers invalidate the whole window.

This API is suitable for independent CPU inference or scripted rollout
windows where each arena's decisions can be generated locally. **Do not**
use it to invent surrogate neural decisions or force an externally batched
GPU policy into per-world synchronous calls. Batched GPU inference, rollout
transfer and PPO scheduling remain separate integration work.

## Cross-platform CPU throughput baseline

From the repository root, with Rust/Cargo installed on Windows or Linux:

```sh
cargo run --release --manifest-path native/Cargo.toml -p bees-sim --example rollout_throughput -- --worlds 16 --ships 2 --steps 1000 --workers 4
```

The CLI creates real authored Wasp/Gunship collider worlds, warms both
configurations, then compares the serial execution path against CPU-parallel
rollout windows. It emits CSV with observed wall seconds, world-steps/s and
the physics workload counters, so runs from different machines/configurations
can be compared. After each timed window, it compares the exact final
ship state, per-world RNG state, and physics-workload totals between
serial and parallel execution. This parity check is not included in the
reported elapsed time. Try larger `--ships` counts to measure arena-size scaling,
and adjust `--worlds` and `--workers` independently.

**Scope:** this is a movement/physics *baseline*, not a completed Bees game,
neural-inference benchmark or an end-to-end training measurement. The fixture
explicitly disables collision layers, firing, and AI because the authored
Unity collision-matrix and full game control path have not been integrated.
The production core retains its requirement for caller-supplied collision
rules; the benchmark does not change them.

## Current status

The portable `bees-sim` crate currently contains:

- Physics now culls off-grid bodies by exact cached AABB and keeps
  very wide authored colliders out of repeated multi-cell insertion.
  The normal world/host telemetry separately reports ship-grid and
  obstacle-grid overflow-body work, alongside broadphase candidates
  and narrowphase tests. These are algorithmic savings, not yet
  empirically measured speedups.
- A fixed-step multi-world dispatcher, per-world deterministic RNG, explicit
  episode reset and sampled timing/failure counters.
- The v26 policy's observation/action *shape* and actual action decoding:
  distinct team coordinate frames, dead zones, held turret aim, healing/fire
  exclusion and clamped communications.
- The existing RL-controlled ship motion algorithm: heading calculation,
  unrestricted timed turning, temporary current-speed behavior, stop sentinel
  and explicit hull-turn propagation to attached turret state.
- Base turret RL aim, three-pass readiness latch, authored cooldown callback
  contract, and firing eligibility.
- Projectile velocity, strict range expiry and continuation/command attribution.
- The reusable ScaledTimer state machine, including immediate execution and
  generation-preserving callback reuse semantics.
- Versioned native assets for **all 24 primary ship colliders**, migrated from
  their specific serialized `Entity.Collider` component references. The same
  collision catalog is loaded once per process and shared across worlds.
- A selected Unity Stage can now export its exact ordered normal
  CollisionAsteroid prefab list and source `AsteroidMaxSpeed` via
  **Bees → Native → Export Selected Stage Asteroid Palette**. The
  `FullAsteroidStage::from_unity_export` loader verifies Stage name,
  speed and prefab identities instead of assuming every map spawns all
  28 known asteroid variants. Duplicate prefab entries retain their
  authored selection weighting; each pooled profile retains its
  Create-time speed. Export per authored Stage as applicable.
- `bees-host::scene_assets::NativeSceneAssets::load` now reads both
  Unity-authored exports once and creates the shared native
  `NativeLevelRules` plus source-validated ordinary asteroid pool setup.
  Every world reuses the immutable collider catalog and physics matrix;
  each keeps its own active asteroid instances and sampled diagnostics.
  If either asset is missing or mismatched, Level construction fails
  rather than running silently with invented collisions or spawn weights.
- The native collision-layer matrix can now be exported directly from the
  authoritative Unity Editor via **Bees → Native → Export Physics2D Collision
  Matrix**. The generated `native/assets/unity-physics-matrix.json` contains
  the complete 32×32 permission matrix; `CollisionMatrix::from_unity_export`
  validates its version, dimensions and symmetry. The native game/worker
  must explicitly load this exported asset when constructing Level rules:
  there is no guessed all-colliding or all-blocked production default.
- Polygon, circular and box hulls (including concave polygon contact);
  reusable broadphase spatial grid; kinematic velocity integration; explicit
  layer-mask filtering; trigger-entry detection and per-step physics counters.
- Source-matched direct-projectile and explosion-contact eligibility rules,
  plus shared piercing/beam power budgets, Splitter Shot fragment generation,
  rocket acceleration and explosion hit tracking.
- A versioned asset catalog for **all 15 projectile types**, covering circles,
  rotated boxes, stationary explosions and the script-driven (non-colliding)
  Striker Bomb. The importer excludes visual-only impact animations.
- A shared, cached world-collider path for both ship and projectile geometry,
  including polygon-to-box and box-to-box trigger checks.
- A physics-only world adapter wired into the shared scheduler. It explicitly
  rejects PPO actions until the complete gameplay rules are migrated.
- A partial shared combat-world impact path with projectile trigger queues,
  health and TSV recalculation, shooter/Hive Mind attribution, death events,
  and source-consistent shot expiry and cleanup. Frigate rockets now accelerate
  with their authored speed cap and create untargeted explosions that inherit
  root-shot/command attribution and ownership without applying direct damage.
- Outgoing target-damage reservations use a single owner per reservation:
  weapon targeting/firing reserves once, projectile expiry releases once, and
  a rocket transfers its reservation to the resulting explosion before dying.
  Reservation totals continue to update with target health.
- Ended projectile physical/metadata storage is reused, so its capacity tracks
  peak concurrent shots instead of increasing across the entire run. World
  entity IDs remain monotonically increasing independently of pooled slots.
  Ships and shots spawn through the same authored collider catalogs in
  rendered/headless contexts.
- Striker Bomb's two-stage fuse, original target/shooter identity checks and
  target-relative attachment are implemented in the shared combat world.
- Frigate, Fire Barge and Fire Tank explosion animation events are imported
  from their Unity clips. Their radius changes modify the actual physics
  collider; harmlessness disables new damage; Kill releases the reservation
  and returns the projectile slot to the pool.
- Leafcutter SplitterShot now uses its authored four-way split, BeeSmall
  child speed, original shot/command attribution and untargeted child
  reservation semantics. Children spawn before a valid parent impact
  finishes; map-border contacts and ordinary range expiry do not split.
- Normal CollisionAsteroid creation and reuse now have a shared authored
  spawn-motion path: pool-owned prefab/speed, exact source-style off-map
  edge sampling, interior destination retry budget, and velocity/spin
  assignment. The Stage's authored prefab palette and reusable normal
  asteroid profiles are now owned by CombatWorld, independent from shard
  profiles, while physical obstacle slots remain recycled separately.
  World.RandomStream owns all draws, and compact per-world counters report
  new/reused profiles and interior placement draws. The source RNG streams
  remain numerically different from Unity.
- Obstacle bodies now participate in the same kinematic physics as ships
  and projectiles, with a separate, layer-filtered obstacle trigger queue.
  Ordinary projectile impacts can damage collision asteroids, terminate
  against borders or record static-obstacle hits; rockets explode on
  non-border obstacles and explosion projectiles deduplicate asteroid hits.
  All **28 authored collision asteroid variants** are imported with both
  primary and child proximity polygons (including inherited vertex
  overrides, transform scale, size class, and separate collision layers). A
  second catalog provides **eight static box variants and four map borders**
  with authored dimensions and prefab-default poses, while a third imports the
  standalone **208-vertex Polygon Obstacle** gameplay collider (excluding its
  separate proximity sensor). Destruction events
  include Unity's size-class-dependent shard and piece counts. Destroyed
  collision asteroids leave the active ID registry and their inactive
  physics/metadata slots are recycled on subsequent spawns, with new entity
  IDs and world-local reuse metrics. End-of-level destruction suppresses
  fragment events. The shared physics now reports separate primary-hull
  and authored-proximity entry/exit contact streams, including directed
  asteroid-to-obstacle proximity contacts. Map borders track asteroid
  entry/exit history and remove exiting asteroids without fragmentation.
  The native asset catalog preserves authored OriginalHealth separately
  from an episode's effective training durability. The shared combat world
  now uses proximity and primary contacts for asteroid/asteroid collisions
  and asteroid/ship damage, with Unity's size comparison, health accounting
  and 0.35-second delayed destruction. Ship contacts require explicit
  authored SizeClass and OriginalHealth (never inferred from adjusted
  training durability); original health comes from server-loaded ship stats
  and SizeClass can legitimately be zero (Beacon and Human Target).
  Missing profiles fail instead of applying guessed damage. Trigger ordering
  still requires comparison with Unity. Configured arenas now use the exact
  RL scene's 13 shard-prefab and 18 debris-prefab palettes. Destroyed
  asteroids spawn real shared-physics shard entities with original size/
  collider shapes, per-prefab training health, inherited angular velocity,
  movement, authored border-entry flags and sibling collision exclusions.
  The dedicated shard pool retains prefab/speed across reuse; cosmetic pieces
  have pooled, non-colliding motion and timed fade/expiry state. All fragment
  draws use the scheduler's seeded world-local RNG. Map/pathfinder invalidation,
  Unity-exact random sequences/callback ordering, renderer integration and
  complete observer cleanup remain unimplemented.
- An optional tactical reward consumer using the current RL team's shared
  positive/negative asymptotic shaping budgets, with mined cargo excluded
  from persistent-fleet damage reward on death.
- A separate, optional native episode-terminal controller uses source
  GameState.IsSideKilled mobile-roster counts, squad-death-triggered
  elimination and elapsed simulated time. Immobile Beacons/targets do not
  prevent elimination; timeout remains an unconditional draw. No game or
  training runner is entitled to infer a terminal winner from TSV.
  Full terminal rewards/MA-POCA delivery remain incomplete.

**Not yet implemented:** complete normal user/Hive Mind movement,
weapon-specific targeting and projectile spawning, remaining authored
static/border/mining obstacle prefabs and the full collision-layer matrix,
moving-asteroid AI, final ship collision-profile wiring from game assets,
other level-specific fragment palettes, complete map/pathfinder/observer
registry cleanup,
Unity-equivalent Animator/FixedUpdate/Physics2D ordering, native Hive Mind
command updates and persistence, squad/formation removal and full ship-death
lifecycle, complete RL reward delivery and episode termination, visibility
and observations, game modes, presentation, server/persistence, distributed
PPO and experiment orchestration.

The current native physics is a **partial implementation**, not a valid
standalone Bees battle. It must not produce training or evaluation samples
until full gameplay parity is achieved. Source tests and collision models
do not imply that Unity/Box2D physics parity is already established.

## Source-of-truth porting map

| Gameplay or service contract | Existing authoritative source |
| --- | --- |
| Authored primary ship hull assets | `Prefabs/Entities/Ships/*.prefab` via serialized `Entity.Collider` |
| Core geometry, timing and body orientation | `Scripts/Entities/Entity.cs`, `Scripts/Utilities.cs`, `Scripts/ScaledTimer.cs` |
| Base turret aim, targeting and shot cadence | `Scripts/Entities/Ships/Weapons/Turret*.cs` |
| Shared health, value and hit accounting | `Scripts/Entities/Ships/Ship.Combat.cs`, `Scripts/Utilities.cs` |
| Ported tactical reward budget | `Scripts/Scenes/RlOneVsOneReward.cs`, `RlOneVsOneEpisodeCoordinator.cs` |
| Ships, movement and subclass behavior | `Scripts/Entities/Ships/` |
| Weapons, projectiles, damage and collisions | `Scripts/Entities/Ships/Weapons/`, `Scripts/Entities/Projectiles/`, `Scripts/Entities/` |
| Scenes, game modes, map generation and UI | `Scripts/Scenes/`, `Scripts/Levels/`, `Scripts/UI Components/` |
| RL policy v26 and perceptions | `Scripts/Scenes/RlPolicySchema.cs`, `RlCombatPerception.cs`, `RlOneVsOneAgent.cs` |
| Rewards, visibility, episode termination | `Scripts/Scenes/RlOneVsOneEpisodeCoordinator.cs`, `RlOneVsOneReward.cs` |
| PPO/MA-POCA and distributed actors | `Training/bees_mlagents_structured_policy.py`, `bees_mlagents_ppo_compat.py`, `bees_wan_actor_worker.py` |
| Experiment scheduling and curriculum | `Training/bees_experiments.js`, `Training/experiment-curriculum.json` |
| Authentication, strategy learning and persistence | `BeesServer~/`, repository `allStackGit/BeesServer` |

The first end-to-end executable milestone must have both a rendered and
headless mode linked to the **same** actual combat implementation. Existing
runtime and experimental branches remain the reference until replacement
parity, cross-platform operation and performance are demonstrated.

## Build interface

From `native/`, when a Rust toolchain is installed, run
`cargo test --workspace` and `cargo check --workspace --all-targets`.
The simulation runtime is independent of Unity and Python; its immutable
asset catalog uses serde/serde_json once during initialization. The importer
is a separate, optional Node script for the migration period. These commands
exercise the library source and unit contracts; they do **not** prove game,
physics, model or distributed-system parity.

Every native gameplay feature must be implemented once in the shared core.
Rendering and learning modules must call that implementation rather than
copying its rules into platform-specific or training-only code.

## Authored collider migration

`native/assets/ship-colliders.json` is the versioned **native** source for
primary ship hulls. To regenerate it from current Unity source during migration,
run from a checkout of this repository:

```sh
node native/tools/import-unity-ship-colliders.mjs
```

The importer resolves the explicit root `Entity.Collider` file ID, including
negative IDs, and distinguishes the hull from attached sensing/range colliders.
It incorporates authored XY transform scale (the Human Target prefab uses
50×) and rejects unsupported shapes or ambiguous layouts. Once Unity assets
are retired, the native catalog remains authoritative and should be maintained
through native asset tooling rather than depending on Unity at runtime.

`native/assets/unity-physics-matrix.json` is the checked-in export of the
project's 32-layer Unity Physics2D matrix. Native `native_stage` run
configurations may omit `collision_matrix_rows` and inherit this validated
matrix; an explicit matrix remains available for runs authored against a
different project configuration. Legacy Unity captures continue to provide
their captured matrix explicitly.

## Local native verification

From the repository root, with Node.js and a Rust/Cargo toolchain installed:

```sh
node native/tools/verify-native.mjs
```

This checks the six authored asset catalogs against the current Unity
prefabs **without rewriting them**, then compiles and runs the native Rust
tests. An optional `--assets-only` skips Cargo explicitly and does **not**
establish native compilation. These checks establish neither Unity
Physics2D parity nor complete battle readiness.

## Collision asteroid prefab migration

`native/assets/asteroid-colliders.json` (schema 3) contains all three
authored polygons for each of the 28 `Collision Asteroids/Asteroid N.prefab`
variants: primary damage hull (layer 19), nearby-entity proximity trigger
(layer 20), and separate navigation clearance mapping (layer 26).
Standalone prefabs and inherited Unity YAML overrides are decoded by a
single source importer:

```sh
node native/tools/import-unity-asteroid-colliders.mjs --check
```

Omit `--check` to regenerate. The importer uses the serialized
`Obstacle.Collider` reference and **honors the declared path-array size**:
serialized point overrides for inactive paths are not collision geometry.
It rejects unsupported multiple *active* polygon paths in any collider.
Proximity and clearance each apply their own authored child scale/offset
and layer, rather than scaling the primary hull by a guessed radius.
Navigation geometry is updated from the same obstacle pose as the combat
hull but is never included in damage/proximity contact streams.
`ObstacleBody.navigation_bounds`, `navigation_contains_point` and
`navigation_closest_point` expose the data used by Unity's
`Pathfinder.GetObstaclePoints`, and
`CombatWorld.dynamic_navigation_asteroids` enumerates the currently
live asteroids rather than keeping a stale pathfinder registration list.
The separate `NavigationGrid` now rasterizes live dynamic asteroids into
a caller-owned blocked-cell mask using Unity's four-unit grid scale,
2.5-second absolute-velocity bounds padding, five point-overlap probes,
closest-point contact and projected-velocity probe. Its explicit map-space
conversion callbacks preserve the Level's local/world transform boundary.
The `NavigationClearance` and `NavigationSearch` modules now consume this
same occupancy rasterizer for static obstacle masks and moving asteroids.
They reproduce Unity's two-pass clearance distances, signed-static egress
map, preferred-clearance penalties, eight-neighbor A* with diagonal
corner checks, static-obstacle egress, and route smoothing. Per-search
arrays and heap storage are reusable, with route points returned in
Level-local grid coordinates. The destination-clearance check and
nearest-walkable ring search are also available; the Level retains
responsibility for its exact ForceBounds behavior.

`NavigationClearance.are_statically_connected` caches source-equivalent
static connectivity regions by ship clearance. It permits blocked starts
through to static-egress recovery and clears cached components when static
geometry changes.

`CombatWorld` owns per-ship `NavigationRequests`: repeated requests
coalesce, changed destinations invalidate existing work, and old search
results are rejected by request and ship-lifecycle identity. A superseded
running job requeues only the most recent destination, using the ship's
current position once its prior worker completes. Invalidating an active
result preserves its occupied worker slot until it actually finishes.
The reusable `NavigationRuntime` owns the Level map's full affine transform,
static/dynamic clearance maps and A* arrays. It refreshes directly from
`CombatWorld`'s live obstacles; `refresh_world_navigation` and
`solve_next_world_navigation_job` provide the shared integration boundary.
For interactive native clients, set `"navigation_workers": 2` in the
run configuration to opt into persistent per-Level background pathfinding.
The default keeps the synchronous search behavior, and headless training
and deterministic input replay reject the option. Because operating-system
completion timing can change the tick at which a route becomes active,
input-trace recording is disabled for these live asynchronous runs.
`NavigationScheduler::pump` uses the same CombatWorld request tokens and
route installation as synchronous gameplay. Each worker reuses its own A*
arrays; a per-fixed-frame immutable clearance snapshot is shared by Arc.
Results are applied only on the world-owning thread. Pending static-layer
rebuilds wait until active searches finish, while newer dynamic-asteroid
snapshots can coexist with older in-flight searches. Worker shutdown drains
owned jobs without leaving the channel receiver blocked. The five-second
Unity search deadline is enforced only for these interactive workers, not
the deterministic synchronous/headless search API. Status gauges and final
run summaries include completed jobs, launches, requeues, discards, static
clearance refreshes, and the number of busy workers.

For normal gameplay, callers supply a `GameMovementProfile` with the
actual configured `ShipTurningRadius` and rendered ship half-extents.
Then `move_ship_to_point` applies the Level's explicit bounds
and collision-asteroid activation settings, sweeps the source-sized rotated
BoxCast against real layer-19 polygon/circle colliders, and chooses direct
movement or A*. Movement locks preserve the latest order and reevaluate
the actual obstacle geometry on unlock. `move_ship_direct`,
`move_ship_in_direction`, and accepted routes use `GameShipSteering`
in the same pre-physics step as RL-controlled `ShipMotion`. Failed routes
use Unity's five attempts separated by two-second timers; asteroid proximity
entries trigger replanning and recurring one-second nearby-asteroid checks
do not invalidate active workers. Route waypoints, egress counts, turning
dead bands, variable speed and StopMoving share the existing physics core.

**Integration still incomplete:** squad/Hive Mind/user command
dispatch must supply authored movement profiles and Level orders. The
interactive native game now pumps background pathfinding at the shared Level
fixed-step boundary; exact Unity search scheduling and gameplay movement
parity remain unverified. The native sweep uses continuous authored-shape
geometry and Unity's 16-hit non-alloc capacity; its buffer fills in stable
physics-slot order, so Box2D's precise hit ordering is not reproduced.
Multi-map placement and gameplay/rendering parity remain unverified.
As requested, these changes have not been compiled or executed.

The catalog stores normal `SizeClass × CollisionAsteroidHealthIncrement` durability;
training must still pass its effective-health override when spawning, while
collision rules retain the original authored health.

## Fragment prefab palettes

The RL training scene's serialized `BreakawayAsteroids` and
`AsteroidPieces` GUID lists are imported to
`native/assets/asteroid-fragments.json`. To verify or regenerate them:

```sh
node native/tools/import-unity-asteroid-fragments.mjs --check
```

The shared `AsteroidFragmentPalette` preserves the scene's exact selection
list rather than choosing arbitrary small asteroid shapes. Set
`CombatWorld.configure_asteroid_fragments` with the game Level's map bounds,
half-extents, Stage maximum asteroid speed, and optional RL health ratio.
The scheduler automatically passes its world-local RNG through
`CombatWorldRules`; direct `step_fixed` deliberately rejects a configured
fragment world unless the caller uses `step_fixed_with_random`. Debris-piece
fade indexes are available to the future renderer; no independent training
fragment simulation exists. Reproducing historical Unity `.NET Random`
draw sequences and cross-episode pool persistence remains outstanding.

## Static boxes and map borders

`native/assets/box-obstacle-colliders.json` records the directly inherited
`_Obstacle` box variants, the two second-level `Slanted Variant` and `Box`
prefabs, and all four authored map-border variants. To verify
against the exact prefab source revisions:

```sh
node native/tools/import-unity-box-obstacle-colliders.mjs --check
```

Omit `--check` to regenerate. Static/border boxes can be spawned by name
through `BoxObstacleCatalog` and `CombatWorld.spawn_box_obstacle`, with an
optional map-specific pose. Gameplay layouts can resize a verified box
prefab with `local_scale` or supply exact collider `local_corners`; both
paths preserve the source collider offset and feed identical geometry to
physics and rendering. Resized playable bounds require replacing captured
map borders with explicit scaled or corner-authored borders. This supports
authored map resizing, but does not automatically scale obstacles when bounds
change. Other obstacle layouts and unrecognized prefab inheritance chains
remain outside this catalog until their relevant gameplay colliders are traced.

## Standalone polygon obstacle

`native/assets/polygon-obstacle-colliders.json` is generated from the
standalone `Polygon Obstacle.prefab`:

```sh
node native/tools/import-unity-polygon-obstacle.mjs --check
```

The import follows `Obstacle.Collider`, not `ProximityCollider`, and
retains the entire concave primary polygon and the authored root scaling.
`PolygonObstacleCatalog` and `CombatWorld.spawn_polygon_obstacle`
share that geometry between rendering and training.

## Projectile collider migration

`native/assets/projectile-colliders.json` records all 15 non-None
`ConfigData.ProjectileTypes`. Its source importer is:

```sh
node native/tools/import-unity-projectile-colliders.mjs --check
```

Omit `--check` to regenerate from Unity prefabs. Both importers use an explicit
serialized collider reference and reject shape assumptions. These are transition
tools, not production runtime dependencies.

Frigate Rocket speed is exported from the prefab's `MaxSpeed` (160);
the explosion's authored collider is loaded from projectile type 13. During
migration, the native combat world requires one shared immutable
`Arc<ProjectileAssetCatalog>` at construction. Explosion event callbacks now run in the native
simulation, but their ordering against Unity Animator and Physics2D ticks
has not been verified in a running reference build.

The runtime shares one transformed-collider implementation between ships and
projectiles. Source-based shape geometry is necessary but **does not establish
Unity Physics2D callback/timestep parity**; validating that will require the
full gameplay integration and the original runtime.
