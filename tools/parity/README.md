# Parity probes (`tools/parity`)

Differential tests comparing `r-engine` directly against a real Roblox client or server. Each script in `probes/` runs unmodified on both engines and prints canonical output lines; `expected/` stores the real engine's output, and the runner diffs them.

New expected output comes only from a source [CONTRIBUTING.md](../../CONTRIBUTING.md#sources) allows: an unmodified Roblox Studio, run normally, through its documented scripting and plugin APIs, captured by hand as `capture=hand` below describes, or a recording maintainers make with our own automation tool, within the limits listed there. Any other capture command that runs Studio or a client with injected code, and any that uses engine flags, is not one.

## Commands

To check the documented physics enum values, run `node tools/parity/run.mjs docs_physics_stepping_methods docs_collision_fidelity_items docs_humanoid_collision_types docs_humanoid_display_modes`. Add `--server` to compare the server outputs. The probes read the stepping and collision type enums without changing place settings or requiring plugin permissions.

```sh
node tools/parity/run.mjs                                # Run all client probes and print pass/diff table
node tools/parity/run.mjs task_order --diff              # Show line-by-line diff (- real engine, + r-engine)
node tools/parity/run.mjs --write-known                  # Update known.json with current diffs (preserves reasons)
node tools/parity/run.mjs ui_signals --r-interface <r-interface-dir>     # Run probes through r-interface's layer (its fonts and renderer)
node tools/parity/run.mjs --server                       # Run server-side probes (expected/server, known-server.json)
node tools/parity/run.mjs --loopback                     # Run paired client+server probes (expected/loopback, known-loopback.json)
node tools/parity/run.mjs --no-batch                     # Run each probe in an `r-engine run` process of its own
node tools/parity/run.mjs --lines actual.json             # Save every probe's lines and errors for a byte comparison

# Re-capture expected outputs after a Roblox update
R_ENGINE_PARITY_CAPTURE="<command>" node tools/parity/run.mjs --capture [probe ...]
```

`cargo test --release --test parity` enforces the exact same checks across client, server, and loopback sets: any line that previously matched must keep matching, any remaining discrepancy must be recorded in `known*.json`, and newly matching entries are flagged so you can remove them from `known*.json`.

- **One process:** r-engine's probes run as the jobs of one `r-engine run --batch` process (up to four at a time, one more for every twelve probes; each with its own engine, VM and `DataModel`, the arguments and the wall-clock cap an `r-engine run` of its own would have, and its harness text given with the job, so no file is written). A probe whose job did not end with a summary, as a run of its own does (because the job hit the cap or the batch crashed), runs again in a process of its own, so what is reported for it is what `--no-batch` reports. `--no-batch` runs every probe that way; `node --test tools/parity/test.mjs` (in `cargo test --test standalone`) checks both read the same.
- **`--server`:** Runs eligible probes with `--run-context server` (skipping device/renderer probes).
- **`--loopback`:** Runs paired probes (`probes/loopback/`) with `--run-context loopback`, testing server+client interaction in one session. The `character_spawn` probe loads the anchored floor from `places/baseplate.project.json` so its rig stands at the same floor height as in the capture; a probe whose character must not fall out of an empty place makes a floor of its own, as `character_tools` does.

## Paired loopback probes

Each `probes/loopback/<name>.luau` file contains shared code at the top, followed by `--- server` and `--- client` sections. Each side executes the file with the other section blanked out (preserving line numbers in `@line:` errors) after `prelude.luau` and `loopback.luau`:
- Server code boots before the player joins; client code runs once client scripts start.
- `P.player()` returns the local player on the client, or waits for the first player to join on the server.
- `P.meet(Tag)` synchronizes both sides at a barrier and yields to a scheduler resumption point. Frame counts are tracked per side and never compared across processes.
- At completion, the server forwards its collected lines to the client, which outputs `server: <line>` followed by `client: <line>`.
- A probe of what only physics does (a seat) says `physics=on` on its parity line, and r-engine runs it with `--physics on`; a real session always has physics.
- Always capture loopback probes 3 times and keep only lines identical across all 3 runs, because cross-process frame phase jitter makes single-send frame counts noisy.

## Animation assets

A probe that plays an animation names a real asset, which the real engine fetches. A parity run (`run.mjs`, `cargo test --test parity`) serves each such id from `animations/<id>.rbxmx` instead, through r-engine's `--animations`, so it needs no asset access: a clip made for the tests with what the probes read of the asset. `animations/507766666.rbxmx` stands in for Roblox's R15 idle (`http://www.roblox.com/asset/?id=507766666`, the form a server fetches too): a looped KeyframeSequence of 4.3 s that moves the `LowerTorso` joint.

- **On the real asset:** `cargo test --test parity` also runs these probes without the stand-ins where the machine fetches the asset (the download worker writes it into the run's cache), and says on stderr which it could not compare; `node tools/parity/run.mjs --real-assets [--server]` does the same by hand.
- **A new asset:** a probe on an asset that has no stand-in yet gets one in the same commit, with the Length, Looped and posed joints its lines depend on.
- **Clips made for the tests:** `clips/<id>.rbxmx` (ids 7000000000000001 up, written by `clips/make.py`) are no asset's stand-ins: a probe whose line says `-- parity: clips` plays them by those ids, r-engine from that folder in every run (`--animations`), the capture from an asset pack that answers the ids offline (a running game refuses RegisterKeyframeSequence). `animation_clips.luau` measures packing, poses, easing, joints and the providers' copies on them.
- **Tones made for the tests:** `clips/<id>.ogg` (ids 7000000000000101 up) are sounds of 2 s and 0.5 s of our own, which a `-- parity: clips` probe gives a `Sound` or an `AudioPlayer` (`docs_sound_playback.luau`, `docs_audio_player_playback.luau`).

## Authoring a probe

- **`prelude.luau` helpers:** `P.num` / `P.f32` (portable number formatting), `P.err` (strips chunk names and normalizes line numbers to `@12:`), `P.try` (prints call outcome), `P.rng` (isolated RNG so `Random` / `math.random` can be tested), `P.sync` (aligns to a scheduler resumption point), `P.script` (a new script from the place's templates: `sources` below). `print` escapes invalid UTF-8 and control bytes.
- **Values made at run time:** the compiler folds the constant fields of a local table that never escapes as it folds literals, so `K.Sub * K.One` from `local K = { ... }` is a compile-time constant; build the table with `table.clone({ ... })` for run-time values (`float_flush.luau`).
- **Avoid nondeterminism:** Never print table addresses, wall timings, or raw frame-time sums. Count frames instead of relying on exact boundary durations (use `0.04` or `0.06` s rather than `0.05` s, which falls on 3 x 60 Hz frames). Headless clients tick `PreRender` independently of simulation steps, so don't rely on `PreRender`-relative ordering.
- **Directive comments:**
  - `-- parity: identity=4` — run at script identity 4; `r-engine` runs its harness at that identity too (`--identity 4`), and the scripts it starts at a game script's. A recording runs at identity 2 unless it is made through Studio's own MCP server, whose code holds identity 4's capabilities (its `printidentity` says 10), so only a probe whose subject is identity 4 or a plugin's code, or that writes `Source` itself, keeps it; a probe that only needs scripts of its own says `sources`.
  - `sources` — a probe that makes scripts runs at a game script's identity 2, which may not write `Source` or `RunContext`: it makes each with `P.script(Class, Source, RunContext?)` (prelude.luau), a clone of a disabled template of that class, text and RunContext, named by them (`P.scriptKey`), from `ReplicatedStorage.ParitySources`, enabled as a new script is and named after its class. Its place is `places/sources.project.json` (`r-engine` runs it with `--rojo` in place of the empty roots, client and server; it also turns `ServerScriptService.LoadStringEnabled` on, as the server captures' place has it). `node tools/parity/sources.mjs` writes that project from the probes: it runs each at identity 4, where `P.script` makes the script itself and notes it, so the project holds the probes' own text and nothing r-engine prints; `test.mjs` fails when it is not current. A recording runs these probes in the place `rojo build tools/parity/places/sources.project.json -o sources.rbxl` makes. A probe's Source writes to a script it already made cannot be cloned: they are probes of their own at `identity=4` (`require_aliases_source_writes`, `script_env_source_write`, `script_stops_source_write`).
  - `project=<name>` — run `r-engine` in the place of `places/<name>.project.json`, also on a `loopback` probe's parity line: `text-chat` has `TextChatService.ChatVersion` set to `TextChatService`, for the probes of the calls a legacy-chat place refuses.
  - `context=edit` — run `r-engine` in its edit run context (`--mode edit --run-context edit`, a plugin's code) for a probe captured at identity 4, whose Plugin capability a game script lacks (`settings()`). Such a probe has no server capture. With `identity=2` it runs as a game script's code in that run (`--identity 2`), held to a plugin's capture (`edit_points_identity2`: Studio's edit session runs no identity-2 code).
  - `capture=studio` — a `context=edit` probe of what only Studio's edit session does (`logservice_edit`: how it logs; `edit_points`: where it runs deferred work), captured by hand: a local plugin (script identity 5) in a Studio edit session runs the probe's body as `run.mjs` wraps it (the prelude, `print` a collector) and leaves its lines in the place, twice in one session, kept where both agree. The plugin starts once Studio renders (on a hidden desktop that takes a few seconds; before it, `edit_points` reads no RenderStepped). `--capture` leaves it out.
  - `capture=hand` — a probe of what the capture command's engine does not have, such as a Studio beta's members (captured by hand in a Studio play test with the beta on) or a method that needs plugin security (`studio_chat_styles`, through Studio's own MCP server in a play test's client): a LocalScript or that server runs the probe's body as `run.mjs` wraps it (the prelude, `print` a collector), and the probe's opening comment and its expected file's header say where. `--capture` leaves it out, so a routine recapture keeps its file (recapture it by hand the same way), and `--server` runs only probes a server capture exists for, so it leaves it out too.
  - `timeout=<seconds>` — a probe captured with `ScriptContext:SetTimeout(<seconds>)` (at identity 4: a game script may not call it): `r-engine` runs it with `--script-timeout <seconds> --max-script-timeouts 0`. The probe calls `SetTimeout` itself in a `pcall` and sets it back to 0 (no timeout) at its end, as the capture session is shared.
  - `studio=false` — a probe of what a running game refuses that Studio allows (the capture's client and server are a running game): `r-engine` runs it with `--studio false`.
  - Server runs pass `--load-string` to match the server captures' place.
  - `mouse` — a paired probe that moves the player's mouse and clicks: `r-engine` runs it with `--mouse`, whose harness `Context.Pointer` and `Context.Button` the probe calls (it reads `Context`, which only r-engine's harness has); a recording carries out the same moves and clicks as a person's input, from requests the probe leaves where `Context` is nil (each a Folder in the client's ReplicatedStorage named `ParityMouse`, a tab and the action, renamed `ParityMouseDone` once done).
  - `physics=on` — a probe of simulated motion (constraints, forces, contacts): `r-engine` runs it, client and server, with `--physics on`; a real session always simulates.
  - `topbar` — a probe of Roblox's top bar, captured at identity 2 on a rendered 1280 x 720 playing client running its core scripts (StarterScript), whose bar has a 58 px inset: `r-engine` runs it with the client profile `{"device":{"topbarInset":58,"viewport":[1280,720]}}`, and not on a server. `--capture` records it in a Studio play test, whose client runs its core scripts (its view 1920 x 1080, the bar 58 px tall from x 164: parity/topbar_inset/2026-12-18-210718-b68e90); a probe recorded there runs under that client's profile, as every Studio play test recording does. `topbar=gamepad` is the same on a client whose only input is a gamepad (`{"device":{"kind":"gamepad",...}}`; the session's `--device-input gamepad`). The capture command runs no core scripts, so `--capture` leaves such a probe out; its expected file is captured by hand.
  - `r-interface-time=<s>` — how many seconds of game time `--r-interface` renders the probe for (5 by default): a probe that runs longer says so (style_motion: 30).
  - `clips` — a probe that plays `clips/`: its session replays an asset pack of the place and the clips (CharacterAutoLoads off: an offline server has no avatar's assets).
  - `place=studio` — capture on a place that holds what Studio puts into every place it opens (StarterPlayer's script folders, TextChatService's configurations), which a place file other tools wrote lacks; `r-engine` has them in every run.
  - `joints=off` — a paired probe whose place has `StarterPlayer.AvatarJointUpgrade` Disabled (characters rigged with Motor6Ds): the capture sets it in its place copy, and `r-engine` runs the project `places/joints-off.project.json` (`AvatarJointUpgrade_SerializedRollout`, the name a place file keeps it under) in place of the empty roots.
  - `web`: a paired probe whose client and server get made-up answers for Roblox's web, the client profile `web-profile.json` (its users, groups, badges, products, events, outfits and catalog items are invented, its player answers Roblox's prompts by its `prompts`, and nothing is requested).
  - `terrain=colors` — a paired probe whose place saves three material colours in its Terrain's `MaterialColors`: the capture writes them into its place copy, and `r-engine` runs the project `places/terrain-colors.project.json`.
  - `signals=<default|immediate|deferred|ancestry-deferred>` — a paired probe whose place saves that `Workspace.SignalBehavior`: `r-engine` runs the project `places/signals-<name>.project.json`.
  - `streaming=<default|legacy|improved|opportunistic|minimum-radius-pause|loaded-area-pause|banning-off>` — a paired probe whose place has `StreamingEnabled` on, a `StreamingTargetRadius` of 256 and the streaming properties its name says: `r-engine` runs the project `places/streaming-<name>.project.json`.
  - `seconds=<n>` — a paired probe that runs longer than 120 s of game time (`docs_net_idled`: two and a half minutes without an input).
  - `web=off` — a paired probe whose session cannot reach Roblox's web, as no `r-engine` run can: the capture sends every request its server and client make to a closed port (`HTTPS_PROXY`), so each fails to connect, and its header says so. So a probe whose answer depends on the web (an avatar's appearance or how long it takes, a group's info) is captured with it: `loopback/character_appearance_offline`, `loopback/character_join`.
  - `core-scripts` — a paired probe whose real clients run their core scripts, as a live client does (r-engine runs none: what the probe reads is what it does in their place).
  - `-- parity: device=desktop rendered` — capture on a rendered 1920x1080 desktop client at device scale 1 (58 px top-bar inset); `r-engine` runs it with that screen (`--client-profile` with the inset, or with none where the expected file's header says "no top-bar inset", `--scale` as that header says, else 1.5 for a recording of a Studio play test's client, drawn on a display of that scale, and 1 for any other). `--r-interface <checkout>` runs it through r-interface's layer instead (`R_INTERFACE_BIN` overrides the `r-interface` binary).
  - `device=phone` — capture on the sim's phone, a headless 844 x 390 touch-screen client (58 px top-bar inset); `r-engine` runs it with the client profile preset `phone` (that screen, touch input), and not on a server.
- Capture new probes twice and verify identical output before checking them in.
- A probe of what crosses between a server and its clients (remotes, replication, shared clocks) or how a value is packed to cross (JSON, buffers, attributes) goes into a group of the parity page's Networking category, and a probe whose every line the docs decide about collisions, queries, assemblies or constraints into one of its Physics category, by a line in the comments at the probe's top, beside its `-- parity:` line: `-- parity-page: networking group="Remote arguments"` or `-- parity-page: physics group="Documented: collisions"`. `tools/parity-page/collect.mjs` adds it at the end of that group (a new name makes a new group), after the probes `NETWORKING` and `PHYSICS_PROBES` list from before the markers; don't add rows to those lists. A probe a list has and a marker names must be in the same group in both, else the collect stops. `collect.test.mjs` fails when a `remote_*`, `replicat*` or `clients_*` probe is in neither.

## Where expected lines come from

The parity page (`tools/parity-page/collect.mjs`, `recording()`) counts a probe as matching only when its expected file has
an allowed source, named in its header:

- **A Studio recording:** an `# engine:` line naming "a Studio play test's" client or server, or "a Studio edit session's" plugin code
  (a `context=edit` probe, recorded while nothing plays), and the `recording` it came from.
- **Roblox's documentation:** a `# source: docs https://create.roblox.com/docs/...` line for each page the lines come from, written
  by hand from the values the page states exactly (an example's output, a default, a limit, an error the page quotes). Such a probe
  prints only lines the page decides; anything it cannot decide waits for a Studio recording.
- **Where the two disagree, Studio wins.** The case expects what the recording shows, keeps the page's sentence quoted beside the line,
  and its expected file says so on a `# docs conflict:` line: what the page says, what Studio did and the recording. A later Studio
  that follows the page then shows up as a difference.

A probe names the documented members it tests on `-- members:` lines (comma-separated, as `tools/parity-page/members.json`
writes them: `Vector3.new`, `Instance:Clone`, `Vector3 + Vector3`, `task.wait`, `print`). The page's documented members groups
count each member there (`members.mjs` writes the list from Roblox's creator-docs reference), matching only when a probe that
names it matches; a member no probe names is untested. Name only what the probe checks the result of, never a member it
calls to do its job, and only names the list has (the page's tests fail on any other). A line that checks only a member's type,
that it exists, that a call does not error, or that a value written reads back proves nothing the page states: such a member goes
on a `-- not counted` line instead, which the page ignores. Ask: if r-engine got this member wrong, would a line catch it?

Guard each step that Roblox may refuse (`pcall`, with the error printed on that step's own line). An unguarded error ends the probe: the
recording stops at a `probe-error` line, and nothing after it ran. r-engine would match it by stopping at the same line, so it is no
expected output, and neither is a recording whose every line is the probe's own error on a nil (`recordingFault` in `run.mjs`).
`--capture` doesn't write one and keeps the file there was; `test.mjs` fails while one is in `expected/`. Where the error is what Roblox
answers, `ERROR_IS_THE_ANSWER` in `run.mjs` lists the side with the reason. The page counts no member from a side whose recording stopped so.

Every other expected file (captured before 2026-12-16 in simulated headless clients and servers, or by hand with no recording
kept) and every client or paired probe with no expected file is shown as unmeasured, a miss, until Studio records it. The
gate (`cargo test --test parity`) still runs them as regression checks. Their lines are no evidence of what Roblox does, so
`run.mjs` says so under each one that differs: don't change r-engine to match them, record the probe in Studio first. A
recording by our own automation tool counts only when its `# captured:` line is 2026-12-17 or later.
A paired probe with no expected file fails that gate, and
`run.mjs --loopback` too, naming the file: it lands with its recording, not before it.

### Recordings that settle nothing

`held.json` lists the sides (`client/<probe>`, `server/<probe>`, `loopback/<probe>`) whose recordings can't say what Roblox does, such as a
probe that compares how long two writes take, which follows the computer that recorded it. The page shows such a side as not measured,
with the row's `why` beside it, whatever its expected file's header says. `recorder` says whose recordings that is true of: `any`, or `studio` where only a
Studio play test's lines are off (Studio adds tools of its own that no player's game has). Two recordings that agree don't lift a
row. Change the probe so that it prints only what every recording shares, record it again, and take the row out in the same change.

## Lines not compared

A header `# not compared: <start of a line>` in an expected file leaves every line starting so out of the comparison, on both sides
(run.mjs `readExpected`, tests/parity.rs `expected_lines`), and out of what `--lines` saves. It is for a line that a real engine and
r-engine print differently from run to run, with a comment line saying why; the rest of the file is compared as before. Once a
re-recorded probe prints the line alike every time, the header goes.

## A probe's own place in a stack

A stack in an Output message names the script that ran the probe and its lines (`Script '<path>', Line <n>`): a capture's script is
the capture tool's, and r-engine's has a few lines more before the probe. A header `# probe script: <path>` in an expected file names
the capture's, and the runners (run.mjs `asRecorded`, tests/parity.rs `as_recorded`) then write r-engine's frames of the probe itself
with that path and the capture's line. The recorded lines stay as captured, and every frame, line, function name and the text around
them is compared (`studio_close_profile`).

## Capture harness contract

`expected/*.txt` headers record the Roblox engine version and date. `--capture` executes `<R_ENGINE_PARITY_CAPTURE> <bodies.json> <outputs.json>`:
- Input: `[{"name", "body", "server"?}]`.
- Output: `{"engine", "date", "probes": {"<name>": {"ok", "lines", "error", "engine"?}}}`.
- Run client bodies at identity 2 (unless overridden) in a play client with `Workspace.SignalBehavior = Deferred`; run `"server": true` bodies as a server `Script` in `ServerScriptService` at identity 2.
- `Workspace.SignalBehavior` is not scriptable, and a place file keeps it under the name `SignalBehavior2`; an entry named `SignalBehavior` is ignored and the session runs the default behaviour. Check in every play session, client and server, that a BindableEvent's handler has not run when `Fire` returns and has a frame later, and capture nothing otherwise.
- The play client's player prints as `Player` with user ID 0, as r-engine's does: no account name or ID goes into an expected file.

A capture may only come from an unmodified Studio, run and signed in normally, through its documented scripting and plugin APIs ([CONTRIBUTING.md](../../CONTRIBUTING.md#measuring-against-studio)). The one exception is the recordings maintainers make with our own automation tool ([Sources](../../CONTRIBUTING.md#sources)). Those are made outside this runner, which still refuses a command that names a simulator.

## Probes out of the gate

A probe without an expected file is not run by the gate. These are out until their expected files can be recorded in Studio:

- `style_motion`, `style_timing` (client and server): they read transition values a fixed number of frames after a change and assume a client steps 1/60 s. A Studio play client steps at its own frame rate (about four times that on the recording machine), so even the lines that agree across sessions follow the frame rate. They come back once they compare each frame against the time it really took.
- `deferred_chains` (client and server): rewritten to print each chain up to its last step, without the frame marks after it, which counted how many frames four waits took. Back with its first Studio recording.
- `style_nesting` (client): its sessions disagree on when one selector's match shows; it comes back recorded in four sessions, keeping the lines all of them print alike.
