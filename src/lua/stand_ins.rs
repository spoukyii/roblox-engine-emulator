//! What a reflected method no behaviour implements answers (lua/instance.rs unimplemented_function), once its arguments and its side
//! are checked and the call has reported itself (Output `missing`): a value of the type the reflection says it returns, so a script goes
//! on where it would in Roblox. The type alone decides the value; what a client would answer is not known here.
//!
//! - bool false, a number 0, a string or a content id "", an enum its first item, a datatype its zero value (a CFrame the identity, a
//!   Content none), a buffer an empty one; a list, a dictionary or Instances a new empty table; a class a script's Instance.new makes a
//!   new instance without a parent; a connection a new one, a signal one, that nothing ever fires.
//! - nil where the type fixes no value: a Variant, a type with a "?", an Instance or Object of any class, a class Instance.new does not
//!   make (an abstract one, a service, the Pages, a Path, an InputObject, an EditableImage), a User, which names someone, and a datatype
//!   the engine has not (AdReward, Secret, OpenCloudModel). No value where it fixes not even how many there are: none (Void) and a Tuple.
//! - A method that waits (its name ends with Async, or Roblox's documentation says it yields) answers at the next frame's start, and one
//!   called in a thread that cannot yield raises `thread is not yieldable`, after the checks and before it reports itself.
//!
//! Measured in a 0.747 playing client and its server (roblox-sim, script identity 2; every method here that could be reached, with
//! arguments its casts take, in a thread that can yield and in one that cannot, twice; tools/parity/probes/stand_ins.luau holds what a
//! probe can keep): of 621 methods on a client and 589 on a server 655 answered, 632 of them one value of the reflected type (one nil where
//! it fixes none, no value where it returns none); the other 23 are a Tuple's, an InputObject or an AdReward. The 119 calls that waited
//! are all of methods the rule lists, each refused where the thread cannot yield; 158 of 216 such waits ended in the next frame, the rest 2
//! to 6 frames on. Thirteen methods timed from three places in a frame (132 waits) resumed between a frame's Heartbeat and the next one's
//! PreAnimation, where time() is the last frame's, 128 of them before wait()'s resumptions. The exceptions are [`AT_ONCE`] and
//! [`SWITCHED_OFF`].

use std::cell::Cell;
use std::rc::Rc;

use mlua::prelude::*;
use rbx_dom_weak::types::{self as dom, Variant};

use super::{Flow, Ret, arguments::Signature, convert, instance_value, none, sides::{self, Side}, types, values};
use crate::{
    ClassId, Engine, NameId,
    dom::flags,
    instance as core,
    reflection::ScriptType,
    signal::SignalId,
    value::{Value, zero_value},
};

/// Methods that wait by the rule above and answer in the call (in a thread that cannot yield as well), on the side given or on every side
/// that takes their calls: measured likewise. Others answer at once for what they are given and wait for the rest (an empty list of
/// badges, a VideoPlayer without a video): they wait here.
const AT_ONCE: &[(&str, &str, Option<Side>)] = &[
    ("AdService", "GetAdAvailabilityNowAsync", None),
    ("AnalyticsService", "GetPlayerSegmentsAsync", None),
    ("AvatarCreationService", "RequestAvatarGenerationSessionAsync", None),
    ("BadgeService", "GetUserBadgesAsync", None),
    ("BadgeService", "IsDisabled", None),
    ("BadgeService", "IsLegal", None),
    ("CaptureService", "ReadCapturesFromGalleryAsync", None),
    ("Chat", "CanUserChatAsync", None),
    ("Chat", "CanUsersChatAsync", None),
    ("ExperienceNotificationService", "CanPromptOptInAsync", None),
    ("FluidForceSensor", "EvaluateAsync", None),
    ("PointsService", "AwardPoints", None),
    ("PointsService", "GetGamePointBalance", None),
    ("PointsService", "GetPointBalance", None),
    ("SceneAnalysisService", "GetAnimationMemoryAsync", None),
    ("SceneAnalysisService", "GetAudioMemoryAsync", None),
    ("SceneAnalysisService", "GetCollisionGeometryMemoryAsync", None),
    ("SceneAnalysisService", "GetInstanceCompositionAsync", None),
    ("SceneAnalysisService", "GetTriangleCompositionAsync", None),
    ("SceneAnalysisService", "GetUnparentedInstancesAsync", None),
    ("TextService", "GetTextSizeOffsetAsync", None),
    ("VoiceChatService", "IsVoiceEnabledForUserIdAsync", Some(Side::Server)),
];

/// Methods that raise on a client and a server whatever they are given, as Roblox has them switched off or took them out ("AudioRecorder
/// is not enabled yet", "Querying applied forces is not currently supported."): no script gets a value from them, so they return nothing
/// and wait for nothing. Measured likewise.
const SWITCHED_OFF: &[(&str, &str)] = &[
    ("AssetService", "CreateAssetAsync"),
    ("AssetService", "CreateAssetVersionAsync"),
    ("AssetService", "CreatePlaceInPlayerInventoryAsync"),
    ("AssetService", "CreateTextureAsync"),
    ("AssetService", "PromptImportAnimationClipFromVideoAsync"),
    ("AudioRecorder", "CanRecordAsync"),
    ("AudioRecorder", "GetUnrecordableInstancesAsync"),
    ("AudioRecorder", "RecordAsync"),
    ("AudioStreamReader", "Peek"),
    ("AudioStreamReader", "Read"),
    ("AudioStreamWriter", "Space"),
    ("AudioStreamWriter", "Write"),
    ("CommerceService", "UserEligibleForRealWorldCommerceAsync"),
    ("Constraint", "GetDebugAppliedForce"),
    ("Constraint", "GetDebugAppliedTorque"),
    ("ControlState", "HasField"),
    ("FeatureMatchingService", "CreateTable"),
    ("FeatureMatchingTable", "GetSchema"),
    ("GuiService", "DismissNotification"),
    ("GuiService", "SendNotification"),
    ("HttpRbxApiService", "RequestLimitedAsync"),
    ("LayerCollector", "GetLayoutNodeTree"),
    ("MLService", "CreateSessionAsync"),
    ("MarketplaceService", "CanUsersTransferRobuxAsync"),
    ("MeshPart", "GetSurfaceSlotsAsync"),
    ("ModerationService", "BindViolationProcessor"),
    ("ModerationService", "MockViolationCallbackAsync"),
    ("OpenCloudService", "GetApiV1"),
    ("QueueService", "GetStandardQueue"),
    ("ScriptService", "ResolveModulePath"),
    ("SocialService", "PromptRateExperienceAsync"),
    ("Terrain", "IterateVoxelsAsync_beta"),
    ("Terrain", "ModifyVoxelsAsync_beta"),
    ("Terrain", "ReadVoxelsAsync_beta"),
    ("Terrain", "WriteVoxelsAsync_beta"),
    ("TestService", "ScopeTime"),
    ("TextChatService", "GetChatGroupsAsync"),
    ("VoiceChatService", "GetChatGroupsAsync"),
];

/// What the reflection says a method returns
#[derive(Debug)]
enum Kind {
    /// No value, or any number of them (a Tuple)
    Nothing,
    /// One value, which the type does not fix
    Nil,
    /// A value the engine holds as one: a primitive, an enum item, a datatype
    Held(Value),
    Table,
    Buffer,
    Instance(ClassId),
    Connection,
    Signal,
}

impl Kind {
    /// A method's last word in src/lua/method_arguments.rs
    fn parse(engine: &Engine, word: &str) -> Self {
        let reflection = &engine.reflection;
        if word.is_empty() || word == "Tuple" {
            return Self::Nothing;
        }
        if word.ends_with('?') {
            return Self::Nil;
        }
        if let Some(name) = word.strip_prefix("Enum.") {
            let first = reflection.enum_id(name).and_then(|id| reflection.enums[id as usize].items.first().copied());
            return first.map_or(Self::Nil, |item| Self::Held(Value::EnumItem(item)));
        }
        if let Some((of, class)) = word.split_once(':') {
            if of == "Instances" {
                return Self::Table;
            }
            // (one a game script's Instance.new makes)
            let made = reflection.class_id(class).filter(|&id| reflection.class(id).creatable && core::new_refusal(class, 0, true).is_none());
            return made.map_or(Self::Nil, Self::Instance);
        }
        let script_type = match word {
            "Instances" | "ValueArray" | "ValueTable" | "ValueMap" => return Self::Table,
            "Connection" => return Self::Connection,
            "EventInstance" => return Self::Signal,
            "Buffer" => return Self::Buffer,
            "Ray" => {
                let zero = dom::Vector3::new(0.0, 0.0, 0.0);
                return Self::Held(Value::Dom(Rc::new(Variant::Ray(dom::Ray::new(zero, zero)))));
            }
            "bool" => ScriptType::Boolean,
            "int" | "int64" | "float" | "double" => ScriptType::Number,
            "string" | "ContentId" => ScriptType::String,
            "CoordinateFrame" => ScriptType::CFrame,
            "Rect2D" => ScriptType::Rect,
            "Content" => ScriptType::Content,
            "Vector3" => ScriptType::Vector3,
            "Vector2" => ScriptType::Vector2,
            "UDim2" => ScriptType::UDim2,
            "Color3" => ScriptType::Color3,
            _ => return Self::Nil,
        };
        zero_value(reflection, script_type, word, None).map_or(Self::Nil, Self::Held)
    }
}

/// An unemulated method's answer
pub(crate) struct StandIn {
    name: NameId,
    kind: Kind,
    /// It answers at the next frame's start
    waits: bool,
    /// What its connections and signal are of; nothing fires it
    signal: Cell<Option<SignalId>>,
}

/// A call waiting for its answer
pub(crate) struct Waiting {
    pub thread: LuaThread,
    stand_in: Rc<StandIn>,
}

impl StandIn {
    /// The answer of method `name` of `class`, declared there or in a superclass; one no game script may call (`signature` is None)
    /// returns nothing.
    pub(crate) fn new(engine: &Engine, class: ClassId, name: NameId, signature: Option<&Signature>) -> Rc<Self> {
        let reflection = &engine.reflection;
        let (owner, method) = (&*reflection.class(reflection.declaring_class(class, name)).name, reflection.name(name));
        let (kind, waits) = match signature {
            Some(signature) if !SWITCHED_OFF.contains(&(owner, method)) => {
                let at_once = AT_ONCE.iter().any(|&(class, name, side)| (class, name) == (owner, method) && (side.is_none() || side == sides::side(engine)));
                (Kind::parse(engine, signature.returns), signature.yields && !at_once)
            }
            _ => (Kind::Nothing, false),
        };
        Rc::new(Self { name, kind, waits, signal: Cell::new(None) })
    }

    /// Refuses a call that would wait in a thread that cannot (before it reports itself)
    pub(crate) fn check(&self, lua: &Lua) -> Result<(), Flow> {
        if self.waits { super::refuse_unyieldable(&lua.current_thread(), super::NOT_YIELDABLE) } else { Ok(()) }
    }

    /// Answers a call that passed [`Self::check`], now or at the next frame's start
    pub(crate) fn answer(self: &Rc<Self>, lua: &Lua, engine: &Engine) -> Ret {
        if self.waits {
            engine.state.borrow_mut().sched.stand_ins.push(Waiting { thread: lua.current_thread(), stand_in: self.clone() });
            return Err(Flow::Yield);
        }
        Ok(self.values(lua, engine)?)
    }

    fn values(&self, lua: &Lua, engine: &Engine) -> LuaResult<LuaMultiValue> {
        Ok(values([match &self.kind {
            Kind::Nothing => return Ok(none()),
            Kind::Nil => LuaValue::Nil,
            Kind::Held(value) => convert::to_lua(lua, engine, value)?,
            Kind::Table => LuaValue::Table(lua.create_table()?),
            Kind::Buffer => LuaValue::Buffer(lua.create_buffer([])?),
            &Kind::Instance(class) => {
                let id = {
                    let mut state = engine.state.borrow_mut();
                    let id = core::create(&mut state, &engine.reflection, class);
                    state.dom.at_mut(id).set_flag(flags::SCRIPT_CREATED, true);
                    id
                };
                instance_value(lua, engine, id)?
            }
            Kind::Connection => connection(lua, engine, self.signal(engine))?,
            Kind::Signal => super::signal_value(lua, engine, self.signal(engine))?,
        }]))
    }

    fn signal(&self, engine: &Engine) -> SignalId {
        self.signal.get().unwrap_or_else(|| {
            let signal = types::new_signal(engine, engine.reflection.name(self.name));
            self.signal.set(Some(signal));
            signal
        })
    }
}

/// A new RBXScriptConnection to a signal nothing fires, its handler nothing
pub(crate) fn connection(lua: &Lua, engine: &Engine, signal: SignalId) -> LuaResult<LuaValue> {
    let connection = engine.state.borrow_mut().signals.connect_with(signal, lua.create_function(|_, ()| Ok(()))?, false, false);
    Ok(LuaValue::UserData(types::connection_userdata(lua, connection)?))
}

/// A frame's start (scheduler.rs heartbeat_timers): the calls made since the last one resume with their answers, in their order.
/// Nothing waiting: one compare.
pub(crate) fn answer(lua: &Lua, engine: &Rc<Engine>) -> LuaResult<()> {
    if engine.state.borrow().sched.stand_ins.is_empty() {
        return Ok(());
    }
    let waiting = std::mem::take(&mut engine.state.borrow_mut().sched.stand_ins);
    for Waiting { thread, stand_in } in waiting {
        if !crate::scheduler::can_resume(engine, &thread) {
            continue;
        }
        let results = stand_in.values(lua, engine)?;
        crate::scheduler::charge_dispatch_to(lua, engine, &thread, crate::cost::RESUMED_DELAY, 0);
        crate::scheduler::resume_ready(lua, engine, &thread, results);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, RunContext, lua::arguments::METHOD_ARGUMENTS};

    fn engines() -> [Rc<Engine>; 2] {
        [
            Options { mode: "play".into(), ..Options::default() },
            Options { mode: "play".into(), run_context: RunContext::Server, local_player: false, ..Options::default() },
        ]
        .map(|options| Engine::new(options).unwrap())
    }

    /// The exceptions are methods the table lists, each once; the ones that answer at once are of the methods that yield, and the
    /// switched-off ones have an answer or a wait to withhold
    #[test]
    fn the_exceptions_are_methods_a_script_may_call() {
        let entry = |class: &str, method: &str| {
            let at = METHOD_ARGUMENTS.binary_search_by(|&(a, b, ..)| (a, b).cmp(&(class, method))).unwrap_or_else(|_| panic!("{class}.{method} is no method a script may call"));
            METHOD_ARGUMENTS[at]
        };
        assert!(AT_ONCE.windows(2).all(|pair| (pair[0].0, pair[0].1) < (pair[1].0, pair[1].1)) && SWITCHED_OFF.windows(2).all(|pair| pair[0] < pair[1]));
        for &(class, method, _) in AT_ONCE {
            assert!(entry(class, method).2.starts_with("yields"), "{class}.{method}");
        }
        for &(class, method) in SWITCHED_OFF {
            assert!(!entry(class, method).3.is_empty() || entry(class, method).2.starts_with("yields"), "{class}.{method}");
        }
    }

    /// Every method without a behaviour answers a value of the type the dump gives it (its script type), or nil where that type fixes
    /// none; nothing that has a value a script can read answers nil
    #[test]
    fn every_unemulated_methods_answer_is_of_its_type() {
        let dump: serde_json::Value = serde_json::from_slice(crate::data::REFLECTION).unwrap();
        let mut types = std::collections::HashMap::new();
        for class in dump["classes"].as_array().unwrap() {
            for method in class["methods"].as_array().unwrap() {
                types.insert((class["name"].as_str().unwrap(), method["name"].as_str().unwrap()), &method["returns"]);
            }
        }
        for engine in engines() {
            let lua = Lua::new();
            crate::lua::start(&lua, &engine).unwrap();
            let mut answered = 0;
            for &(class, method, _, word) in METHOD_ARGUMENTS {
                let (id, name) = (engine.class_id(class).unwrap(), engine.reflection.name_id(method).unwrap());
                if engine.behaviors.borrow().find_method_or_alias(&engine.reflection, id, name).is_some() {
                    continue;
                }
                let returns = types[&(class, method)];
                let engine_type = returns["engine"].as_str().unwrap();
                assert_eq!(word.is_empty(), engine_type == "Void", "{class}.{method}");
                let signature = super::super::arguments::signature(&engine, id, name);
                let stand_in = StandIn::new(&engine, id, name, signature.as_deref());
                let found = stand_in.values(&lua, &engine).unwrap();
                if SWITCHED_OFF.contains(&(class, method)) || matches!(engine_type, "Void" | "Tuple") {
                    assert!(found.is_empty() && !(stand_in.waits && SWITCHED_OFF.contains(&(class, method))), "{class}.{method}");
                    continue;
                }
                assert_eq!(found.len(), 1, "{class}.{method}");
                let script = returns["script"].as_str().unwrap_or("");
                let typed = super::super::typeof_value(&engine, &found[0]);
                let right = match engine_type {
                    "Variant" | "AdReward" | "OpenCloudModel" | "Secret" | "User" => "nil",
                    "Connection" => "RBXScriptConnection",
                    "EventInstance" => "RBXScriptSignal",
                    "Instances" => "table",
                    "Instance" | "Object" => match returns["instance"].as_str() {
                        Some(of) if engine.class_id(of).is_some_and(|of| engine.reflection.class(of).creatable) => "Instance",
                        _ => "nil",
                    },
                    _ if script.ends_with('?') => "nil",
                    _ => script,
                };
                assert_eq!(typed, right, "{class}.{method} returns {engine_type}");
                answered += usize::from(right != "nil");
            }
            // (the audio graph's 100-odd methods have behaviours since parity E15)
            assert!(answered > 200, "{answered}");
        }
    }
}
