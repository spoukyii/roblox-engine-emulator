//! Virtual-time task scheduler (port of `runtime/engine/scheduler.luau`): the deferred queue with
//! causal event depth, task / legacy timers, virtual clocks, the frame loop, display-duration
//! stepping and recorded Studio clocks. Every rule is the Luau runtime's (measured in Studio by the
//! runtime this was ported from):
//!
//! Studio edit mode: Heartbeat runs on its own ~240 Hz clock and rendering at 60 Hz, so one frame
//! is 4 x [ legacy wait/spawn/delay resumptions, task.wait/task.delay resumptions, Heartbeat ]
//! then the render step: BindToRenderStep callbacks, the TweenService step, RenderStepped,
//! PreRender, layout. The Heartbeat dts replay a fixed two-frame pattern of float32 beats whose
//! sum exceeds 1/60 by the smallest step. Running games (Mode ~= "edit") get one Heartbeat per
//! frame, as a playing client runs it (measured, Studio 0.744 and 0.747, tools/parity): wait / delay /
//! spawn resumptions (then a full flush), PreAnimation, Stepped / PreSimulation, PostSimulation, the
//! due task.wait / task.delay threads (then one pass over the deferred queue), Heartbeat, then the
//! render step (bindings, the tween step, the style pass, LogService.MessageOut, one pass,
//! RenderStepped / PreRender, a full flush).
//!
//! A render is a pure function of its inputs and the hour: the wall clock starts at the current
//! whole hour and math.random at a fixed seed. A recorded Studio clock (RUR_CLOCK, written by
//! `rur compare`) replaces the ideal frame clock with the Heartbeats and render steps of that
//! Studio run, its os.clock / tick / DateTime / GetServerTimeNow values and its random seed, and
//! ends the run where Studio captured (see [`Scheduler::use_recorded_clock`]).

use std::{cmp::Ordering, collections::BinaryHeap, collections::VecDeque, rc::Rc};

use mlua::prelude::*;
use rustc_hash::FxHashMap;
use serde_json::Value as Json;

use super::{
    Engine, InstanceId, Options, profile,
    signal::{ConnectionId, SignalId},
    value::Value,
};

/// Roblox's cut of a chain of deferred work: a handler of an event fired from a deferred handler, or a thread a
/// deferred thread task.defers, runs one level deeper than it, and nothing deeper than 80 runs. One depth for both
/// (measured in a playing client, Studio 0.744: a self-firing event, a Changed ping-pong, a task.defer chain and an
/// event / task.defer alternation all stop at 80 steps; task.spawn and coroutine.wrap carry the depth along;
/// tools/parity/probes/deferred_chains.luau, deferred_points.luau).
pub const MAX_REENTRANCY: u32 = 80;

/// The longest simulation step of a running game ([`Scheduler::game_delta`]): 16 of Roblox's 240 a second.
const LONGEST_GAME_STEP: f64 = 1.0 / 15.0;

/// The shortest dt a step begun right behind a late one gets ([`Scheduler::step_delta`]; a client's read 0 to 0.001 s there, and ree's
/// would be 0 exactly, which a script's division by it would not expect).
const SHORTEST_STEP: f64 = 0.001;

/// A job that belongs to no signal.
pub const NO_SIGNAL: SignalId = SignalId::MAX;

/// Where the price of dispatching to a handler came from. A job keeps this instead of the cost.rs kind bits themselves, because
/// a profile can begin while the job is queued: the bits are worked out at delivery, when a profile is known to be running.
#[derive(Clone, Copy)]
pub enum DispatchKind {
    /// The first handler of a signal: the price its signal kind has
    Signal(crate::cost::SignalKind),
    /// A handler after the first on one signal: a Studio-era price
    ExtraHandler,
    /// A handler run at once (an immediate signal): a price measured in a client
    Client,
}

impl DispatchKind {
    /// The cost.rs kind bits for this origin
    fn bits(self) -> u8 {
        match self {
            Self::Signal(kind) => crate::cost::signal_kinds(kind).thread,
            Self::ExtraHandler => crate::cost::kind::STUDIO,
            Self::Client => 0,
        }
    }
}

/// A deferred resumption.
pub enum JobTarget {
    /// A thread parked in `Scheduler::sched_threads` at this 1-based slot (zero mlua ref overhead; 4 bytes so `JobTarget` stays compact).
    ThreadSlot(u32),
    Thread(LuaThread),
    /// A thread's resumption one deferred hop later: when it runs, it queues the thread (a BindableFunction's invoker whose
    /// callback yielded goes on two hops after the callback ends: lua/stubs.rs R.Defer)
    Hop(LuaThread),
    /// First deferred hop of a BindableFunction invoker whose callback yielded (`Scheduler::invoke_answers` key).
    InvokeHop(u32),
    /// Second deferred hop resuming a BindableFunction invoker with its callback's direct outcome (`Scheduler::invoke_answers` key).
    InvokeResume(u32),
    /// A connection's handler: a fresh thread on its callback, if still connected when it runs. `kind` says where the price of
    /// starting it came from (cost.rs kind bits). It sits here and not in [`Job`]: the `Thread` variant is larger and leaves room
    /// for it, where a byte in `Job` would make every queued job bigger (scheduler_tests profiling_does_not_enlarge_queued_jobs).
    Handler { connection: ConnectionId, kind: DispatchKind },
    /// Destroy's deferred signal cleanup
    DisconnectAll(InstanceId),
    /// An Actor's message to one serial binding: when it runs, it queues the binding's handler (lua/actors.rs)
    Post(ConnectionId),
    /// A script's start, queued by the write that took it to where it runs (scripts.rs run_start: the key of its pending start)
    Start(u32),
    /// The connections of a script run that an Enabled false stopped (scripts.rs disconnect_run)
    DisconnectRun(u32),
    /// A CollectionService collection's update for an instance (services/collections.rs run_job; the job's arguments say which)
    Collection(InstanceId),
    /// SetCore("ChatActive")'s value becomes what GetCore reads (services/core_settings.rs chat_active)
    ChatActive,
}

pub struct Job {
    pub target: JobTarget,
    pub args: Vec<Value>,
    pub event_depth: u32,
    /// The signal whose handler or waiting thread this is (the refusal names it), else `NO_SIGNAL`
    pub signal: SignalId,
    /// Seconds of script work the thread's resume costs before its first line (cost.rs signal_costs for a signal's handlers and waiting
    /// threads; 0 for a job whose resume is priced elsewhere)
    pub resume_cost: f64,
}

/// A queued [`Job`] with the sender's VM when a BindableEvent:Fire carried a function in a split DataModel (lua/vms.rs),
/// avoiding per-argument `FromVm` userdata allocation while keeping `Job`'s layout unchanged.
struct QueuedJob {
    job: Job,
    sender_vm: Option<super::lua::vms::Vm>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TimerKind {
    Wait,
    LegacyWait,
    Delay,
}

/// Where a scheduled timer's thread lives: an mlua handle, or a slot in `Scheduler::sched_threads`.
pub enum TimerThread {
    Owned(LuaThread),
    Slot(u32),
}

pub struct Timer {
    pub due: f64,
    pub sequence: u64,
    pub thread: TimerThread,
    pub args: Vec<Value>,
    pub started: f64,
    pub kind: TimerKind,
    /// Build progress (instances created) of a call made before the first Heartbeat while a
    /// recorded clock places the build (PlaceBuild)
    pub created_work: Option<u64>,
}

/// Compact `Copy` inline argument stored per slot in [`SchedThreads`] so 0/1/2-arg `task.defer` / `task.delay` calls
/// allocate zero `Vec<Value>` heap memory without enlarging [`Job`].
#[derive(Clone, Copy, Default)]
pub(crate) enum InlineArg {
    #[default]
    Nil,
    Bool(bool),
    Num(f64),
    Vec3(f32, f32, f32),
}

#[derive(Clone, Copy, Default)]
struct SlotMeta {
    ptr: usize,
    /// `0`, `1`, or `2` inline args stored in `inline`; `u8::MAX` means args live in `job.args` / `timer.args`.
    inline_len: u8,
    inline: [InlineArg; 2],
}

/// Luau-table storage for scheduled/waiting threads (avoids mlua auxiliary ref-stack slots on hot task.* calls).
#[derive(Default)]
pub(crate) struct SchedThreads {
    table: Option<LuaTable>,
    reg_ref: std::ffi::c_int,
    _reg_key: Option<LuaRegistryKey>,
    /// 1-based slot -> metadata (`ptr == 0` when free)
    slots: Vec<SlotMeta>,
    free: Vec<u32>,
}

impl SchedThreads {
    pub(crate) fn hold_in(&mut self, lua: &Lua, table: LuaTable) -> LuaResult<()> {
        let key = lua.create_registry_value(table.clone())?;
        self.reg_ref = key.id();
        self._reg_key = Some(key);
        self.table = Some(table);
        Ok(())
    }

    #[inline]
    pub(crate) fn reg_ref(&self) -> std::ffi::c_int {
        self.reg_ref
    }

    #[inline]
    pub(crate) fn alloc_slot(&mut self, ptr: usize, inline_len: u8, inline: [InlineArg; 2]) -> u32 {
        let meta = SlotMeta { ptr, inline_len, inline };
        if let Some(slot) = self.free.pop() {
            self.slots[slot as usize] = meta;
            slot
        } else {
            if self.slots.is_empty() {
                self.slots.push(SlotMeta::default()); // slot 0 unused (Luau arrays are 1-based)
            }
            let slot = self.slots.len() as u32;
            self.slots.push(meta);
            slot
        }
    }

    #[inline]
    pub(crate) fn ptr_of(&self, slot: u32) -> usize {
        self.slots.get(slot as usize).map_or(0, |m| m.ptr)
    }

    #[inline]
    fn take_slot(&mut self, slot: u32) -> Option<SlotMeta> {
        // Public ThreadSlot jobs can name an unknown or already released slot.
        let entry = self.slots.get_mut(slot as usize)?;
        if entry.ptr == 0 {
            return None;
        }
        self.free.push(slot);
        Some(std::mem::take(entry))
    }

    #[inline]
    fn get_thread(&self, slot: u32) -> Option<LuaThread> {
        self.table.as_ref()?.raw_get::<LuaThread>(slot).ok()
    }
}

impl PartialEq for Timer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Timer {}
impl PartialOrd for Timer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Timer {
    // BinaryHeap is a max-heap: the earliest (due, sequence) must compare greatest
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .due
            .partial_cmp(&self.due)
            .unwrap_or(Ordering::Equal)
            .then(other.sequence.cmp(&self.sequence))
    }
}

/// What one of the engine's own timers does when the engine's timer step reaches it ([`engine_timers`]).
#[derive(Clone, Copy)]
enum EngineJob {
    /// Debris:AddItem's item is destroyed
    Debris(InstanceId),
    /// A WaitForChild's timeout: the waiter `key`, if it still waits, ends with nil
    ChildTimeout { key: u64 },
    /// A WaitForChild without a timeout warns that it may wait for ever, if it still waits
    ChildWarning { key: u64 },
}

/// One of the engine's own timers: Debris lifetimes and WaitForChild's timeouts and warnings ([`engine_timers`]).
struct EngineTimer {
    due: f64,
    sequence: u64,
    started: f64,
    /// [`Timer::created_work`]
    created_work: Option<u64>,
    job: EngineJob,
}

impl PartialEq for EngineTimer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for EngineTimer {}
impl PartialOrd for EngineTimer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for EngineTimer {
    // (as Timer's: the earliest (due, sequence) compares greatest)
    fn cmp(&self, other: &Self) -> Ordering {
        other.due.partial_cmp(&self.due).unwrap_or(Ordering::Equal).then(other.sequence.cmp(&self.sequence))
    }
}

/// A thread in WaitForChild ([`wait_for_child`]).
struct ChildWaiter {
    parent: InstanceId,
    /// The name it waits for (a name that is no string matches no child)
    name: Option<crate::value::Str>,
    thread: LuaThread,
    /// The "Infinite yield possible" line of a wait without a timeout
    warning: Option<Box<str>>,
}

/// Indexed registry of active WaitForChild waiters: O(1) lookup by key (timeout/warning) and by
/// `(parent, name)` (child arrival/rename), preserving exact FIFO order per `(parent, name)`.
#[derive(Default)]
struct ChildWaiters {
    by_key: FxHashMap<u64, ChildWaiter>,
    by_name: FxHashMap<(InstanceId, crate::value::Str), Vec<u64>>,
    by_parent: FxHashMap<InstanceId, u32>,
}

impl ChildWaiters {
    #[inline]
    fn is_empty(&self) -> bool {
        self.by_key.is_empty()
    }

    fn insert(&mut self, key: u64, parent: InstanceId, name: Option<Box<[u8]>>, thread: LuaThread, warning: Option<Box<str>>) {
        let name = name.map(|bytes| crate::value::Str::new(&bytes));
        if let Some(ref name) = name {
            self.by_name.entry((parent, name.clone())).or_default().push(key);
        }
        *self.by_parent.entry(parent).or_insert(0) += 1;
        self.by_key.insert(key, ChildWaiter { parent, name, thread, warning });
    }

    fn take_by_key(&mut self, key: u64) -> Option<ChildWaiter> {
        let waiter = self.by_key.remove(&key)?;
        if let Some(count) = self.by_parent.get_mut(&waiter.parent) {
            if *count <= 1 {
                self.by_parent.remove(&waiter.parent);
            } else {
                *count -= 1;
            }
        }
        if let Some(ref name) = waiter.name {
            let lookup = (waiter.parent, name.clone());
            let remove_entry = match self.by_name.get_mut(&lookup) {
                Some(list) if list.len() == 1 && list[0] == key => true,
                Some(list) => {
                    if let Some(pos) = list.iter().position(|&k| k == key) {
                        list.remove(pos);
                    }
                    list.is_empty()
                }
                None => false,
            };
            if remove_entry {
                self.by_name.remove(&lookup);
            }
        }
        Some(waiter)
    }

    fn warning_for(&self, key: u64) -> Option<Box<str>> {
        self.by_key.get(&key).and_then(|waiter| waiter.warning.clone())
    }

    fn take_matching(&mut self, parent: InstanceId, name: &crate::value::Str, out: &mut Vec<(LuaThread, Value)>, child: InstanceId) {
        if !self.by_parent.contains_key(&parent) {
            return;
        }
        let Some(keys) = self.by_name.remove(&(parent, name.clone())) else { return };
        let mut removed = 0u32;
        for key in keys {
            if let Some(waiter) = self.by_key.remove(&key) {
                removed += 1;
                out.push((waiter.thread, Value::Instance(child)));
            }
        }
        if removed > 0
            && let Some(count) = self.by_parent.get_mut(&parent)
        {
            if *count <= removed {
                self.by_parent.remove(&parent);
            } else {
                *count -= removed;
            }
        }
    }
}

/// Completed outcome of a yielded BindableFunction callback awaiting its two-hop caller resume.
struct InvokeAnswer {
    caller: LuaThread,
    ok: bool,
    mark_crossed: bool,
    values: LuaMultiValue,
}

/// Frame phases hooked by services and the layout (Scheduler.AddHook).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Simulation,
    Heartbeat,
    /// A host's input on a client: the frame's pointer movement and what it hovers and presses, at the render step's start,
    /// before the bindings. Measured in a 0.747 client (roblox-sim native input, two sessions; ST4b st4_order): a move's
    /// MouseEnter, InputBegan, Changed "GuiState" and UserInputService.InputChanged run before the bindings, which and
    /// RenderStepped still read the styled values of before; the GuiState stored here restyles at the frame's state pass, after
    /// the PreRender handlers (styles::state_pass)
    Input,
    /// The render-step bindings
    RenderStep,
    /// The frame's layout point: after the render-step bindings and the tween step, before a playing client's style pass and
    /// RenderStepped (a host's lazy layout marks it here)
    Tween,
    /// RenderStepped and PreRender
    RenderEvents,
    /// TweenService's step: after the render-step bindings on a playing client and in edit mode, before the Heartbeat handlers
    /// on a server
    TweenStep,
    PreRender,
    Render,
}

impl Phase {
    const COUNT: usize = 9;
}

pub type PhaseHook = Rc<dyn Fn(&Lua, &Rc<Engine>, f64) -> LuaResult<()>>;

/// float32 rounding (Studio's dts, tween times and easing results are floats).
#[inline]
pub fn f32r(value: f64) -> f64 {
    value as f32 as f64
}

/// The next float32 above a positive float32.
fn next_f32(value: f64) -> f64 {
    f32::from_bits((value as f32).to_bits() + 1) as f64
}

/// One event of a recorded Studio clock: `{ kind, a, b }` = the JSON array `[kind, a, b]`
/// (`tonumber` of the fields; see [`Scheduler::use_recorded_clock`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordedEvent {
    /// b't' / b'h' / b'r' / b'c', 0 for anything else
    pub kind: u8,
    pub a: Option<f64>,
    pub b: Option<f64>,
}

/// Luau `tonumber` of a decoded JSON value (numbers, numeric strings).
fn json_number(value: Option<&Json>) -> Option<f64> {
    match value? {
        Json::Number(n) => n.as_f64(),
        Json::String(text) => {
            let text = text.trim();
            if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                return u64::from_str_radix(hex, 16).ok().map(|v| v as f64);
            }
            text.parse::<f64>().ok().filter(|_| !text.is_empty() && !text.eq_ignore_ascii_case("nan") && !text.to_ascii_lowercase().contains("inf"))
        }
        _ => None,
    }
}

impl RecordedEvent {
    fn from_json(event: &Json) -> Self {
        let kind = match event.get(0).and_then(Json::as_str) {
            Some("t") => b't',
            Some("h") => b'h',
            Some("r") => b'r',
            Some("c") => b'c',
            _ => 0,
        };
        RecordedEvent { kind, a: json_number(event.get(1)), b: json_number(event.get(2)) }
    }
}

/// Display-duration stepping's Heartbeat cursor (StepDisplayDuration's DisplayBeatClock): the
/// edit-mode beats keep their own deadlines whatever durations the display presents.
#[derive(Clone, Debug)]
struct BeatClock {
    origin: f64,
    first_interval: u64,
    start: f64,
    interval: u64,
    /// 1-based index of the next beat in `beats`
    beat: usize,
    elapsed: f64,
    duration: f64,
    beats: Vec<f64>,
}

/// How far a recorded clock was replayed (Scheduler.ReplayStatus, diagnostics).
#[derive(Clone, Debug, PartialEq)]
pub struct ReplayStatus {
    pub events: usize,
    pub replayed: usize,
    pub captured: bool,
    pub time: f64,
    pub heartbeats: u64,
    pub frames: u64,
}

pub struct Scheduler {
    pub now: f64,
    /// What time() reads from a running game's frame start to its simulation step (PreAnimation): the last frame's time, while
    /// `now`, the frame's clock (os.clock, the timers' deadlines), is already the frame's; None elsewhere ([`Scheduler::time`])
    time_behind: Option<f64>,
    /// Workspace.DistributedGameTime in a running game: `now` as of the last simulation step, or what a script wrote since; None
    /// before the first step, where it reads time() (services/mod.rs install_workspace_and_camera)
    pub game_time: Option<f64>,
    pub frame: u64,
    /// The output lines waiting for LogService.MessageOut: a server and an edit run deliver them after the frame's Heartbeat
    /// handlers and the deferred work they leave, a playing client at the start of its next step ([`deliver_log`], `render`)
    pub log_queue: Vec<crate::LogLine>,
    /// A playing client's lines from before its render step, while that step runs (`render`); empty between, its buffer kept
    log_early: Vec<crate::LogLine>,
    /// While MessageOut's handlers run: a line they log reaches no handler (measured)
    pub delivering_log: bool,
    pub heartbeat_count: u64,
    pub frame_duration: f64,
    /// Heartbeats per second when Heartbeat has its own clock (edit mode)
    pub heartbeat_rate: Option<f64>,
    /// Edit-mode Heartbeat beats of a 60 Hz frame, in ms, one entry per frame, cycled
    pub heartbeat_pattern: Option<Vec<Vec<f64>>>,
    pub edit_mode: bool,
    pub legacy_minimum_wait: f64,
    pub clock_origin: f64,
    pub clock_base: f64,
    pub epoch_millis: f64,
    epoch_pinned: bool,
    pub random_seed: f64,
    pub max_deferred_per_flush: usize,
    /// Set once a recorded clock reached Studio's capture point: nothing runs after it
    pub captured: bool,
    pub clock_call_allowance: u32,
    pub clock_call_quantum: f64,
    /// Clock reads in a row that found the clock where the last one left it (this phase; with a frozen clock, this outermost
    /// resumption)
    phase_clock_calls: u32,
    /// How many scheduler resumptions are running, nested (scheduler::resume)
    resume_depth: u32,
    /// The threads those resumptions run, outermost first (a script's stop leaves the ones of its run going: scripts.rs retire)
    resuming: Vec<usize>,
    /// What those reads past the allowance added (this phase) and the last clock they saw, without it
    clock_drift: f64,
    last_clock: f64,
    /// Script work charged since the last clock read (seconds of Studio's time, [`crate::cost`]);
    /// shared with the Instance API's C metamethods, which charge without borrowing the state
    pub work: Rc<std::cell::Cell<f64>>,
    /// Depth of the engine's own Luau that prices itself (services.luau Priced): the Instance API's charges
    /// are dropped while it is above 0, shared with the C metamethods like `work`
    pub muted: Rc<std::cell::Cell<u32>>,
    /// What clock reads have taken out of `work` so far (the profile of the work clock adds it back:
    /// [`crate::luau_profile`])
    pub work_drained: Rc<std::cell::Cell<f64>>,
    /// The frame each instance was last touched in (cost.rs COLD_TOUCH), shared with the C metamethods like `work`
    pub touched: Rc<std::cell::RefCell<crate::cost::Touched>>,
    /// The engine's charges by kind (cost.rs WorkKinds: cold, dispatch, Studio-era and defaulted prices), running totals beside `work`'s
    pub kinds: Option<Rc<crate::cost::WorkKinds>>,
    /// The Luau VM's work counters (lua::raw::install), charged by what they cost Studio (cost::luau)
    pub vm_counters: Option<*const crate::cost::VmCounters>,
    /// Whether the VM counts cold touches (cost::cold_tracking): on from the first frame of a VM whose scripts are interpreted
    pub cold_tracking: bool,
    /// What the VM's work had cost when last charged
    vm_charged: f64,
    /// The work clock:the virtual time plus the work charged since, never behind the frame's time
    cpu: f64,
    /// How far frames that ran over their length have put the work clock ahead of the virtual time
    stretch: f64,
    /// Where the clock had reached when the current frame began (its first read starts no earlier)
    carry: f64,
    /// How far time() is ahead of the virtual time: what a running game's frames that ran over their length added to it
    /// ([`Scheduler::game_delta`])
    game_ahead: f64,
    /// A running game's frame: its length in virtual time, and how much longer than it the frame before lasted, which is how much
    /// later than the virtual time says this one began ([`Scheduler::open_frame`]; 0 where the work fitted the frame)
    frame_length: f64,
    over: f64,
    /// How long after their frame's start the last simulation step, Heartbeat step and render step began, where the work before them
    /// had run past the frame's length (0 elsewhere): [`Scheduler::step_delta`]
    late: [f64; 3],
    /// What the Heartbeat handlers get for their dt where it is not the frame's length (run_timers to heartbeat_handlers)
    beat: Option<f64>,
    /// Whether work is charged: from the first frame on
    charging: bool,
    /// REE_FROZEN_CLOCK=1: os.clock and elapsedTime follow the frames only, as before the first frame. Work moves no clock reading,
    /// so a code change that is faster or slower leaves what a script writes from the time it reads as it was. Nor do the reads:
    /// they count against the allowance only in a row within one resumption, so only a busy loop moves the clock, and a frame's
    /// threads that each read it (copies timed on os.clock) all read the frame's time, as the bench's frame-locked clock gives
    /// them however many there are
    pub frozen_clock: bool,
    /// Roblox's script execution timeout for this VM's resumptions (watchdog.rs; installed by `ree run` / `ree record`)
    pub timeout: Option<crate::watchdog::ScriptTimeout>,
    /// The Heartbeat step's resumption point of the script timeout's, open from the pass after the task.wait / task.delay
    /// resumptions to the end of the flush after the Heartbeat handlers (run_timers_in, heartbeat_handlers)
    heartbeat_point: Option<crate::watchdog::Point>,
    standard_offset: f64,
    server_offset: f64,
    elapsed_time_offset: f64,

    deferred: VecDeque<QueuedJob>,
    holding: bool,
    held: Vec<QueuedJob>,
    event_depth: u32,
    flushing: u32,
    timers: BinaryHeap<Timer>,
    legacy_timers: BinaryHeap<Timer>,
    pub(crate) sched_threads: SchedThreads,
    /// The engine's own timers, stepped after the task.wait / task.delay resumptions ([`engine_timers`])
    engine_timers: BinaryHeap<EngineTimer>,
    /// Threads in WaitForChild indexed by key and `(parent, name)` ([`wait_for_child`])
    child_waiters: ChildWaiters,
    /// Waits for a child that ended (the child came, or the timeout passed), with the child or nil: they resume at the next wait /
    /// delay / spawn resumptions, first ([`run_timers_in`])
    child_answers: Vec<(LuaThread, Value)>,
    timer_sequence: u64,
    /// Threads waiting for a path, in the order they asked (services/pathfinding.rs)
    pub(crate) pathfinding: Vec<crate::services::pathfinding::Request>,
    /// Calls of unemulated methods a frame's start answers, in the order they were made (lua/stand_ins.rs)
    pub(crate) stand_ins: Vec<crate::lua::stand_ins::Waiting>,
    /// Cancelled threads task.cancel could not close (the running thread and the ones it resumed), held so their
    /// address is not reused by a new thread while it is listed (a closed thread is dead: [`resume`] skips it).
    cancelled: FxHashMap<usize, LuaThread>,
    /// Threads task.defer or task.delay queued that have not resumed since, by address, with their task-library state
    /// ('deferred', 'delayed'); the queued job or timer holds each one alive while it is listed
    task_states: FxHashMap<usize, &'static str>,
    /// Threads a task.delay came due on when they could not run (returned, died): 'delayed' for good, as on a client (nothing
    /// clears it: whether a task.cancel would is not measured), by thread in a table with weak keys (they go with their thread, and
    /// a new thread at a freed one's address is not one); made at the first
    stale_delays: Option<LuaTable>,
    /// 64-bit 2-bit bloom filter of thread addresses ever inserted into `stale_delays` (fast negative reject in `task_state`)
    stale_bloom: u64,
    /// Originating script `Instance` recorded when a script spawns/defers/delays a C-function thread (`task.spawn(error, ...)`)
    thread_scripts: FxHashMap<usize, InstanceId>,
    /// Threads whose end something waits for, by address, with where their outcome goes ([`ThreadEnd`]): [`resume`] hands it over
    /// when the thread returns or raises. A thread task.cancel closes leaves the list (what waited for it waits on, as on a client)
    thread_ends: FxHashMap<usize, (LuaThread, ThreadEnd)>,
    /// Yielded BindableFunction outcomes waiting for their two-hop caller resume (`JobTarget::InvokeHop` -> `InvokeResume`)
    invoke_answers: FxHashMap<u32, InvokeAnswer>,
    next_invoke_answer: u32,
    pattern_cache: Vec<(f64, Vec<Vec<f64>>)>,
    hooks: [Option<Rc<[PhaseHook]>>; Phase::COUNT],

    /// The Luau main thread (Scheduler.MainThread): resumptions made from it are top-level
    main_thread: Option<usize>,

    // Build-time placement (recorded clock only, see place_build)
    track_build: bool,
    build_clock: bool,
    build_start_explicit: bool,
    build_work: u64,
    build_work_start: Option<u64>,
    build_work_end: Option<u64>,
    studio_build: f64,
    studio_instances: f64,

    // Recorded clock (RUR_CLOCK)
    recorded: Option<Rc<Vec<RecordedEvent>>>,
    /// 0-based index of the next event to replay
    recorded_index: usize,
    recorded_clocks: bool,
    recorded_wait: f64,
    handlers_pending: bool,
    /// A recorded clock's seed that math.random must restart from (Luau's UseRecordedClock
    /// calls math.randomseed itself; the Rust side reseeds when it next reaches Luau)
    pub reseed_pending: bool,
    /// The seed the last unseeded Random.new() took (the next one follows from it; None: the next
    /// starts from `random_seed`)
    pub unseeded_random: Option<f64>,
    /// [`Self::unseeded_random`] of the Studio VM's sequence (lua/vms.rs: its own, which starts as the game VM's does)
    pub studio_unseeded_random: Option<f64>,
    /// Every Random made so far, in the order made, while it lives (Context.ReseedRandoms)
    pub randoms: crate::lua::types::RandomRegistry,

    // Display cadence
    display_interval_index: Option<u64>,
    display_beat_clock: Option<BeatClock>,
    /// What the clock's script work is scaled by for the device the run prices (cost.rs device_scale: 1 on a desktop)
    price_scale: f64,
}

/// The run's random seed: 1, or `REE_RANDOM_SEED` (another seed shows what a run draws at random:
/// math.random and unseeded Random.new() both follow it).
fn default_random_seed() -> f64 {
    std::env::var("REE_RANDOM_SEED").ok().and_then(|text| text.trim().parse().ok()).unwrap_or(1.0)
}

/// The wall clock of a frozen-clock run: 2026-09-21 14:00 UTC (an hour boundary), in Unix milliseconds.
const FROZEN_EPOCH_MILLIS: f64 = 1_789_999_200_000.0;

thread_local! {
    /// The hour this thread's engines take as their wall clock's start while a batch pins it ([`pin_hour`]), in Unix milliseconds
    static PINNED_HOUR: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

/// The hour now, or the one this thread's batch pinned ([`pin_hour`])
fn current_hour_millis() -> f64 {
    PINNED_HOUR.with(std::cell::Cell::get).unwrap_or_else(wall_hour_millis)
}

/// The hour the wall clock is in now, in Unix milliseconds
pub(crate) fn wall_hour_millis() -> f64 {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    ((seconds / 3600) * 3600 * 1000) as f64
}

/// While it lives, the engines this thread makes start their wall clocks at `hour` (Unix ms), unless RUR_EPOCH pins one or a frozen
/// clock stops it: a `--batch`'s workers pin the hour the batch started in (record/run.rs batch_cli), so a job that starts later,
/// after a slow one or a host's wait, reads the same hour. On this thread alone, and only until it drops: the process's later runs
/// take their own hour.
pub(crate) fn pin_hour(hour: f64) -> HourPin {
    HourPin(PINNED_HOUR.with(|cell| cell.replace(Some(hour))))
}

/// [`pin_hour`]'s pin: the thread's hour before it comes back when it drops
pub(crate) struct HourPin(Option<f64>);

impl Drop for HourPin {
    fn drop(&mut self) {
        PINNED_HOUR.with(|cell| cell.set(self.0));
    }
}

/// The zone's standard offset in seconds (smaller of January and July, as tick() uses).
pub fn standard_offset_seconds() -> f64 {
    use chrono::{Local, NaiveDate, TimeZone};
    let offset_at = |month: u32| -> Option<i32> {
        let naive = NaiveDate::from_ymd_opt(2026, month, 15)?.and_hms_opt(12, 0, 0)?;
        Local.offset_from_local_datetime(&naive).single().map(|o| o.local_minus_utc())
    };
    // scheduler.luau reads January only; datatypes.luau the smaller of January and July
    offset_at(1).unwrap_or(0) as f64
}

pub fn standard_offset_min_seconds() -> f64 {
    use chrono::{Local, NaiveDate, TimeZone};
    let offset_at = |month: u32| -> Option<i32> {
        let naive = NaiveDate::from_ymd_opt(2026, month, 15)?.and_hms_opt(12, 0, 0)?;
        Local.offset_from_local_datetime(&naive).single().map(|o| o.local_minus_utc())
    };
    match (offset_at(1), offset_at(7)) {
        (Some(a), Some(b)) => a.min(b) as f64,
        (Some(a), None) | (None, Some(a)) => a as f64,
        _ => 0.0,
    }
}

impl Scheduler {
    /// Scheduler state plus Scheduler.Configure: the mode, RUR_EPOCH and RUR_CLOCK.
    pub fn new(options: &Options) -> Self {
        let muted = Rc::new(std::cell::Cell::new(0));
        let mut scheduler = Scheduler {
            now: 0.0,
            time_behind: None,
            game_time: None,
            frame: 0,
            log_queue: Vec::new(),
            log_early: Vec::new(),
            delivering_log: false,
            heartbeat_count: 0,
            frame_duration: 1.0 / 60.0,
            heartbeat_rate: Some(240.0),
            heartbeat_pattern: Some(vec![vec![3.5, 4.5, 4.2], vec![3.5, 3.9, 4.6]]),
            edit_mode: true,
            legacy_minimum_wait: 0.03,
            clock_origin: 10000.0,
            clock_base: 10000.0,
            epoch_millis: current_hour_millis(),
            epoch_pinned: false,
            random_seed: default_random_seed(),
            max_deferred_per_flush: 200_000,
            captured: false,
            clock_call_allowance: 256,
            clock_call_quantum: 1e-5,
            phase_clock_calls: 0,
            resume_depth: 0,
            resuming: Vec::new(),
            clock_drift: 0.0,
            last_clock: f64::NEG_INFINITY,
            work: Rc::new(std::cell::Cell::new(0.0)),
            muted: muted.clone(),
            work_drained: Rc::new(std::cell::Cell::new(0.0)),
            touched: Rc::new(std::cell::RefCell::new(crate::cost::Touched::new(muted))),
            kinds: None,
            vm_counters: None,
            cold_tracking: false,
            vm_charged: 0.0,
            cpu: f64::NEG_INFINITY,
            stretch: 0.0,
            carry: f64::NEG_INFINITY,
            game_ahead: 0.0,
            frame_length: 0.0,
            over: 0.0,
            late: [0.0; 3],
            beat: None,
            charging: false,
            frozen_clock: std::env::var("REE_FROZEN_CLOCK").as_deref() == Ok("1"),
            timeout: None,
            heartbeat_point: None,
            standard_offset: standard_offset_seconds(),
            server_offset: 0.0,
            elapsed_time_offset: 0.0,
            deferred: VecDeque::new(),
            holding: false,
            held: Vec::new(),
            event_depth: 0,
            flushing: 0,
            timers: BinaryHeap::new(),
            legacy_timers: BinaryHeap::new(),
            sched_threads: SchedThreads::default(),
            engine_timers: BinaryHeap::new(),
            child_waiters: ChildWaiters::default(),
            child_answers: Vec::new(),
            pathfinding: Vec::new(),
            stand_ins: Vec::new(),
            timer_sequence: 0,
            cancelled: FxHashMap::default(),
            task_states: FxHashMap::default(),
            stale_delays: None,
            stale_bloom: 0,
            thread_scripts: FxHashMap::default(),
            thread_ends: FxHashMap::default(),
            invoke_answers: FxHashMap::default(),
            next_invoke_answer: 0,
            pattern_cache: Vec::new(),
            hooks: [const { None }; Phase::COUNT],
            main_thread: None,
            track_build: false,
            build_clock: false,
            build_start_explicit: false,
            build_work: 0,
            build_work_start: None,
            build_work_end: None,
            studio_build: 0.0,
            studio_instances: 0.0,
            recorded: None,
            recorded_index: 0,
            recorded_clocks: false,
            recorded_wait: 0.0,
            handlers_pending: false,
            reseed_pending: false,
            unseeded_random: None,
            studio_unseeded_random: None,
            randoms: Default::default(),
            display_interval_index: None,
            display_beat_clock: None,
            // (a timing check's probe: os.clock within each frame runs on the probe's multiple of the modelled work, record/run.rs)
            price_scale: crate::cost::device_scale(options.profile.device.kind().name()) * options.clock_probe.unwrap_or(1.0),
        };
        scheduler.edit_mode = options.edit_mode();
        // Scheduler.Configure: RUR_EPOCH=<Unix seconds or ms> pins the wall clock's start
        if let Some(epoch) = std::env::var("RUR_EPOCH").ok().and_then(|v| v.trim().parse::<f64>().ok()) {
            scheduler.epoch_millis = if epoch < 1e11 { epoch * 1000.0 } else { epoch };
            scheduler.epoch_pinned = true;
        }
        if scheduler.frozen_clock {
            scheduler.freeze_wall_clock();
        }
        if options.clock_probe.is_some() {
            scheduler.frozen_clock = false;
        }
        // RUR_CLOCK=<file.json> replays a recorded Studio frame clock instead of the ideal one
        if let Ok(path) = std::env::var("RUR_CLOCK") {
            if !path.is_empty() {
                match std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|text| super::lune_json::decode(&text)) {
                    // (lua::start seeds math.random from random_seed afterwards, as Configure does)
                    Ok(clock) => {
                        scheduler.use_recorded_clock(Some(&clock));
                        scheduler.reseed_pending = false;
                    }
                    Err(error) => eprintln!("rur: RUR_CLOCK {path}: {error}"),
                }
            }
        }
        scheduler
    }

    pub fn add_hook(&mut self, phase: Phase, hook: PhaseHook) {
        let slot = &mut self.hooks[phase as usize];
        let mut list = slot.as_deref().map(<[PhaseHook]>::to_vec).unwrap_or_default();
        list.push(hook);
        *slot = Some(Rc::from(list));
    }

    #[inline]
    fn hooks_of(&self, phase: Phase) -> Option<Rc<[PhaseHook]>> {
        self.hooks[phase as usize].clone()
    }

    /// Scheduler.MainThread: resumptions made from `thread` count as the top level (the build of
    /// a recorded clock's build-time placement). Set by the host after `lua::start`.
    pub fn set_main_thread(&mut self, thread: &LuaThread) {
        self.main_thread = Some(thread.to_pointer() as usize);
    }

    // Clocks: within one phase the clock advances only by the script work charged in it (what the
    // engine calls a script makes cost Studio, crate::cost), and never falls behind the frame's
    // virtual time. A clock that stands still (a loop that only reads it, a clock that takes no
    // charges: before the first frame, a recorded replay) advances by `clock_call_quantum` for each
    // read past `clock_call_allowance` in a row, so a busy loop ends; a clock that moves between reads
    // needs none. A frozen clock counts the reads in a row of one outermost resumption, not of the phase
    // (frozen_clock). A recorded clock replays Studio's values and takes no charges.

    fn begin_phase(&mut self) {
        self.phase_clock_calls = 0;
        self.settle_drift();
        self.last_clock = f64::NEG_INFINITY;
    }

    /// Whether what a busy loop's reads add to a clock that stands still is time that passed. A frozen clock's and a recorded one's
    /// values are the frames' and Studio's: what their reads add is gone at the next phase
    fn keeps_drift(&self) -> bool {
        !self.frozen_clock && self.recorded.is_none()
    }

    /// The clock goes on from where a busy loop's reads took it (it never runs backwards): the loop's time is the frame's, as work is.
    /// (Dropped at the phase's end, a build that read the clock 3,000 times ran 28 ms ahead, the first frame fell back by them, and a
    /// wait begun meanwhile ended that much early against GetServerTimeNow.)
    fn settle_drift(&mut self) {
        let drift = std::mem::take(&mut self.clock_drift);
        if drift > 0.0 && self.keeps_drift() {
            let reached = self.last_clock + drift;
            if self.charging {
                self.cpu = self.cpu.max(reached);
            } else {
                self.carry = self.carry.max(reached);
            }
        }
    }

    /// Whether a running game's frames last as long as the work in them (a frame's length at least): a clock that takes charges
    fn runs_on_work(&self) -> bool {
        self.charging && !self.edit_mode && !self.frozen_clock && self.recorded.is_none() && !self.build_clock
    }

    /// A running game's frame begins, `length` of virtual time after the last: a frame lasts as long as its work, so after one that ran
    /// over its length this one starts that much later ([`Scheduler::over`]) and the clock is ahead of the virtual time by it from here
    /// on. A playing client, a server and Studio's edit mode alike start the next frame as soon as the long one's work ends (Studio
    /// 0.747 and 0.748: tools/parity/probes/long_frame.luau). The frames themselves stay where the host steps them.
    fn open_frame(&mut self, length: f64) {
        self.frame_length = length;
        self.over = 0.0;
        if !self.runs_on_work() {
            return;
        }
        let base = self.now + self.stretch;
        let reached = std::mem::replace(&mut self.carry, f64::NEG_INFINITY);
        if reached > base + 1e-9 {
            self.over = reached - base;
            self.stretch += self.over;
        }
        self.cpu = self.now + self.stretch;
    }

    /// The dt a step of the frame gets (`step`: the place of its last start in `late`), where it is not `delta`, the frame's length:
    /// the real time since the step before it began, as a client's and a server's Heartbeat, render step and simulation step each
    /// measure it. A frame after one that ran over its length is longer by that; a step that starts late, behind work that had already
    /// run past the frame's length, is longer by its lateness, and the next one shorter by it (Studio 0.747: 140 ms of work in a
    /// PreSimulation handler gives that frame's Heartbeat 0.156 s and the next one's 0 to 0.001 s; in a Heartbeat handler, the next
    /// Heartbeat 0.140 s).
    fn step_delta(&mut self, step: usize, delta: f64) -> Option<f64> {
        if !self.runs_on_work() {
            return None;
        }
        let late = self.work_clock() + self.clock_drift - (self.now + self.stretch);
        let late = if late > self.frame_length { late } else { 0.0 };
        let before = std::mem::replace(&mut self.late[step], late);
        if self.over == 0.0 && late == 0.0 && before == 0.0 {
            return None;
        }
        Some((delta + self.over + late - before).max(SHORTEST_STEP))
    }

    /// The simulation step's dt (PreAnimation, Stepped, PreSimulation, PostSimulation, the Animator, free flight), and time() moves by
    /// it: the real time since the last one, but never more than 1/15 s. A client's and a server's game time so falls behind os.clock in
    /// a frame longer than that (measured as in [`Self::step_delta`]: after 0.14 s, 0.45 s and 1.3 s of work alike time() and
    /// DistributedGameTime moved 1/15 s, an AnimationTrack's TimePosition too).
    fn game_delta(&mut self, delta: f64) -> f64 {
        match self.step_delta(0, self.frame_length) {
            Some(real) => {
                let step = real.min(LONGEST_GAME_STEP.max(self.frame_length));
                self.game_ahead += step - self.frame_length;
                f32r(step)
            }
            None => delta,
        }
    }

    /// All script work charged so far, in seconds of Studio's time (cost.rs): the engine calls' and the VM's
    /// own, whether or not a clock read took it; the same for the same run, whatever the host's speed.
    pub fn work_total(&self) -> f64 {
        let vm = self.vm_counters.map(|counters| crate::cost::luau(unsafe { &*counters })).unwrap_or(0.0);
        self.work_drained.get() + self.work.get() + vm
    }

    /// Charges `seconds` of script work to the clock (cost.rs).
    #[inline]
    pub fn charge(&self, seconds: f64) {
        if self.muted.get() == 0 {
            crate::cost::tally_charge(seconds);
            crate::boundary::charged(seconds);
            self.work.set(self.work.get() + seconds);
            self.watch_charge(seconds);
        }
    }

    /// A large charge arms the script timeout of the running resumption at once (watchdog.rs `ScriptTimeout::charged`)
    #[inline]
    fn watch_charge(&self, seconds: f64) {
        if let Some(timeout) = &self.timeout {
            timeout.charged(seconds);
        }
    }

    /// Charges `seconds` the engine takes for delivering an event to a handler (the boundary profiler keeps these apart from the
    /// script's own crossings), of the dispatch kind and the price's provenance (`kinds`: cost.rs kind bits).
    #[inline]
    pub fn charge_dispatch(&self, seconds: f64, kinds: u8) {
        if self.muted.get() == 0 {
            crate::cost::tally_charge(seconds);
            crate::boundary::dispatched(seconds);
            self.work.set(self.work.get() + seconds);
            self.watch_charge(seconds);
            if let Some(totals) = &self.kinds {
                totals.add(crate::cost::kind::DISPATCH | kinds, seconds);
            }
        }
    }

    /// Charges `seconds` of the kinds `kinds` names (cost.rs kind bits: a Studio-era or a borrowed price)
    #[inline]
    pub fn charge_kind(&self, seconds: f64, kinds: u8) {
        if self.muted.get() == 0 {
            crate::cost::tally_charge(seconds);
            crate::boundary::charged(seconds);
            self.work.set(self.work.get() + seconds);
            self.watch_charge(seconds);
            if let Some(totals) = &self.kinds {
                totals.add(kinds, seconds);
            }
        }
    }

    /// What the clock multiplies script work by (cost.rs device_scale, and a timing check's factor): a profile reports in these units
    pub fn price_scale(&self) -> f64 {
        self.price_scale
    }

    /// Whether the engine's own Luau is pricing a whole call (charges are dropped)
    pub fn is_muted(&self) -> bool {
        self.muted.get() != 0
    }

    /// Charges `seconds` whether or not the engine's Luau is pricing itself (its own total).
    pub fn charge_priced(&self, seconds: f64) {
        crate::boundary::charged(seconds);
        crate::boundary::add_cost(seconds);
        self.work.set(self.work.get() + seconds);
        self.watch_charge(seconds);
    }

    /// The work charged since the last take: the engine calls' and the VM's own since then, in the clock's seconds (the device's
    /// scale on it: cost.rs device_scale; the totals, work_total, stay the desktop prices').
    fn take_work(&mut self) -> f64 {
        let mut work = self.work.replace(0.0);
        self.work_drained.set(self.work_drained.get() + work);
        if let Some(counters) = self.vm_counters {
            let total = crate::cost::luau(unsafe { &*counters });
            work += total - self.vm_charged;
            self.vm_charged = total;
        }
        work * self.price_scale
    }

    /// A frame begins: its first read starts from its own time, unless the work before it ran past
    /// that; then the clock is stretched by as much from there on (Studio's frame would have lasted
    /// that long; the frames themselves stay at their fixed or replayed times), so it never runs
    /// backwards. A running game's frame takes it in at its start ([`Self::open_frame`]), an edit-mode one at its first read.
    /// Work before the first frame (a story's or harness's build) is not charged: Studio's build
    /// takes time ree does not model (a recorded clock's build placement does).
    fn begin_frame_work(&mut self) {
        self.settle_drift();
        let end = self.cpu.max(self.now + self.stretch) + self.take_work();
        if self.charging {
            self.carry = self.carry.max(end);
        }
        self.charging = true;
        self.cpu = f64::NEG_INFINITY;
    }

    /// Virtual seconds since the engine started plus the script work charged (and the busy-loop
    /// drift of the current phase); during a recorded clock's build placement, the build's progress.
    pub fn elapsed(&mut self) -> f64 {
        let now = self.work_clock();
        // Only a clock that stands still drifts (a loop that reads it and nothing else, or a clock that
        // takes no charges): a read that finds it moved is a read of real work, however many a phase
        // holds. Every read past 256 billed 10 us, which made a spawn replay's os.clock brackets cost
        // 7x their Studio time.
        if now > self.last_clock {
            self.last_clock = now;
            self.phase_clock_calls = 0;
        } else {
            self.phase_clock_calls += 1;
            if self.phase_clock_calls > self.clock_call_allowance {
                self.clock_drift += self.clock_call_quantum;
            }
        }
        now + self.clock_drift
    }

    /// [`Self::elapsed`] without the drift of a clock read: the virtual time plus the script work charged.
    fn work_clock(&mut self) -> f64 {
        let work = self.take_work();
        if self.build_clock {
            self.build_now()
        } else if self.recorded.is_some() || !self.charging || self.frozen_clock {
            self.now
        } else {
            let base = self.now + self.stretch;
            if self.carry > base {
                self.stretch += self.carry - base;
            }
            self.carry = f64::NEG_INFINITY;
            self.cpu = (self.cpu + work).max(self.now + self.stretch);
            self.cpu
        }
    }

    /// When a call made now is made, on the timers' time: in a running game the clock os.clock reads, so a wait lasts what the clock
    /// says, whatever a frame's work; edit mode's timers run on the frames' time (its clock's lead over it left out). A clock that takes
    /// no charges (recorded, frozen, before the first frame, a placed build) gives the frame's time.
    fn call_time(&mut self) -> f64 {
        if self.build_clock {
            return self.now;
        }
        let clock = self.work_clock();
        let time = self.now + (clock - (self.now + self.stretch)).max(0.0) + if self.keeps_drift() { self.clock_drift } else { 0.0 };
        if self.edit_mode { time } else { time + self.stretch }
    }

    /// The frame's time on the timers' time ([`Self::call_time`])
    fn frame_time(&self) -> f64 {
        if self.edit_mode { self.now } else { self.now + self.stretch }
    }

    /// A frozen clock also stops the wall clock at the hour the run began (tick(), os.time(), DateTime.now(), GetServerTimeNow): two
    /// runs an hour apart read the same time unless RUR_EPOCH pinned one (differential runs start whenever they are started).
    pub fn freeze_wall_clock(&mut self) {
        self.frozen_clock = true;
        if !self.epoch_pinned {
            self.epoch_millis = FROZEN_EPOCH_MILLIS;
            self.epoch_pinned = true;
        }
    }

    /// time() in a running game: the time of the frame's simulation step, which moves at PreAnimation. Until then (the frame's
    /// start: what the other side sent, the legacy wait / delay / spawn resumptions and the deferred work they leave) it reads the
    /// last frame's, as a playing client and a server do (Studio 0.747, tools/parity/probes/resumption_time.luau and
    /// probes/loopback/remote_time.luau), equal to Workspace.DistributedGameTime there; the frame's clock is `now` all along. A frame
    /// that ran over its length moves it on by no more than 1/15 s ([`Self::game_delta`])
    pub fn time(&self) -> f64 {
        self.time_behind.unwrap_or(self.now + self.game_ahead)
    }

    /// Set the shared game-time origin before a running physics replay mounts its place.
    pub(crate) fn set_initial_game_time(&mut self, seconds: f64) {
        self.game_ahead = seconds;
        self.game_time = Some(seconds);
    }

    /// time() on the virtual clock's timeline (a recording's frames): the frame's virtual time where time() reads the frame's, the
    /// last frame's where it still reads that one (a running game's frame start, before its simulation step). What frames that ran
    /// over their length put time() ahead by ([`Self::game_ahead`]) is left out.
    pub fn time_on_frames(&self) -> f64 {
        self.time() - self.game_ahead
    }

    /// How far time() has run ahead of the virtual clock: what a running game's frames that ran over their length added to it.
    pub fn game_ahead(&self) -> f64 {
        self.game_ahead
    }

    /// os.clock() at the frame's time, before the work charged in the frame, without taking a reading (a reading moves the clock's
    /// work into it and counts against the busy-loop allowance)
    pub fn frame_clock(&self) -> f64 {
        self.clock_base + self.now + self.stretch
    }

    /// os.clock()
    pub fn clock(&mut self) -> f64 {
        self.clock_base + self.elapsed()
    }

    /// elapsedTime()
    pub fn elapsed_time(&mut self) -> f64 {
        self.clock_base + self.elapsed_time_offset + self.elapsed()
    }

    /// Whether the wall clock this scheduler took reads the same now: its hour and the zone's offset,
    /// unless pinned (a recording run ahead of its job: record/prepare.rs).
    pub fn wall_clock_current(&self) -> bool {
        self.epoch_pinned || (self.epoch_millis == current_hour_millis() && self.standard_offset == standard_offset_seconds())
    }

    /// DateTime.now() / os.time() (whole milliseconds)
    pub fn unix_millis(&mut self) -> f64 {
        (self.epoch_millis + self.elapsed() * 1000.0).floor()
    }

    /// workspace:GetServerTimeNow()
    pub fn unix_time(&mut self) -> f64 {
        (self.epoch_millis + self.elapsed() * 1000.0) / 1000.0 + self.server_offset
    }

    /// tick()
    pub fn tick(&mut self) -> f64 {
        (self.epoch_millis + self.elapsed() * 1000.0) / 1000.0 + self.standard_offset
    }

    /// Scheduler.BeginMount (the host reseeds math.random from `random_seed` right after): the
    /// wall clock is taken again when the story mounts, and a placed build starts here.
    pub fn begin_mount(&mut self) {
        if !self.epoch_pinned {
            self.epoch_millis = current_hour_millis();
        }
        if self.track_build {
            self.build_start_explicit = true;
            self.build_work_start = Some(self.build_work);
        }
    }

    // Build-time placement (recorded clock only). Progress through the story build is counted in
    // instance creations (NoteBuildWork, from every instance creation): Studio and the offline run
    // create the same instances in the same order, so the count is a deterministic stand-in for
    // the build's elapsed time. The build is the last resumption the main thread makes outside a
    // deferred flush before the first Heartbeat, unless BeginMount marks its start. In Studio the
    // calls a story makes while it is built happen over the build (fixtures/anim-mount.luau),
    // while the offline build takes no virtual time: timers created during it are placed, once it
    // is over, at the same fraction of Studio's build as the instances created before them are of
    // the build's instances; clock reads during the build use the instances Studio's build made
    // as the total.

    /// Scheduler.NoteBuildWork: an instance was created (engine::instance::create).
    #[inline]
    pub fn note_build_work(&mut self) {
        if self.track_build {
            self.build_work += 1;
        }
    }

    /// NoteBuildWork for `count` instances at once (a model imported lazily counts all of its
    /// instances when it is imported, as making them then would).
    pub fn note_build_work_many(&mut self, count: u32) {
        if self.track_build {
            self.build_work += count as u64;
        }
    }

    /// Scheduler.TracksBuild
    pub fn tracks_build(&self) -> bool {
        self.track_build
    }

    fn build_now(&self) -> f64 {
        if let (true, Some(start)) = (self.studio_instances > 0.0, self.build_work_start) {
            let fraction = ((self.build_work as f64 - start as f64) / self.studio_instances).clamp(0.0, 1.0);
            return -(1.0 - fraction) * self.studio_build;
        }
        -self.studio_build / 2.0
    }

    fn place_build(&mut self) {
        self.track_build = false;
        self.build_clock = false;
        self.now = 0.0;
        let (Some(start), Some(finish)) = (self.build_work_start, self.build_work_end) else { return };
        if self.studio_build <= 0.0 {
            return;
        }
        let studio_build = self.studio_build;
        let placed = |created: u64| {
            let fraction = if finish > start { ((created as f64 - start as f64) / (finish as f64 - start as f64)).clamp(0.0, 1.0) } else { 0.5 };
            -(1.0 - fraction) * studio_build
        };
        for heap in [&mut self.timers, &mut self.legacy_timers] {
            let mut entries = std::mem::take(heap).into_vec();
            for entry in &mut entries {
                if let Some(created) = entry.created_work.take() {
                    let call = placed(created);
                    entry.due = call + (entry.due - entry.started);
                    entry.started = call;
                }
            }
            *heap = BinaryHeap::from(entries);
        }
        let mut entries = std::mem::take(&mut self.engine_timers).into_vec();
        for entry in &mut entries {
            if let Some(created) = entry.created_work.take() {
                let call = placed(created);
                entry.due = call + (entry.due - entry.started);
                entry.started = call;
            }
        }
        self.engine_timers = BinaryHeap::from(entries);
    }

    // Deferred queue

    /// Below Roblox's cut of a chain of deferred work: events fired from deferred handlers and task.defer calls from
    /// deferred threads share one depth, and nothing deeper than [`MAX_REENTRANCY`] runs.
    pub fn can_defer_event(&self) -> bool {
        self.event_depth < MAX_REENTRANCY
    }

    pub fn defer(&mut self, target: JobTarget, args: Vec<Value>) {
        self.defer_costing(target, args, 0.0);
    }

    /// Holds what is deferred from now (`on`) for a later point, or stops: a server's style pass's signals wait for its Heartbeat
    /// handlers (styles/resolve.rs, heartbeat_timers takes them in)
    pub(crate) fn hold(&mut self, on: bool) {
        self.holding = on;
    }

    /// task.defer: one level deeper than the thread that calls it (a chain of them is cut at [`MAX_REENTRANCY`]).
    pub fn defer_task(&mut self, target: JobTarget, args: Vec<Value>) {
        self.event_depth += 1;
        self.defer_costing(target, args, 0.0);
        self.event_depth -= 1;
    }

    fn defer_costing(&mut self, target: JobTarget, args: Vec<Value>, resume_cost: f64) {
        self.defer_signal(target, args, resume_cost, NO_SIGNAL);
    }

    fn defer_signal(&mut self, target: JobTarget, args: Vec<Value>, resume_cost: f64, signal: SignalId) {
        self.defer_signal_from(target, args, resume_cost, signal, None);
    }

    fn defer_signal_from(
        &mut self,
        target: JobTarget,
        args: Vec<Value>,
        resume_cost: f64,
        signal: SignalId,
        sender_vm: Option<super::lua::vms::Vm>,
    ) {
        let queued = QueuedJob {
            job: Job { target, args, event_depth: self.event_depth, signal, resume_cost },
            sender_vm,
        };
        if self.holding {
            self.held.push(queued);
        } else {
            self.deferred.push_back(queued);
        }
    }

    pub fn defer_event(&mut self, target: JobTarget, args: Vec<Value>) {
        self.defer_event_costing(target, args, 0.0);
    }

    /// [`Self::defer_event`] for a job whose resume costs `resume_cost` seconds of script work when it runs
    pub fn defer_event_costing(&mut self, target: JobTarget, args: Vec<Value>, resume_cost: f64) {
        self.event_depth += 1;
        self.defer_costing(target, args, resume_cost);
        self.event_depth -= 1;
    }

    /// An Actor's message to a serial binding of the topic `signal`: a job at the sender's depth that queues the handler when it runs
    /// (lua/actors.rs)
    pub fn post(&mut self, connection: ConnectionId, signal: SignalId, args: Vec<Value>) {
        self.defer_signal(JobTarget::Post(connection), args, 0.0, signal);
    }

    /// A handler (or waiting thread) of `signal`, one level deeper than what fired it; one past the cut is refused
    /// when its turn comes (run_job), as Roblox reports it for the handler it would call
    pub fn defer_handler(&mut self, target: JobTarget, args: Vec<Value>, resume_cost: f64, signal: SignalId) {
        self.defer_handler_from(target, args, resume_cost, signal, None);
    }

    /// [`Self::defer_handler`] carrying the sending VM when an argument holds a function in a split DataModel (lua/vms.rs)
    pub(crate) fn defer_handler_from(
        &mut self,
        target: JobTarget,
        args: Vec<Value>,
        resume_cost: f64,
        signal: SignalId,
        sender_vm: Option<super::lua::vms::Vm>,
    ) {
        self.event_depth += 1;
        self.defer_signal_from(target, args, resume_cost, signal, sender_vm);
        self.event_depth -= 1;
    }

    pub fn has_deferred(&self) -> bool {
        !self.deferred.is_empty()
    }

    /// Queued jobs (diagnostics: census.rs)
    pub fn deferred_len(&self) -> usize {
        self.deferred.len() + self.held.len()
    }

    /// task.defer of a thread parked in `sched_threads` at `slot`: one level deeper than the caller.
    pub(crate) fn defer_task_slot(&mut self, slot: u32, args: Vec<Value>) {
        self.event_depth += 1;
        self.defer_costing(JobTarget::ThreadSlot(slot), args, 0.0);
        self.event_depth -= 1;
    }

    /// task.delay / task.wait of a thread parked in `sched_threads` at `slot`.
    pub(crate) fn schedule_call_slot(&mut self, kind: TimerKind, delay: f64, slot: u32, args: Vec<Value>) {
        let started = self.call_time();
        self.timer_sequence += 1;
        let wait = if delay.is_nan() { 0.0 } else { delay.max(0.0) };
        let timer = Timer {
            due: started + wait,
            sequence: self.timer_sequence,
            thread: TimerThread::Slot(slot),
            args,
            started,
            kind,
            created_work: (self.track_build && self.heartbeat_count == 0).then_some(self.build_work),
        };
        self.timers.push(timer);
    }

    /// Registers the Luau table that roots fast-path scheduled threads (`globals::start`).
    pub(crate) fn hold_threads_in(&mut self, lua: &Lua, table: LuaTable) -> LuaResult<()> {
        self.sched_threads.hold_in(lua, table)
    }

    /// The threads the scheduler will resume, with what holds each ("timer" for task.wait, "delay", "legacy"
    /// for wait / spawn / delay, "deferred", "path" for a pathfinding call, "answer" for an
    /// unemulated method's, "child" for WaitForChild) and when it is due (diagnostics: census.rs).
    pub fn visit_waiting(&self, visit: &mut dyn FnMut(&LuaThread, &'static str, f64)) {
        for (heap, legacy) in [(&self.timers, false), (&self.legacy_timers, true)] {
            for timer in heap.iter() {
                let kind = match (legacy, timer.kind) {
                    (true, _) => "legacy",
                    (false, TimerKind::Delay) => "delay",
                    (false, _) => "timer",
                };
                match &timer.thread {
                    TimerThread::Owned(thread) => {
                        if !self.is_cancelled(thread) {
                            visit(thread, kind, timer.due);
                        }
                    }
                    TimerThread::Slot(slot) => {
                        if !self.is_cancelled_ptr(self.sched_threads.ptr_of(*slot))
                            && let Some(thread) = self.sched_threads.get_thread(*slot)
                        {
                            visit(&thread, kind, timer.due);
                        }
                    }
                }
            }
        }
        for queued in self.deferred.iter().chain(&self.held) {
            match &queued.job.target {
                JobTarget::Thread(thread) | JobTarget::Hop(thread) => visit(thread, "deferred", self.now),
                JobTarget::ThreadSlot(slot) => {
                    if let Some(thread) = self.sched_threads.get_thread(*slot) {
                        visit(&thread, "deferred", self.now);
                    }
                }
                _ => {}
            }
        }
        for answer in self.invoke_answers.values().filter(|answer| !self.is_cancelled(&answer.caller)) {
            visit(&answer.caller, "deferred", self.now);
        }
        for request in self.pathfinding.iter().filter(|request| !self.is_cancelled(&request.thread)) {
            visit(&request.thread, "path", request.due.unwrap_or(self.now));
        }
        for waiting in self.stand_ins.iter().filter(|waiting| !self.is_cancelled(&waiting.thread)) {
            visit(&waiting.thread, "answer", self.now);
        }
        let waiters = self.child_waiters.by_key.values().map(|waiter| &waiter.thread);
        for thread in waiters.chain(self.child_answers.iter().map(|(thread, _)| thread)).filter(|thread| !self.is_cancelled(thread)) {
            visit(thread, "child", self.now);
        }
    }

    // Timers

    fn schedule(&mut self, legacy: bool, kind: TimerKind, delay: f64, thread: LuaThread, args: Vec<Value>, started: f64) {
        self.timer_sequence += 1;
        // NaN and negative delays resume at the next Heartbeat
        let wait = if delay.is_nan() { 0.0 } else { delay.max(0.0) };
        let timer = Timer {
            due: started + wait,
            sequence: self.timer_sequence,
            thread: TimerThread::Owned(thread),
            args,
            started,
            kind,
            created_work: (self.track_build && self.heartbeat_count == 0).then_some(self.build_work),
        };
        if legacy {
            self.legacy_timers.push(timer);
        } else {
            self.timers.push(timer);
        }
    }

    /// A thread an engine call parks on the task queue for `delay` (EditableMesh's load), counted from the moment of the call
    pub fn schedule_task(&mut self, kind: TimerKind, delay: f64, thread: LuaThread, args: Vec<Value>) {
        self.schedule_call(kind, delay, thread, args);
    }

    /// One of the engine's own timers, `delay` from the moment of the call (none, NaN or less: the next step).
    ///
    /// Debris lifetimes and WaitForChild's timeouts count from the call, as the waits do (Studio 0.747 and 0.748: the 56 of 560 begun
    /// after 60 to 160 ms of work in their frame count from the call), and come due at the engine's timer step ([`engine_timers`]) on
    /// what elapsedTime() reads: the host's coarse tick (about 1 ms on the PC measured, so up to 4 ms behind os.clock; 15.6 ms
    /// where no process asked for a finer one), which ends a few of them a frame before or after a task.delay of the same length
    /// (roblox-sim 0.747, a client and a server, 1,200 lifetimes: the frames elapsedTime() gives match 98 %, os.clock's 95 %; one
    /// server run of 2026-11-29 ended 14 up to 10.9 ms early). ree's clock has no tick: they end where os.clock says.
    fn schedule_engine(&mut self, delay: f64, job: EngineJob) {
        let started = self.call_time();
        self.timer_sequence += 1;
        let wait = if delay.is_nan() { 0.0 } else { delay.max(0.0) };
        self.engine_timers.push(EngineTimer {
            due: started + wait,
            sequence: self.timer_sequence,
            started,
            created_work: (self.track_build && self.heartbeat_count == 0).then_some(self.build_work),
            job,
        });
    }

    /// Debris:AddItem: the engine's timer step destroys `item` once `lifetime` has passed ([`Self::schedule_engine`]); a lifetime of
    /// 0 or less at the next step, never in the call (measured, roblox-sim 0.747, a client and a server:
    /// tools/parity/probes/waiter_expiry.luau)
    pub fn add_debris(&mut self, item: InstanceId, lifetime: f64) {
        self.schedule_engine(lifetime, EngineJob::Debris(item));
    }

    #[inline]
    pub(crate) fn child_waiters_empty(&self) -> bool {
        self.child_waiters.is_empty()
    }

    /// A script's task.delay / task.wait: it counts from the moment of the call and resumes at the first resumption
    /// phase at least that far on (measured in roblox-sim's Studio 0.746 client and server,
    /// tools/parity/probes/task_delay_time.luau: 5,000 delays and waits from Heartbeat and RenderStepped handlers and
    /// resumed threads; the phase's time is read just before its first thread). A delay of whole frames started after
    /// any script work in a frame so takes one frame more, and task.wait returns a little less than whole frames.
    pub fn schedule_call(&mut self, kind: TimerKind, delay: f64, thread: LuaThread, args: Vec<Value>) {
        let started = self.call_time();
        self.schedule(false, kind, delay, thread, args, started);
    }

    fn legacy_delay(&self, duration: Option<f64>) -> f64 {
        let wait = duration.unwrap_or(0.0);
        let wait = if wait.is_nan() { 0.0 } else { wait };
        wait.max(self.legacy_minimum_wait)
    }

    /// wait() / spawn() / delay(): resume at the first frame's start at least 0.03 s after the call, counted from the moment of the call
    /// as task.wait's is (Studio 0.747, a client and a server: of 560 waits begun after 0 to 160 ms of work in their frame none ended
    /// early against os.clock, and wait() returned what os.clock had moved)
    pub fn schedule_legacy(&mut self, kind: TimerKind, duration: Option<f64>, thread: LuaThread) {
        let delay = self.legacy_delay(duration);
        let started = self.call_time();
        self.schedule(true, kind, delay, thread, Vec::new(), started);
    }

    pub fn next_timer_due(&self) -> Option<f64> {
        match (self.timers.peek(), self.legacy_timers.peek()) {
            (Some(a), Some(b)) => Some(a.due.min(b.due)),
            (Some(a), None) => Some(a.due),
            (None, Some(b)) => Some(b.due),
            (None, None) => None,
        }
    }

    /// task.cancel of a thread it could not close: the scheduler never resumes it again. Entries go once their thread
    /// is dead, so the list holds only live threads (keyed by a bare address that was never released, a new
    /// thread allocated where a collected cancelled one had been was never resumed, and its task.defer was lost).
    pub fn cancel(&mut self, thread: &LuaThread) {
        if !self.thread_ends.is_empty() {
            self.thread_ends.remove(&(thread.to_pointer() as usize));
        }
        if self.cancelled.len() >= 64 && self.cancelled.len().is_power_of_two() {
            self.cancelled.retain(|_, listed| matches!(listed.status(), LuaThreadStatus::Resumable | LuaThreadStatus::Running));
        }
        if matches!(thread.status(), LuaThreadStatus::Resumable | LuaThreadStatus::Running) {
            self.cancelled.insert(thread.to_pointer() as usize, thread.clone());
        }
    }

    /// Fast cancel for a thread already closed/reset via `lua_resetthread` (cannot be Resumable or Running).
    #[inline]
    pub(crate) fn cancel_closed_ptr(&mut self, ptr: usize) {
        if !self.thread_ends.is_empty() {
            self.thread_ends.remove(&ptr);
        }
        if !self.task_states.is_empty() {
            self.task_states.remove(&ptr);
        }
    }

    /// Fast task-state check by raw thread pointer: `Ok(state)` when resolved without touching `stale_delays`, `Err(())` if `stale_delays` must be checked.
    #[inline]
    pub(crate) fn task_state_ptr_fast(&self, ptr: usize) -> Result<Option<&'static str>, ()> {
        if let Some(state) = (!self.task_states.is_empty()).then(|| self.task_states.get(&ptr).copied()).flatten() {
            return Ok(Some(state));
        }
        if self.stale_delays.is_some() {
            let bits = Self::stale_bits(ptr);
            if (self.stale_bloom & bits) == bits {
                return Err(());
            }
        }
        Ok(None)
    }

    #[inline]
    pub(crate) fn set_task_state_ptr(&mut self, ptr: usize, state: &'static str) {
        self.task_states.insert(ptr, state);
    }

    #[inline]
    pub(crate) fn clear_task_state_ptr(&mut self, ptr: usize) {
        if !self.task_states.is_empty() {
            self.task_states.remove(&ptr);
        }
    }

    #[inline]
    fn queued_state_ptr(&self, ptr: usize) -> Option<&'static str> {
        if self.task_states.is_empty() {
            return None;
        }
        self.task_states.get(&ptr).copied()
    }

    #[inline]
    pub(crate) fn set_thread_script_ptr(&mut self, ptr: usize, script: InstanceId) {
        self.thread_scripts.insert(ptr, script);
    }

    #[inline]
    pub(crate) fn clear_thread_script_ptr(&mut self, ptr: usize) {
        if !self.thread_scripts.is_empty() {
            self.thread_scripts.remove(&ptr);
        }
    }

    #[inline]
    pub(crate) fn is_cancelled_ptr(&self, ptr: usize) -> bool {
        !self.cancelled.is_empty() && self.cancelled.contains_key(&ptr)
    }

    #[inline]
    fn stale_bits(ptr: usize) -> u64 {
        let h = (ptr as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        (1u64 << ((h >> 58) & 63)) | (1u64 << ((h >> 52) & 63))
    }

    /// The task-library state of a thread task.defer or task.delay queued and that has not resumed since: Roblox
    /// refuses to queue it again, `Cannot call task.defer on a thread that is already 'deferred' in the task library`
    /// (task.spawn, task.defer and task.delay alike; measured in a playing client, Studio 0.744:
    /// tools/parity/probes/task_order.luau).
    pub fn task_state(&self, thread: &LuaThread) -> Option<&'static str> {
        let ptr = thread.to_pointer() as usize;
        if let Some(state) = (!self.task_states.is_empty()).then(|| self.task_states.get(&ptr).copied()).flatten() {
            return Some(state);
        }
        let stale = self.stale_delays.as_ref()?;
        let bits = Self::stale_bits(ptr);
        if (self.stale_bloom & bits) != bits {
            return None;
        }
        stale.raw_get::<bool>(thread).unwrap_or(false).then_some("delayed")
    }

    pub fn set_task_state(&mut self, thread: &LuaThread, state: &'static str) {
        self.task_states.insert(thread.to_pointer() as usize, state);
    }

    /// The thread resumes (or was cancelled): it may be queued again.
    pub fn clear_task_state(&mut self, thread: &LuaThread) {
        if !self.task_states.is_empty() {
            self.task_states.remove(&(thread.to_pointer() as usize));
        }
    }

    /// The state of a thread a task.defer or a timer holds now, without the stale 'delayed' ones ([`Scheduler::task_state`])
    fn queued_state(&self, thread: &LuaThread) -> Option<&'static str> {
        if self.task_states.is_empty() {
            return None;
        }
        self.task_states.get(&(thread.to_pointer() as usize)).copied()
    }

    /// A task.delay came due on `thread`, which could not run: it stays 'delayed' ([`Scheduler::stale_delays`])
    fn keep_delayed(&mut self, lua: &Lua, thread: &LuaThread) -> LuaResult<()> {
        let ptr = thread.to_pointer() as usize;
        if self.task_states.remove(&ptr) != Some("delayed") {
            return Ok(());
        }
        if self.stale_delays.is_none() {
            let stale = lua.create_table()?;
            let weak = lua.create_table()?;
            weak.raw_set("__mode", "k")?;
            stale.set_metatable(Some(weak))?;
            self.stale_delays = Some(stale);
        }
        self.stale_bloom |= Self::stale_bits(ptr);
        self.stale_delays.as_ref().map_or(Ok(()), |stale| stale.raw_set(thread, true))
    }

    pub fn set_thread_script(&mut self, thread: &LuaThread, script: InstanceId) {
        self.thread_scripts.insert(thread.to_pointer() as usize, script);
    }

    pub fn thread_script(&self, thread: &LuaThread) -> Option<InstanceId> {
        self.thread_scripts.get(&(thread.to_pointer() as usize)).copied()
    }

    pub fn clear_thread_script(&mut self, thread: &LuaThread) {
        if !self.thread_scripts.is_empty() {
            self.thread_scripts.remove(&(thread.to_pointer() as usize));
        }
    }

    /// `thread` (suspended) ends later: hand its outcome to `end` when [`resume`] sees it return or raise
    /// The threads the scheduler's resumptions are running now, outermost first (their states)
    pub(crate) fn visit_resuming(&self, visit: &mut dyn FnMut(*mut mlua::ffi::lua_State)) {
        for &thread in &self.resuming {
            visit(thread as *mut mlua::ffi::lua_State);
        }
    }

    pub(crate) fn await_end(&mut self, thread: &LuaThread, end: ThreadEnd) {
        self.thread_ends.insert(thread.to_pointer() as usize, (thread.clone(), end));
    }

    pub fn is_cancelled(&self, thread: &LuaThread) -> bool {
        !self.cancelled.is_empty() && self.cancelled.contains_key(&(thread.to_pointer() as usize))
    }

    /// The Heartbeat dts of one `delta`-long frame (FrameBeats): the pattern's beats (scaled to
    /// the frame) plus a completing beat that makes their sum strictly exceed the frame (so a
    /// `> 1/120` style accumulator such as Vide's crosses its thresholds inside the frame), or
    /// uniform 1/HeartbeatRate beats.
    fn frame_beats(&mut self, delta: f64, frame_index: u64) -> Vec<f64> {
        if self.heartbeat_pattern.as_ref().is_some_and(|p| !p.is_empty()) {
            let cache_index = match self.pattern_cache.iter().position(|(d, _)| *d == delta) {
                Some(index) => index,
                None => {
                    let pattern = self.heartbeat_pattern.as_ref().unwrap();
                    let mut frames = Vec::with_capacity(pattern.len());
                    for beats in pattern {
                        let mut dts = Vec::with_capacity(beats.len() + 1);
                        let mut sum = 0.0;
                        for milliseconds in beats {
                            let dt = f32r(milliseconds / 1000.0 * delta * 60.0);
                            dts.push(dt);
                            sum += dt;
                        }
                        let mut last = f32r(delta - sum);
                        while sum + last <= delta {
                            last = next_f32(last);
                        }
                        dts.push(last);
                        frames.push(dts);
                    }
                    let index = self.pattern_cache.len();
                    self.pattern_cache.push((delta, frames));
                    index
                }
            };
            let frames = &self.pattern_cache[cache_index].1;
            return frames[(frame_index % frames.len() as u64) as usize].clone();
        }
        let count = ((delta * self.heartbeat_rate.unwrap_or(60.0) + 0.5).floor() as usize).max(1);
        vec![f32r(delta / count as f64); count]
    }

    // Recorded clock (RUR_CLOCK): a Studio run's frame clock replaces the ideal one.
    //
    // Version 2 (`rur compare`: cli/compare.mjs records it from the story mount to the capture):
    //   { version = 2, time, seed, mount = { start, end, instances }, unix, tick, server, elapsed, events }
    // with Studio's os.clock() at the start and end of the story build (its end is virtual time 0
    // here) and the instances the build left under the target, the Unix time (ms), tick(),
    // GetServerTimeNow() and elapsedTime() read at that moment, and the events in the order
    // Studio ran them:
    //   { "t", clock }                 a Heartbeat's resumption phase (read by a task.wait() loop)
    //   { "h", dt, clock }             the Heartbeat's handlers, with its float32 dt
    //   { "r", dt, clock }             a render step (RenderStepped), with its float32 dt
    //   { "c", clock, call, waited }   the capture: Studio's `task.wait(time)` (called at `call`)
    //                                  resumed in the resumption phase just logged; the run ends there
    // Virtual time is Studio's os.clock() minus the mount's, so timers, os.clock(), tick() and
    // DateTime.now() read what they read in Studio.
    // Version 1 (tools/analysis/anim_clock.py, from a probe log): { events = { { "h" | "r", dt } } },
    // dts only; virtual time advances by the Heartbeat dts.

    /// Scheduler.UseRecordedClock (None = back to the ideal clock). A recorded seed sets
    /// `random_seed` and `reseed_pending`: callers with a Lua state reseed math.random
    /// ([`use_recorded_clock`] does).
    pub fn use_recorded_clock(&mut self, clock: Option<&Json>) {
        self.display_beat_clock = None;
        self.display_interval_index = None;
        let events = match clock {
            None | Some(Json::Null) => None,
            Some(Json::Object(map)) => Some(map.get("events").unwrap_or(&Json::Null)),
            Some(other) => Some(other),
        };
        self.recorded = events.map(|events| {
            Rc::new(match events {
                Json::Array(items) => items.iter().map(RecordedEvent::from_json).collect(),
                _ => Vec::new(),
            })
        });
        self.recorded_index = 0;
        self.handlers_pending = false;
        self.captured = false;
        let Some(Json::Object(clock)) = clock else {
            self.recorded_clocks = false;
            return;
        };
        let mount = clock.get("mount").and_then(Json::as_object);
        self.recorded_clocks = json_number(clock.get("version")) == Some(2.0) && mount.is_some();
        let Some(mount) = mount.filter(|_| self.recorded_clocks) else { return };

        // Studio's clocks at the end of the mount (virtual time 0); the build before it lasted
        // studio_build seconds, and until the offline build is over clock reads follow its
        // progress (build_now)
        let mount_end = json_number(mount.get("end")).unwrap_or(self.clock_origin);
        self.clock_base = mount_end;
        self.studio_build = (mount_end - json_number(mount.get("start")).unwrap_or(mount_end)).max(0.0);
        self.studio_instances = json_number(mount.get("instances")).unwrap_or(0.0);
        if self.heartbeat_count == 0 && self.studio_build > 0.0 {
            self.track_build = true;
            self.build_clock = true;
            self.now = -self.studio_build / 2.0;
        }
        if let Some(unix) = json_number(clock.get("unix")) {
            self.epoch_millis = unix;
            self.epoch_pinned = true;
            if let Some(tick) = json_number(clock.get("tick")) {
                self.standard_offset = tick - unix / 1000.0;
            }
            if let Some(server) = json_number(clock.get("server")) {
                self.server_offset = server - unix / 1000.0;
            }
        }
        if let Some(elapsed) = json_number(clock.get("elapsed")) {
            self.elapsed_time_offset = elapsed - mount_end;
        }
        self.recorded_wait = json_number(clock.get("time")).unwrap_or(0.0);
        if let Some(seed) = json_number(clock.get("seed")) {
            self.random_seed = seed;
            self.reseed_pending = true;
        }
    }

    /// Scheduler.HasRecordedClock
    pub fn has_recorded_clock(&self) -> bool {
        self.recorded.is_some()
    }

    /// Studio's os.clock() value `clock` as virtual time (never backwards).
    fn recorded_at(&self, clock: Option<f64>) -> f64 {
        match clock {
            Some(value) => self.now.max(value - self.clock_base),
            None => self.now,
        }
    }

    /// Scheduler.HasCapturePoint: whether the recorded clock ends at a Studio capture.
    pub fn has_capture_point(&self) -> bool {
        let Some(events) = &self.recorded else { return false };
        events.iter().rev().take(3).any(|event| event.kind == b'c')
    }

    /// Scheduler.ReplayStatus
    pub fn replay_status(&self) -> Option<ReplayStatus> {
        let events = self.recorded.as_ref()?;
        Some(ReplayStatus {
            events: events.len(),
            replayed: self.recorded_index,
            captured: self.captured,
            time: self.now,
            heartbeats: self.heartbeat_count,
            frames: self.frame,
        })
    }

    fn recorded_remaining(&self) -> bool {
        self.recorded.as_ref().is_some_and(|events| self.recorded_index < events.len())
    }
}

// Script execution (these release the state borrow while scripts run)

/// The message of a Luau error as `tostring(message)` shows it (without the traceback mlua
/// appends to errors of resumed threads; tracebacks are reported separately).
pub fn error_message(error: &LuaError) -> String {
    match error {
        LuaError::RuntimeError(message) => match message.rfind("\nstack traceback:\n") {
            Some(index) => message[..index].to_string(),
            None => message.clone(),
        },
        LuaError::CallbackError { cause, .. } => error_message(cause),
        LuaError::SyntaxError { message, .. } => message.clone(),
        LuaError::WithContext { cause, .. } => error_message(cause),
        // mlua's reference stack could not hold a callback's arguments: mlua 0.12 returns this where 0.11 panicked (lua/refs.rs)
        LuaError::StackError => super::lua::refs::message(),
        other => other.to_string(),
    }
}

/// Scheduler.Resume: resumes a suspended, uncancelled thread; errors go to the output with the
/// thread's traceback. Returns whether it ran without error.
pub fn resume(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, args: LuaMultiValue) -> bool {
    resume_thread(lua, engine, thread, args, true, false)
}

/// task.spawn's resumption ([`resume`]): a BindableFunction callback's thread that it takes to its end reads "dead" after, what it
/// returned taken for its invoker and cleared from its stack, where a deferred or a timer's resumption leaves it there ("suspended";
/// measured, a 0.747 playing client and a server: tools/parity/probes/callback_threads.luau)
pub(crate) fn resume_spawned(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, args: LuaMultiValue) -> bool {
    resume_thread(lua, engine, thread, args, true, true)
}

/// Whether a queued thread can run: not cancelled, and suspended. A caller that charges for the resumption asks this first and then
/// resumes with [`resume_ready`], so the thread is checked once.
pub(crate) fn can_resume(engine: &Engine, thread: &LuaThread) -> bool {
    let state = engine.state.borrow();
    state_ready(&state, thread)
}

fn thread_ready(scheduler: &Scheduler, thread: &LuaThread) -> bool {
    !scheduler.is_cancelled(thread) && thread.status() == LuaThreadStatus::Resumable
}

/// A resumption point of the script timeout's (watchdog.rs [`crate::watchdog::point`]) while this lives: a flush of the deferred
/// queue, an engine event's handlers with the flush after them
pub(crate) fn resumption_point(engine: &Engine) -> crate::watchdog::Point {
    crate::watchdog::point(engine.state.borrow().sched.timeout.as_ref())
}

/// What a client logs for a thread the task library cannot resume ([`refused_resume`])
pub const NOT_SUSPENDED: &str = "cannot resume non-suspended coroutine";

/// What task.spawn of a thread it cannot resume raises when it is given arguments (Studio 0.747, a playing client and a server: a
/// thread that returned, died on an error, was cancelled, or is running; tools/parity/probes/task_spawn_dead.luau)
pub const NOT_SUSPENDED_ARGUMENTS: &str = "cannot spawn non-suspended coroutine with arguments";

/// task.spawn of `thread`, which [`can_resume`] said cannot run, or a task.defer / task.delay of it coming due: a thread that
/// returned or was cancelled is left as it is, and one that died on an error, the running one and one resuming another log
/// [`NOT_SUSPENDED`] as an uncaught error of that thread (its stack: where it raised, or where it runs now; ScriptContext.Error
/// with its script), task.spawn at once and the others when they come due. Measured in a 0.747 playing client and a server
/// (tools/parity/probes/task_spawn_dead.luau); the log costs a script what a client spends on it, by the frames of its stack
/// (cost.rs [`crate::cost::not_suspended_logged`]).
pub(crate) fn refused_resume(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread) {
    if engine.state.borrow().sched.is_cancelled(thread) || !matches!(thread.status(), LuaThreadStatus::Error | LuaThreadStatus::Running | LuaThreadStatus::Normal) {
        return;
    }
    // SAFETY: a live thread of the running VM
    let script = unsafe { super::lua::script_of_thread(thread.state()) };
    let script = script.or_else(|| engine.state.borrow().sched.thread_script(thread));
    let trace = super::lua::traceback(lua, thread);
    let frames = trace.as_deref().map_or(0, |trace| crate::stack_frames(trace).len());
    engine.output_error_with_script(NOT_SUSPENDED.into(), trace, script, true);
    engine.state.borrow().sched.charge(crate::cost::not_suspended_logged(frames));
}

/// [`thread_ready`], and not a thread a stopped script's run left waiting (scripts.rs): those never resume
fn state_ready(state: &crate::State, thread: &LuaThread) -> bool {
    thread_ready(&state.sched, thread) && crate::scripts::may_resume(state, thread)
}

/// Resumes a thread [`can_resume`] has just said can run, with no Luau run in between that could have changed that.
pub(crate) fn resume_ready(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, args: LuaMultiValue) -> bool {
    resume_thread(lua, engine, thread, args, false, false)
}

enum ResumeError {
    String(String, Option<InstanceId>),
    /// An error raised before any frame ran on the thread (a legacy spawn's value that is no function)
    Frameless(String),
    LogError(String, Option<InstanceId>),
    /// A value that is no string (a table, nil, a datatype), raised in the script's frames
    NonString(Option<InstanceId>),
    Exhaustion,
    Other(LuaError),
}

/// Extracts a [`ResumeError`] from `thread` after `lua_resume_` returned a non-OK/non-YIELD status.
#[cold]
#[inline(never)]
fn extract_resume_error(lua: &Lua, thread: &LuaThread, status: std::ffi::c_int, log_errors: u64) -> ResumeError {
    use mlua::ffi;
    let thread_state = thread.state();
    if status == ffi::LUA_ERRMEM {
        // SAFETY: `thread_state` is a live thread of `lua`'s VM.
        unsafe { ffi::lua_settop(thread_state, 0) };
        return ResumeError::String("not enough memory".into(), None);
    }
    let mut outcome = ResumeError::NonString(None);
    // SAFETY: `thread_state` is a live errored thread of `lua`'s VM; `state` is the running thread inside `exec_raw`.
    let exec = unsafe {
        lua.exec_raw::<()>((), |state| {
            if ffi::lua_checkstack(thread_state, 4) == 0 {
                outcome = ResumeError::Other(LuaError::StackError);
                return;
            }
            let script = super::lua::script_of_thread(thread_state);
            let kind = ffi::lua_type(thread_state, -1);
            let mut frame: ffi::lua_Debug = std::mem::zeroed();
            let frameless = ffi::lua_getinfo(thread_state, 0, c"".as_ptr(), &mut frame) == 0;
            outcome = match kind {
                ffi::LUA_TSTRING | ffi::LUA_TNUMBER => {
                    ffi::lua_pushvalue(thread_state, -1);
                    let mut len = 0usize;
                    let data = ffi::lua_tolstring(thread_state, -1, &mut len);
                    let text = if data.is_null() {
                        String::new()
                    } else {
                        String::from_utf8_lossy(std::slice::from_raw_parts(data as *const u8, len)).into_owned()
                    };
                    ffi::lua_pop(thread_state, 1);
                    if frameless { ResumeError::Frameless(text) } else { ResumeError::String(text, script) }
                }
                ffi::LUA_TTABLE => {
                    let mut log_text = None;
                    if ffi::lua_getmetatable(thread_state, -1) != 0 {
                        ffi::lua_pushstring(thread_state, c"__tostring".as_ptr());
                        ffi::lua_rawget(thread_state, -2);
                        if ffi::lua_type(thread_state, -1) == ffi::LUA_TFUNCTION {
                            ffi::lua_pushvalue(thread_state, -3);
                            ffi::lua_xmove(thread_state, state, 2);
                            if ffi::lua_pcall(state, 1, 1, 0) == ffi::LUA_OK && ffi::lua_type(state, -1) == ffi::LUA_TSTRING {
                                let mut len = 0usize;
                                let data = ffi::lua_tolstring(state, -1, &mut len);
                                if !data.is_null() {
                                    let text = String::from_utf8_lossy(std::slice::from_raw_parts(data as *const u8, len)).into_owned();
                                    if super::lua::stubs::uncaught_log_error(log_errors, thread, &text) {
                                        log_text = Some(text);
                                    }
                                }
                            }
                            ffi::lua_pop(state, 1);
                        } else {
                            ffi::lua_pop(thread_state, 1);
                        }
                        ffi::lua_pop(thread_state, 1);
                    }
                    match log_text {
                        Some(text) => ResumeError::LogError(text, script),
                        None => ResumeError::NonString(script),
                    }
                }
                ffi::LUA_TUSERDATA => {
                    let is_mlua_error = if ffi::lua_getmetatable(thread_state, -1) != 0 {
                        ffi::lua_pushstring(thread_state, c"__type".as_ptr());
                        ffi::lua_rawget(thread_state, -2);
                        let matches = if ffi::lua_type(thread_state, -1) == ffi::LUA_TSTRING {
                            let mut len = 0usize;
                            let ptr = ffi::lua_tolstring(thread_state, -1, &mut len);
                            !ptr.is_null() && std::slice::from_raw_parts(ptr as *const u8, len) == b"error"
                        } else {
                            false
                        };
                        ffi::lua_pop(thread_state, 2);
                        matches
                    } else {
                        false
                    };
                    if !is_mlua_error {
                        ResumeError::NonString(script)
                    } else {
                        ffi::lua_pushvalue(thread_state, -1);
                        ffi::lua_xmove(thread_state, state, 1);
                        let mut len = 0usize;
                        let data = ffi::luaL_tolstring(state, -1, &mut len);
                        let raw = if data.is_null() {
                            String::new()
                        } else {
                            String::from_utf8_lossy(std::slice::from_raw_parts(data as *const u8, len)).into_owned()
                        };
                        ffi::lua_pop(state, 2);
                        if super::lua::refs::is_exhaustion_text(&raw) {
                            ResumeError::Exhaustion
                        } else {
                            let stripped = match raw.rfind("\nstack traceback:\n") {
                                Some(index) => &raw[..index],
                                None => &raw,
                            };
                            let stripped = stripped.strip_prefix("runtime error: ").unwrap_or(stripped);
                            ResumeError::String(stripped.to_string(), script)
                        }
                    }
                }
                _ => ResumeError::NonString(script),
            };
        })
    };
    match exec {
        Ok(()) => outcome,
        Err(error) => ResumeError::Other(error),
    }
}

/// Zero-allocation argument payload for resuming a Luau thread directly over the C API.
pub(crate) enum ResumeArgs<'a> {
    None,
    OneNum(f64),
    TwoNum(f64, f64),
    Inline(u8, [InlineArg; 2]),
    Values(&'a [Value]),
    Multi(LuaMultiValue),
}

#[inline]
fn value_is_direct_push(v: &Value) -> bool {
    matches!(v, Value::Nil | Value::Bool(_) | Value::Number(_) | Value::Vector3(_) | Value::String(_))
}

#[inline]
fn values_all_direct(args: &[Value]) -> bool {
    args.iter().all(value_is_direct_push)
}

/// Constructs an mlua `LuaThread` from a live raw `lua_State` pointer (cold paths only: uncaught error, refused resume, stale delay, thread_ends).
#[cold]
#[inline(never)]
unsafe fn lua_thread_from_state(lua: &Lua, co: *mut mlua::ffi::lua_State) -> Option<LuaThread> {
    use mlua::ffi;
    unsafe {
        if ffi::lua_checkstack(co, 1) == 0 {
            return None;
        }
        lua.exec_raw::<LuaThread>((), |state| {
            ffi::lua_pushthread(co);
            ffi::lua_xmove(co, state, 1);
        })
        .ok()
    }
}

/// Resumes `thread_state` with `args`, leaving an error's stack intact long enough to inspect both its value type
/// (string/number vs LogService error table vs non-string throw) and its innermost script frame. Answers whether the thread
/// returned (else it yielded); `keep` leaves what it returned on its stack.
fn resume_raw_args(
    lua: &Lua,
    thread_state: *mut mlua::ffi::lua_State,
    thread_opt: Option<&LuaThread>,
    args: ResumeArgs<'_>,
    log_errors: u64,
    keep: bool,
) -> Result<bool, ResumeError> {
    use mlua::ffi;
    let finish_status = |status: std::ffi::c_int| -> Result<bool, ResumeError> {
        match status {
            ffi::LUA_OK | ffi::LUA_YIELD => {
                if !(keep && status == ffi::LUA_OK) {
                    unsafe { ffi::lua_settop(thread_state, 0) };
                }
                Ok(status == ffi::LUA_OK)
            }
            _ => match thread_opt {
                Some(thread) => Err(extract_resume_error(lua, thread, status, log_errors)),
                None => match unsafe { lua_thread_from_state(lua, thread_state) } {
                    Some(thread) => Err(extract_resume_error(lua, &thread, status, log_errors)),
                    None => Err(ResumeError::Other(LuaError::StackError)),
                },
            },
        }
    };
    match args {
        ResumeArgs::None => unsafe {
            if ffi::lua_checkstack(thread_state, 1) == 0 {
                return Err(ResumeError::Other(LuaError::StackError));
            }
            let status = ffi::lua_resume_(thread_state, lua.state(), 0);
            finish_status(status)
        },
        ResumeArgs::OneNum(a) => unsafe {
            if ffi::lua_checkstack(thread_state, 1) == 0 {
                return Err(ResumeError::Other(LuaError::StackError));
            }
            ffi::lua_pushnumber(thread_state, a);
            let status = ffi::lua_resume_(thread_state, lua.state(), 1);
            finish_status(status)
        },
        ResumeArgs::TwoNum(a, b) => unsafe {
            if ffi::lua_checkstack(thread_state, 2) == 0 {
                return Err(ResumeError::Other(LuaError::StackError));
            }
            ffi::lua_pushnumber(thread_state, a);
            ffi::lua_pushnumber(thread_state, b);
            let status = ffi::lua_resume_(thread_state, lua.state(), 2);
            finish_status(status)
        },
        ResumeArgs::Inline(len, args) => unsafe {
            let nargs = len as std::ffi::c_int;
            if ffi::lua_checkstack(thread_state, nargs.max(1)) == 0 {
                return Err(ResumeError::Other(LuaError::StackError));
            }
            for arg in &args[..len as usize] {
                match *arg {
                    InlineArg::Nil => ffi::lua_pushnil(thread_state),
                    InlineArg::Bool(b) => ffi::lua_pushboolean(thread_state, std::ffi::c_int::from(b)),
                    InlineArg::Num(n) => ffi::lua_pushnumber(thread_state, n),
                    InlineArg::Vec3(x, y, z) => ffi::lua_pushvector(thread_state, x, y, z),
                }
            }
            let status = ffi::lua_resume_(thread_state, lua.state(), nargs);
            finish_status(status)
        },
        ResumeArgs::Values(slice) => unsafe {
            let nargs = slice.len() as std::ffi::c_int;
            if ffi::lua_checkstack(thread_state, nargs.max(1)) == 0 {
                return Err(ResumeError::Other(LuaError::StackError));
            }
            for value in slice {
                match value {
                    Value::Nil => ffi::lua_pushnil(thread_state),
                    Value::Bool(b) => ffi::lua_pushboolean(thread_state, std::ffi::c_int::from(*b)),
                    Value::Number(n) => ffi::lua_pushnumber(thread_state, *n),
                    Value::Vector3(v) => ffi::lua_pushvector(thread_state, v.x, v.y, v.z),
                    Value::String(s) => {
                        let bytes = s.as_bytes();
                        ffi::lua_pushlstring_(thread_state, bytes.as_ptr().cast(), bytes.len());
                    }
                    _ => unreachable!("ResumeArgs::Values requires direct-push values"),
                }
            }
            let status = ffi::lua_resume_(thread_state, lua.state(), nargs);
            finish_status(status)
        },
        ResumeArgs::Multi(args) => {
            let nargs = args.len() as std::ffi::c_int;
            let all_prim = args.is_empty()
                || args.iter().all(|v| {
                    matches!(v, LuaValue::Nil | LuaValue::Boolean(_) | LuaValue::Integer(_) | LuaValue::Number(_) | LuaValue::Vector(_))
                });
            if all_prim {
                unsafe {
                    if ffi::lua_checkstack(thread_state, nargs.max(1)) == 0 {
                        return Err(ResumeError::Other(LuaError::StackError));
                    }
                    if nargs > 0 {
                        for value in args.iter() {
                            match value {
                                LuaValue::Nil => ffi::lua_pushnil(thread_state),
                                LuaValue::Boolean(b) => ffi::lua_pushboolean(thread_state, std::ffi::c_int::from(*b)),
                                LuaValue::Integer(n) => ffi::lua_pushinteger(thread_state, *n),
                                LuaValue::Number(n) => ffi::lua_pushnumber(thread_state, *n),
                                LuaValue::Vector(v) => ffi::lua_pushvector(thread_state, v.x(), v.y(), v.z()),
                                _ => unreachable!(),
                            }
                        }
                    }
                    let status = ffi::lua_resume_(thread_state, lua.state(), nargs);
                    return finish_status(status);
                }
            }
            let mut status = ffi::LUA_OK;
            let mut stack_err = false;
            let exec = unsafe {
                lua.exec_raw::<()>(args, |state| {
                    if ffi::lua_checkstack(thread_state, nargs) == 0 {
                        stack_err = true;
                        return;
                    }
                    ffi::lua_xmove(state, thread_state, nargs);
                    status = ffi::lua_resume_(thread_state, state, nargs);
                    if matches!(status, ffi::LUA_OK | ffi::LUA_YIELD) && !(keep && status == ffi::LUA_OK) {
                        ffi::lua_settop(thread_state, 0);
                    }
                })
            };
            if let Err(error) = exec {
                return Err(ResumeError::Other(error));
            }
            if stack_err {
                return Err(ResumeError::Other(LuaError::StackError));
            }
            finish_status(status)
        }
    }
}

/// What an uncaught error that is no string (a table, nil, a datatype) logs
pub const NO_OUTPUT: &str = "Error occurred, no output from Luau.";

/// A RemoteFunction's or a BindableFunction's callback raised `problem` before it first yielded (loopback.luau `Run`: its error
/// handler calls this where the error was raised, the callback's frames still on its thread; a BindableFunction's callback is the
/// bottom of a thread of its own, reported by [`resume_own`] once that thread stopped). A client logs it as it logs an uncaught
/// error, with the callback's own frames as its stack, and fires ScriptContext.Error, a value that is no string as [`NO_OUTPUT`];
/// the caller gets the error as well. Measured in a 0.747 play session's server and client, OnServerInvoke, OnClientInvoke and
/// OnInvoke alike: tools/parity/probes/loopback/remote_callback_errors.luau. The work clock is charged what logging it cost a
/// client (cost.rs [`crate::cost::CALLBACK_ERROR_REPORTED`]).
pub fn report_callback_error(lua: &Lua, engine: &Engine, problem: &LuaValue) {
    // SAFETY: the running thread's state, valid while the error handler runs
    unsafe { report_callback_error_on(lua.state(), engine, problem) }
}

/// [`report_callback_error`] of an error raised on the thread `state`, its frames still on it
///
/// # Safety
/// `state` must be a live thread of the running VM.
unsafe fn report_callback_error_on(state: *mut mlua::ffi::lua_State, engine: &Engine, problem: &LuaValue) {
    let (trace, script) = unsafe { (super::lua::script_traceback_on(state), super::lua::script_of_thread(state)) };
    let message = match problem {
        LuaValue::String(text) => text.to_string_lossy(),
        _ => NO_OUTPUT.into(),
    };
    engine.output_error_with_script(message, Some(trace), script, true);
    engine.state.borrow().sched.charge(crate::cost::CALLBACK_ERROR_REPORTED);
}

/// How a thread [`resume_own`] resumed stopped
pub(crate) enum Ran {
    /// It returned these values (left on its stack as well: a thread whose end a client waited for reads "suspended" after)
    Returned(LuaMultiValue),
    /// It raised this value, reported as the resumption said
    Raised(LuaValue),
    /// It yielded
    Yielded,
}

/// How an error a resumed thread raises is reported
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Report {
    /// As an uncaught error: the Output with the thread's stack, ScriptContext.Error
    Uncaught,
    /// As a callback's error before it first yielded ([`report_callback_error`])
    Callback,
    /// Not at all
    Quiet,
}

/// What a thread's end goes to (Scheduler::await_end)
pub(crate) enum ThreadEnd {
    /// A module's chunk (lua/modules.rs require_run): its outcome finishes the module and wakes its requirers; an error is reported
    /// as an uncaught one
    Module { key: super::lua::modules::RecordKey },
    /// A BindableFunction's or RemoteFunction's callback that yielded (lua/bindable.rs run_own): its outcome, packed as
    /// `table.pack(xpcall(...))` packs one, goes to the function; an error is not reported (measured, a 0.747 client and server:
    /// tools/parity/probes/engine_threads.luau)
    Invoke { finished: LuaFunction, crossed: bool },
    /// A BindableFunction's callback that yielded under direct `R.RunOwn` (lua/bindable.rs `run_own_direct`): avoids allocating
    /// a Luau closure and packed table, queuing `InvokeHop` -> `InvokeResume` directly to `caller` (None for `InvokeApart`).
    InvokeCaller { caller: Option<LuaThread>, crossed: bool },
}

/// Resumes `thread`, a thread of its own whose bottom is a module's chunk or a callback, from the running thread (as a client's
/// require and BindableFunction:Invoke do: the running thread is "normal" meanwhile), and answers how it stopped; an error is
/// reported as `report` says.
pub(crate) fn resume_own(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, args: LuaMultiValue, report: Report) -> Ran {
    resume_core(lua, engine, thread, args, false, report, true, true).unwrap_or(Ran::Yielded)
}

/// [`resume_own`] as a resumption of the scheduler's own (its build placement, nesting depth and script timeout), for a callback
/// the engine runs outside any script's resumption (a RemoteFunction's at the receive point: loopback/remotes.rs)
pub(crate) fn resume_apart(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, args: LuaMultiValue, report: Report) -> Ran {
    resume_core(lua, engine, thread, args, false, report, true, false).unwrap_or(Ran::Yielded)
}

/// Resumes a newly created `task.spawn(fn, ...)` thread directly in C (function + `nargs` already on `co`'s stack;
/// `co` is rooted on `from`'s stack). Zero mlua ref slots, zero `LuaMultiValue` allocation.
///
/// # Safety
/// `from` and `co` must be live threads of `engine`'s VM, with `co` newly created and rooted on `from`'s stack.
pub(crate) unsafe fn resume_spawned_c(
    from: *mut mlua::ffi::lua_State,
    engine: &Engine,
    co: *mut mlua::ffi::lua_State,
    nargs: std::ffi::c_int,
) {
    use mlua::ffi;
    let (top_level, _entered) = {
        let mut state = engine.state.borrow_mut();
        let sched = &mut state.sched;
        let top_level = sched.track_build
            && sched.flushing == 0
            && sched.heartbeat_count == 0
            && sched.main_thread.is_some_and(|main| main == from as usize);
        if top_level && !sched.build_start_explicit {
            sched.build_work_start = Some(sched.build_work);
        }
        if sched.frozen_clock && sched.resume_depth == 0 {
            sched.phase_clock_calls = 0;
        }
        sched.resume_depth += 1;
        sched.resuming.push(co as usize);
        (top_level, crate::watchdog::enter(sched.timeout.as_ref()))
    };
    let log_errors = super::lua::stubs::log_error_texts();
    let resumed = {
        let _resuming = super::lua::refs::Resuming::enter();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            ffi::lua_resume_(co, from, nargs)
        }))
    };
    match resumed {
        Ok(ffi::LUA_OK) => {
            unsafe { ffi::lua_settop(co, 0) };
            let mut state = engine.state.borrow_mut();
            state.sched.resume_depth -= 1;
            state.sched.resuming.pop();
            state.sched.clear_thread_script_ptr(co as usize);
            if top_level {
                state.sched.build_work_end = Some(state.sched.build_work);
            }
        }
        Ok(ffi::LUA_YIELD) => {
            unsafe { ffi::lua_settop(co, 0) };
            let mut state = engine.state.borrow_mut();
            state.sched.resume_depth -= 1;
            state.sched.resuming.pop();
            if top_level {
                state.sched.build_work_end = Some(state.sched.build_work);
            }
        }
        Ok(status) => {
            {
                let mut state = engine.state.borrow_mut();
                state.sched.resume_depth -= 1;
                state.sched.resuming.pop();
            }
            if let Some(lua) = super::lua::raw::engine_lua(engine)
                && let Some(rc_engine) = lua.app_data_ref::<Rc<Engine>>().map(|e| e.clone())
                && let Some(thread) = unsafe { lua_thread_from_state(&lua, co) }
            {
                let err = extract_resume_error(&lua, &thread, status, log_errors);
                report_uncaught(&lua, &rc_engine, &thread, err);
            }
            unsafe { ffi::lua_settop(co, 0) };
            let mut state = engine.state.borrow_mut();
            state.sched.clear_thread_script_ptr(co as usize);
            if top_level {
                state.sched.build_work_end = Some(state.sched.build_work);
            }
        }
        Err(panic) if super::lua::refs::is_exhaustion(&*panic) => {
            {
                let mut state = engine.state.borrow_mut();
                state.sched.resume_depth -= 1;
                state.sched.resuming.pop();
            }
            if let Some(lua) = super::lua::raw::engine_lua(engine)
                && let Some(thread) = unsafe { lua_thread_from_state(&lua, co) }
            {
                let trace = super::lua::traceback(&lua, &thread);
                engine.output("error", super::lua::refs::message(), trace);
            }
            let mut state = engine.state.borrow_mut();
            state.sched.clear_thread_script_ptr(co as usize);
            if top_level {
                state.sched.build_work_end = Some(state.sched.build_work);
            }
        }
        Err(panic) => {
            let mut state = engine.state.borrow_mut();
            state.sched.resume_depth -= 1;
            state.sched.resuming.pop();
            drop(state);
            std::panic::resume_unwind(panic);
        }
    }
}

/// Resumes a ready slot-backed thread `co` (kept rooted on `lua.state()`'s stack by caller) with zero-alloc `args`.
fn resume_slot_ready(lua: &Lua, engine: &Rc<Engine>, co: *mut mlua::ffi::lua_State, args: ResumeArgs<'_>) -> bool {
    let key = co as usize;
    let has_end = {
        let state = engine.state.borrow();
        !state.sched.thread_ends.is_empty() && state.sched.thread_ends.contains_key(&key)
    };
    if has_end
        && let Some(thread) = unsafe { lua_thread_from_state(lua, co) }
    {
        let multi = match args {
            ResumeArgs::None => LuaMultiValue::new(),
            ResumeArgs::OneNum(a) => LuaMultiValue::from_iter([LuaValue::Number(a)]),
            ResumeArgs::TwoNum(a, b) => LuaMultiValue::from_iter([LuaValue::Number(a), LuaValue::Number(b)]),
            ResumeArgs::Inline(len, inline) => inline[..len as usize]
                .iter()
                .map(|a| match *a {
                    InlineArg::Nil => LuaValue::Nil,
                    InlineArg::Bool(b) => LuaValue::Boolean(b),
                    InlineArg::Num(n) => LuaValue::Number(n),
                    InlineArg::Vec3(x, y, z) => LuaValue::Vector(mlua::Vector::new(x, y, z)),
                })
                .collect(),
            ResumeArgs::Values(slice) => slice
                .iter()
                .filter_map(|v| super::lua::convert::to_lua(lua, engine, v).ok())
                .collect(),
            ResumeArgs::Multi(m) => m,
        };
        return resume_thread(lua, engine, &thread, multi, false, false);
    }
    matches!(resume_core_ptr(lua, engine, co, None, args, false, Report::Uncaught, false, false), Some(Ran::Returned(_) | Ran::Yielded))
}

/// `check_ready`: look at the thread first (`resume`), or trust the caller's [`can_resume`] (`resume_ready`). A thread whose end
/// something waits for (Scheduler::await_end) hands its outcome there once it returns or raises (`spawned`: [`resume_spawned`]).
fn resume_thread(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, args: LuaMultiValue, check_ready: bool, spawned: bool) -> bool {
    resume_thread_args(lua, engine, thread, ResumeArgs::Multi(args), check_ready, spawned)
}

fn resume_thread_args(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, args: ResumeArgs<'_>, check_ready: bool, spawned: bool) -> bool {
    let key = thread.to_pointer() as usize;
    let report = {
        let state = engine.state.borrow();
        let ends = &state.sched.thread_ends;
        match if ends.is_empty() { None } else { ends.get(&key) } {
            None => None,
            Some((_, ThreadEnd::Invoke { .. } | ThreadEnd::InvokeCaller { .. })) => Some(Report::Quiet),
            Some((_, ThreadEnd::Module { .. })) => Some(Report::Uncaught),
        }
    };
    let Some(report) = report else {
        return matches!(resume_core_ptr(lua, engine, thread.state(), Some(thread), args, check_ready, Report::Uncaught, false, false), Some(Ran::Returned(_) | Ran::Yielded));
    };
    let ran = resume_core_ptr(lua, engine, thread.state(), Some(thread), args, check_ready, report, true, false);
    let ok = matches!(ran, Some(Ran::Returned(_) | Ran::Yielded));
    if let Some(outcome @ (Ran::Returned(_) | Ran::Raised(_))) = ran {
        let end = engine.state.borrow_mut().sched.thread_ends.remove(&key);
        if let Some((_, end)) = end {
            let invoke = matches!(end, ThreadEnd::Invoke { .. } | ThreadEnd::InvokeCaller { .. });
            thread_ended(lua, engine, end, outcome);
            if spawned && invoke {
                // SAFETY: the thread stopped; what it returned was copied out for its invoker
                unsafe { mlua::ffi::lua_settop(thread.state(), 0) };
            }
        }
    }
    ok
}

/// Hands a waited-for thread's outcome to what waited for it
fn thread_ended(lua: &Lua, engine: &Rc<Engine>, end: ThreadEnd, outcome: Ran) {
    match end {
        ThreadEnd::Module { key } => super::lua::modules::chunk_ended(lua, engine, key, outcome),
        ThreadEnd::Invoke { finished, crossed } => {
            let packed = pack_outcome_for(lua, outcome, crossed).and_then(|packed| finished.call::<()>(packed));
            if let Err(error) = packed {
                engine.output("error", error_message(&error), None);
            }
        }
        ThreadEnd::InvokeCaller { caller: None, .. } => {}
        ThreadEnd::InvokeCaller { caller: Some(caller), crossed } => {
            let (ok, values) = match outcome {
                Ran::Returned(values) => (true, values),
                Ran::Raised(value) => (false, LuaMultiValue::from_iter([value])),
                Ran::Yielded => (true, LuaMultiValue::new()),
            };
            let mark_crossed = crossed
                && ok
                && values.iter().any(|value| matches!(value, LuaValue::Function(_) | LuaValue::Table(_)));
            let mut state = engine.state.borrow_mut();
            state.sched.next_invoke_answer = state.sched.next_invoke_answer.wrapping_add(1);
            let key = state.sched.next_invoke_answer;
            state.sched.invoke_answers.insert(key, InvokeAnswer { caller, ok, mark_crossed, values });
            state.sched.defer(JobTarget::InvokeHop(key), Vec::new());
        }
    }
}

/// An outcome packed as `table.pack(xpcall(...))` packs one: `{ true, ... }` or `{ false, error }`, with `n`, also marking
/// `Crossed = true` (with hash capacity reserved up front so the table never rehashes) when a successful cross-VM callback
/// returns a function or table that may hold one (services.luau `Answer`, lua/vms.rs)
pub(crate) fn pack_outcome_for(lua: &Lua, outcome: Ran, crossed: bool) -> LuaResult<LuaTable> {
    let (ok, values) = match outcome {
        Ran::Returned(values) => (true, values),
        Ran::Raised(value) => (false, LuaMultiValue::from_iter([value])),
        Ran::Yielded => (true, LuaMultiValue::new()),
    };
    let mark_crossed = crossed
        && ok
        && values.iter().any(|value| matches!(value, LuaValue::Function(_) | LuaValue::Table(_)));
    let packed = lua.create_table_with_capacity(values.len() + 1, if mark_crossed { 2 } else { 1 })?;
    packed.raw_set(1, ok)?;
    let count = values.len();
    for (index, value) in values.into_iter().enumerate() {
        packed.raw_set(index + 2, value)?;
    }
    packed.raw_set("n", count + 1)?;
    if mark_crossed {
        packed.raw_set("Crossed", true)?;
    }
    Ok(packed)
}

/// The resumption itself: None when `check_ready` finds the thread can't run. `keep` collects what it returns or raises (left on
/// its stack when it returned). A `nested` one is part of the resumption running now, as a script's coroutine.resume is: it is
/// no resumption of the scheduler's (no build placement, frozen-clock count, nesting depth or script timeout of its own).
#[allow(clippy::too_many_arguments)]
fn resume_core(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, args: LuaMultiValue, check_ready: bool, report: Report, keep: bool, nested: bool) -> Option<Ran> {
    resume_core_ptr(lua, engine, thread.state(), Some(thread), ResumeArgs::Multi(args), check_ready, report, keep, nested)
}

#[allow(clippy::too_many_arguments)]
fn resume_core_ptr(
    lua: &Lua,
    engine: &Rc<Engine>,
    thread_state: *mut mlua::ffi::lua_State,
    thread_opt: Option<&LuaThread>,
    args: ResumeArgs<'_>,
    check_ready: bool,
    report: Report,
    keep: bool,
    nested: bool,
) -> Option<Ran> {
    let (top_level, _entered) = if nested {
        (false, None)
    } else {
        let mut state = engine.state.borrow_mut();
        if check_ready {
            let ready = match thread_opt {
                Some(thread) => state_ready(&state, thread),
                None => {
                    !state.sched.is_cancelled_ptr(thread_state as usize)
                        && unsafe { mlua::ffi::lua_costatus(lua.state(), thread_state) } == mlua::ffi::LUA_COSUS
                        && unsafe { crate::scripts::may_resume_state(&state, thread_state) }
                }
            };
            if !ready {
                return None;
            }
        }
        let sched = &mut state.sched;
        // Build-time placement: a top-level resumption before the first Heartbeat is (part of) the
        // story build
        let top_level = sched.track_build
            && sched.flushing == 0
            && sched.heartbeat_count == 0
            && sched.main_thread.is_some_and(|main| main == lua.state() as usize);
        if top_level && !sched.build_start_explicit {
            sched.build_work_start = Some(sched.build_work);
        }
        // (a frozen clock counts the reads in a row of one outermost resumption: Scheduler::frozen_clock)
        if sched.frozen_clock && sched.resume_depth == 0 {
            sched.phase_clock_calls = 0;
        }
        sched.resume_depth += 1;
        sched.resuming.push(thread_state as usize);
        // (the script timeout times the outermost resumption of a nest: watchdog.rs)
        (top_level, Some(crate::watchdog::enter(sched.timeout.as_ref())))
    };
    let log_errors = super::lua::stubs::log_error_texts();
    let resumed = {
        let _resuming = super::lua::refs::Resuming::enter();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| resume_raw_args(lua, thread_state, thread_opt, args, log_errors, keep)))
    };
    if !nested {
        let mut state = engine.state.borrow_mut();
        state.sched.resume_depth -= 1;
        state.sched.resuming.pop();
    }
    let ran = match resumed {
        Ok(Ok(true)) if keep => Ran::Returned(thread_values_state(lua, thread_state, false)),
        Ok(Ok(true)) => Ran::Returned(LuaMultiValue::new()),
        Ok(Ok(false)) => Ran::Yielded,
        Ok(Err(err)) => {
            let raised = if keep || report == Report::Callback {
                thread_values_state(lua, thread_state, true).pop_front().unwrap_or(LuaValue::Nil)
            } else {
                LuaValue::Nil
            };
            match report {
                Report::Uncaught => match thread_opt {
                    Some(thread) => report_uncaught(lua, engine, thread, err),
                    None => {
                        if let Some(thread) = unsafe { lua_thread_from_state(lua, thread_state) } {
                            report_uncaught(lua, engine, &thread, err);
                        }
                    }
                },
                // SAFETY: the errored thread's state, its frames still on it
                Report::Callback => unsafe { report_callback_error_on(thread_state, engine, &raised) },
                Report::Quiet => {}
            }
            // Clear the errored thread's stack now that its traceback has been taken
            unsafe { mlua::ffi::lua_settop(thread_state, 0) };
            Ran::Raised(raised)
        }
        // mlua's reference stack ran full under this thread (lua/refs.rs): its error, and the run goes on
        Err(panic) if super::lua::refs::is_exhaustion(&*panic) => {
            let trace = match thread_opt {
                Some(thread) => super::lua::traceback(lua, thread),
                None => unsafe { lua_thread_from_state(lua, thread_state) }.and_then(|t| super::lua::traceback(lua, &t)),
            };
            engine.output("error", super::lua::refs::message(), trace);
            Ran::Raised(LuaValue::Nil)
        }
        Err(panic) => std::panic::resume_unwind(panic),
    };
    let still_resumable = unsafe { mlua::ffi::lua_costatus(lua.state(), thread_state) } == mlua::ffi::LUA_COSUS;
    if !still_resumable || top_level {
        let mut state = engine.state.borrow_mut();
        if !still_resumable {
            state.sched.clear_thread_script_ptr(thread_state as usize);
        }
        if top_level {
            state.sched.build_work_end = Some(state.sched.build_work);
        }
    }
    Some(ran)
}

/// The values on a stopped thread's stack (what it returned, or its error on top: `top` takes that one alone), copied to the
/// running thread and left where they are
fn thread_values_state(lua: &Lua, thread_state: *mut mlua::ffi::lua_State, top: bool) -> LuaMultiValue {
    use mlua::ffi;
    // SAFETY: `thread_state` is a live stopped thread of `lua`'s VM.
    unsafe {
        let raw_count = ffi::lua_gettop(thread_state);
        if raw_count == 0 {
            return LuaMultiValue::new();
        }
        let (first, count) = if top { (raw_count, 1) } else { (1, raw_count) };
        let mut all_prim = true;
        for index in first..first + count {
            if !matches!(ffi::lua_type(thread_state, index), ffi::LUA_TNIL | ffi::LUA_TBOOLEAN | ffi::LUA_TNUMBER | ffi::LUA_TVECTOR) {
                all_prim = false;
                break;
            }
        }
        if all_prim {
            let mut out = LuaMultiValue::with_capacity(count as usize);
            for index in first..first + count {
                let value = match ffi::lua_type(thread_state, index) {
                    ffi::LUA_TNIL => LuaValue::Nil,
                    ffi::LUA_TBOOLEAN => LuaValue::Boolean(ffi::lua_toboolean(thread_state, index) != 0),
                    ffi::LUA_TNUMBER => {
                        let n = ffi::lua_tonumber(thread_state, index);
                        let min = mlua::Integer::MIN as f64;
                        if n >= min && n < -min {
                            let i = n as mlua::Integer;
                            if n.to_bits() == (i as f64).to_bits() {
                                LuaValue::Integer(i)
                            } else {
                                LuaValue::Number(n)
                            }
                        } else {
                            LuaValue::Number(n)
                        }
                    }
                    ffi::LUA_TVECTOR => {
                        let v = ffi::lua_tovector(thread_state, index);
                        if v.is_null() {
                            LuaValue::Nil
                        } else {
                            LuaValue::Vector(mlua::Vector::new(*v, *v.add(1), *v.add(2)))
                        }
                    }
                    _ => unreachable!(),
                };
                out.push_back(value);
            }
            return out;
        }
        lua.exec_raw::<LuaMultiValue>((), |state| {
            if ffi::lua_checkstack(thread_state, count) == 0 || ffi::lua_checkstack(state, count) == 0 {
                return;
            }
            for index in first..first + count {
                ffi::lua_pushvalue(thread_state, index);
            }
            ffi::lua_xmove(thread_state, state, count);
        })
        .unwrap_or_default()
    }
}

/// An uncaught error of `thread` (still on its stack), to the Output with the thread's stack and to ScriptContext.Error
fn report_uncaught(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, err: ResumeError) {
    let trace = super::lua::traceback(lua, thread);
    let fallback_script = engine.state.borrow().sched.thread_script(thread);
    match err {
        ResumeError::LogError(message, script) => {
            engine.uncaught_log_error(&message, trace, script.or(fallback_script));
        }
        ResumeError::String(message, script) => {
            if super::lua::refs::is_stack_error_text(&message) && super::lua::refs::at_capacity(engine) {
                engine.output("error", super::lua::refs::message(), trace);
            } else {
                engine.output_error_with_script(message, trace, script.or(fallback_script), true);
            }
        }
        ResumeError::Frameless(message) => {
            engine.output_error_frameless(message, fallback_script);
        }
        ResumeError::NonString(script) => {
            // Non-string uncaught error (table, nil, etc.): logs NO_OUTPUT with its stack and fires
            // ScriptContext.Error with that text and its script (Studio 0.747, a playing client and server, a spawned thread's
            // `error({})`: tools/parity/probes/loopback/remote_callback_errors.luau; logservice.luau; a module's chunk's:
            // engine_threads.luau).
            engine.output_error_with_script(NO_OUTPUT.into(), trace, script.or(fallback_script), true);
        }
        ResumeError::Exhaustion => {
            engine.output("error", super::lua::refs::message(), trace);
        }
        ResumeError::Other(error) => {
            let message = error_message(&error);
            engine.output_error_with_script(message, trace, fallback_script, true);
        }
    }
}

/// A job's arguments as Luau values for the receiver whose VM `receiver` names (asked only when `sender_vm` marks a
/// BindableEvent:Fire carrying a function in a split DataModel, or when a caller wrapped a value in `FromVm`: lua/vms.rs)
fn job_args(
    lua: &Lua,
    engine: &Rc<Engine>,
    args: &[Value],
    sender_vm: Option<super::lua::vms::Vm>,
    receiver: &dyn Fn() -> super::lua::vms::Vm,
) -> LuaResult<LuaMultiValue> {
    let mut values = LuaMultiValue::with_capacity(args.len());
    if args.is_empty() {
        return Ok(values);
    }
    if let Some(from) = sender_vm {
        if receiver() != from {
            for value in args {
                values.push_back(super::lua::vms::value_crossed(lua, engine, value)?);
            }
            return Ok(values);
        }
        for value in args {
            values.push_back(super::lua::convert::to_lua(lua, engine, value)?);
        }
        return Ok(values);
    }
    for value in args {
        values.push_back(super::lua::convert::to_lua(lua, engine, value)?);
    }
    Ok(values)
}

/// RunHandler's Profile.BeginCallback (only with RUR_PROFILE_CALLBACKS=1): the sample of a
/// connection handler about to run, named after its signal.
pub(crate) fn sample_handler(engine: &Engine, signal: SignalId, callback: &LuaFunction) -> Option<profile::Sample> {
    if !profile::sample_callbacks() {
        return None;
    }
    profile::begin_callback(callback, || {
        engine.state.borrow().signals.get(signal).name.to_str_lossy().into_owned()
    })
}

/// The MicroProfiler label of a connection handler: its signal and where the handler is defined
/// ("Heartbeat · ui/button:42"), cached per function
pub(crate) fn handler_label(engine: &Engine, signal: SignalId, callback: &LuaFunction) -> &'static str {
    thread_local! {
        static LABELS: std::cell::RefCell<std::collections::HashMap<(usize, u64), &'static str>> = Default::default();
    }
    let key = (callback.to_pointer() as usize, signal_key(signal));
    if let Some(label) = LABELS.with(|labels| labels.borrow().get(&key).copied()) {
        return label;
    }
    let name = engine.state.borrow().signals.get(signal).name.to_str_lossy().into_owned();
    let info = callback.info();
    let source = info.short_src.or(info.source).unwrap_or_default();
    // The last two path parts are enough to find the script
    let parts: Vec<&str> = source.split(['/', '\\', '.']).filter(|part| !part.is_empty() && *part != "luau" && *part != "lua").collect();
    let short = parts[parts.len().saturating_sub(2)..].join("/");
    let line = info.line_defined.map(|line| format!(":{line}")).unwrap_or_default();
    let label = crate::microprofile::intern(&format!("{name} · {short}{line}"));
    LABELS.with(|labels| {
        let mut labels = labels.borrow_mut();
        if labels.len() > 8192 {
            labels.clear();
        }
        labels.insert(key, label);
    });
    label
}

fn signal_key<T: std::fmt::Debug>(signal: T) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    format!("{signal:?}").hash(&mut hash);
    hash.finish()
}

/// Profile.EndCallback once the handler returned (RunHandler records it after the callback; a
/// handler that yielded is not sampled here).
pub(crate) fn end_handler_sample(sample: Option<profile::Sample>, thread: &LuaThread) {
    if sample.is_some() && thread.status() != LuaThreadStatus::Resumable {
        profile::end_callback(sample);
    }
}

/// Charges the engine's dispatch of a handler or its resumption of a thread, `seconds` of the dispatch kind (and `kinds`' provenance),
/// booked to `thread` while a profile steps: the line it waited on, or its function's first line (a handler's new thread)
pub(crate) fn charge_dispatch_to(lua: &Lua, engine: &Rc<Engine>, thread: &LuaThread, seconds: f64, kinds: u8) {
    charge_dispatch_to_state(lua, engine, thread.state(), seconds, kinds);
}

#[inline]
fn charge_dispatch_to_state(lua: &Lua, engine: &Rc<Engine>, thread_state: *mut mlua::ffi::lua_State, seconds: f64, kinds: u8) {
    if seconds == 0.0 {
        return;
    }
    if crate::profiler::attribution::on() {
        // (both are the running VM's threads)
        unsafe { crate::profiler::attribution::book_next(lua.state(), thread_state) };
    }
    engine.state.borrow().sched.charge_dispatch(seconds, kinds);
}

struct StackPop(*mut mlua::ffi::lua_State, std::ffi::c_int);
impl Drop for StackPop {
    #[inline]
    fn drop(&mut self) {
        unsafe {
            let top = mlua::ffi::lua_gettop(self.0);
            if top == self.1 {
                mlua::ffi::lua_pop(self.0, 1);
            } else if top > self.1 {
                mlua::ffi::lua_remove(self.0, self.1);
            }
        }
    }
}

/// Pops the thread parked at `slot` in `sched_threads` onto `lua.state()`'s stack (keeping it rooted for GC until
/// `StackPop` drops), clears the table slot, frees `slot`, and decrements the gauge's `extra_held`.
unsafe fn take_slot_thread(lua: &Lua, engine: &Engine, slot: u32) -> Option<(*mut mlua::ffi::lua_State, SlotMeta, StackPop)> {
    use mlua::ffi;
    let (reg_ref, meta) = {
        let mut state = engine.state.borrow_mut();
        let reg_ref = state.sched.sched_threads.reg_ref();
        let meta = state.sched.sched_threads.take_slot(slot)?;
        (reg_ref, meta)
    };
    super::lua::refs::add_extra_held(engine, -1);
    if reg_ref == 0 {
        return None;
    }
    let main = lua.state();
    unsafe {
        if ffi::lua_checkstack(main, 3) == 0 {
            return None;
        }
        ffi::lua_rawgeti_(main, ffi::LUA_REGISTRYINDEX, reg_ref);
        let kind = ffi::lua_rawgeti_(main, -1, slot as std::ffi::c_int);
        let co = if kind == ffi::LUA_TTHREAD { ffi::lua_tothread(main, -1) } else { std::ptr::null_mut() };
        ffi::lua_pushnil(main);
        ffi::lua_rawseti_(main, -3, slot as std::ffi::c_int);
        ffi::lua_remove(main, -2);
        if co.is_null() {
            ffi::lua_pop(main, 1);
            None
        } else {
            let idx = ffi::lua_gettop(main);
            Some((co, meta, StackPop(main, idx)))
        }
    }
}

/// What the engine charges to deliver an event to a handler or thread, and where the price came from
#[derive(Clone, Copy)]
pub(crate) struct DispatchPrice {
    pub seconds: f64,
    pub kind: DispatchKind,
}

/// A handler of `connection` (on `signal`) runs on `thread` after the engine's dispatch to it, which costs `dispatch`: charges the
/// dispatch to the handler and, while a profile steps, keeps the run's whole work by the site that connected it
/// (profiler/attribution.rs)
pub(crate) fn run_handler(lua: &Lua, engine: &Rc<Engine>, connection: ConnectionId, signal: SignalId, thread: &LuaThread, args: LuaMultiValue, dispatch: DispatchPrice) {
    run_handler_args(lua, engine, connection, signal, thread, ResumeArgs::Multi(args), dispatch);
}

fn run_handler_args(lua: &Lua, engine: &Rc<Engine>, connection: ConnectionId, signal: SignalId, thread: &LuaThread, args: ResumeArgs<'_>, dispatch: DispatchPrice) {
    let profiling = crate::profiler::attribution::on();
    // (only a profile reads the work total and the kind bits, so an ordinary run skips both)
    let mut work_before = 0.0;
    let mut kinds = 0;
    if profiling {
        work_before = engine.state.borrow().sched.work_total();
        kinds = dispatch.kind.bits();
    }
    charge_dispatch_to(lua, engine, thread, dispatch.seconds, kinds);
    resume_thread_args(lua, engine, thread, args, true, false);
    if profiling {
        let work = engine.state.borrow().sched.work_total() - work_before;
        let label = engine.state.borrow().signals.get(signal).label.to_str_lossy().into_owned();
        crate::profiler::attribution::handler_ran(connection.slot(), &label, dispatch.seconds, work);
    }
}

fn run_job(lua: &Lua, engine: &Rc<Engine>, queued: QueuedJob) -> LuaResult<()> {
    let QueuedJob { job, sender_vm } = queued;
    if job.event_depth > MAX_REENTRANCY && job.signal != NO_SIGNAL {
        return refuse(lua, engine, job);
    }
    match job.target {
        // (a ConnectParallel handler of a deferred event waits for the next parallel point: lua/actors.rs)
        JobTarget::Handler { connection, .. } if engine.state.borrow().signals.is_parallel(connection) => {
            let begun = engine.state.borrow_mut().signals.begin_handler(connection);
            if let Some((callback, _)) = begun {
                let args = job_args(lua, engine, &job.args, sender_vm, &|| super::lua::vms::connection_vm(lua, engine, connection))?;
                super::lua::actors::defer_parallel(engine, lua.create_thread(callback)?, args);
            }
        }
        JobTarget::Post(connection) => {
            let mut state = engine.state.borrow_mut();
            super::lua::actors::queue_handler(&mut state, connection, job.signal, job.args);
        }
        JobTarget::Hop(thread) => engine.state.borrow_mut().sched.defer(JobTarget::Thread(thread), job.args),
        JobTarget::InvokeHop(key) => engine.state.borrow_mut().sched.defer(JobTarget::InvokeResume(key), Vec::new()),
        JobTarget::InvokeResume(key) => {
            let Some(mut answer) = engine.state.borrow_mut().sched.invoke_answers.remove(&key) else {
                return Ok(());
            };
            let deferred = {
                let mut state = engine.state.borrow_mut();
                let deferred = state.sched.queued_state(&answer.caller) == Some("deferred");
                state.sched.clear_task_state(&answer.caller);
                deferred
            };
            if !crate::scripts::may_resume(&engine.state.borrow(), &answer.caller) {
                return Ok(());
            }
            let _scope = crate::microprofile::scope("Resume thread");
            if can_resume(engine, &answer.caller) {
                if answer.mark_crossed {
                    super::lua::vms::cross_next();
                }
                answer.values.push_front(LuaValue::Boolean(answer.ok));
                resume_ready(lua, engine, &answer.caller, answer.values);
            } else if deferred {
                refused_resume(lua, engine, &answer.caller);
            }
        }
        JobTarget::ThreadSlot(slot) => {
            let Some((co, meta, _root)) = (unsafe { take_slot_thread(lua, engine, slot) }) else {
                return Ok(());
            };
            let ptr = co as usize;
            let (deferred, may_resume, ready) = {
                let mut state = engine.state.borrow_mut();
                let deferred = state.sched.queued_state_ptr(ptr) == Some("deferred");
                state.sched.clear_task_state_ptr(ptr);
                let may_resume = unsafe { crate::scripts::may_resume_state(&state, co) };
                let ready = may_resume
                    && !state.sched.is_cancelled_ptr(ptr)
                    && unsafe { mlua::ffi::lua_costatus(lua.state(), co) } == mlua::ffi::LUA_COSUS;
                (deferred, may_resume, ready)
            };
            if !may_resume {
                return Ok(());
            }
            let _scope = crate::microprofile::scope("Resume thread");
            charge_dispatch_to_state(lua, engine, co, job.resume_cost, 0);
            if ready {
                let args = if meta.inline_len == 0 {
                    ResumeArgs::None
                } else if meta.inline_len <= 2 {
                    ResumeArgs::Inline(meta.inline_len, meta.inline)
                } else if sender_vm.is_none() && values_all_direct(&job.args) {
                    if job.args.is_empty() { ResumeArgs::None } else { ResumeArgs::Values(&job.args) }
                } else {
                    let multi = job_args(lua, engine, &job.args, sender_vm, &|| {
                        unsafe { lua_thread_from_state(lua, co) }
                            .map_or(super::lua::vms::Vm::Game, |t| super::lua::vms::thread_vm_for(engine, lua, &t))
                    })?;
                    ResumeArgs::Multi(multi)
                };
                resume_slot_ready(lua, engine, co, args);
            } else if deferred
                && let Some(thread) = unsafe { lua_thread_from_state(lua, co) }
            {
                refused_resume(lua, engine, &thread);
            }
        }
        JobTarget::Thread(thread) => {
            let (deferred, may_resume, ready) = {
                let mut state = engine.state.borrow_mut();
                let deferred = state.sched.queued_state(&thread) == Some("deferred");
                state.sched.clear_task_state(&thread);
                let may_resume = crate::scripts::may_resume(&state, &thread);
                let ready = may_resume && thread_ready(&state.sched, &thread);
                (deferred, may_resume, ready)
            };
            // (a thread a stopped script's run left queued never resumes, and costs nothing: scripts.rs)
            if !may_resume {
                return Ok(());
            }
            let direct = sender_vm.is_none() && values_all_direct(&job.args);
            let _scope = crate::microprofile::scope("Resume thread");
            // (a thread a signal's Wait parked: its resumption is booked to its wait)
            charge_dispatch_to(lua, engine, &thread, job.resume_cost, 0);
            if ready {
                let args = if direct {
                    if job.args.is_empty() { ResumeArgs::None } else { ResumeArgs::Values(&job.args) }
                } else {
                    ResumeArgs::Multi(job_args(lua, engine, &job.args, sender_vm, &|| super::lua::vms::thread_vm_for(engine, lua, &thread))?)
                };
                resume_thread_args(lua, engine, &thread, args, false, false);
            } else if deferred {
                // (task.defer of a thread that died on an error: refused_resume)
                refused_resume(lua, engine, &thread);
            }
        }
        JobTarget::Handler { connection, kind } => {
            // Merge handler_may_run + take_threads + begin_handler under one state borrow_mut!
            let census = crate::census::handler_site(engine, connection);
            let (kept, connector, callback) = {
                let mut state = engine.state.borrow_mut();
                if !crate::scripts::handler_may_run(&mut state, connection) {
                    return Ok(());
                }
                let (kept, connector) = state.signals.take_threads(connection);
                let callback = state.signals.begin_handler(connection);
                (kept, connector, callback)
            };
            // A kept handler thread already adopted its connecting thread's owner tag; skip `scripts::maker` unless
            // a fresh thread must be created or an Actor VM crossing needs the connecting thread's original globals.
            let maker = if kept.is_none() || (sender_vm.is_some() && engine.has_actor_vm.get()) {
                crate::scripts::maker(engine, connection)
            } else {
                None
            };
            if let Some((callback, signal)) = callback {
                let args = if sender_vm.is_none() && values_all_direct(&job.args) {
                    if job.args.is_empty() { ResumeArgs::None } else { ResumeArgs::Values(&job.args) }
                } else {
                    let receiver = || {
                        maker
                            .as_ref()
                            .or(connector.as_ref())
                            .or(kept.as_ref())
                            .map_or(super::lua::vms::Vm::Game, |thread| super::lua::vms::thread_vm_for(engine, lua, thread))
                    };
                    ResumeArgs::Multi(job_args(lua, engine, &job.args, sender_vm, &receiver)?)
                };
                let sample = sample_handler(engine, signal, &callback);
                let _scope = crate::microprofile::enabled()
                    .then(|| crate::microprofile::scope(handler_label(engine, signal, &callback)));
                let thread = super::lua::globals::handler_thread_lazy(lua, kept, connector, maker, callback, || crate::scripts::maker(engine, connection))?;
                if let Some(site) = census {
                    crate::census::handler_ran(site, &thread);
                }
                let dispatch = DispatchPrice { seconds: job.resume_cost, kind };
                run_handler_args(lua, engine, connection, signal, &thread, args, dispatch);
                super::lua::globals::handler_ran(engine, connection, &thread);
                end_handler_sample(sample, &thread);
            }
        }
        JobTarget::DisconnectAll(id) => {
            super::instance::disconnect_all(&mut engine.state.borrow_mut(), id);
        }
        JobTarget::Start(key) => crate::scripts::run_start(lua, engine, key)?,
        JobTarget::DisconnectRun(key) => crate::scripts::disconnect_run(&mut engine.state.borrow_mut(), key),
        JobTarget::Collection(id) => crate::services::collections::run_job(lua, engine, id, &job.args)?,
        JobTarget::ChatActive => crate::services::core_settings::chat_active(&mut engine.state.borrow_mut()),
    }
    Ok(())
}

/// A thread waiting on a signal (its Wait) that fires past the cut of a chain is not resumed: a client logs `Maximum re-entrancy
/// depth (80) exceeded` as the signal fires, before the firing thread goes on (the refused handlers' errors come when their turn
/// does: [`refuse`]), and the thread stays suspended for good (it left the signal's waiting threads: a later fire does not reach
/// it). Measured in a 0.747 playing client and a server (separate client process): tools/parity/probes/signal_cut.luau.
pub(crate) fn refuse_waiter(state: &mut crate::State) {
    log_engine_error(state, format!("Maximum re-entrancy depth ({MAX_REENTRANCY}) exceeded"));
}

/// An engine error with no stack where only the State is at hand, logged as [`Engine::output`] logs one: the Output, LogService's
/// history and the line MessageOut delivers later in the frame (bare text, as the engine's messages arrive)
fn log_engine_error(state: &mut crate::State, message: String) {
    let now = state.sched.now;
    crate::log_line(state, "error", std::rc::Rc::from(message.as_str()), None);
    state.output.add("error", message, None, now);
}

/// A handler past the cut of a chain does not run; Roblox logs it as an error naming the event and the handler
/// (measured in a playing client, Studio 0.744: `Maximum event re-entrancy depth exceeded for IntValue.Changed when
/// calling anonymous function on line 12 in ReplicatedStorage.Module`, the line where the function was defined).
fn refuse(lua: &Lua, engine: &Rc<Engine>, job: Job) -> LuaResult<()> {
    let label = engine.state.borrow().signals.get(job.signal).label.to_str_lossy().into_owned();
    let mut message = format!("Maximum event re-entrancy depth exceeded for {label}");
    if let JobTarget::Handler { connection, .. } = job.target {
        let begun = engine.state.borrow_mut().signals.begin_handler(connection);
        let Some((callback, _)) = begun else { return Ok(()) };
        let info = callback.info();
        let name = info.name.filter(|name| !name.is_empty()).unwrap_or_else(|| "anonymous function".into());
        let source = info.short_src.unwrap_or_default();
        message = format!("{message} when calling {name} on line {} in {source}", info.line_defined.unwrap_or(0));
    }
    let _ = lua;
    // (through Engine::output, so LogService.MessageOut gets it as Roblox's does: tools/parity/probes/deferred_points.luau)
    engine.output("error", message, None);
    Ok(())
}

/// Scheduler.FlushDeferred: runs queued jobs (including ones queued meanwhile) in order, each
/// with the causal event depth it was queued at.
pub fn flush_deferred(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    // Profile: the "deferred" bucket, flushes (and those that had work) and jobs run
    profile::enter("deferred");
    profile::count("deferredFlushes", 1);
    if profile::active() && engine.state.borrow().sched.has_deferred() {
        profile::count("nonemptyDeferredFlushes", 1);
    }
    let mut processed = 0usize;
    let result = flush_deferred_jobs(lua, engine, &mut processed);
    profile::count("deferredJobs", processed as u64);
    profile::leave();
    result
}

/// One pass over the deferred queue: the jobs queued before it began run; what they queue waits for the next
/// resumption point. A playing client resumes this way after its task.wait / task.delay step (measured, Studio 0.744: a
/// task.defer chain started there runs its first step there and the rest after the Heartbeat handlers;
/// tools/parity/probes/deferred_points.luau) and after its render-step bindings (`render`).
pub fn flush_deferred_once(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    let queued = engine.state.borrow().sched.deferred.len();
    flush_deferred_first(lua, engine, queued)
}

/// One pass over the first `queued` jobs of the deferred queue (what was queued before a point the pass began from)
fn flush_deferred_first(lua: &Lua, engine: &Rc<Engine>, queued: usize) -> LuaResult<()> {
    profile::enter("deferred");
    profile::count("deferredFlushes", 1);
    let mut processed = 0usize;
    let result = flush_deferred_upto(lua, engine, &mut processed, Some(queued));
    profile::count("deferredJobs", processed as u64);
    profile::leave();
    result
}

fn flush_deferred_jobs(lua: &Lua, engine: &Rc<Engine>, processed: &mut usize) -> LuaResult<()> {
    flush_deferred_upto(lua, engine, processed, None)
}

fn flush_deferred_upto(lua: &Lua, engine: &Rc<Engine>, processed: &mut usize, upto: Option<usize>) -> LuaResult<()> {
    if upto == Some(0) || engine.state.borrow().sched.deferred.is_empty() {
        return Ok(());
    }
    // (the jobs of one flush share the script timeout's timer: watchdog.rs point)
    let _point = resumption_point(engine);
    engine.state.borrow_mut().sched.flushing += 1;
    loop {
        if upto.is_some_and(|upto| *processed >= upto) {
            break;
        }
        let (queued, previous) = {
            let mut state = engine.state.borrow_mut();
            if state.sched.deferred.is_empty() {
                break;
            }
            if *processed >= state.sched.max_deferred_per_flush {
                drop(state);
                engine.output(
                    "error",
                    "Scheduler: deferred queue exceeded its per-flush budget (runaway re-entrancy?)",
                    None,
                );
                break;
            }
            let queued = state.sched.deferred.pop_front().unwrap();
            let previous = std::mem::replace(&mut state.sched.event_depth, queued.job.event_depth);
            (queued, previous)
        };
        *processed += 1;
        let result = run_job(lua, engine, queued);
        engine.state.borrow_mut().sched.event_depth = previous;
        if let Err(error) = result {
            engine.state.borrow_mut().sched.flushing -= 1;
            return Err(error);
        }
    }
    engine.state.borrow_mut().sched.flushing -= 1;
    Ok(())
}

/// How a timer step lets the deferred work of the threads it resumed run: a playing client, a server and Studio's edit session
/// alike (edit: Studio 0.748, a plugin's code, tools/parity/probes/edit_points.luau)
#[derive(Clone, Copy, PartialEq, Eq)]
enum TimerFlush {
    /// every due timer first, then one pass (the task.wait / task.delay step), Heartbeat's handlers taken before it
    OncePass,
    /// every due timer first, then a full flush (the wait / delay / spawn step)
    AfterAll,
}

/// RunTimers: resumes timers due at this Heartbeat (only those due by `limit`); timers scheduled
/// while this runs wait for the next Heartbeat.
fn run_timers(lua: &Lua, engine: &Rc<Engine>, legacy: bool, limit: Option<f64>, flush: TimerFlush) -> LuaResult<()> {
    profile::enter("timers");
    let result = run_timers_in(lua, engine, legacy, limit, flush);
    profile::leave();
    result
}

fn run_timers_in(lua: &Lua, engine: &Rc<Engine>, legacy: bool, limit: Option<f64>, flush: TimerFlush) -> LuaResult<()> {
    let (cutoff, until, phase, has_answers, has_timer, has_engine) = {
        let mut state = engine.state.borrow_mut();
        // The task queue's phase reads its time once, just before its first thread (measured with the task.delay
        // calls, [`Scheduler::schedule_call`]): the frame's time plus the work run in the frame before it (a thread the
        // legacy phase resumed that calls task.delay(0) is resumed in this frame's phase, tools/parity frame_phases)
        let phase = if legacy { state.sched.frame_time() } else { state.sched.call_time() };
        let mut until = phase + 1e-9;
        if let Some(limit) = limit {
            if limit + 1e-9 < until {
                until = limit + 1e-9;
            }
        }
        let cutoff = state.sched.timer_sequence;
        let has_answers = legacy && !state.sched.child_answers.is_empty();
        let heap = if legacy { &state.sched.legacy_timers } else { &state.sched.timers };
        let has_timer = heap.peek().is_some_and(|top| top.due <= until && top.sequence <= cutoff);
        let has_engine = !legacy && !state.sched.engine_timers.is_empty();
        (cutoff, until, phase, has_answers, has_timer, has_engine)
    };
    if has_answers {
        child_answers(lua, engine)?;
    }
    let mut ran_timer = false;
    if has_timer {
        loop {
            let timer = {
                let mut state = engine.state.borrow_mut();
                let heap = if legacy { &mut state.sched.legacy_timers } else { &mut state.sched.timers };
                match heap.peek() {
                    Some(top) if top.due <= until && top.sequence <= cutoff => heap.pop().unwrap(),
                    _ => break,
                }
            };
            ran_timer = true;
            // (cancelled entries count too: they are popped and discarded by resume)
            profile::count("timerEntries", 1);
            let elapsed = phase - timer.started;
            let price = match timer.kind {
                TimerKind::Wait | TimerKind::LegacyWait => crate::cost::RESUMED_WAIT,
                TimerKind::Delay => crate::cost::RESUMED_DELAY,
            };
            match timer.thread {
                TimerThread::Slot(slot) => {
                    let Some((co, meta, _root)) = (unsafe { take_slot_thread(lua, engine, slot) }) else {
                        continue;
                    };
                    let ptr = co as usize;
                    let resumable = {
                        let state = engine.state.borrow();
                        !state.sched.is_cancelled_ptr(ptr)
                            && unsafe { mlua::ffi::lua_costatus(lua.state(), co) } == mlua::ffi::LUA_COSUS
                            && unsafe { crate::scripts::may_resume_state(&state, co) }
                    };
                    if resumable {
                        charge_dispatch_to_state(lua, engine, co, price, 0);
                        if crate::profiler::attribution::on() {
                            crate::profiler::attribution::resumed(price);
                        }
                    }
                    let args = match timer.kind {
                        TimerKind::Wait => {
                            let mut state = engine.state.borrow_mut();
                            if state.sched.queued_state_ptr(ptr) == Some("waiting") {
                                state.sched.clear_task_state_ptr(ptr);
                            }
                            ResumeArgs::OneNum(elapsed)
                        }
                        TimerKind::LegacyWait => {
                            let clock = engine.state.borrow_mut().sched.clock();
                            ResumeArgs::TwoNum(elapsed, clock)
                        }
                        TimerKind::Delay if legacy => {
                            let mut state = engine.state.borrow_mut();
                            state.sched.clear_task_state_ptr(ptr);
                            let clock = state.sched.frame_clock();
                            ResumeArgs::TwoNum(elapsed, clock)
                        }
                        TimerKind::Delay => {
                            if resumable {
                                engine.state.borrow_mut().sched.clear_task_state_ptr(ptr);
                            } else if let Some(thread) = unsafe { lua_thread_from_state(lua, co) } {
                                engine.state.borrow_mut().sched.keep_delayed(lua, &thread)?;
                            }
                            if meta.inline_len == 0 {
                                ResumeArgs::None
                            } else if meta.inline_len <= 2 {
                                ResumeArgs::Inline(meta.inline_len, meta.inline)
                            } else if values_all_direct(&timer.args) {
                                if timer.args.is_empty() { ResumeArgs::None } else { ResumeArgs::Values(&timer.args) }
                            } else {
                                ResumeArgs::Multi(job_args(lua, engine, &timer.args, None, &|| {
                                    unsafe { lua_thread_from_state(lua, co) }
                                        .map_or(super::lua::vms::Vm::Game, |t| super::lua::vms::thread_vm_for(engine, lua, &t))
                                })?)
                            }
                        }
                    };
                    if resumable {
                        resume_slot_ready(lua, engine, co, args);
                    } else if !legacy
                        && timer.kind == TimerKind::Delay
                        && let Some(thread) = unsafe { lua_thread_from_state(lua, co) }
                    {
                        refused_resume(lua, engine, &thread);
                    }
                }
                TimerThread::Owned(thread) => {
                    // (a client resumes a parked thread at a price of its own, booked to the line it waited on: cost.rs RESUMED_WAIT, RESUMED_DELAY)
                    let resumable = can_resume(engine, &thread);
                    if resumable {
                        charge_dispatch_to(lua, engine, &thread, price, 0);
                        if crate::profiler::attribution::on() {
                            crate::profiler::attribution::resumed(price);
                        }
                    }
                    let args = match timer.kind {
                        TimerKind::Wait => {
                            // (its wait is over: task.spawn / defer / delay take it again, to_thread)
                            let mut state = engine.state.borrow_mut();
                            if state.sched.queued_state(&thread) == Some("waiting") {
                                state.sched.clear_task_state(&thread);
                            }
                            ResumeArgs::OneNum(elapsed)
                        }
                        TimerKind::LegacyWait => {
                            let clock = engine.state.borrow_mut().sched.clock();
                            ResumeArgs::TwoNum(elapsed, clock)
                        }
                        // A function delay() or spawn() calls gets two numbers, the time it waited and a clock, as wait() returns them (Studio
                        // 0.747, a playing client and a server: tools/parity/probes/resumption_time.luau; a client's clock is a real-time one of
                        // the game's run, about a frame below time()). The clock is os.clock's at the frame's time, read without taking a
                        // clock reading (a frame's first reading sets where its work starts counting)
                        TimerKind::Delay if legacy => {
                            let mut state = engine.state.borrow_mut();
                            state.sched.clear_task_state(&thread);
                            let clock = state.sched.frame_clock();
                            ResumeArgs::TwoNum(elapsed, clock)
                        }
                        TimerKind::Delay => {
                            // (a task.delay due on a thread that cannot run, one that returned or died, leaves it 'delayed' for good: task.spawn,
                            // task.defer, task.delay and task.wait refuse it after, a reused callback's or binding's thread too; a task.defer
                            // due on one clears it. Measured, a 0.747 client and server: tools/parity/probes/callback_threads.luau)
                            if resumable {
                                engine.state.borrow_mut().sched.clear_task_state(&thread);
                            } else {
                                engine.state.borrow_mut().sched.keep_delayed(lua, &thread)?;
                            }
                            if values_all_direct(&timer.args) {
                                if timer.args.is_empty() { ResumeArgs::None } else { ResumeArgs::Values(&timer.args) }
                            } else {
                                ResumeArgs::Multi(job_args(lua, engine, &timer.args, None, &|| super::lua::vms::thread_vm_for(engine, lua, &thread))?)
                            }
                        }
                    };
                    if resumable {
                        resume_thread_args(lua, engine, &thread, args, false, false);
                    } else if !legacy && timer.kind == TimerKind::Delay {
                        // (task.delay of a thread that died on an error: refused_resume)
                        refused_resume(lua, engine, &thread);
                    }
                }
            }
        }
    }
    if !legacy && (has_engine || ran_timer) {
        engine_timers(lua, engine, limit)?;
    }
    match flush {
        TimerFlush::OncePass => {
            // A server's spatial index takes in what entered the Workspace (since its physics step) right after the task.wait /
            // task.delay resumptions, before their deferred pass; it steps no physics there (an unanchored part made at the
            // resumptions has not fallen by the Heartbeat). A client takes them in at its physics step only. Measured in roblox-sim
            // (Studio 0.747, a server whose client ran in a process of its own; six sessions): GetLargestCutoffDistance, which takes
            // nothing in, sees a part made at PostSimulation, at a task.wait or a task.delay resumption from that pass on, one made in
            // the pass from a later physics step; tools/parity/probes/camera_cutoff.luau.
            let server = engine.options.server();
            if server {
                crate::luau_profile::engine_step("physics", || crate::world::broadphase::index_parts(engine));
                // A server's style pass: after the task.wait / task.delay resumptions and before the deferred threads they leave (a
                // thread they deferred reads the new styles), its signals after the Heartbeat handlers (measured, roblox-sim 0.747, a
                // server's game script: tools/parity/probes/style_signals.luau; styles/resolve.rs holds them back)
                crate::styles::pass(engine);
            }
            // (the pass, the Heartbeat handlers and the flush after them share the script timeout's timer, while each task.wait /
            // task.delay resumption before the pass has its own: measured, a 0.747 headless client and a server, a deferred thread
            // of the pass and a Heartbeat handler of 0.25 s each under a 0.3 s limit; tools/parity/probes/timeout_points.luau.
            // heartbeat_handlers closes it)
            let point = resumption_point(engine);
            engine.state.borrow_mut().sched.heartbeat_point = Some(point);
            // (Heartbeat's handlers are those it has now: what the pass connects runs from the next frame, services/mod.rs; Studio's
            // edit session alike, a handler and a Heartbeat:Wait() begun in the pass: tools/parity/probes/edit_points.luau)
            crate::services::freeze_heartbeat(engine);
            let flushed = flush_deferred_once(lua, engine);
            // (the style pass's signals, for after the Heartbeat handlers)
            if server {
                let mut state = engine.state.borrow_mut();
                if !state.sched.held.is_empty() {
                    let held = std::mem::take(&mut state.sched.held);
                    state.sched.deferred.extend(held);
                }
            }
            flushed
        }
        TimerFlush::AfterAll => flush_deferred(lua, engine),
    }
}

/// The engine's timer step: Debris destroys its items and WaitForChild's timeouts end and warn, every one due by then (on the clock
/// the step reads, after the task.wait / task.delay resumptions' work), earliest first, with no script in between. It comes right
/// after those resumptions and before their deferred pass, every frame of a playing client and a server alike (measured, roblox-sim
/// 0.747, two sessions each, headless and rendered clients: a lifetime and a timeout due with a task.delay of the same length end
/// after it, whether scheduled before or after it, and before the work it defers; a child that thread adds is found, one its
/// deferred work adds is not; Debris items go by their due time; tools/parity/probes/waiter_expiry.luau). Edit mode's Heartbeats
/// take it at the same place (not measured: the sim has no edit DataModel).
fn engine_timers(lua: &Lua, engine: &Rc<Engine>, limit: Option<f64>) -> LuaResult<()> {
    let (until, cutoff) = {
        let mut state = engine.state.borrow_mut();
        if state.sched.engine_timers.is_empty() {
            return Ok(());
        }
        let mut until = state.sched.call_time() + 1e-9;
        if let Some(limit) = limit {
            until = until.min(limit + 1e-9);
        }
        (until, state.sched.timer_sequence)
    };
    loop {
        enum Next {
            Done,
            Debris(InstanceId),
            Warning(Box<str>),
        }
        // Drain consecutive ChildTimeouts (and already-resolved ChildWarnings) under one borrow_mut.
        let next = {
            let mut state = engine.state.borrow_mut();
            loop {
                let job = match state.sched.engine_timers.peek() {
                    Some(top) if top.due <= until && top.sequence <= cutoff => state.sched.engine_timers.pop().unwrap().job,
                    _ => break Next::Done,
                };
                profile::count("timerEntries", 1);
                match job {
                    EngineJob::Debris(item) => break Next::Debris(item),
                    EngineJob::ChildTimeout { key } => {
                        if let Some(waiter) = state.sched.child_waiters.take_by_key(key) {
                            state.sched.child_answers.push((waiter.thread, Value::Nil));
                        }
                    }
                    EngineJob::ChildWarning { key } => {
                        if let Some(warning) = state.sched.child_waiters.warning_for(key) {
                            break Next::Warning(warning);
                        }
                    }
                }
            }
        };
        match next {
            Next::Done => break,
            Next::Debris(item) => {
                // (a client's Debris destroys the item in the engine's own step, outside any script: no script pays for it)
                let muted = Muted::raise(&engine.state.borrow().sched.muted);
                let _ = super::lua::instance::destroy(lua, engine, item);
                drop(muted);
            }
            Next::Warning(warning) => engine.warn(String::from(warning)),
        }
    }
    Ok(())
}

/// WaitForChild of a child `parent` does not have (lua/instance.rs wait_for_child, which yields `thread` after this): the wait ends
/// when a child of `parent` takes the name, by coming in with it or by a rename while it is a child (the child it had then is what the
/// call returns, wherever it went and whatever it is called after), or at the engine's timer step once `timeout` has passed since the
/// call (nil); without one, that step warns `warning` 5 s on if it still waits. Either way the thread resumes at the next wait /
/// delay / spawn resumptions that start after it ended, before the timers due there ([`child_answers`]), several in the order they
/// called. Measured in roblox-sim 0.747, a client (headless and rendered) and a server, two sessions each:
/// tools/parity/probes/waiter_expiry.luau. The warning's place is the timeout's by analogy: a client's or a server's log shows it
/// a frame either way of a task.delay of 5 s in 8 of 16 calls (its line is no earlier than the frame's task.delay lines in 14).
pub(crate) fn wait_for_child(engine: &Rc<Engine>, parent: InstanceId, name: Option<Box<[u8]>>, thread: LuaThread, timeout: Option<f64>, warning: Option<String>) {
    let mut state = engine.state.borrow_mut();
    let sched = &mut state.sched;
    sched.timer_sequence += 1;
    let key = sched.timer_sequence;
    match timeout {
        Some(timeout) => sched.schedule_engine(timeout, EngineJob::ChildTimeout { key }),
        None => sched.schedule_engine(5.0, EngineJob::ChildWarning { key }),
    }
    let warning = warning.map(String::into_boxed_str);
    sched.child_waiters.insert(key, parent, name, thread, warning);
}

/// `child` of `parent` came in or took a new name (called inline from instance.rs `reparent` and `notify_changed_hooks`):
/// the waits on `parent` for its name end with it in exact FIFO order.
#[inline]
pub(crate) fn child_named(state: &mut crate::State, parent: InstanceId, child: InstanceId) {
    if state.sched.child_waiters.is_empty() {
        return;
    }
    let name = state.dom.at(child).name.clone();
    state.sched.child_waiters.take_matching(parent, &name, &mut state.sched.child_answers, child);
}

/// The waits for a child that ended since the last wait / delay / spawn resumptions resume, with the child or nil, before the timers
/// due there; one that ends meanwhile waits for the next ([`wait_for_child`]). A client resumes a parked thread at a price of its own:
/// a WaitForChild's is not measured, so it is task.wait's (cost.rs RESUMED_WAIT).
fn child_answers(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    let mut answers = {
        let mut state = engine.state.borrow_mut();
        if state.sched.child_answers.is_empty() {
            return Ok(());
        }
        std::mem::take(&mut state.sched.child_answers)
    };
    let result = (|| {
        for (thread, value) in answers.drain(..) {
            if !can_resume(engine, &thread) {
                continue;
            }
            charge_dispatch_to(lua, engine, &thread, crate::cost::RESUMED_WAIT, 0);
            if crate::profiler::attribution::on() {
                crate::profiler::attribution::resumed(crate::cost::RESUMED_WAIT);
            }
            let args = job_args(lua, engine, std::slice::from_ref(&value), None, &|| super::lua::vms::thread_vm_for(engine, lua, &thread))?;
            resume_ready(lua, engine, &thread, args);
        }
        Ok(())
    })();
    answers.clear();
    if answers.capacity() <= 256 {
        let mut state = engine.state.borrow_mut();
        if state.sched.child_answers.is_empty() && state.sched.child_answers.capacity() < answers.capacity() {
            state.sched.child_answers = answers;
        }
    }
    result
}

fn run_hooks(lua: &Lua, engine: &Rc<Engine>, phase: Phase, delta: f64) -> LuaResult<()> {
    // HookBuckets
    profile::enter(match phase {
        Phase::Simulation | Phase::Heartbeat => "heartbeat",
        Phase::RenderEvents | Phase::PreRender | Phase::Render => "renderEvents",
        _ => "other",
    });
    let result = (|| {
        let Some(hooks) = engine.state.borrow().sched.hooks_of(phase) else { return Ok(()) };
        for hook in hooks.iter() {
            hook(lua, engine, delta)?;
            flush_deferred(lua, engine)?;
        }
        Ok(())
    })();
    profile::leave();
    result
}

/// math.random restarts from a recorded clock's seed (UseRecordedClock's math.randomseed).
fn reseed(engine: &Rc<Engine>) -> LuaResult<()> {
    let pending = std::mem::take(&mut engine.state.borrow_mut().sched.reseed_pending);
    if pending {
        super::lua::globals::randomseed(engine)?;
    }
    Ok(())
}

/// Scheduler.UseRecordedClock from a Lua context (tests, sessions): also reseeds math.random.
pub fn use_recorded_clock(engine: &Rc<Engine>, clock: Option<&Json>) -> LuaResult<()> {
    engine.state.borrow_mut().sched.use_recorded_clock(clock);
    reseed(engine)
}

/// A Heartbeat's resumption phase at virtual time `at`: legacy wait/spawn/delay resumptions,
/// then task.wait / task.delay (measured order; only those due by `limit`, if given). `delta` is
/// the Heartbeat's dt, for the running-game simulation events that precede them.
fn heartbeat_timers(lua: &Lua, engine: &Rc<Engine>, at: f64, delta: f64, limit: Option<f64>) -> LuaResult<()> {
    let edit_mode = {
        let mut state = engine.state.borrow_mut();
        // (a Heartbeat step whose handlers did not run, a capture's: its resumption point ends here)
        let point = state.sched.heartbeat_point.take();
        drop(point);
        // (a running game's time() reads the last frame's until the simulation step: Scheduler::time)
        if !state.sched.edit_mode {
            state.sched.time_behind = Some(state.sched.time());
        }
        let length = at - state.sched.now;
        state.sched.now = at;
        state.sched.heartbeat_count += 1;
        state.sched.begin_phase();
        state.sched.open_frame(length);
        profile::count("heartbeats", 1);
        state.sched.edit_mode
    };
    let start = (|| -> LuaResult<()> {
        flush_deferred(lua, engine)?;
        // A loopback run's receive point (loopback.rs): what the other side sent last frame applies before the legacy
        // resumptions, its events queued for their flush (measured: a remote's handlers run after the legacy wait() resumptions
        // and before PreAnimation; a RemoteFunction's callback and an answered call before those resumptions)
        crate::loopback::receive(lua, engine)?;
        // (a server's network step: kicked players' connections closing and their leaves, services/players.rs)
        crate::services::players::network_step(lua, engine)?;
        // (the paths computed since: services/pathfinding.rs)
        crate::services::pathfinding::answer(lua, engine)?;
        // (the unemulated methods' calls since the last frame: lua/stand_ins.rs)
        crate::lua::stand_ins::answer(lua, engine)?;
        if !edit_mode {
            // A playing client (measured, Studio 0.744: tools/parity/probes/deferred_points.luau and a wait / spawn
            // chain probe) resumes wait / delay / spawn threads after the render step's PreRender handlers and before
            // PreAnimation, every due one first and then a full flush; then the simulation events; then every due
            // task.wait / task.delay thread, in the order they were scheduled, and one pass over the deferred queue
            // before the Heartbeat handlers. A server resumes them at its frame's start as well (Studio 0.747,
            // tools/parity/probes/resumption_time.luau). All of this reads the last frame's time(), and the deadlines the
            // frame's own time: a wait() that took two frames returns their length
            run_timers(lua, engine, true, None, TimerFlush::AfterAll)?;
        }
        Ok(())
    })();
    // (the paths asked for since the last frame: services/pathfinding.rs)
    crate::services::pathfinding::take_up(engine);
    // time() moves here, at PreAnimation
    let game_delta = {
        let mut state = engine.state.borrow_mut();
        state.sched.time_behind = None;
        state.sched.game_delta(delta)
    };
    start?;
    if !edit_mode {
        run_hooks(lua, engine, Phase::Simulation, game_delta)?;
        // (departed players' characters and Players whose time came, destroyed where task.delay threads resume: services/players.rs)
        crate::services::players::destroy_due(lua, engine, at)?;
        // (the Heartbeat step begins with the task.wait resumptions: work in them lengthens the next frame's dt, work before them this
        // one's, measured)
        let beat = {
            let mut state = engine.state.borrow_mut();
            if state.collection.tools.has_outgoing() {
                crate::services::tools::send_grips(&mut state);
            }
            let beat = state.sched.step_delta(1, delta).map(f32r);
            state.sched.beat = beat;
            beat
        };
        run_timers(lua, engine, false, limit, TimerFlush::OncePass)?;
        // A server has no render step: it steps its tweens after the task.wait resumptions and before the Heartbeat
        // handlers (measured, a Studio 0.744 server's game script: tools/parity/probes/tween.luau; a tween played at a
        // resumption point has moved by the first Heartbeat and a 0.09 s tween ends at the sixth, a frame before a
        // client's), its events delivered after the Heartbeat handlers. Not measured: where among the simulation events.
        if engine.options.server() {
            step_tweens(lua, engine, beat.unwrap_or(delta))?;
        }
        return Ok(());
    }
    // Edit mode has no simulation step: Motor6D.Transform changes apply where it would run
    // (world::joints; play mode applies them after PreSimulation)
    super::world::joints::step_transforms(engine);
    // (animation assets still arrive: crate::animation; and sounds load and play: world/sound.rs, not measured in edit mode)
    crate::animation::arrivals(engine);
    if crate::world::sound::step(engine) {
        flush_deferred(lua, engine)?;
    }
    // Studio's edit session resumes its timers as a playing client does (measured, Studio 0.748, a plugin's code in the edit
    // DataModel, three sessions: tools/parity/probes/edit_points.luau): every due wait / delay / spawn thread first, then a full
    // flush; then every due task.wait / task.delay thread, in the order they were scheduled, and one pass over the deferred
    // queue before the Heartbeat handlers (a task.defer chain begun there runs its first step there, the rest after them; a
    // ScriptContext.Error handler queued by a deferred handler's error runs after them). An edit session has no simulation
    // step: these open each of its Heartbeats, several to a render step
    run_timers(lua, engine, true, None, TimerFlush::AfterAll)?;
    run_timers(lua, engine, false, limit, TimerFlush::OncePass)
}

/// A server's tween step (heartbeat_timers): the tween step, then the frame's layout point, their events queued as deferred work.
fn step_tweens(lua: &Lua, engine: &Rc<Engine>, delta: f64) -> LuaResult<()> {
    run_phase(lua, engine, Phase::TweenStep, "tweens", delta)?;
    run_phase(lua, engine, Phase::Tween, "tweens", delta)
}

/// A phase's hooks with no resumption point between them.
fn run_phase(lua: &Lua, engine: &Rc<Engine>, phase: Phase, label: &'static str, delta: f64) -> LuaResult<()> {
    profile::enter(label);
    let hooks = engine.state.borrow().sched.hooks_of(phase);
    let result = match hooks {
        Some(hooks) => hooks.iter().try_for_each(|hook| hook(lua, engine, delta)),
        None => Ok(()),
    };
    profile::leave();
    result
}

/// A client's tween step (with `phases` after it: the frame's layout point in edit mode), its events held back (`held`).
fn step_tweens_held(lua: &Lua, engine: &Rc<Engine>, phases: &[Phase], delta: f64) -> LuaResult<()> {
    profile::enter("tweens");
    let result = (|| {
        for &phase in phases {
            let hooks = {
                let mut state = engine.state.borrow_mut();
                state.sched.holding = true;
                state.sched.hooks_of(phase)
            };
            if let Some(hooks) = hooks {
                for hook in hooks.iter() {
                    if let Err(err) = hook(lua, engine, delta) {
                        engine.state.borrow_mut().sched.holding = false;
                        return Err(err);
                    }
                }
            }
        }
        engine.state.borrow_mut().sched.holding = false;
        Ok(())
    })();
    profile::leave();
    result
}

/// A Heartbeat's handlers (after its resumptions), with delta `delta` (float32), or the real one of a frame that ran over.
fn heartbeat_handlers(lua: &Lua, engine: &Rc<Engine>, delta: f64) -> LuaResult<()> {
    let delta = engine.state.borrow_mut().sched.beat.take().unwrap_or(delta);
    run_hooks(lua, engine, Phase::Heartbeat, delta)?;
    flush_deferred(lua, engine)?;
    // (Heartbeat's parallel point, before the log's delivery: lua/actors.rs)
    super::lua::actors::parallel_point(lua, engine)?;
    let point = engine.state.borrow_mut().sched.heartbeat_point.take();
    drop(point);
    // (a playing client's lines wait for its render step: `render`)
    if engine.options.server() || engine.state.borrow().sched.edit_mode {
        deliver_log(lua, engine)?;
    }
    Ok(())
}

/// LogService.MessageOut: the lines logged since the last delivery, each with its MessageType and a context table, handlers
/// called later-connected first; a line a MessageOut handler logs reaches no handler. The third argument is always a table
/// (measured, client, server and edit session: select("#") is 3 for print and warn too): a LogService method's converted
/// context, else a new empty one.
///
/// Where: a server and an edit run deliver after the frame's Heartbeat handlers and the deferred work they leave (a server's
/// game script, Studio 0.744: tools/parity/probes/logservice.luau with --server; Studio's edit session, 0.748, a plugin's code:
/// tools/parity/probes/logservice_edit.luau). A playing client delivers at the start of each step, its handlers before the
/// work that step's first resumption point runs (rendered 0.747 and 0.748 clients, two sessions each:
/// tools/parity/probes/render_step_order.luau): the lines from before the render step (the simulation step's, Heartbeat's
/// included) after the render-step bindings, the tween step and the style pass, before the bindings' deferred work, and the
/// render step's own (the style pass's warnings too) after its last flush, before PreAnimation (`render`).
pub fn deliver_log(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    if engine.state.borrow().sched.log_queue.is_empty() {
        return Ok(());
    }
    let mut lines = std::mem::take(&mut engine.state.borrow_mut().sched.log_queue);
    let result = deliver_lines(lua, engine, &mut lines);
    // (the emptied buffer is the next frame's queue, so a frame of many lines grows nothing: what logging costs a run that never
    // listens is a slot and a reference count a line; a buffer grown past a few thousand lines is let go)
    lines.clear();
    let mut state = engine.state.borrow_mut();
    if state.sched.log_queue.is_empty() && lines.capacity() <= 4096 {
        state.sched.log_queue = lines;
    }
    result
}

/// A playing client's lines from before its render step ([`deliver_log`]), taken aside at the step's start: the queue then
/// holds the step's own. The two buffers trade places, so neither grows again.
fn take_early_log(engine: &Engine) {
    let mut state = engine.state.borrow_mut();
    let sched = &mut state.sched;
    if !sched.log_queue.is_empty() {
        std::mem::swap(&mut sched.log_queue, &mut sched.log_early);
    }
}

/// The lines [`take_early_log`] took aside, to MessageOut's handlers
fn deliver_early_log(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    let mut lines = std::mem::take(&mut engine.state.borrow_mut().sched.log_early);
    let result = deliver_lines(lua, engine, &mut lines);
    lines.clear();
    if lines.capacity() <= 4096 {
        engine.state.borrow_mut().sched.log_early = lines;
    }
    result
}

/// [`deliver_log`]'s lines to MessageOut's handlers, none where LogService or its MessageOut was never made
fn deliver_lines(lua: &Lua, engine: &Rc<Engine>, lines: &mut Vec<crate::LogLine>) -> LuaResult<()> {
    let game = engine.world().game;
    let (signal, message_types) = {
        let mut state = engine.state.borrow_mut();
        let Some(log) = crate::services::log_service_in(&state, game) else { return Ok(()) };
        let Some(event) = state.collection.message_out else { return Ok(()) };
        let Some(signal) = state.dom.at(log).cold().signals.as_ref().and_then(|signals| signals.event(event)) else {
            return Ok(());
        };
        if !state.signals.has_handlers(signal) {
            return Ok(());
        }
        state.sched.delivering_log = true;
        (signal, state.collection.message_types)
    };
    let mut result = Ok(());
    for line in lines.drain(..) {
        let item = message_types[match line.kind {
            "info" => 1,
            "warn" => 2,
            "error" => 3,
            _ => 0,
        }];
        let Some(item) = item else { continue };
        let context = match line.context {
            Some(context) => context,
            None => match lua.create_table() {
                Ok(table) => Value::Lua(Box::new(LuaValue::Table(table))),
                Err(error) => {
                    result = Err(error);
                    break;
                }
            },
        };
        result = crate::lua::instance::fire_immediate(lua, engine, signal, &[Value::String(crate::value::Str::from(&*line.text)), Value::EnumItem(item), context]);
        if result.is_err() {
            break;
        }
    }
    engine.state.borrow_mut().sched.delivering_log = false;
    result
}

/// One Heartbeat at virtual time `at` with delta `delta` (float32).
fn heartbeat(lua: &Lua, engine: &Rc<Engine>, at: f64, delta: f64) -> LuaResult<()> {
    heartbeat_timers(lua, engine, at, delta, None)?;
    heartbeat_handlers(lua, engine, delta)
}

/// Start before interpreted scripts run, so work before the first render has a cold-code frame too.
pub(crate) fn start_cold_tracking(lua: &Lua, engine: &Engine) {
    let ready = {
        let state = engine.state.borrow();
        !state.sched.cold_tracking && state.sched.vm_counters.is_some()
    };
    if ready && crate::lua::modules::interprets_scripts(engine) {
        crate::cost::cold_tracking(lua, true);
        engine.state.borrow_mut().sched.cold_tracking = true;
    }
}

/// [`Sched::muted`] raised for engine work no script pays for (Debris destroying an item in the engine's step) and lowered when this
/// drops, a panic's unwinding included: left raised, the Instance API would charge no script anything.
pub struct Muted(Rc<std::cell::Cell<u32>>);

impl Muted {
    pub fn raise(muted: &Rc<std::cell::Cell<u32>>) -> Self {
        muted.set(muted.get() + 1);
        Muted(muted.clone())
    }
}

impl Drop for Muted {
    fn drop(&mut self) {
        self.0.set(self.0.get().saturating_sub(1));
    }
}

/// After a client's RenderStepped and PreRender handlers (a playing client's and edit mode's): the input state a layer stored
/// before the bindings restyles here, and one StyledPropertiesChanged an instance says what both passes did (styles/resolve.rs
/// state_pass). The queue then reads the tween step's events (`held`), the styled signals, the pass's own events (`pass_events`:
/// IsActive's Changed), then what was queued before: the styled signals join the queue's end and it turns past what was there,
/// which moves those few jobs rather than every signal.
#[inline]
fn release_render_signals(engine: &Rc<Engine>, pass_events: Vec<QueuedJob>) {
    let mut state = engine.state.borrow_mut();
    if !state.styles.pass.state_roots.is_empty() || !state.styles.pass.held.is_empty() {
        let behind = state.sched.deferred.len();
        drop(state);
        crate::styles::state_pass(engine);
        let mut state = engine.state.borrow_mut();
        let sched = &mut state.sched;
        if !pass_events.is_empty() {
            sched.deferred.extend(pass_events);
        }
        if sched.deferred.len() > behind && behind > 0 {
            sched.deferred.rotate_left(behind);
        }
        if !sched.held.is_empty() {
            let (held, deferred) = (&mut sched.held, &mut sched.deferred);
            for job in held.drain(..).rev() {
                deferred.push_front(job);
            }
        }
    } else {
        let sched = &mut state.sched;
        if !pass_events.is_empty() {
            let behind = sched.deferred.len();
            sched.deferred.extend(pass_events);
            if behind > 0 {
                sched.deferred.rotate_left(behind);
            }
        }
        if !sched.held.is_empty() {
            let (held, deferred) = (&mut sched.held, &mut sched.deferred);
            for job in held.drain(..).rev() {
                deferred.push_front(job);
            }
        }
    }
}

/// The render step: a playing client's bindings, tween step, style pass, MessageOut lines and one pass, then RenderStepped /
/// PreRender and one resumption point; edit mode's bindings, tween step and pass, then RenderStepped / PreRender (a server's
/// tweens step in heartbeat_timers); then the render hooks (input, layout).
fn render(lua: &Lua, engine: &Rc<Engine>, delta: f64) -> LuaResult<()> {
    let (delta, cold, edit_mode) = {
        let mut state = engine.state.borrow_mut();
        state.sched.frame += 1;
        let frame = state.sched.frame;
        state.sched.touched.borrow_mut().begin_frame(frame);
        crate::boundary::begin_frame(delta);
        state.sched.begin_phase();
        profile::count("renderSteps", 1);
        // (the real time since the last render step where a frame ran over: RenderStepped's, PreRender's and the bindings' dt and the
        // client's tween step, measured in a Studio 0.748 playtest's client: roblox-sim's clients render with a fixed 1/60 s)
        let delta = state.sched.step_delta(2, delta).map_or(delta, f32r);
        (delta, state.sched.cold_tracking, state.sched.edit_mode)
    };
    let server = engine.options.server();
    // A client's and edit mode's render step keeps subnormals, where the rest of the frame flushes them (lua/float_mode.rs); a
    // server has none
    let _float_mode = (!server).then(|| crate::lua::float_mode::RenderStep::enter(lua));
    // The VM's tables, closures and functions go cold with the instances (cost.rs LUAU_COLD_TABLE): a VM that interprets its
    // scripts (their Luau is charged) counts their first touch in a frame from the first frame on
    if cold {
        crate::cost::cold_frame(lua);
    } else {
        start_cold_tracking(lua, engine);
    }
    flush_deferred(lua, engine)?;
    let playing = !server && !edit_mode;
    if playing {
        // (the lines logged before the render step: MessageOut gets them after the bindings, the render step's own at its end)
        take_early_log(engine);
    }
    // (edit mode's style pass warnings, for MessageOut at the render step's end)
    let mut pass_lines: Vec<crate::LogLine> = Vec::new();
    // (a host's input step: its events' handlers run before the bindings, each event's before the next one's)
    run_hooks(lua, engine, Phase::Input, delta)?;
    run_phase(lua, engine, Phase::RenderStep, "renderBindings", delta)?;
    if playing {
        // A playing client (measured in rendered 0.747 and 0.748 clients, roblox-sim, two sessions each, every case alike:
        // tools/parity/probes/render_step_order.luau; notes/macro bindprobe.luau and tweenprobe.luau retaken, which 0.744 had read
        // otherwise): the bindings (at any priority, First to Last), then the tween step (a tween played in a binding takes its
        // first step there, one played later in the frame at the next render step, so RenderStepped and PreRender read the
        // stepped values), the frame's layout point, the style pass (it takes every change made before it, a binding's too, and
        // RenderStepped reads what it styled), LogService.MessageOut's lines from before the render step, then one pass over the
        // deferred queue: the bindings' deferred work (what that work and the MessageOut handlers defer waits); RenderStepped and
        // PreRender with no resumption point between them; then the tween step's events (Changed, Completed), the style pass's
        // signals (StyledPropertiesChanged in tree order, then IsActive's Changed), and what is left in the queue, a full flush.
        step_tweens_held(lua, engine, &[Phase::TweenStep], delta)?;
        run_phase(lua, engine, Phase::Tween, "tweens", delta)?;
        // (the pass's own events, IsActive's Changed, wait for its StyledPropertiesChanged, which the state pass releases)
        let (pass_events, queued, early) = {
            let mut state = engine.state.borrow_mut();
            if crate::styles::pass_pending(&mut state, false) {
                state.sched.hold(true);
                let mark = state.sched.held.len();
                drop(state);
                crate::styles::pass_ready(engine);
                let mut state = engine.state.borrow_mut();
                let sched = &mut state.sched;
                sched.hold(false);
                // (a Vec only when the pass fired something: `held` keeps its buffer from frame to frame)
                let events = if sched.held.len() > mark { sched.held.drain(mark..).collect::<Vec<_>>() } else { Vec::new() };
                (events, sched.deferred.len(), !sched.log_early.is_empty())
            } else {
                let sched = &state.sched;
                (Vec::new(), sched.deferred.len(), !sched.log_early.is_empty())
            }
        };
        if early {
            deliver_early_log(lua, engine)?;
        }
        // (a pass over nothing runs nothing: skipped)
        if queued > 0 {
            flush_deferred_first(lua, engine, queued)?;
        }
        // (RenderStepped's and PreRender's handlers and the flush after them share the script timeout's timer, each binding has its
        // own: measured, a 0.747 headless client, tools/parity/probes/timeout_points.luau)
        let point = resumption_point(engine);
        run_phase(lua, engine, Phase::RenderEvents, "renderEvents", delta)?;
        release_render_signals(engine, pass_events);
        flush_deferred(lua, engine)?;
        // (PreRender's parallel point: lua/actors.rs)
        super::lua::actors::parallel_point(lua, engine)?;
        drop(point);
    } else if !server {
        // Edit mode: the bindings, the tween step and the frame's layout point, then the style pass (it takes the bindings'
        // changes, which their deferred work reads), one pass for the bindings' deferred work, RenderStepped and PreRender, then the
        // tween step's events, the style pass's signals (StyledPropertiesChanged, then IsActive's Changed) and what RenderStepped
        // and PreRender deferred; the pass's warnings reach LogService.MessageOut at the render step's end. A playing client's
        // render step but for its log. Measured: Studio 0.747's edit session, a plugin's bindings writing a rule and a StyleQuery's
        // condition, two rounds (tools/parity/probes/style_edit_points.luau); the tween step, Studio 0.748, a plugin's binding that
        // begins a task.defer chain and a tween's value read in a binding, RenderStepped, PreRender and its Changed
        // (tools/parity/probes/edit_points.luau)
        step_tweens_held(lua, engine, &[Phase::TweenStep, Phase::Tween], delta)?;
        let pass_events = {
            let mut state = engine.state.borrow_mut();
            if crate::styles::pass_pending(&mut state, false) {
                let logged = state.sched.log_queue.len();
                state.sched.hold(true);
                let mark = state.sched.held.len();
                drop(state);
                crate::styles::pass_ready(engine);
                let mut state = engine.state.borrow_mut();
                let sched = &mut state.sched;
                sched.hold(false);
                if sched.log_queue.len() > logged {
                    pass_lines = sched.log_queue.drain(logged..).collect();
                }
                if sched.held.len() > mark { sched.held.drain(mark..).collect::<Vec<_>>() } else { Vec::new() }
            } else {
                Vec::new()
            }
        };
        flush_deferred_once(lua, engine)?;
        run_phase(lua, engine, Phase::RenderEvents, "renderEvents", delta)?;
        release_render_signals(engine, pass_events);
        flush_deferred(lua, engine)?;
        super::lua::actors::parallel_point(lua, engine)?;
    } else {
        // A server (its tweens step before its Heartbeat handlers: heartbeat_timers)
        flush_deferred_once(lua, engine)?;
        {
            let mut state = engine.state.borrow_mut();
            let held = std::mem::take(&mut state.sched.held);
            state.sched.deferred.extend(held);
        }
        run_hooks(lua, engine, Phase::RenderEvents, delta)?;
        super::lua::actors::parallel_point(lua, engine)?;
    }
    run_hooks(lua, engine, Phase::PreRender, delta)?;
    // (the input state a PreRender hook stored this frame (a touch screen's, rur) restyles now, before the frame is laid out and
    // drawn; its StyledPropertiesChanged comes in the flush below, before Heartbeat; styles/resolve.rs state_pass)
    if !server {
        crate::styles::state_pass(engine);
    }
    run_hooks(lua, engine, Phase::Render, delta)?;
    flush_deferred(lua, engine)?;
    // (a playing client's render-step lines, the style pass's warnings among them: deliver_log; edit mode's pass warnings)
    if playing {
        deliver_log(lua, engine)?;
    } else if !pass_lines.is_empty() {
        deliver_lines(lua, engine, &mut pass_lines)?;
    }
    // Frees unreachable parentless instances now and then (lua/raw.rs)
    super::lua::raw::collect_if_due(lua, engine)
}

/// Replays the capture: the resumption phase in which Studio's `task.wait(time)` resumed runs
/// the legacy resumptions and the task.wait / task.delay threads due before the capture's own due
/// time (they ran before it in Studio), then everything stops.
fn capture(lua: &Lua, engine: &Rc<Engine>, at: f64, event: RecordedEvent) -> LuaResult<()> {
    let due = {
        let state = engine.state.borrow();
        match event.b {
            Some(call) => call - state.sched.clock_base + state.sched.recorded_wait,
            None => at,
        }
    };
    heartbeat_timers(lua, engine, at, 0.0, Some(due))?;
    let mut state = engine.state.borrow_mut();
    state.sched.handlers_pending = false;
    state.sched.captured = true;
    Ok(())
}

/// Replays recorded events up to and including the next render step; false when none ran (the
/// clock ended or reached its capture).
fn step_recorded(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<bool> {
    // (the boundary profile counts the phases marked in this step in the frame it renders; `run_until` calls this
    // directly when it replays up to a capture, and the capture's last step renders nothing)
    let _boundary_frame = crate::boundary::Frame::begin();
    let events = {
        let mut state = engine.state.borrow_mut();
        if state.sched.track_build {
            state.sched.place_build();
        }
        state.sched.recorded.clone().unwrap_or_default()
    };
    loop {
        let (event, next, clocks, pending) = {
            let mut state = engine.state.borrow_mut();
            let sched = &mut state.sched;
            if sched.recorded_index >= events.len() || sched.captured {
                return Ok(false);
            }
            let event = events[sched.recorded_index];
            sched.recorded_index += 1;
            (event, events.get(sched.recorded_index).copied(), sched.recorded_clocks, sched.handlers_pending)
        };
        match event.kind {
            b't' => {
                let at = engine.state.borrow().sched.recorded_at(event.a);
                if let Some(next) = next.filter(|n| n.kind == b'c') {
                    engine.state.borrow_mut().sched.recorded_index += 1;
                    capture(lua, engine, at, next)?;
                    return Ok(false);
                }
                if pending {
                    heartbeat_handlers(lua, engine, 0.0)?;
                }
                let delta = match next {
                    Some(next) if next.kind == b'h' => f32r(next.a.unwrap_or(0.0)),
                    _ => 0.0,
                };
                // (the resumption phase's time is read after the pending handlers ran)
                let at = engine.state.borrow().sched.recorded_at(event.a);
                heartbeat_timers(lua, engine, at, delta, None)?;
                engine.state.borrow_mut().sched.handlers_pending = true;
            }
            b'h' => {
                let delta = f32r(event.a.unwrap_or(0.0));
                if clocks {
                    let at = engine.state.borrow().sched.recorded_at(event.b);
                    if pending {
                        let mut state = engine.state.borrow_mut();
                        state.sched.now = at;
                        state.sched.begin_phase();
                    } else {
                        heartbeat_timers(lua, engine, at, delta, None)?;
                    }
                } else {
                    let at = engine.state.borrow().sched.now + delta;
                    heartbeat_timers(lua, engine, at, delta, None)?;
                }
                engine.state.borrow_mut().sched.handlers_pending = false;
                heartbeat_handlers(lua, engine, delta)?;
            }
            b'r' => {
                if pending {
                    heartbeat_handlers(lua, engine, 0.0)?;
                    engine.state.borrow_mut().sched.handlers_pending = false;
                }
                if clocks {
                    let mut state = engine.state.borrow_mut();
                    state.sched.now = state.sched.recorded_at(event.b);
                }
                render(lua, engine, f32r(event.a.unwrap_or(0.0)))?;
                return Ok(true);
            }
            b'c' => {
                let at = engine.state.borrow().sched.recorded_at(event.a);
                capture(lua, engine, at, event)?;
                return Ok(false);
            }
            _ => {}
        }
    }
}

/// Scheduler.Step: one rendered frame of `duration` (default FrameDuration): the frame's
/// Heartbeats (their times spread over the frame, the last at its end), then its render step. A
/// recorded clock replays its next frame instead while it has one; after its capture nothing
/// runs.
pub fn step(lua: &Lua, engine: &Rc<Engine>, duration: Option<f64>) -> LuaResult<()> {
    // (a loopback run's client steps its server first: loopback.rs)
    if engine.peer.borrow().is_some() {
        return crate::loopback::step_pair(lua, engine, duration);
    }
    step_one(lua, engine, duration)
}

/// The two engines of a loopback pair share the real time: a frame of the pair lasts as long as the longer of its two sides' work, so
/// both sides' clocks (os.clock, GetServerTimeNow) stay together, as in Studio's play solo, where the two share a process and a long
/// frame on one holds the other's up (Studio 0.748: a client's frame after 0.14 s of work of its own began only once its server's 0.14 s
/// were over too). `duration`: the frame the pair is about to step.
pub(crate) fn share_frame(a: &Rc<Engine>, b: &Rc<Engine>, duration: Option<f64>) {
    let (mut a, mut b) = (a.state.borrow_mut(), b.state.borrow_mut());
    let (a, b) = (&mut a.sched, &mut b.sched);
    let mut lead = f64::NEG_INFINITY;
    for sched in [&mut *a, &mut *b] {
        sched.begin_frame_work();
        if !sched.runs_on_work() {
            return;
        }
        let target = sched.now + duration.unwrap_or(sched.frame_duration);
        lead = lead.max(sched.stretch).max(sched.carry - target);
    }
    for sched in [a, b] {
        if lead > sched.stretch + 1e-9 {
            let target = sched.now + duration.unwrap_or(sched.frame_duration);
            sched.carry = sched.carry.max(target + lead);
        }
    }
}

/// What [`share_frames`] gives each engine it visits
pub(crate) type EngineVisit<'a> = dyn FnMut(&Rc<Engine>) + 'a;

/// [`share_frame`] of a loopback session of several clients: the engines `each` visits (the server's, then each client's that
/// steps this frame), a frame lasting as long as the longest one's work. Nothing is collected: `each` is walked twice.
pub(crate) fn share_frames(each: &dyn Fn(&mut EngineVisit<'_>), duration: Option<f64>) {
    let mut lead = f64::NEG_INFINITY;
    let mut min_stretch = f64::INFINITY;
    let mut on_work = true;
    each(&mut |engine| {
        if !on_work {
            return;
        }
        let mut state = engine.state.borrow_mut();
        let sched = &mut state.sched;
        sched.begin_frame_work();
        if !sched.runs_on_work() {
            on_work = false;
            return;
        }
        let target = sched.now + duration.unwrap_or(sched.frame_duration);
        min_stretch = min_stretch.min(sched.stretch);
        lead = lead.max(sched.stretch).max(sched.carry - target);
    });
    if !on_work || !(lead > min_stretch + 1e-9) {
        return;
    }
    each(&mut |engine| {
        let mut state = engine.state.borrow_mut();
        let sched = &mut state.sched;
        if lead > sched.stretch + 1e-9 {
            let target = sched.now + duration.unwrap_or(sched.frame_duration);
            sched.carry = sched.carry.max(target + lead);
        }
    });
}

/// [`step`] of this engine alone (a loopback pair steps each of its engines this way)
pub fn step_one(lua: &Lua, engine: &Rc<Engine>, duration: Option<f64>) -> LuaResult<()> {
    // (the boundary profile's step guard; a recorded clock's `step_recorded` below opens a nested one, which does nothing)
    let _boundary_frame = crate::boundary::Frame::begin();
    // (a profile's timeline: one row a frame; off, one thread-local read)
    if crate::profiler::active() {
        crate::profiler::frame_begin(engine);
        let result = step_frame(lua, engine, duration);
        crate::profiler::frame_end(engine);
        return result;
    }
    step_frame(lua, engine, duration)
}

fn step_frame(lua: &Lua, engine: &Rc<Engine>, duration: Option<f64>) -> LuaResult<()> {
    {
        let state = engine.state.borrow();
        if state.sched.captured {
            return Ok(());
        }
    }
    if engine.state.borrow().sched.recorded_remaining() {
        let stepped = step_recorded(lua, engine)?;
        if stepped || engine.state.borrow().sched.captured {
            return Ok(());
        }
    }
    if engine.state.borrow().sched.handlers_pending {
        heartbeat_handlers(lua, engine, 0.0)?;
        engine.state.borrow_mut().sched.handlers_pending = false;
    }
    let (start, delta, beats, display) = {
        let mut state = engine.state.borrow_mut();
        let sched = &mut state.sched;
        sched.begin_frame_work();
        let delta = duration.unwrap_or(sched.frame_duration);
        let display = sched.display_beat_clock.is_some() && sched.recorded.is_none();
        let beats = if !display && sched.edit_mode && sched.heartbeat_rate.is_some() {
            let index = sched.display_interval_index.unwrap_or(sched.frame);
            Some(sched.frame_beats(delta, index))
        } else {
            None
        };
        (sched.now, delta, beats, display)
    };
    if display {
        step_display_duration(lua, engine, delta)?;
        return Ok(());
    }
    let target = start + delta;
    match beats {
        Some(beats) => {
            let mut elapsed = 0.0;
            let count = beats.len();
            for (index, dt) in beats.into_iter().enumerate() {
                elapsed += dt;
                let at = if index + 1 == count { target } else { start + elapsed };
                heartbeat(lua, engine, at, dt)?;
            }
        }
        None => heartbeat(lua, engine, target, f32r(delta))?,
    }
    engine.state.borrow_mut().sched.now = target;
    render(lua, engine, f32r(delta))?;
    let mut state = engine.state.borrow_mut();
    if let Some(index) = state.sched.display_interval_index.as_mut() {
        *index += 1;
    }
    Ok(())
}

/// Scheduler.StepDisplayDuration: presents one render step after `duration` seconds of display
/// time. Display deadlines are independent of the edit-mode Heartbeat clock: the next beat is
/// retained across calls, including calls shorter than one beat and switches back to fixed
/// stepping. Returns the render steps run (0 or 1).
pub fn step_display_duration(lua: &Lua, engine: &Rc<Engine>, duration: f64) -> LuaResult<u32> {
    // (the boundary profile's step guard: a step of 0 or 1 render steps counts a frame only if it renders)
    let _boundary_frame = crate::boundary::Frame::begin();
    {
        let state = engine.state.borrow();
        if state.sched.recorded.is_some() {
            return Err(LuaError::runtime("recorded clocks require fixed-step replay"));
        }
        if state.sched.captured || !(duration > 0.0) {
            return Ok(0);
        }
    }
    if engine.state.borrow().sched.handlers_pending {
        heartbeat_handlers(lua, engine, 0.0)?;
        engine.state.borrow_mut().sched.handlers_pending = false;
    }
    let (first, beat_clock) = {
        let mut state = engine.state.borrow_mut();
        let sched = &mut state.sched;
        let first = sched.now;
        sched.begin_frame_work();
        let clock = if sched.edit_mode && sched.heartbeat_rate.is_some() {
            Some(match sched.display_beat_clock.take() {
                Some(clock) => clock,
                None => {
                    let interval = sched.display_interval_index.unwrap_or(sched.frame);
                    let beat_duration = sched.frame_duration;
                    BeatClock {
                        origin: first,
                        first_interval: interval,
                        start: first,
                        interval,
                        beat: 1,
                        elapsed: 0.0,
                        duration: beat_duration,
                        beats: sched.frame_beats(beat_duration, interval),
                    }
                }
            })
        } else {
            None
        };
        (first, clock)
    };
    let target = first + duration;
    match beat_clock {
        Some(mut clock) => {
            // DisplayBeatClock is the scheduler's while the Heartbeats run Luau; a recorded clock
            // installed meanwhile (UseRecordedClock) drops it and the rest runs on the local cursor
            engine.state.borrow_mut().sched.display_beat_clock = Some(clock.clone());
            let mut detached = false;
            loop {
                let dt = clock.beats[clock.beat - 1];
                let last = clock.beat == clock.beats.len();
                let at = if last {
                    clock.origin + (clock.interval - clock.first_interval + 1) as f64 * clock.duration
                } else {
                    clock.start + clock.elapsed + dt
                };
                if at > target + 1e-12 {
                    break;
                }
                heartbeat(lua, engine, at, dt)?;
                detached = detached || engine.state.borrow().sched.display_beat_clock.is_none();
                if last {
                    clock.interval += 1;
                    clock.start = clock.origin + (clock.interval - clock.first_interval) as f64 * clock.duration;
                    clock.beat = 1;
                    clock.elapsed = 0.0;
                    clock.beats = engine.state.borrow_mut().sched.frame_beats(clock.duration, clock.interval);
                } else {
                    clock.elapsed += dt;
                    clock.beat += 1;
                }
            }
            let mut state = engine.state.borrow_mut();
            state.sched.display_interval_index = Some(clock.interval);
            if !detached {
                state.sched.display_beat_clock = Some(clock);
            }
        }
        None => heartbeat(lua, engine, target, f32r(duration))?,
    }
    engine.state.borrow_mut().sched.now = target;
    render(lua, engine, f32r(duration))?;
    Ok(1)
}

/// Scheduler.StepDisplay: integer-interval callers keep the fixed-step API and recorded replay
/// behaviour. Returns the render steps run.
pub fn step_display(lua: &Lua, engine: &Rc<Engine>, intervals: u32) -> LuaResult<u32> {
    if engine.state.borrow().sched.recorded.is_some() {
        let before = engine.state.borrow().sched.frame;
        for _ in 0..intervals {
            step(lua, engine, None)?;
        }
        return Ok((engine.state.borrow().sched.frame - before) as u32);
    }
    let duration = intervals as f64 * engine.state.borrow().sched.frame_duration;
    step_display_duration(lua, engine, duration)
}

/// Scheduler.RunUntil: whole frames until virtual time reaches `until` (the last frame may end up
/// to one frame later: frames are never shortened). A recorded clock with a capture point runs to
/// the capture instead, wherever that falls: it is the moment Studio showed.
pub fn run_until(lua: &Lua, engine: &Rc<Engine>, until: f64) -> LuaResult<()> {
    let replay_to_capture = {
        let state = engine.state.borrow();
        state.sched.recorded.is_some() && state.sched.recorded_clocks && state.sched.has_capture_point()
    };
    if replay_to_capture {
        loop {
            {
                let state = engine.state.borrow();
                if state.sched.captured || !state.sched.recorded_remaining() {
                    break;
                }
            }
            step_recorded(lua, engine)?;
        }
        if engine.state.borrow().sched.captured {
            return Ok(());
        }
    }
    loop {
        {
            let state = engine.state.borrow();
            if state.sched.now + 1e-9 >= until || state.sched.captured {
                return Ok(());
            }
        }
        step(lua, engine, None)?;
    }
}

// Instance references held by queued work: lua::raw::collect keeps these instances alive.
impl Scheduler {
    pub fn visit_instance_refs(&self, visit: &mut dyn FnMut(InstanceId)) {
        for queued in self.deferred.iter().chain(self.held.iter()) {
            if let JobTarget::DisconnectAll(id) | JobTarget::Collection(id) = queued.job.target {
                visit(id);
            }
            for value in &queued.job.args {
                value.visit_instances(visit);
            }
        }
        for timer in self.timers.iter().chain(self.legacy_timers.iter()) {
            for value in &timer.args {
                value.visit_instances(visit);
            }
        }
        // (Debris's items until it destroys them, the instances WaitForChild waits on and the children it hands over)
        for timer in self.engine_timers.iter() {
            if let EngineJob::Debris(item) = timer.job {
                visit(item);
            }
        }
        for &parent in self.child_waiters.by_parent.keys() {
            visit(parent);
        }
        for (_, value) in &self.child_answers {
            value.visit_instances(visit);
        }
    }
}
