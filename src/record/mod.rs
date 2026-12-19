//! The 3D world recorder: what a run puts in the Workspace (and does to Lighting), frame by frame,
//! as a scene file, a ror playback and an event log, so ror draws the game's own code running
//! (port and extension of an earlier Lune-based recorder). Engine core: it reads
//! the dom, reflection and the scheduler's clock, observes property and hierarchy hooks and
//! engine::world's events, and depends on nothing of the UI side (layout, text, export, input,
//! sessions). run.rs is its command line (`rur-native record`).
//!
//! - Everything that is ever in the Workspace gets one copy in the scene, as it was when it
//!   appeared (a Camera's children too, as roots: Roblox draws what a client parents to a camera in
//!   the Workspace, a game's client-only world folders among it); before that frame and after it leaves it is
//!   hidden (a part's or decal's Transparency 1, a Glass part out of the world, an emitter's /
//!   trail's / beam's / light's Enabled off and its particles cleared, a GUI's Enabled or a GUI
//!   object's Visible off), and shown again if it comes back.
//! - Property writes become `set` actions or, where a property changes frame after frame, tweens
//!   keyed every frame (keys a straight line reproduces dropped); parts that move get motion tracks
//!   (world CFrames), as do attachments whose CFrame is written (or whose parent is not a part).
//!   `ParticleEmitter:Emit(n)` and `Clear()` become actions at their frame; an instance reparented
//!   inside the world a `parent` action.
//! - Lighting's own properties play on ror's `Lighting`: every write of the run, its setup's at frame 0
//!   (the engine's values before the run stand in for the place's, ror's stage). A run whose Lighting no place's stands for
//!   (no Studio hierarchy; a Lighting holding no value, attribute or child a place gave it; no clouds in the Terrain:
//!   [`unplaced_lighting`]) states it instead: the scene's root `Lighting`, as a place file holds one, as the first frame
//!   found it (issue 88: ror drew such a run in its own default light); the skies, atmospheres and post effects a
//!   run parents to Lighting are kept in the scene's `~Lighting` folder and parented into
//!   `Lighting` while they are there (so are the post effects it parents to the CurrentCamera: Studio
//!   draws them as it draws Lighting's). The place's own (ror's stage: `--lighting-from`'s) leave with
//!   the run's taking its own of their class out of Lighting and come back with them.
//! - The Terrain's Clouds (a Clouds in the Workspace's Terrain, the only place Roblox draws one) play on
//!   ror's `Workspace.Terrain.Clouds` as Lighting's own properties do: every write of the run, its setup's
//!   at frame 0 (the engine's clouds stand in for the place's, ror's stage). No Clouds is recorded as an instance.
//! - A Studio-only placeholder (the place's hierarchy snapshot gives it a class and a name and no values;
//!   project::materialize builds it when a script first lists its parent) is the place's own: one that
//!   draws (an effect, a part, a highlight, a sky) is never drawn, in the world or in Lighting, since the
//!   renderer's stage draws the place's look, and a folder or model is drawn only once something the run
//!   made is under it, as that appears. So a run that looks at more of the place records what one that
//!   does not records.
//! - The ScreenGuis the local player's PlayerGui shows are kept in the scene's `PlayerGui` (ror draws
//!   them over the finished image), hidden by Enabled off while they are not there.
//! - A client's players are kept as the DataModel holds them, Players in the scene's Players service `~Players`, the local
//!   player first (the viewer a client measures name tags from), then the others in the Players service's order: each with
//!   its TeamColor (a BrickColor by its number) and Neutral, its DisplayName (a `set` at the frame it appears: files keep none), its Character and Team
//!   the copies of the model and the team they name (none when they name nothing, or something that never entered the
//!   scene), and `set` actions where those name another. Under each Player, what the player list shows of it: its
//!   `leaderstats` and the stats in it (IntValue, NumberValue, StringValue, BoolValue, IntConstrainedValue and
//!   DoubleConstrainedValue), their Value followed. The Teams service's Teams are kept in the scene's Teams `~Teams`. A
//!   player, team or stat that comes later or leaves is parented into and out of its place. A server's recording keeps none.
//! - A client's core GUI switches are the boolean properties of the scene's StarterGui `~StarterGui`, one per CoreGuiType
//!   but All (StarterGui:SetCoreGuiEnabled) and `TopbarEnabled` (SetCore), `set` at each frame they change: what of
//!   Roblox's own GUI (the top bar, the player list, the health bar) a client draws over the frame.
//! - A Humanoid's Health is in the scene file as Studio saves it (Health_XML), and its Health and MaxHealth, as the name
//!   tags' and the health bar's other properties, are followed.
//! - Prints, warnings, errors go to the event log with their times; the CFrame and
//!   field of view of the camera the frame is drawn from (the CurrentCamera) when they change to the
//!   camera track.
//! - The event log's sound log (`soundVersion` 2) is what a mixer needs to play the run's sounds back flat: a row for each change
//!   of what a Sound's playback plays, as world/sound.rs makes it and when it makes it (a start, a hold, a resume, a stop, a
//!   natural end, a change in place), with the playback's voice and everything it plays from then (asset, gains, speed, where in
//!   the asset, loop and regions), read at the change; a voice per playback, across renames and moves, and one per local play.
//!   Times are on the frames' clock: a frame that ran over its length moves time() and the playheads on further than the frames,
//!   so its sample writes where each heard playhead is ([`sound_frame`]).
//! - A part's or decal's Transparency is recorded as drawn, with its LocalTransparencyModifier, in the
//!   scene file as in the playback.
//! - A FaceControls' values (the face a client poses a dynamic head's mesh with) are followed as `set` actions or
//!   tweens, the values it has when it appears among them: files keep none, so ror reads 0 for each until a set.
//!
//! Time `t` of frame `n` is `n / fps`; frame 0 is the world right after the harness started.

pub mod encode;
pub mod prepare;
pub mod run;
mod stream;

pub use stream::Streamed;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod sound_log_tests;

#[cfg(test)]
mod stream_tests;

use std::{cell::RefCell, path::Path, rc::{Rc, Weak}, sync::Arc};

use glam::Affine3A;
use rbx_dom_weak::{InstanceBuilder, Ustr, WeakDom, types as dom, types::Variant, ustr};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Serialize;
use serde_json::{Map, Value as Json, json};

use super::{
    ClassId, Engine, InstanceId, K, NameId, State,
    value::Value,
    world::{self, Emission, WorldEvent, frame},
};
use crate::dom::flags;
use encode::{cframe_json, cframe_numbers, numbers, round, to_json};

/// How a tracked property plays back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Track {
    /// A part's CFrame: a motion track
    Motion,
    /// An attachment's CFrame (a bone's Transform): where it is drawn, sampled every frame
    Attachment,
    /// Transparency as drawn (Transparency with LocalTransparencyModifier)
    Effective,
    /// Enabled of what ror switches: `enabled` actions
    Enabled,
    /// An emitter's TimeScale: `timeScale` actions
    TimeScale,
    /// What no two values of have one between them (a BrickColor, by its number): `set` actions, however often it changes
    Stepped,
    /// Anything else: `set` actions, or keyed tweens where it changes every frame
    Plain,
}

/// The visual properties per class (and what inherits it).
const VISUAL: &[(&str, &[(&str, Track)])] = {
    use Track::*;
    &[
        ("BasePart", &[("CFrame", Motion), ("Size", Plain), ("Transparency", Effective), ("LocalTransparencyModifier", Effective), ("Color", Plain), ("Material", Plain), ("MaterialVariant", Plain), ("Reflectance", Plain)]),
        ("MeshPart", &[("TextureID", Plain), ("TextureContent", Plain), ("MeshContent", Plain), ("InitialSize", Plain)]),
        ("SurfaceAppearance", &[
            ("Color", Plain), ("EmissiveStrength", Plain), ("EmissiveTint", Plain), ("ColorMapContent", Plain), ("NormalMapContent", Plain),
            ("RoughnessMapContent", Plain), ("MetalnessMapContent", Plain), ("EmissiveMaskContent", Plain),
        ]),
        ("SpecialMesh", &[("Scale", Plain), ("Offset", Plain), ("VertexColor", Plain), ("TextureId", Plain), ("TextureContent", Plain)]),
        ("Decal", &[("Transparency", Effective), ("LocalTransparencyModifier", Effective), ("Color3", Plain), ("Texture", Plain), ("TextureContent", Plain), ("ZIndex", Plain), ("UVOffset", Plain), ("UVScale", Plain)]),
        ("Texture", &[("OffsetStudsU", Plain), ("OffsetStudsV", Plain), ("StudsPerTileU", Plain), ("StudsPerTileV", Plain)]),
        ("ParticleEmitter", &[
            ("Enabled", Enabled), ("TimeScale", TimeScale), ("Rate", Plain), ("Color", Plain), ("Size", Plain), ("Transparency", Plain),
            ("LightEmission", Plain), ("LightInfluence", Plain), ("Brightness", Plain), ("Speed", Plain), ("Lifetime", Plain),
            ("Acceleration", Plain), ("Drag", Plain), ("ZOffset", Plain), ("SpreadAngle", Plain), ("Texture", Plain), ("Rotation", Plain),
            ("RotSpeed", Plain), ("Squash", Plain), ("EmissionDirection", Plain), ("Orientation", Plain), ("LockedToPart", Plain),
            ("VelocityInheritance", Plain), ("FlipbookFramerate", Plain), ("FlipbookLayout", Plain), ("FlipbookMode", Plain),
            ("Shape", Plain), ("ShapeInOut", Plain), ("ShapeStyle", Plain), ("ShapePartial", Plain),
        ]),
        ("Beam", &[
            ("Enabled", Enabled), ("Color", Plain), ("Transparency", Plain), ("Width0", Plain), ("Width1", Plain), ("CurveSize0", Plain),
            ("CurveSize1", Plain), ("Texture", Plain), ("TextureLength", Plain), ("TextureMode", Plain), ("TextureSpeed", Plain),
            ("LightEmission", Plain), ("LightInfluence", Plain), ("Brightness", Plain), ("ZOffset", Plain), ("Segments", Plain), ("FaceCamera", Plain),
        ]),
        ("Trail", &[
            ("Enabled", Enabled), ("Color", Plain), ("Transparency", Plain), ("WidthScale", Plain), ("Lifetime", Plain), ("MinLength", Plain),
            ("MaxLength", Plain), ("Texture", Plain), ("TextureLength", Plain), ("TextureMode", Plain), ("LightEmission", Plain),
            ("LightInfluence", Plain), ("Brightness", Plain), ("FaceCamera", Plain),
        ]),
        ("Light", &[("Enabled", Enabled), ("Brightness", Plain), ("Range", Plain), ("Color", Plain), ("Shadows", Plain)]),
        ("SpotLight", &[("Angle", Plain), ("Face", Plain)]),
        ("SurfaceLight", &[("Angle", Plain), ("Face", Plain)]),
        ("Highlight", &[("Enabled", Enabled), ("FillColor", Plain), ("FillTransparency", Plain), ("OutlineColor", Plain), ("OutlineTransparency", Plain), ("DepthMode", Plain)]),
        ("Humanoid", &[
            ("RigType", Plain), ("DisplayDistanceType", Plain), ("NameDisplayDistance", Plain), ("HealthDisplayDistance", Plain),
            ("HealthDisplayType", Plain), ("NameOcclusion", Plain), ("DisplayName", Plain), ("Health", Plain), ("MaxHealth", Plain),
        ]),
        // a client's players and teams (`~Players`, `~Teams`) and its players' stats
        ("Player", &[("DisplayName", Plain), ("TeamColor", Stepped), ("Neutral", Plain)]),
        ("Team", &[("TeamColor", Stepped)]),
        ("IntValue", &[("Value", Plain)]),
        ("NumberValue", &[("Value", Plain)]),
        ("StringValue", &[("Value", Plain)]),
        ("BoolValue", &[("Value", Plain)]),
        ("IntConstrainedValue", &[("Value", Plain)]),
        ("DoubleConstrainedValue", &[("Value", Plain)]),
        ("Attachment", &[("CFrame", Attachment)]),
        ("Bone", &[("Transform", Attachment)]),
        // a dynamic head's face (a client poses the head's mesh from it: E18); files keep none of it
        ("FaceControls", &[
            ("ChinRaiserUpperLip", Plain), ("ChinRaiser", Plain), ("FlatPucker", Plain), ("Funneler", Plain), ("LowerLipSuck", Plain),
            ("LipPresser", Plain), ("LipsTogether", Plain), ("MouthLeft", Plain), ("MouthRight", Plain), ("Pucker", Plain), ("UpperLipSuck", Plain),
            ("LeftCheekPuff", Plain), ("LeftDimpler", Plain), ("LeftLipCornerDown", Plain), ("LeftLowerLipDepressor", Plain),
            ("LeftLipCornerPuller", Plain), ("LeftLipStretcher", Plain), ("LeftUpperLipRaiser", Plain), ("RightCheekPuff", Plain),
            ("RightDimpler", Plain), ("RightLipCornerDown", Plain), ("RightLowerLipDepressor", Plain), ("RightLipCornerPuller", Plain),
            ("RightLipStretcher", Plain), ("RightUpperLipRaiser", Plain), ("JawDrop", Plain), ("JawLeft", Plain), ("JawRight", Plain),
            ("Corrugator", Plain), ("LeftBrowLowerer", Plain), ("LeftOuterBrowRaiser", Plain), ("LeftNoseWrinkler", Plain),
            ("LeftInnerBrowRaiser", Plain), ("RightBrowLowerer", Plain), ("RightOuterBrowRaiser", Plain), ("RightInnerBrowRaiser", Plain),
            ("RightNoseWrinkler", Plain), ("EyesLookDown", Plain), ("EyesLookLeft", Plain), ("EyesLookUp", Plain), ("EyesLookRight", Plain),
            ("LeftCheekRaiser", Plain), ("LeftEyeUpperLidRaiser", Plain), ("LeftEyeClosed", Plain), ("RightCheekRaiser", Plain),
            ("RightEyeUpperLidRaiser", Plain), ("RightEyeClosed", Plain), ("TongueDown", Plain), ("TongueOut", Plain), ("TongueUp", Plain),
        ]),
        ("Fire", &[("Enabled", Enabled), ("Size", Plain), ("Heat", Plain), ("Color", Plain), ("SecondaryColor", Plain), ("TimeScale", TimeScale)]),
        ("Smoke", &[("Enabled", Enabled), ("Size", Plain), ("Opacity", Plain), ("RiseVelocity", Plain), ("Color", Plain), ("TimeScale", TimeScale)]),
        ("Sparkles", &[("Enabled", Enabled), ("SparkleColor", Plain), ("TimeScale", TimeScale)]),
        // GUIs drawing on the world (ground decals and telegraphs on a part's face, billboards)
        ("LayerCollector", &[("Enabled", Plain), ("ZIndexBehavior", Plain)]),
        // GUIs drawing on the screen, over the finished image
        ("ScreenGui", &[("DisplayOrder", Plain), ("IgnoreGuiInset", Plain), ("ScreenInsets", Plain)]),
        ("SurfaceGuiBase", &[("Face", Plain)]),
        ("SurfaceGui", &[("Brightness", Plain), ("ZOffset", Plain), ("LightInfluence", Plain), ("AlwaysOnTop", Plain), ("PixelsPerStud", Plain), ("CanvasSize", Plain), ("SizingMode", Plain)]),
        ("BillboardGui", &[("Brightness", Plain), ("LightInfluence", Plain), ("AlwaysOnTop", Plain), ("Size", Plain), ("StudsOffset", Plain), ("StudsOffsetWorldSpace", Plain), ("ExtentsOffset", Plain)]),
        ("GuiObject", &[
            ("Visible", Plain), ("Size", Plain), ("Position", Plain), ("AnchorPoint", Plain), ("Rotation", Plain),
            ("BackgroundTransparency", Plain), ("BackgroundColor3", Plain), ("ZIndex", Plain), ("ClipsDescendants", Plain),
        ]),
        ("ImageLabel", &[("Image", Plain), ("ImageColor3", Plain), ("ImageTransparency", Plain), ("ImageRectOffset", Plain), ("ImageRectSize", Plain), ("ScaleType", Plain), ("SliceCenter", Plain), ("SliceScale", Plain), ("TileSize", Plain)]),
        ("ImageButton", &[("Image", Plain), ("ImageColor3", Plain), ("ImageTransparency", Plain), ("ImageRectOffset", Plain), ("ImageRectSize", Plain), ("ScaleType", Plain), ("SliceCenter", Plain), ("SliceScale", Plain), ("TileSize", Plain)]),
        ("TextLabel", &[
            ("Text", Plain), ("TextColor3", Plain), ("TextTransparency", Plain), ("TextSize", Plain), ("TextStrokeColor3", Plain), ("TextStrokeTransparency", Plain),
            ("MaxVisibleGraphemes", Plain),
        ]),
        ("UIStroke", &[("Enabled", Plain), ("Color", Plain), ("Transparency", Plain), ("Thickness", Plain)]),
        ("UIShadow", &[("Color", Plain), ("Transparency", Plain)]),
        ("UIGradient", &[("Enabled", Plain), ("Color", Plain), ("Transparency", Plain), ("Rotation", Plain), ("Offset", Plain)]),
        ("UIScale", &[("Scale", Plain)]),
        ("ViewportFrame", &[("ImageTransparency", Plain), ("ImageColor3", Plain), ("Ambient", Plain), ("LightColor", Plain), ("LightDirection", Plain)]),
        ("Lighting", &[
            ("ExposureCompensation", Plain), ("Brightness", Plain), ("Ambient", Plain), ("OutdoorAmbient", Plain), ("ClockTime", Plain),
            ("FogColor", Plain), ("FogStart", Plain), ("FogEnd", Plain), ("ColorShift_Top", Plain), ("ColorShift_Bottom", Plain),
            ("EnvironmentDiffuseScale", Plain), ("EnvironmentSpecularScale", Plain), ("GeographicLatitude", Plain), ("GlobalShadows", Plain),
            ("ShadowSoftness", Plain),
        ]),
        ("PostEffect", &[("Enabled", Plain)]),
        ("ColorCorrectionEffect", &[("Brightness", Plain), ("Contrast", Plain), ("Saturation", Plain), ("TintColor", Plain)]),
        ("BloomEffect", &[("Intensity", Plain), ("Size", Plain), ("Threshold", Plain)]),
        ("BlurEffect", &[("Size", Plain)]),
        ("SunRaysEffect", &[("Intensity", Plain), ("Spread", Plain)]),
        ("DepthOfFieldEffect", &[("FarIntensity", Plain), ("FocusDistance", Plain), ("InFocusRadius", Plain), ("NearIntensity", Plain)]),
        ("Atmosphere", &[("Density", Plain), ("Offset", Plain), ("Color", Plain), ("Decay", Plain), ("Glare", Plain), ("Haze", Plain)]),
        ("Clouds", &[("Color", Plain), ("Cover", Plain), ("Density", Plain), ("Enabled", Plain)]),
    ]
};

/// What ror switches on and off (its `switchable` classes).
const SWITCHABLE: &[&str] = &["ParticleEmitter", "Trail", "Beam", "PointLight", "SpotLight", "SurfaceLight", "Highlight", "Fire", "Smoke", "Sparkles"];
/// What `Clear()` and a hide empty.
const CLEARABLE: &[&str] = &["ParticleEmitter", "Trail"];
/// What a child of Lighting adds to the look.
const LIGHTING_CHILDREN: &[&str] = &["Sky", "Atmosphere", "ColorCorrectionEffect", "BloomEffect", "BlurEffect", "SunRaysEffect", "DepthOfFieldEffect", "ColorGradingEffect"];
/// What draws nothing itself but changes how its parent draws (a part's shape, a GUI's corners or layout, a
/// character's clothing, a model's Humanoid), with no property that hides it: out of the world while it is gone.
const MODIFIERS: &[&str] = &["DataModelMesh", "UIComponent", "CharacterAppearance", "Humanoid"];
/// Never recorded, with everything under them: code, sounds, values and the like draw nothing (and
/// the Terrain's Clouds play on [`CLOUDS`]).
const SKIPPED: &[&str] = &[
    "LuaSourceContainer", "Sound", "ValueBase", "BindableEvent", "BindableFunction", "RemoteEvent", "UnreliableRemoteEvent",
    "RemoteFunction", "Animation", "AnimationController", "Animator", "Configuration", "SoundEffect", "SoundGroup",
    "Terrain", "Camera", "Clouds",
];
/// Recorded without anything under them. A Humanoid makes its model a character: Studio dresses the
/// limbs of its RigType in the model's BodyColors, Shirt, Pants and ShirtGraphic, and shows its name
/// over the Head unless its DisplayDistanceType is None (Roblox's documentation), so the renderer reads
/// both. What it holds (its Animator, HumanoidDescription and scale values) draws nothing.
const CLOSED: &[&str] = &["Humanoid"];

/// How the world's walk takes an instance of a class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Walk {
    /// Not recorded, nor anything under it ([`SKIPPED`])
    Skip,
    /// Recorded, but nothing under it ([`CLOSED`])
    Closed,
    /// Recorded, and what is under it walked
    Open,
}
/// The scene folder holding what the run parented to Lighting.
const LIGHTING_FOLDER: &str = "~Lighting";
/// The scene's Lighting, which states the run's Lighting as it started when nothing of a place stands for it
/// ([`unplaced_lighting`]): a Lighting service at the root, as a place file holds one, which ror reads as the light its stage
/// draws in and which the playback's `Lighting` path names.
const LIGHTING: &str = "Lighting";
/// The playback's target for the Terrain's Clouds: their path in a place, where ror keeps the clouds it
/// draws (its stage's).
const CLOUDS: &str = "Workspace.Terrain.Clouds";
/// The scene's PlayerGui, holding the ScreenGuis the local player's PlayerGui shows (ror draws them on
/// the screen; their paths read as Roblox names them).
const PLAYER_GUI: &str = "PlayerGui";
/// The scene's Players service, holding a client's players (the local player first: [`Inner::players`]); the playback's target
/// for a player's Character, Team and DisplayName is `~Players.<name>`.
const PLAYERS: &str = "~Players";
/// The scene's Teams service, holding the Teams service's Teams (what a player's Team names).
const TEAMS: &str = "~Teams";
/// The scene's StarterGui, holding a client's core GUI switches as boolean properties ([`Inner::core_gui`]).
const STARTER_GUI: &str = "~StarterGui";
/// What of a player's `leaderstats` (its first child of that name, whatever its class) the player list shows: its children of
/// these classes, neither ObjectValue, Color3Value, Vector3Value, CFrameValue, BrickColorValue, RayValue nor anything inside a
/// child (measured in 0.747 clients running their core scripts, two sessions alike; a stat keeps the name it had when it came,
/// as the list does).
const STATS: &[&str] = &["IntValue", "NumberValue", "StringValue", "BoolValue", "IntConstrainedValue", "DoubleConstrainedValue"];
/// A player's references the recorder follows itself at each sample ([`PlayerTrack`]), as they may name what enters the
/// scene later
const PLAYER_REFS: [&str; 2] = ["Character", "Team"];

/// How an instance is hidden and shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Visibility {
    /// Transparency 1 (parts, decals and textures)
    Transparency,
    /// `enabled` off (and particles / trail segments cleared)
    Switch { clear: bool },
    /// Enabled false (LayerCollectors, UIStroke, UIGradient)
    Enabled,
    /// Visible false (GuiObjects)
    Visible,
    /// Parented out of Lighting (skies, atmospheres, post effects)
    Lighting,
    /// Parented out of the world (SurfaceAppearances: a part shows the one it holds; meshes, UI
    /// components, character appearances and Humanoids: [`MODIFIERS`]; Glass parts, which still draw at
    /// Transparency 1: [`is_glass`])
    Detach,
    /// Never hidden: draws nothing and changes nothing its descendants do not hide themselves
    /// (folders, models, attachments, joints...)
    None,
}

struct Record {
    id: InstanceId,
    class: ClassId,
    class_name: String,
    /// The copy's name in the scene (unique among its siblings)
    name: String,
    path: String,
    parent: Option<usize>,
    appear: u32,
    visibility: Visibility,
    /// The copy as it appeared: (property, value) as rbx-dom stores them, references separately
    properties: Vec<(Ustr, Variant)>,
    references: Vec<(Ustr, InstanceId)>,
    /// Encoded values: as in the file, and as last recorded
    file: FxHashMap<NameId, Json>,
    last: FxHashMap<NameId, Json>,
    /// Changes per property: how it plays back, (frame, encoded value)
    changes: Vec<(NameId, Track, Vec<(u32, Json)>)>,
    /// (frame, count, where it emitted from at the call)
    emits: Vec<(u32, f64, Option<Emission>)>,
    clears: Vec<u32>,
    /// Its instance references the file holds (a beam's attachments, a model's PrimaryPart, a GUI's
    /// Adornee), as last recorded, and their changes after it appeared: (frame, property, the instance
    /// it then names), set actions naming that instance's path or none
    refs: Vec<(NameId, Option<InstanceId>)>,
    ref_changes: Vec<(u32, NameId, Option<InstanceId>)>,
    /// World CFrame at appearance (parts, attachments) and over time
    rest: Option<Affine3A>,
    motion: Vec<(u32, Affine3A)>,
    /// The frame physics first moved it from (world::gravity): its LockedToPart particles stay behind;
    /// not written when something else moved it too after that (a script's moves carry them)
    physics_from: Option<u32>,
    physics_steered: bool,
    /// Where it was moved inside the world: (frame, new parent record; None for Lighting's folder)
    parents: Vec<(u32, Option<usize>, String)>,
    /// The parent instance it last had, and that parent's path (where a detached copy comes back to)
    parent_id: Option<InstanceId>,
    home: String,
    /// A child of Lighting (kept in ~Lighting, parented into Lighting while there)
    lighting_child: bool,
    /// A ScreenGui of the PlayerGui (kept in the scene's PlayerGui)
    screen: bool,
    /// An Attachment or Bone: placed by its parent's motion, never given a still track
    attachment: bool,
    /// Kept under one of the scene's own services ([`PLAYERS`], [`TEAMS`]): a player, a team or a player's stat, which leaves by
    /// being parented out
    holder: Option<&'static str>,
}

/// A kept player ([`Inner::players`]): its record and, from the sample it appeared on, the records of what its [`PLAYER_REFS`] name
/// (none when nothing the scene holds) at each frame one changes.
struct PlayerTrack {
    record: usize,
    refs: [Vec<(u32, Option<usize>)>; 2],
}

/// The sound log's version (events.json `soundVersion`): 2, a row per change of what a mixer plays ([`SoundRow`]); a sidecar
/// without it holds version 1's plays and stops.
const SOUND_VERSION: u32 = 2;

/// Sentinel index for optional side-table entries on [`SoundRow`] (`playback_region`, `loop_region`, `place`).
const NO_INDEX: u32 = u32::MAX;

/// A sound-log row's `event` kind (1 byte instead of a 16-byte `&str` slice).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum SoundEvent {
    Play,
    Resume,
    Pause,
    Stop,
    End,
    Set,
}

impl SoundEvent {
    #[inline]
    fn as_str(self) -> &'static str {
        match self {
            SoundEvent::Play => "play",
            SoundEvent::Resume => "resume",
            SoundEvent::Pause => "pause",
            SoundEvent::Stop => "stop",
            SoundEvent::End => "end",
            SoundEvent::Set => "set",
        }
    }
}

/// Interned string table for sound log display paths and `soundId`s: keeps `SoundRow` free of per-row heap allocations
/// and lets the JSON writer pre-escape each unique string once.
struct SoundStrings {
    list: Vec<String>,
    by_text: FxHashMap<String, u32>,
}

impl Default for SoundStrings {
    fn default() -> Self {
        let mut by_text = FxHashMap::default();
        by_text.insert(String::new(), 0);
        SoundStrings { list: vec![String::new()], by_text }
    }
}

impl SoundStrings {
    #[inline]
    fn get(&self, id: u32) -> &str {
        &self.list[id as usize]
    }

    fn intern(&mut self, text: &str) -> u32 {
        if text.is_empty() {
            return 0;
        }
        if let Some(&id) = self.by_text.get(text) {
            return id;
        }
        let id = self.list.len() as u32;
        let owned = text.to_string();
        self.list.push(owned.clone());
        self.by_text.insert(owned, id);
        id
    }

    fn intern_owned(&mut self, text: String) -> u32 {
        if text.is_empty() {
            return 0;
        }
        if let Some(&id) = self.by_text.get(text.as_str()) {
            return id;
        }
        let id = self.list.len() as u32;
        self.list.push(text.clone());
        self.by_text.insert(text, id);
        id
    }
}

/// One row of events.json's sound log: a change of one voice (a playback a mixer plays on its own), with everything it plays from
/// then, as it was at the change (world/sound.rs [`world::sound::Heard`]). Field order is the file's.
/// Variable-length strings, optional regions and spatial place data live in side tables on [`Inner`] indexed by `u32`,
/// so appending a row does zero heap allocations.
#[derive(Clone, Copy)]
struct SoundRow {
    /// Seconds on the recording's timeline (the frames' virtual clock) when the change happened
    time: f64,
    volume: f64,
    group_volume: f64,
    speed: f64,
    position: f64,
    /// The frame whose sample took it: the first drawn with it
    frame: u32,
    voice: u32,
    /// The Sound's full name at the change (`Inner::sound_strings` index)
    sound: u32,
    /// `soundId` (`Inner::sound_strings` index)
    sound_id: u32,
    /// `Inner::sound_regions` index, or [`NO_INDEX`]
    playback_region: u32,
    /// `Inner::sound_regions` index, or [`NO_INDEX`]
    loop_region: u32,
    /// `Inner::sound_places` index, or [`NO_INDEX`] on rows of a voice never heard from a part or an attachment
    place: u32,
    /// `Inner::sound_graph` index ([`GraphExtra`]), or [`NO_INDEX`] on every row but those of an AudioPlayer's voice with `ears` or
    /// `effects`
    graph: u32,
    event: SoundEvent,
    local: bool,
    looped: bool,
}

/// What a spatial voice's emitter is: `None` (`"emitter":null`, flat now), a `BasePart`, or an `Attachment`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
enum EmitterKind {
    None = 0,
    BasePart = 1,
    Attachment = 2,
}

impl EmitterKind {
    #[inline]
    const fn as_str(self) -> &'static str {
        match self {
            EmitterKind::None => "",
            EmitterKind::BasePart => "BasePart",
            EmitterKind::Attachment => "Attachment",
        }
    }
}

/// A spatial voice's roll-off and SoundService settings, interned in `Inner::sound_roll_offs`.
#[derive(Clone, Copy, Debug)]
struct RollOff {
    mode: &'static str,
    min: f64,
    max: f64,
    scale: f64,
    doppler: f64,
    factor: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RollOffKey {
    mode: &'static str,
    min: u64,
    max: u64,
    scale: u64,
    doppler: u64,
    factor: u64,
}

impl RollOff {
    #[inline]
    fn key(self) -> RollOffKey {
        RollOffKey {
            mode: self.mode,
            min: self.min.to_bits(),
            max: self.max.to_bits(),
            scale: self.scale.to_bits(),
            doppler: self.doppler.to_bits(),
            factor: self.factor.to_bits(),
        }
    }
}

/// A spatial voice's row's `emitter` (`kind == EmitterKind::None`: `null`, flat now) and, with an emitter, its
/// interned `roll_off` index (`Inner::sound_roll_offs`). Kept compact (40 bytes) for moving voices.
#[derive(Clone, Copy)]
struct RowPlace {
    position: [f64; 3],
    /// The parent's full name (`Inner::sound_strings` index); unused when `kind == EmitterKind::None`.
    path: u32,
    /// `Inner::sound_roll_offs` index, or [`NO_INDEX`] when `kind == EmitterKind::None`.
    roll_off: u32,
    kind: EmitterKind,
}

/// What an AudioPlayer's voice row carries beside a Sound's ([`graph_frame`]): `ears` (a spatial voice's share of the source in each
/// ear) and `effects` (the classes on its paths a mixer does not play, comma-joined: `Inner::sound_strings` index, 0 for none).
#[derive(Clone, Copy, PartialEq)]
struct GraphExtra {
    ears: Option<[f64; 2]>,
    effects: u32,
}

/// What an open AudioPlayer voice's last row said ([`graph_frame`]): a change of any of it writes a `set`.
#[derive(Clone, Copy, PartialEq)]
struct GraphLast {
    volume: f64,
    group_volume: f64,
    speed: f64,
    looped: bool,
    playback_region: Option<[f64; 2]>,
    loop_region: Option<[f64; 2]>,
    sound: u32,
    sound_id: u32,
    extra: GraphExtra,
}

/// An AudioPlayer's open voice: its flat part, or its part heard through emitters and listeners (`spatial`), from its first row
/// until it stops or ends ([`graph_frame`]).
struct GraphOpen {
    player: InstanceId,
    spatial: bool,
    voice: u32,
    /// services/audio.rs Player::epoch at its last row: another means the playhead jumped
    epoch: u32,
    last: GraphLast,
    /// Where its last row put the playhead, and when (a closing row carries where it played to)
    position: f64,
    time: f64,
    /// Where it ends unless looped ([`crate::services::audio::GraphVoice::until`]): an `end` row's playhead
    until: f64,
}

/// An AudioPlayer's strings in the log ([`graph_frame`]): its full name and asset as interned, kept while the DOM's names and
/// structure (`stamp`) and its asset stay what they were, so a sample does not build them again.
struct GraphNames {
    stamp: (u64, u32),
    asset: Box<[u8]>,
    sound: u32,
    sound_id: u32,
}

#[cfg(test)]
struct SoundRowSer<'a>(&'a SoundRow, &'a Inner);

#[cfg(test)]
struct EmitterSer<'a> {
    kind: &'static str,
    path: &'a str,
    position: [f64; 3],
}

#[cfg(test)]
impl Serialize for EmitterSer<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("Emitter", 3)?;
        s.serialize_field("kind", self.kind)?;
        s.serialize_field("path", self.path)?;
        s.serialize_field("position", &self.position)?;
        s.end()
    }
}

#[cfg(test)]
impl Serialize for SoundRowSer<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let (r, inner) = (self.0, self.1);
        let place = (r.place != NO_INDEX).then(|| &inner.sound_places[r.place as usize]);
        let placed = place.map_or(0, |place| if place.roll_off != NO_INDEX { 7 } else { 1 });
        let graphed = if r.graph == NO_INDEX { 0 } else { 2 };
        let mut row = serializer.serialize_struct("SoundRow", 14 + placed + graphed)?;
        row.serialize_field("time", &r.time)?;
        row.serialize_field("frame", &r.frame)?;
        row.serialize_field("event", r.event.as_str())?;
        row.serialize_field("voice", &r.voice)?;
        row.serialize_field("local", &r.local)?;
        row.serialize_field("sound", inner.sound_strings.get(r.sound))?;
        row.serialize_field("soundId", inner.sound_strings.get(r.sound_id))?;
        row.serialize_field("volume", &r.volume)?;
        row.serialize_field("groupVolume", &r.group_volume)?;
        row.serialize_field("playbackSpeed", &r.speed)?;
        row.serialize_field("timePosition", &r.position)?;
        row.serialize_field("looped", &r.looped)?;
        let region = |idx: u32| (idx != NO_INDEX).then(|| inner.sound_regions[idx as usize]);
        row.serialize_field("playbackRegion", &region(r.playback_region))?;
        row.serialize_field("loopRegion", &region(r.loop_region))?;
        if let Some(place) = place {
            let emitter = (place.kind != EmitterKind::None).then(|| EmitterSer {
                kind: place.kind.as_str(),
                path: inner.sound_strings.get(place.path),
                position: place.position,
            });
            row.serialize_field("emitter", &emitter)?;
            if place.roll_off != NO_INDEX {
                let ro = inner.sound_roll_offs[place.roll_off as usize];
                row.serialize_field("rollOffMode", ro.mode)?;
                row.serialize_field("rollOffMinDistance", &ro.min)?;
                row.serialize_field("rollOffMaxDistance", &ro.max)?;
                row.serialize_field("rollOffScale", &ro.scale)?;
                row.serialize_field("dopplerScale", &ro.doppler)?;
                row.serialize_field("distanceFactor", &ro.factor)?;
            }
        }
        if r.graph != NO_INDEX {
            let extra = inner.sound_graph[r.graph as usize];
            if let Some(ears) = extra.ears {
                row.serialize_field("ears", &ears)?;
            }
            if extra.effects != 0 {
                let effects: Vec<&str> = inner.sound_strings.get(extra.effects).split(',').collect();
                row.serialize_field("effects", &effects)?;
            }
        }
        row.end()
    }
}

/// Where a reader that started a voice from `row` has its playhead at `now` (ror's crates/ror/src/audio.rs `Voice`): the row's
/// position held to the played part's start, on by the time since the row times its playbackSpeed, gone round the looped part
/// (`length`: the asset's, once loaded). What a row that only places the voice anew carries ([`Inner::moved`]).
fn advanced(row: &SoundRow, regions: &[[f64; 2]], now: f64, length: Option<f64>) -> f64 {
    let length = length.unwrap_or(f64::INFINITY);
    let playback_region = (row.playback_region != NO_INDEX).then(|| regions[row.playback_region as usize]);
    let loop_region = (row.loop_region != NO_INDEX).then(|| regions[row.loop_region as usize]);
    let (start, end) = match playback_region {
        Some([min, max]) if max > min => (min.max(0.0).min(length), max.min(length)),
        _ => (0.0, length),
    };
    let (loop_start, loop_end) = match loop_region {
        Some([min, max]) if max > min && max.min(end) > min.max(start) => (min.max(start), max.min(end)),
        _ => (start, end),
    };
    let at = row.position.max(start) + (now - row.time) * row.speed;
    if row.looped && loop_end > loop_start && loop_end.is_finite() && at >= loop_end { loop_start + (at - loop_end) % (loop_end - loop_start) } else { at }
}

/// Where a Sound is heard from and how it rolls off, as a 0.747 client hears it (measured 2026-11-30: docs/engine.md "Sounds"): a
/// Sound whose parent is a BasePart is heard at the part's position (its centre, whatever its size), one in an Attachment at the
/// attachment's world position, anything else flat. Rounded as the rows are, so a part that keeps still writes nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Spot {
    kind: EmitterKind,
    parent: InstanceId,
    position: [f64; 3],
    mode: &'static str,
    min: f64,
    max: f64,
    scale: f64,
    /// SoundService's DopplerScale and DistanceFactor (the pitch a client gives a moving voice: docs/cli.md)
    doppler: f64,
    factor: f64,
}

/// A Sound's open voice: from the first start heard until its stop or end ([`Inner::hear`]).
struct Voice {
    id: u32,
    /// Whether its playhead moves (a held one waits for a resume)
    heard: bool,
    /// The SoundGroup gain its last row had (a group's change writes a row where it differs)
    group_volume: f64,
    /// Where its last row put it: None while it never was heard from a part or an attachment (its rows carry no emitter),
    /// `Some(None)` flat since
    placed: Option<Option<Spot>>,
    /// Its last row ([`Inner::sound_log`]): a row that only moves it plays on from there ([`Inner::moved`])
    last_row: usize,
    /// Cached `dom.full_name` (`Inner::sound_strings` index) and `(structure_version, name_version)` stamp
    sound_name: u32,
    sound_name_stamp: (u64, u32),
    /// Cached `soundId` (`Inner::sound_strings` index)
    sound_id: u32,
    /// Cached emitter parent `dom.full_name` (`Inner::sound_strings` index) for `(parent, structure_version, name_version)`
    emitter_parent: Option<InstanceId>,
    emitter_path: u32,
    emitter_path_stamp: (u64, u32),
    /// Cached Sound roll-off `(mode, min, max)` valid while `roll_off_version == Inner::roll_off_version`
    roll_off_version: u64,
    roll_off: (&'static str, f64, f64),
    /// Cached `Inner::sound_roll_offs` index matching `placed`'s roll-off + SoundService settings, or [`NO_INDEX`]
    roll_off_idx: u32,
    /// Cached BasePart parent `dom.at(parent).version` when `placed == Some(Some(spot))` and `spot.kind == EmitterKind::BasePart`
    parent_version: u32,
    parent_version_valid: bool,
    /// Cached loaded asset length for this open voice (avoids `state.sounds.kept` lookup per moving frame)
    asset_length: Option<f64>,
}

/// A copy (a local play, PlayOnRemove's) playing in a SoundGroup ([`world::sound::copy_group`]): a client's copy follows that
/// group's gain until it ends or the group leaves the DataModel, so a change of that gain writes the copy a `set`
/// ([`Inner::regroup_copies`]).
#[derive(Clone, Copy)]
struct GroupedCopy {
    group: InstanceId,
    /// Its last row (its play, then each `set`), which a `set` repeats
    row: usize,
    /// When it started (the recording's timeline), from where in the asset and at what speed, and when its played part ends
    start: f64,
    from: f64,
    speed: f64,
    end: f64,
}

/// What a recording reads to place its voices ([`Inner::spot`]), interned once.
struct SpotNames {
    part: ClassId,
    attachment: ClassId,
    cframe: NameId,
    fov: Option<NameId>,
    mode: NameId,
    min: NameId,
    max: NameId,
    scale: NameId,
    doppler: NameId,
    factor: NameId,
    sound_service: ClassId,
}

impl SpotNames {
    fn of(reflection: &crate::Reflection) -> Option<SpotNames> {
        Some(SpotNames {
            part: reflection.class_id("BasePart")?,
            attachment: reflection.class_id("Attachment")?,
            cframe: reflection.name_id("CFrame")?,
            fov: reflection.name_id("FieldOfView"),
            mode: reflection.name_id("RollOffMode")?,
            min: reflection.name_id("RollOffMinDistance")?,
            max: reflection.name_id("RollOffMaxDistance")?,
            scale: reflection.name_id("RolloffScale")?,
            doppler: reflection.name_id("DopplerScale")?,
            factor: reflection.name_id("DistanceFactor")?,
            sound_service: reflection.class_id("SoundService")?,
        })
    }
}

#[derive(Default)]
struct SiblingNames {
    used: FxHashSet<String>,
    /// Next suffix to try for a base name that has already collided (starts at 2)
    next: FxHashMap<String, usize>,
}

struct SerializedProp {
    dom_name: Ustr,
    stored: NameId,
    sibling: Option<NameId>,
    data_type: &'static rbx_reflection::DataType<'static>,
    is_ref: bool,
}

struct ExtraProp {
    dom_name: Ustr,
    name: NameId,
    sibling: Option<NameId>,
    engine_type: crate::reflection::EngineType,
}

struct TrackedProp {
    name: NameId,
    track: Track,
    sibling: Option<NameId>,
    is_content_id: bool,
    file_key: NameId,
}

struct SnapshotPlan {
    serialized: Vec<SerializedProp>,
    extra: Vec<ExtraProp>,
    known_attrs: bool,
    visibility: Visibility,
    is_part: bool,
    is_attachment: bool,
    is_bone: bool,
    is_viewport: bool,
    is_explosion: bool,
    tracked: Vec<TrackedProp>,
}

type TrackedList = Arc<[(NameId, Track, Option<NameId>)]>;

#[derive(Default)]
struct Inner {
    /// The copies of the recorded instances' pseudo-instances (styles::pseudo), by instance: (class, record, shown)
    pseudo: FxHashMap<InstanceId, Vec<(ClassId, usize, bool)>>,
    /// Instances whose pseudo-instances the style pass changed since the last sample
    pseudo_dirty: FxHashSet<InstanceId>,
    frame: u32,
    fps: f64,
    /// The moments of frames 1.. when they are not every 1 / fps (`--frame-times`)
    times: Option<Vec<f64>>,
    records: Vec<Record>,
    by_id: FxHashMap<InstanceId, usize>,
    /// Per record: in the world at the last walk (what was drawn then)
    present: Vec<bool>,
    /// The records in the world at the last walk, in walk order
    present_list: Vec<usize>,
    /// Per record: the last walk that found it in the world ([`Inner::walks`])
    seen: Vec<u32>,
    walks: u32,
    /// The last walk's entries and list, kept for their buffers
    walk_buffer: Vec<Listed>,
    listed_buffer: Vec<InstanceId>,
    /// The subtrees of the Workspace the walks keep while their shape stays as it was, by root ([`Segment`])
    segments: FxHashMap<InstanceId, Segment>,
    /// The drawn camera at the last walk (None before the first): a walk after it changed keeps no segment
    segment_camera: Option<Option<InstanceId>>,
    /// Every walk lists the whole world, keeping no segment (a test's reference), and how many walks kept one (tests)
    #[cfg(test)]
    whole_walks: bool,
    #[cfg(test)]
    kept_walks: u32,
    /// Per slot, the walk that listed the instance in it before the PlayerGui's adorned GUIs were looked at (its generation and
    /// the walk's number: [`walk_world`]), kept for its buffer
    drawn_stamps: Vec<u64>,
    /// Property writes since the last sample, in order (deduplicated)
    dirty: Vec<(InstanceId, NameId)>,
    dirty_set: FxHashSet<(InstanceId, NameId)>,
    emits: Vec<(InstanceId, f64, Option<Emission>)>,
    clears: Vec<InstanceId>,
    /// The sound log, in the order its changes happened; rows from `sound_framed` on have no frame yet (the next sample's)
    sound_log: Vec<SoundRow>,
    sound_framed: usize,
    /// Side tables for [`SoundRow`]: interned paths/`soundId`s, optional regions, spatial place entries, and interned roll-off settings
    sound_strings: SoundStrings,
    sound_regions: Vec<[f64; 2]>,
    sound_places: Vec<RowPlace>,
    sound_roll_offs: Vec<RollOff>,
    sound_roll_off_map: FxHashMap<RollOffKey, u32>,
    /// Bumped whenever any Sound's `RollOffMode`, `RollOffMinDistance`, or `RollOffMaxDistance` changes
    roll_off_version: u64,
    /// The open voices, by Sound, and the last voice number given
    voices: FxHashMap<InstanceId, Voice>,
    /// The open voices of AudioPlayers heard through the audio graph, in the order they opened ([`graph_frame`]), and their rows'
    /// `ears` / `effects` ([`GraphExtra`])
    graph_open: Vec<GraphOpen>,
    sound_graph: Vec<GraphExtra>,
    /// Each heard AudioPlayer's strings ([`GraphNames`])
    graph_names: FxHashMap<InstanceId, GraphNames>,
    /// Open voices whose `placed` is `Some(Some(_))` (lets `place_voices` return in O(1) for flat recordings)
    placed_voices: usize,
    /// The copies playing in a SoundGroup, in voice order ([`GroupedCopy`])
    grouped_copies: Vec<GroupedCopy>,
    /// Reusable buffer for `place_voices` so per-frame sampling allocates nothing
    place_scratch: Vec<(u32, InstanceId)>,
    last_voice: u32,
    /// How far time() was ahead of the frames at the last sample: a frame that ran over its length moves every voice's playhead
    /// on by what it added ([`sound_frame`])
    game_ahead: f64,
    /// The first sample seeded the voices already heard then (a playback started before the recorder could hear it)
    sounds_seeded: bool,
    /// The Sound class, SoundGroup class, and the Volume name
    sound_class: Option<ClassId>,
    sound_group: Option<ClassId>,
    volume: Option<NameId>,
    /// What places a voice ([`Inner::spot`]); None where the reflection lacks it
    spot_names: Option<SpotNames>,
    /// The game, and its SoundService once found (a spatial voice reads its RolloffScale / DopplerScale / DistanceFactor)
    game: Option<InstanceId>,
    sound_service: Option<InstanceId>,
    /// Cached `(service_id, instance_version, (scale, doppler, factor))` for SoundService's rounded spatial settings
    sound_service_cache: Option<(InstanceId, u32, (f64, f64, f64))>,
    /// Sounds with an open voice that moved in the hierarchy since the last sample: a flat one may now be heard from a part
    reparented: Vec<InstanceId>,
    /// A voice has been heard from a part or an attachment: the listener is followed from then on ([`listen`])
    spatial: bool,
    /// events.json's `listener`: where the recorded world hears from, at the first spatial voice and at each change after
    listener: Vec<(f64, [f64; 12])>,
    /// Last listener CFrame pushed/seen (bit-exact match skips `cframe_numbers` and 12 `round`s when the listener keeps still)
    last_listener_cframe: Option<Affine3A>,
    /// Attachment records sampled every frame
    sampled: FxHashSet<usize>,
    camera: Vec<(u32, Affine3A, f64)>,
    /// Lighting's own properties (target "Lighting")
    lighting: Option<Record>,
    /// The Terrain's Clouds' properties (target [`CLOUDS`]) and what finds those clouds
    clouds: Option<Record>,
    terrain_clouds: Option<TerrainClouds>,
    warnings: Vec<String>,
    unsupported: FxHashSet<String>,
    /// Sibling names already used in the scene, by parent record (None: the file's roots)
    names: FxHashMap<Option<usize>, SiblingNames>,
    /// Precomputed per-class snapshot & tracking plans
    plans: FxHashMap<ClassId, Arc<SnapshotPlan>>,
    /// Tracked properties cached per class: `(name, track, content_sibling)`.
    tracked: FxHashMap<ClassId, TrackedList>,
    /// The instance references the scene file holds, per class
    reference_names: FxHashMap<ClassId, Arc<[NameId]>>,
    /// Property names by id, for the playback
    property_names: FxHashMap<NameId, String>,
    /// Lighting's children before the run (the place's own sky and effects: the renderer's stage
    /// brings its own; and a place's Studio-only ones hold no real values)
    ignored: FxHashSet<InstanceId>,
    /// Lighting, as the run started
    lighting_id: Option<InstanceId>,
    /// Nothing of a place stands for the run's Lighting ([`unplaced_lighting`]): the scene states it ([`LIGHTING`])
    states_lighting: bool,
    /// The run's Lighting as the first sample found it, the scene's root [`LIGHTING`] when the recording states it
    starting_lighting: Option<Vec<(Ustr, Variant)>>,
    /// Moves out of and into Lighting since the last sample: (instance, class, into Lighting)
    lighting_moves: Vec<(InstanceId, ClassId, bool)>,
    /// The place's own skies, atmospheres and post effects of a class taken out of Lighting and put
    /// back, which ror's stage stands for: (frame, class name, in Lighting)
    stage: Vec<(u32, String, bool)>,
    /// The dom's structure version and the CurrentCamera when the world was last walked: while both
    /// are the same nothing appeared, left or moved, and the walk is skipped
    walked: Option<(u64, Option<InstanceId>)>,
    /// The camera this frame is drawn from: the Workspace's CurrentCamera as the render step left it (read once a sample)
    drawn_camera: Option<InstanceId>,
    /// Walk every frame (a test comparing the two)
    walk_always: bool,
    /// The work clock's total (seconds, desktop prices) at each sampled frame, for a timing check's comparison of the work a
    /// frame did ([`Recorder::track_work`]); None when not asked for
    frame_work: Option<Vec<f64>>,
    /// An Adornee was written since the last walk: a GUI of the PlayerGui may draw on something else
    /// now, or on nothing, with nothing parented (the walk finds what [`Inner::adorned`] holds)
    adornee_written: bool,
    /// GUIs of the local player's PlayerGui that draw on something in the world, by what they are
    /// adorned to: recorded under it, where they draw
    adorned: FxHashMap<InstanceId, InstanceId>,
    /// ScreenGuis of the local player's PlayerGui (in it or a Folder of it), by that PlayerGui: drawn on
    /// the screen, recorded as the scene PlayerGui's children
    screens: FxHashMap<InstanceId, InstanceId>,
    /// Per class: how the walk takes it (SKIPPED, CLOSED)
    walks_by_class: Vec<Option<Walk>>,
    /// The ViewportFrame records each camera is the CurrentCamera of (their CameraCFrame and
    /// CameraFieldOfView follow it; a window's is skewed every frame to look through its face)
    viewports: FxHashMap<InstanceId, Vec<usize>>,
    /// Whether the run is a client's (it has a local player): only a client's recording keeps players, teams and switches
    client: bool,
    /// The Players service's Players and the Teams service's Teams the last walk found, by the scene service keeping them
    held: FxHashMap<InstanceId, &'static str>,
    /// The kept players, the local player's first, in the order they appeared
    players: Vec<PlayerTrack>,
    /// [`PLAYER_REFS`]' name ids
    player_refs: [Option<NameId>; 2],
    /// The core GUI switches at each sample they changed: (frame, whether each of [`Inner::core_gui_items`] is enabled,
    /// TopbarEnabled)
    core_gui: Vec<(u32, Vec<bool>, bool)>,
    /// The CoreGuiType items the switches are kept for (All left out: it turns them all on or off)
    core_gui_items: Vec<(crate::reflection::EnumItemId, String)>,
    /// A frame has been sampled
    sampled_once: bool,
    /// Streaming ([`Recorder::stream`]): how much of the recording the takes handed over
    stream: Option<Box<stream::Stream>>,
}

/// Records the Workspace of one engine (create it before the run builds anything, then call
/// [`Recorder::sample`] after the harness starts and after every frame).
pub struct Recorder {
    inner: Rc<RefCell<Inner>>,
}

impl Recorder {
    /// Installs the recorder's hooks on `engine` (property writes, world events).
    pub fn install(engine: &Rc<Engine>, fps: f64) -> Recorder {
        let mut state = Inner { fps, ..Default::default() };
        // (a world root named PlayerGui is renamed rather than mixed with the scene's PlayerGui; so is one named as its Players)
        state.names.entry(None).or_default().used.insert(PLAYER_GUI.to_string());
        state.names.entry(None).or_default().used.insert(PLAYERS.to_string());
        state.names.entry(None).or_default().used.insert(TEAMS.to_string());
        state.names.entry(None).or_default().used.insert(STARTER_GUI.to_string());
        state.client = engine.world().local_player.is_some();
        state.player_refs = PLAYER_REFS.map(|name| engine.reflection.name_id(name));
        for (name, property) in PLAYER_REFS.iter().zip(state.player_refs) {
            if let Some(property) = property {
                state.property_names.insert(property, name.to_string());
            }
        }
        if let Some(id) = engine.reflection.enum_id("CoreGuiType") {
            let reflection = &engine.reflection;
            state.core_gui_items = reflection.enums[id as usize].items.iter().map(|&item| (item, reflection.enum_item_info(item).name.to_string())).filter(|(_, name)| name != "All").collect();
        }
        for property in ["Transparency", "Enabled", "Visible", "CameraCFrame", "CameraFieldOfView"] {
            if let Some(name) = engine.reflection.name_id(property) {
                state.property_names.insert(name, property.to_string());
            }
        }
        // (Lighting's record is there before the harness runs: what it writes then is a change at frame 0)
        if let Some(lighting) = super::services::find_service(engine, engine.world().game, "Lighting") {
            let engine_state = engine.state.borrow();
            state.ignored.extend(engine_state.dom.children_of(lighting).iter().copied());
            state.lighting_id = Some(lighting);
            state.lighting = Some(stage_record(lighting, engine_state.dom.at(lighting).class, "Lighting", "Lighting"));
        }
        // (a run whose Lighting no place stands for: the scene states it, and a world root of that name is renamed rather than
        // named by the playback's Lighting path)
        if state.lighting_id.is_some() && unplaced_lighting(engine) {
            state.states_lighting = true;
            state.names.entry(None).or_default().used.insert(LIGHTING.to_string());
        }
        // (so is the Terrain's Clouds', whenever the place's clouds are built or the run makes its own)
        let terrain_clouds = TerrainClouds::of(engine);
        if let Some(found) = terrain_clouds {
            state.clouds = Some(stage_record(found.workspace, found.clouds, "Clouds", CLOUDS));
            state.terrain_clouds = terrain_clouds;
        }
        state.sound_class = engine.reflection.class_id("Sound");
        state.sound_group = engine.reflection.class_id("SoundGroup");
        if let Some(group) = state.sound_group {
            // (counted from now on, so a move with no SoundGroup in the world costs one read: the hierarchy hook below)
            engine.state.borrow_mut().dom.count_of_class(group);
        }
        state.volume = engine.reflection.name_id("Volume");
        state.spot_names = SpotNames::of(&engine.reflection);
        state.game = Some(engine.world().game);
        let lighting_id = state.lighting_id;
        let sound_class = state.sound_class;
        let inner = Rc::new(RefCell::new(state));
        // the sound log: every change of what a mixer plays, as world/sound.rs makes it (the recorded engine's only)
        // (capture `Rc<Reflection>` directly so flat changes never touch `Weak<Engine>::upgrade`)
        let heard = inner.clone();
        let reflection = engine.reflection.clone();
        let weak = Rc::downgrade(engine);
        engine.state.borrow_mut().sounds.observe(Rc::new(move |state: &State, id, change| {
            heard.borrow_mut().hear(state, &reflection, &weak, id, change);
        }));
        let mut hooks = engine.hooks.borrow_mut();
        let moves = inner.clone();
        let reflection = engine.reflection.clone();
        let weak = Rc::downgrade(engine);
        hooks.hierarchy_changed.push(Box::new(move |state: &mut State, id, old, new| {
            let mut inner = moves.borrow_mut();
            // (a SoundGroup moved into or out of another, or into or out of the DataModel, itself or with what holds it: the gain of
            // the voices and copies in it)
            if (!inner.voices.is_empty() || !inner.grouped_copies.is_empty())
                && let Some(group) = inner.sound_group
            {
                let moved = state.dom.at(id);
                let holds = moved.class != group && !moved.children.is_empty() && Some(moved.class) != inner.sound_class && state.dom.tracked_count(group) > 0 && {
                    let game = inner.game;
                    let inside = |parent: Option<InstanceId>| parent.is_some_and(|parent| Some(parent) == game || game.is_some_and(|game| state.dom.is_descendant_of(parent, game)));
                    inside(old) != inside(new)
                };
                if moved.class == group || holds {
                    inner.regroup(state, &reflection, &weak);
                }
            }
            // (a Sound with an open voice moved: the next sample places it again)
            if !inner.voices.is_empty() && inner.voices.contains_key(&id) {
                inner.reparented.push(id);
            }
            let Some(lighting) = inner.lighting_id else { return };
            let into = new == Some(lighting);
            if (old == Some(lighting)) != into {
                let class = state.dom.at(id).class;
                inner.lighting_moves.push((id, class, into));
            }
        }));
        let writes = inner.clone();
        let adornee = engine.reflection.name_id("Adornee");
        let roll_off_mode = engine.reflection.name_id("RollOffMode");
        let roll_off_min = engine.reflection.name_id("RollOffMinDistance");
        let roll_off_max = engine.reflection.name_id("RollOffMaxDistance");
        let reflection = engine.reflection.clone();
        let weak = Rc::downgrade(engine);
        hooks.property_changed.push(Box::new(move |state: &mut State, id, name| {
            // (a pseudo-instance's value: its copy follows at the sample, sample_pseudo)
            if state.styled_pseudo.is_some() {
                writes.borrow_mut().pseudo_dirty.insert(id);
                return;
            }
            // (Sounds are skipped from the visual scene, have no Adornee and are never SoundGroups; the sound observer handles them)
            if sound_class == Some(state.dom.at(id).class) {
                if Some(name) == roll_off_mode || Some(name) == roll_off_min || Some(name) == roll_off_max {
                    let mut inner = writes.borrow_mut();
                    inner.roll_off_version = inner.roll_off_version.wrapping_add(1);
                }
                return;
            }
            let mut inner = writes.borrow_mut();
            if Some(name) == adornee {
                inner.adornee_written = true;
            }
            // (a SoundGroup's Volume: the gain of the voices and copies in it)
            if Some(name) == inner.volume && (!inner.voices.is_empty() || !inner.grouped_copies.is_empty()) && inner.sound_group == Some(state.dom.at(id).class) {
                inner.regroup(state, &reflection, &weak);
            }
            if inner.dirty_set.insert((id, name)) {
                inner.dirty.push((id, name));
            }
        }));
        // a write to Lighting or the Terrain's Clouds is the run's even when it stores the value the engine
        // held: that value only stands in for the place's, which the renderer's stage draws
        if lighting_id.is_some() || terrain_clouds.is_some() {
            let kept = inner.clone();
            hooks.property_unchanged.push(Box::new(move |state: &mut State, id, name| {
                if Some(id) == lighting_id || terrain_clouds.is_some_and(|clouds| clouds.holds(state, id)) {
                    let mut inner = kept.borrow_mut();
                    if inner.dirty_set.insert((id, name)) {
                        inner.dirty.push((id, name));
                    }
                }
            }));
        }
        let events = inner.clone();
        hooks.world_events.push(Box::new(move |_state: &mut State, event: &WorldEvent| {
            let mut inner = events.borrow_mut();
            match event {
                WorldEvent::Emit { emitter, count, from } => inner.emits.push((*emitter, *count, *from)),
                WorldEvent::Clear { instance } => inner.clears.push(*instance),
                // (the sound log hears world/sound.rs itself: these say only that a method was called)
                WorldEvent::SoundPlayed { .. } | WorldEvent::SoundStopped { .. } => {}
            }
        }));
        Recorder { inner }
    }

    /// The frame rate of the recording, before its first frame is sampled (a prepared run's job's own:
    /// record/prepare.rs).
    pub fn set_fps(&self, fps: f64) {
        self.inner.borrow_mut().fps = fps;
    }

    /// The moments of the frames after frame 0 when the run steps `--frame-times` (else one every
    /// 1 / fps), before its first frame is sampled.
    pub fn set_frame_times(&self, args: &run::RecordArgs) {
        self.inner.borrow_mut().times = args.frame_times.is_some().then(|| args.frame_schedule());
    }

    /// Walks the world every frame, as the recorder did before it skipped frames where nothing was
    /// parented (a test's reference).
    #[cfg(test)]
    pub(crate) fn walk_every_frame(&self) {
        self.inner.borrow_mut().walk_always = true;
    }

    /// Lists the whole world at every walk, as the recorder did before it kept the subtrees whose shape did not change (a test's
    /// reference)
    #[cfg(test)]
    pub(crate) fn walk_whole(&self) {
        self.inner.borrow_mut().whole_walks = true;
    }

    /// How many walks kept a subtree as the last walk listed it (tests)
    #[cfg(test)]
    pub(crate) fn kept_walks(&self) -> u32 {
        self.inner.borrow().kept_walks
    }

    /// Records the work each frame does (the summary's `frame_work_ms`): a timing check compares it between its probes, as a
    /// script that budgets its work on os.clock does a different amount of it a frame when the clock moves.
    pub fn track_work(&self) {
        self.inner.borrow_mut().frame_work = Some(Vec::new());
    }

    /// Records the world as it is now as frame `frame`.
    pub fn sample(&self, engine: &Rc<Engine>, frame: u32) {
        // (EditableMesh snapshots of the meshes changed since the last sample)
        crate::timing::time("frames: sample: meshes", || crate::meshes::flush(engine));
        let mut inner = self.inner.borrow_mut();
        inner.frame = frame;
        inner.sampled_once = true;
        if inner.stream.is_some() {
            stream::clock_frame(&mut inner, engine, frame);
        }
        if inner.frame_work.is_some() {
            let total = engine.state.borrow().sched.work_total();
            if let Some(work) = inner.frame_work.as_mut() {
                work.push(total);
            }
        }
        sample(&mut inner, engine);
    }

    /// Writes `scene.rbxm`, `playback.json`, `events.json`, `camera.json` and returns the summary
    /// (also written as `summary.json`). Output lines the engine spooled as events.json holds them
    /// (`ree record`: [`event_line`]) are copied into its `output` array.
    pub fn write(&self, engine: &Rc<Engine>, out: &Path, extra: Map<String, Json>) -> Result<Json, String> {
        let inner = self.inner.borrow();
        std::fs::create_dir_all(out).map_err(|e| format!("{}: {e}", out.display()))?;
        let inner_ref: &Inner = &inner;
        let profiling = crate::timing::enabled();
        let (scene_res, (playback, pb_secs)) = rayon::join(
            || -> Result<(Vec<u8>, f64), String> {
                let t0 = profiling.then(std::time::Instant::now);
                let bytes = scene(inner_ref)?;
                Ok((bytes, t0.map_or(0.0, |t| t.elapsed().as_secs_f64())))
            },
            || {
                let t0 = profiling.then(std::time::Instant::now);
                // (a streaming recorder writes what its takes handed over: stream.rs)
                let pb = match inner_ref.stream.as_deref() {
                    Some(stream) => stream::playback(inner_ref, stream),
                    None => playback(inner_ref),
                };
                (pb, t0.map_or(0.0, |t| t.elapsed().as_secs_f64()))
            },
        );
        let (scene_bytes, scene_secs) = scene_res?;
        if profiling {
            crate::timing::add("write: scene", scene_secs);
        }
        std::fs::write(out.join("scene.rbxm"), scene_bytes).map_err(|e| format!("scene.rbxm: {e}"))?;
        if profiling {
            crate::timing::add("write: playback", pb_secs);
        }
        crate::timing::time("write: playback.json", || write_playback(&out.join("playback.json"), &playback))?;
        let spooled = engine.state.borrow_mut().output.take_spool();
        let mut events = events(engine);
        // (where the world heard from, once a voice was heard from a part or an attachment: before `sounds`, which stays last;
        // write_events fills it)
        if !inner.listener.is_empty() {
            events["listener"] = json!([]);
        }
        let counts = {
            let state = engine.state.borrow();
            let count = |kind: &str| state.output.entries.iter().filter(|entry| entry.kind == kind).count();
            (count("error"), count("warn"))
        };
        let counts = match spooled {
            Some(spool) => {
                // (none are kept beside a spool: `events` holds only the sounds)
                let counts = (counts.0 + spool.errors(), counts.1 + spool.warnings());
                let lines = spool.lines();
                write_events(&out.join("events.json"), &events, &inner, (lines > 0).then_some(spool.finish()?))?;
                counts
            }
            None => {
                write_events(&out.join("events.json"), &events, &inner, None)?;
                counts
            }
        };
        let camera: Vec<Json> = inner.camera.iter().map(|(frame, cframe, fov)| json!({ "at": time_of(&inner, *frame), "cframe": cframe_json(cframe), "fov": round(*fov) })).collect();
        write_json(&out.join("camera.json"), &Json::Array(camera))?;
        let summary = summary(&inner, counts, &playback, extra);
        write_json(&out.join("summary.json"), &summary)?;
        Ok(summary)
    }
}

/// `value` as pretty JSON in `path`, written as it is serialized (not built as one string first).
fn write_json(path: &Path, value: &Json) -> Result<(), String> {
    use std::io::Write;
    let fail = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let mut file = std::io::BufWriter::with_capacity(1 << 16, std::fs::File::create(path).map_err(|e| fail(&e))?);
    serde_json::to_writer_pretty(&mut file, value).map_err(|e| fail(&e))?;
    file.flush().map_err(|e| fail(&e))
}

type ElementStream<'a> = Box<dyn FnOnce(&mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()> + 'a>;

/// What goes into one of a top-level object's arrays left empty in its JSON: the elements' bytes, with
/// `,\n` between them ([`element`]).
enum Elements<'a> {
    File(std::fs::File),
    Bytes(Box<dyn Iterator<Item = &'a [u8]> + 'a>),
    Stream(ElementStream<'a>),
}

/// Writes `top` as JSON to `path` (`compact` for `playback.json`, pretty for `events.json`) with the
/// arrays of `arrays` (top-level keys, each holding `[]` in `top`) filled with their elements: the
/// exact bytes of `serde_json::to_vec` (`compact`) or `serde_json::to_vec_pretty` (`!compact`).
fn write_filled(path: &Path, top: &Json, arrays: Vec<(&str, Elements)>, compact: bool) -> Result<(), String> {
    use std::io::Write;
    let text = if compact { serde_json::to_string(top) } else { serde_json::to_string_pretty(top) }.map_err(|e| e.to_string())?;
    // (keys and strings are escaped: `"key":[]` / `"key": []` with an unescaped quote is a key; each top-level key is
    // the first of its kind, the object's own coming before any value's)
    let mut places = Vec::new();
    for (key, elements) in arrays {
        let needle = if compact { format!("\"{key}\":[]") } else { format!("\"{key}\": []") };
        let at = text.find(&needle).ok_or_else(|| format!("{}: no {key} array", path.display()))? + needle.len() - 2;
        places.push((at, elements));
    }
    crate::sort::by_key(&mut places, |(at, _)| *at);
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut file = std::io::BufWriter::with_capacity(1 << 16, std::fs::File::create(path).map_err(fail)?);
    let mut written = 0;
    for (at, elements) in places {
        file.write_all(text[written..at].as_bytes()).map_err(fail)?;
        written = at + 2;
        match elements {
            Elements::File(mut lines) => {
                file.write_all(b"[\n").map_err(fail)?;
                std::io::copy(&mut lines, &mut file).map_err(fail)?;
                file.write_all(b"\n  ]").map_err(fail)?;
            }
            Elements::Bytes(mut items) => match items.next() {
                None => file.write_all(b"[]").map_err(fail)?,
                Some(first) => {
                    file.write_all(if compact { b"[" } else { b"[\n" }).map_err(fail)?;
                    file.write_all(first).map_err(fail)?;
                    let sep: &[u8] = if compact { b"," } else { b",\n" };
                    for item in items {
                        file.write_all(sep).map_err(fail)?;
                        file.write_all(item).map_err(fail)?;
                    }
                    file.write_all(if compact { b"]" } else { b"\n  ]" }).map_err(fail)?;
                }
            },
            Elements::Stream(write_fn) => write_fn(&mut file).map_err(fail)?,
        }
    }
    file.write_all(text[written..].as_bytes()).map_err(fail)?;
    file.flush().map_err(fail)
}

/// events.json: `events` with the sound log's rows (`inner`, streamed via [`write_sound_rows_to`]) in its `sounds` array,
/// the listener's entries in its `listener` array when it holds one (an entry a line: [`compact_line`]) and the spooled
/// output lines (`lines`, [`event_line`]s with `,\n` between) in its `output` array, which `events` holds empty: the
/// bytes [`write_json`] writes of it holding them, but for the rows and entries, a line each.
fn write_events(path: &Path, events: &Json, inner: &Inner, lines: Option<std::fs::File>) -> Result<(), String> {
    let mut arrays: Vec<(&str, Elements)> = vec![("sounds", Elements::Stream(Box::new(move |file| write_sound_rows_to(inner, file))))];
    if events.get("listener").is_some() {
        arrays.push(("listener", Elements::Stream(Box::new(move |file| write_listener_to(inner, file)))));
    }
    if let Some(lines) = lines {
        arrays.push(("output", Elements::File(lines)));
    }
    write_filled(path, events, arrays, false)
}

/// Formats one listener entry (`    {"cframe":[12 numbers],"time":t}`) directly via [`write_json_f64`],
/// byte-identical to `compact_line` of `{ cframe, time }`.
#[inline]
fn write_listener_entry(buf: &mut Vec<u8>, time: f64, cframe: &[f64; 12]) {
    buf.extend_from_slice(b"    {\"cframe\":[");
    write_json_f64(buf, cframe[0]);
    for &value in &cframe[1..] {
        buf.push(b',');
        write_json_f64(buf, value);
    }
    buf.extend_from_slice(b"],\"time\":");
    write_json_f64(buf, time);
    buf.push(b'}');
}

/// events.json's `listener` array ([`Inner::listener`]): `{"cframe": [12 numbers], "time": t}` an entry a line (the keys in
/// the order a `json!` map wrote them before).
fn write_listener_to(inner: &Inner, file: &mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()> {
    use std::io::Write;
    let mut buf = Vec::with_capacity(inner.listener.len() * 160 + 8);
    buf.push(b'[');
    for (index, (time, cframe)) in inner.listener.iter().enumerate() {
        buf.extend_from_slice(if index > 0 { b",\n" } else { b"\n" });
        write_listener_entry(&mut buf, *time, cframe);
    }
    buf.extend_from_slice(if inner.listener.is_empty() { b"]" } else { b"\n  ]" });
    file.write_all(&buf)
}

/// Writes pretty-printed JSON with a 4-space prefix on every line directly into `out`,
/// matching `serde_json::to_writer_pretty` followed by prefixing every line with four spaces.
struct Indent4Writer<'a>(&'a mut Vec<u8>);

impl std::io::Write for Indent4Writer<'_> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf == b"\n" {
            self.0.extend_from_slice(b"\n    ");
            return Ok(1);
        }
        if !buf.contains(&b'\n') {
            self.0.extend_from_slice(buf);
            return Ok(buf.len());
        }
        let mut start = 0;
        for (i, &b) in buf.iter().enumerate() {
            if b == b'\n' {
                self.0.extend_from_slice(&buf[start..i]);
                self.0.extend_from_slice(b"\n    ");
                start = i + 1;
            }
        }
        self.0.extend_from_slice(&buf[start..]);
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn indented_serialize<T: Serialize>(value: &T, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(b"    ");
    let mut serializer = serde_json::Serializer::pretty(Indent4Writer(out));
    if value.serialize(&mut serializer).is_err() {
        out.truncate(start);
        out.extend_from_slice(b"    ");
    }
}

/// `value` as pretty JSON two levels in (an element of a top-level object's array): each line 4
/// spaces in, as the object's pretty JSON holds it.
fn indented(value: &Json, out: &mut Vec<u8>) {
    indented_serialize(value, out);
}

/// Formatter matching `serde_json::ser::CompactFormatter` byte-for-byte while accelerating 5-decimal
/// rounded floats and common exact values (`0.0`, `1.0`, `-1.0`, `0.5`) via [`format_fixed5`].
struct FastFloatFormatter;

impl serde_json::ser::Formatter for FastFloatFormatter {
    #[inline]
    fn write_f64<W: ?Sized + std::io::Write>(&mut self, writer: &mut W, value: f64) -> std::io::Result<()> {
        let bits = value.to_bits();
        if bits == 0.0f64.to_bits() {
            writer.write_all(b"0.0")
        } else if bits == 1.0f64.to_bits() {
            writer.write_all(b"1.0")
        } else if bits == (-1.0f64).to_bits() {
            writer.write_all(b"-1.0")
        } else if bits == 0.5f64.to_bits() {
            writer.write_all(b"0.5")
        } else if bits == (-0.0f64).to_bits() {
            writer.write_all(b"-0.0")
        } else if let Some((tmp, len)) = format_fixed5(bits) {
            writer.write_all(&tmp[..len])
        } else {
            serde_json::ser::CompactFormatter.write_f64(writer, value)
        }
    }
}

/// Compact JSON of one playback array element (no pretty-print indentation or newlines).
fn serialize_element<T: Serialize>(value: &T) -> Box<[u8]> {
    let mut buf = Vec::with_capacity(96);
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, FastFloatFormatter);
    let _ = value.serialize(&mut ser);
    buf.into_boxed_slice()
}

#[inline]
fn write_json_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    if bytes.iter().all(|&b| b >= 0x20 && b != b'"' && b != b'\\') {
        buf.push(b'"');
        buf.extend_from_slice(bytes);
        buf.push(b'"');
    } else {
        let _ = serde_json::to_writer(&mut *buf, s);
    }
}

/// Direct byte-for-byte compact JSON serializer for `MotionTrack` / `MotionPiece`.
pub(super) fn serialize_motion_bytes(keys: &[MotionKey], physics_from: Option<f64>, target: &str) -> Box<[u8]> {
    let mut buf = Vec::with_capacity(48 + target.len() + keys.len() * 80);
    buf.extend_from_slice(b"{\"keys\":[");
    for (i, key) in keys.iter().enumerate() {
        if i > 0 {
            buf.push(b',');
        }
        buf.extend_from_slice(b"{\"at\":");
        write_json_f64(&mut buf, key.at);
        buf.extend_from_slice(b",\"cframe\":[");
        for (j, &v) in key.cframe.iter().enumerate() {
            if j > 0 {
                buf.push(b',');
            }
            write_json_f64(&mut buf, v);
        }
        buf.extend_from_slice(b"]}");
    }
    buf.push(b']');
    if let Some(pf) = physics_from {
        buf.extend_from_slice(b",\"physicsFrom\":");
        write_json_f64(&mut buf, pf);
    }
    buf.extend_from_slice(b",\"target\":");
    write_json_str(&mut buf, target);
    buf.push(b'}');
    buf.into_boxed_slice()
}

/// Direct byte-for-byte compact JSON serializer for `StillMotionTrack`.
fn serialize_still_motion_bytes(cframe: &[f64; 12], target: &str) -> Box<[u8]> {
    let mut buf = Vec::with_capacity(112 + target.len());
    buf.extend_from_slice(b"{\"keys\":[{\"at\":0,\"cframe\":[");
    for (j, &v) in cframe.iter().enumerate() {
        if j > 0 {
            buf.push(b',');
        }
        write_json_f64(&mut buf, v);
    }
    buf.extend_from_slice(b"]}],\"target\":");
    write_json_str(&mut buf, target);
    buf.push(b'}');
    buf.into_boxed_slice()
}

/// An output line as events.json holds it in its `output` array (pretty, 4 spaces in).
pub(crate) fn event_line(entry: &crate::output::Entry, out: &mut Vec<u8>) {
    indented(&event_json(entry), out);
}

/// playback.json: its arrays as their compact elements' bytes ([`serialize_element`]; a recording of a busy scene made
/// a JSON value of hundreds of thousands of actions and a string of all of it, ~3 GB for one effect scene's, and
/// pretty-printing alone more than doubled playback.json's size with per-number indentation inside 12-float CFrames).
struct Playback {
    /// (time, bytes) of each action, in time order
    actions: Vec<(f64, Box<[u8]>)>,
    tweens: Vec<Box<[u8]>>,
    motion: Vec<Box<[u8]>>,
    frames: Option<Json>,
}

fn write_playback(path: &Path, playback: &Playback) -> Result<(), String> {
    // (`play`: a recording of a running game, which ror draws as one: a SurfaceAppearance map that
    // cannot load is left out rather than hiding the part)
    let mut top = json!({ "actions": [], "tweens": [], "motion": [], "play": true });
    if let Some(frames) = &playback.frames {
        top["frames"] = frames.clone();
    }
    write_filled(
        path,
        &top,
        vec![
            ("actions", Elements::Bytes(Box::new(playback.actions.iter().map(|(_, bytes)| &bytes[..])))),
            ("tweens", Elements::Bytes(Box::new(playback.tweens.iter().map(|bytes| &bytes[..])))),
            ("motion", Elements::Bytes(Box::new(playback.motion.iter().map(|bytes| &bytes[..])))),
        ],
        true,
    )
}

fn event_json(entry: &crate::output::Entry) -> Json {
    let mut item = json!({ "time": round(entry.time), "kind": entry.kind, "message": entry.message });
    if let Some(trace) = &entry.trace {
        item["trace"] = json!(trace);
    }
    // (a loopback run's line names its side; no other run's has one; a session's client of several, its player's user id)
    if let Some(side) = entry.side {
        item["side"] = json!(side);
    }
    if let Some(user_id) = entry.user_id {
        item["userId"] = json!(user_id);
    }
    item
}

/// Borrowed engine reference for [`Inner::spot`]: avoids upgrading `Weak<Engine>` unless an Attachment needs `world_cframe`.
#[derive(Clone, Copy)]
enum EngineRef<'a> {
    Ref(&'a Engine),
    Weak(&'a Weak<Engine>),
}

/// World position of a BasePart's stored CFrame, rounded as sound log rows are (bit-identical to `world_cframe.translation`).
#[inline]
fn part_position(state: &State, cframe_name: NameId, parent: InstanceId) -> [f64; 3] {
    match state.dom.raw_get(parent, cframe_name) {
        Some(Value::Dom(variant)) => match &**variant {
            Variant::CFrame(cframe) | Variant::OptionalCFrame(Some(cframe)) => {
                [round(cframe.position.x as f64), round(cframe.position.y as f64), round(cframe.position.z as f64)]
            }
            _ => [0.0, 0.0, 0.0],
        },
        _ => [0.0, 0.0, 0.0],
    }
}

/// Reads a Sound's rounded `(RollOffMode, RollOffMinDistance, RollOffMaxDistance)`.
#[inline]
fn read_roll_off(state: &State, reflection: &crate::Reflection, names: &SpotNames, id: InstanceId) -> (&'static str, f64, f64) {
    let mode = match state.dom.raw_get(id, names.mode) {
        Some(Value::EnumItem(item)) => match &*reflection.enum_item_info(*item).name {
            "Linear" => "Linear",
            "LinearSquare" => "LinearSquare",
            "InverseTapered" => "InverseTapered",
            _ => "Inverse",
        },
        _ => "Inverse",
    };
    let min = round(state.dom.number(id, names.min).unwrap_or(10.0));
    let max = round(state.dom.number(id, names.max).unwrap_or(10_000.0));
    (mode, min, max)
}

/// What a `set` row takes of its open voice ([`Inner::push_set`]): its number, cached name (and the name's stamp) and cached
/// `soundId`, the voice's group gain and last row moved on to the row about to be written (`next_row`).
#[inline]
fn voice_set(voice: &mut Voice, group_volume: f64, next_row: usize) -> (u32, u32, (u64, u32), u32) {
    voice.group_volume = group_volume;
    voice.last_row = next_row;
    (voice.id, voice.sound_name, voice.sound_name_stamp, voice.sound_id)
}

#[inline]
fn same_affine_bits(a: &Affine3A, b: &Affine3A) -> bool {
    let ac = a.matrix3.to_cols_array();
    let bc = b.matrix3.to_cols_array();
    a.translation.x.to_bits() == b.translation.x.to_bits()
        && a.translation.y.to_bits() == b.translation.y.to_bits()
        && a.translation.z.to_bits() == b.translation.z.to_bits()
        && ac[0].to_bits() == bc[0].to_bits()
        && ac[1].to_bits() == bc[1].to_bits()
        && ac[2].to_bits() == bc[2].to_bits()
        && ac[3].to_bits() == bc[3].to_bits()
        && ac[4].to_bits() == bc[4].to_bits()
        && ac[5].to_bits() == bc[5].to_bits()
        && ac[6].to_bits() == bc[6].to_bits()
        && ac[7].to_bits() == bc[7].to_bits()
        && ac[8].to_bits() == bc[8].to_bits()
}

impl Inner {
    #[inline]
    fn push_region(&mut self, region: Option<(f64, f64)>) -> u32 {
        match region {
            None => NO_INDEX,
            Some((start, end)) => {
                let idx = self.sound_regions.len() as u32;
                self.sound_regions.push([round(start), round(end)]);
                idx
            }
        }
    }

    #[inline]
    fn intern_roll_off(&mut self, ro: RollOff) -> u32 {
        let key = ro.key();
        if let Some(&idx) = self.sound_roll_off_map.get(&key) {
            return idx;
        }
        let idx = self.sound_roll_offs.len() as u32;
        self.sound_roll_offs.push(ro);
        self.sound_roll_off_map.insert(key, idx);
        idx
    }

    #[inline]
    fn push_place(&mut self, placed: Option<&Option<Spot>>, emitter_path: u32, pre_roll_off: Option<u32>) -> u32 {
        match placed {
            None => NO_INDEX,
            Some(None) => {
                let idx = self.sound_places.len() as u32;
                self.sound_places.push(RowPlace { position: [0.0; 3], path: 0, roll_off: NO_INDEX, kind: EmitterKind::None });
                idx
            }
            Some(Some(spot)) => {
                let roll_off = pre_roll_off.unwrap_or_else(|| {
                    self.intern_roll_off(RollOff {
                        mode: spot.mode,
                        min: spot.min,
                        max: spot.max,
                        scale: spot.scale,
                        doppler: spot.doppler,
                        factor: spot.factor,
                    })
                });
                let idx = self.sound_places.len() as u32;
                self.sound_places.push(RowPlace { position: spot.position, path: emitter_path, roll_off, kind: spot.kind });
                idx
            }
        }
    }

    #[inline]
    fn intern_sound_id(&mut self, cached: u32, raw: Option<&crate::value::Str>) -> u32 {
        match raw {
            None => 0,
            Some(s) if s.is_empty() => 0,
            Some(s) if self.sound_strings.get(cached).as_bytes() == s.as_bytes() => cached,
            Some(s) => self.sound_strings.intern(&s.to_str_lossy()),
        }
    }

    #[inline]
    fn resolve_name(&mut self, state: &State, reflection: &crate::Reflection, id: InstanceId, cached: u32, stamp: (u64, u32)) -> (u32, (u64, u32)) {
        let now = (state.dom.structure_version, state.dom.name_version);
        if stamp == now {
            return (cached, stamp);
        }
        let sym = self.sound_strings.intern_owned(state.dom.full_name(reflection, id));
        (sym, now)
    }

    /// Rounded `(RolloffScale, DopplerScale, DistanceFactor)` from SoundService, cached by SoundService's `instance.version`.
    #[inline]
    fn service_sound_settings(&mut self, state: &State) -> (f64, f64, f64) {
        if let Some(service) = self.sound_service
            && let Some(inst) = state.dom.get(service)
        {
            let version = inst.version;
            if let Some((cached_id, cached_ver, vals)) = self.sound_service_cache
                && cached_id == service
                && cached_ver == version
            {
                return vals;
            }
            return self.refresh_sound_service(state, service, version);
        }
        self.find_sound_service(state)
    }

    #[cold]
    #[inline(never)]
    fn find_sound_service(&mut self, state: &State) -> (f64, f64, f64) {
        let Some(names) = self.spot_names.as_ref() else { return (1.0, 1.0, 3.33) };
        let service_class = names.sound_service;
        let found = self.game.and_then(|game| state.dom.children_of(game).iter().copied().find(|&child| state.dom.at(child).class == service_class));
        self.sound_service = found;
        let Some(service) = found else { return (1.0, 1.0, 3.33) };
        let version = state.dom.at(service).version;
        self.refresh_sound_service(state, service, version)
    }

    #[cold]
    #[inline(never)]
    fn refresh_sound_service(&mut self, state: &State, service: InstanceId, version: u32) -> (f64, f64, f64) {
        let Some(names) = self.spot_names.as_ref() else { return (1.0, 1.0, 3.33) };
        let vals = (
            round(state.dom.number(service, names.scale).unwrap_or(1.0)),
            round(state.dom.number(service, names.doppler).unwrap_or(1.0)),
            round(state.dom.number(service, names.factor).unwrap_or(3.33)),
        );
        self.sound_service_cache = Some((service, version, vals));
        vals
    }

    /// A change of what a Sound's playback plays (world/sound.rs reports it as it happens): a row of the sound log with the
    /// playback's voice and everything it plays from now, read now (a later change in the frame, a rename or the Sound's freeing
    /// before the sample keep it). A start opens the Sound's voice (a fresh one after a stop or an end), a hold keeps it for a
    /// resume, a stop or an end closes it; a change to no open voice, or a hold of a held one, writes nothing. Each copy (a local
    /// play, PlayOnRemove's) is a voice of its own, heard once.
    fn hear(&mut self, state: &State, reflection: &crate::Reflection, weak: &Weak<Engine>, id: InstanceId, change: world::sound::Change) {
        self.hear_with(state, reflection, EngineRef::Weak(weak), id, change);
    }

    fn hear_with(&mut self, state: &State, reflection: &crate::Reflection, engine: EngineRef<'_>, id: InstanceId, change: world::sound::Change) {
        use world::sound::Change;
        // Fast path for `Change::Set` (the common per-frame fade case) of a flat voice, or of a placed one heard from where its
        // last row placed it: one `voices` lookup (two placed), zero `Weak::upgrade`, zero `full_name` walk when unchanged, zero
        // heap allocations, no new place.
        if change == Change::Set && self.reparented.is_empty() {
            let Some(voice) = self.voices.get_mut(&id) else { return };
            match voice.placed {
                None => {
                    let Some(heard) = world::sound::heard_ref(state, id, change) else { return };
                    let set = voice_set(voice, heard.group_volume, self.sound_log.len());
                    self.push_set(state, reflection, id, &heard, set, NO_INDEX);
                    return;
                }
                Some(Some(prev)) if prev.kind == EmitterKind::BasePart => {
                    if self.hear_unmoved(state, reflection, id, prev) {
                        return;
                    }
                }
                Some(_) => {}
            }
        }
        self.hear_general(state, reflection, engine, id, change);
    }

    /// A `set` of `id`'s voice heard from `prev` (a part), written with its last row's place when it is heard from there still
    /// (same part, unchanged part version, unchanged emitter path, unchanged roll-off and SoundService settings); false when
    /// it may not be ([`Inner::hear_general`] looks again). Kept out of [`Inner::hear_with`] so a flat `set` runs the code it did.
    #[inline(never)]
    fn hear_unmoved(&mut self, state: &State, reflection: &crate::Reflection, id: InstanceId, prev: Spot) -> bool {
        let service = self.service_sound_settings(state);
        if (prev.scale, prev.doppler, prev.factor) != service {
            return false;
        }
        let Some(names) = self.spot_names.as_ref() else { return false };
        let ro_ver = self.roll_off_version;
        let now_stamp = (state.dom.structure_version, state.dom.name_version);
        let Some(voice) = self.voices.get_mut(&id) else { return false };
        if !voice.parent_version_valid
            || voice.emitter_parent != Some(prev.parent)
            || state.dom.parent_of(id) != Some(prev.parent)
            || voice.parent_version != state.dom.at(prev.parent).version
        {
            return false;
        }
        let Some(last) = self.sound_log.get(voice.last_row) else { return false };
        let place = last.place;
        if place == NO_INDEX {
            return false;
        }
        if voice.roll_off_version != ro_ver {
            let roll_off = read_roll_off(state, reflection, names, id);
            if roll_off != (prev.mode, prev.min, prev.max) {
                return false;
            }
            voice.roll_off = roll_off;
            voice.roll_off_version = ro_ver;
        }
        if voice.emitter_path_stamp != now_stamp {
            // (something was renamed or moved somewhere: the part's name now, the same as the row's or a look)
            let path = self.sound_strings.intern_owned(state.dom.full_name(reflection, prev.parent));
            if path != voice.emitter_path {
                return false;
            }
            voice.emitter_path_stamp = now_stamp;
        }
        if let Some(heard) = world::sound::heard_ref(state, id, world::sound::Change::Set) {
            let set = voice_set(voice, heard.group_volume, self.sound_log.len());
            self.push_set(state, reflection, id, &heard, set, place);
        }
        true
    }

    /// The row of a `set` of `id`'s open voice whose place needs no look: flat (`place` [`NO_INDEX`]) or heard from where its
    /// last row put it (`place` that row's: [`Inner::hear_unmoved`]); `set` is what [`voice_set`] took of the voice.
    #[inline(always)]
    fn push_set(&mut self, state: &State, reflection: &crate::Reflection, id: InstanceId, heard: &world::sound::HeardRef<'_>, set: (u32, u32, (u64, u32), u32), place: u32) {
        let (voice_id, cached_name, name_stamp, cached_sid) = set;
        let now_stamp = (state.dom.structure_version, state.dom.name_version);
        let (sound_name, updated_name) = if name_stamp == now_stamp {
            (cached_name, false)
        } else {
            (self.sound_strings.intern_owned(state.dom.full_name(reflection, id)), true)
        };
        let sound_id = self.intern_sound_id(cached_sid, heard.sound_id);
        if (updated_name || sound_id != cached_sid)
            && let Some(voice) = self.voices.get_mut(&id)
        {
            voice.sound_name = sound_name;
            voice.sound_name_stamp = now_stamp;
            voice.sound_id = sound_id;
        }
        let playback_region = self.push_region(heard.playback_region);
        let loop_region = self.push_region(heard.loop_region);
        self.sound_log.push(SoundRow {
            time: round(state.sched.time_on_frames()),
            volume: round(heard.volume),
            group_volume: round(heard.group_volume),
            speed: round(heard.speed),
            position: round(heard.position),
            frame: 0,
            voice: voice_id,
            sound: sound_name,
            sound_id,
            playback_region,
            loop_region,
            place,
            graph: NO_INDEX,
            event: SoundEvent::Set,
            local: false,
            looped: heard.looped,
        });
    }

    #[inline(never)]
    fn hear_general(&mut self, state: &State, reflection: &crate::Reflection, engine: EngineRef<'_>, id: InstanceId, change: world::sound::Change) {
        use world::sound::Change;
        let (open, placed_before) = self.voices.get(&id).map_or((None, false), |voice| (Some(voice.heard), voice.placed.is_some()));
        let event = match (change, open) {
            (Change::Play, _) => SoundEvent::Play,
            (Change::Resume, _) => SoundEvent::Resume,
            (Change::Local | Change::Removed { .. }, _) => SoundEvent::Play,
            (Change::Pause, Some(true)) => SoundEvent::Pause,
            (Change::Stop, Some(_)) => SoundEvent::Stop,
            (Change::End, Some(_)) => SoundEvent::End,
            (Change::Set, Some(_)) => SoundEvent::Set,
            _ => return,
        };
        let Some(heard) = world::sound::heard_ref(state, id, change) else { return };
        // where it is heard from: looked at on a start, and for a voice placed before or moved in the hierarchy since the last sample
        // (a voice never placed cannot be now otherwise: no look, so a flat recording costs what it did). A local play's copy is
        // heard from where the Sound's parent is at the call and stays there (a 0.747 client: its part moved or the Sound
        // reparented while the copy plays changes nothing), so its one row carries that place; PlayOnRemove's copy is heard from
        // where the Sound's parent was at the removal (the parent it left when it was the Sound that left).
        let look = match change {
            Change::Play | Change::Resume | Change::Local | Change::Removed { .. } => true,
            _ => placed_before || (!self.reparented.is_empty() && self.reparented.contains(&id)),
        };
        let spot = match change {
            Change::Removed { from } => self.spot_from(state, reflection, engine, id, state.dom.parent_of(id).unwrap_or(from)),
            _ if look => self.spot(state, reflection, engine, id),
            _ => None,
        };
        let ro_idx = spot.map(|s| {
            self.intern_roll_off(RollOff {
                mode: s.mode,
                min: s.min,
                max: s.max,
                scale: s.scale,
                doppler: s.doppler,
                factor: s.factor,
            })
        });
        let now_stamp = (state.dom.structure_version, state.dom.name_version);
        let (voice_id, placed, sound_name, sound_id, emitter_path) = match change {
            Change::Local | Change::Removed { .. } => {
                self.last_voice += 1;
                // (a removed Sound's name as it was in the DataModel: the place it left, then its own path from what left)
                let full = match change {
                    Change::Removed { from } => format!("{}.{}", state.dom.full_name(reflection, from), state.dom.full_name(reflection, id)),
                    _ => state.dom.full_name(reflection, id),
                };
                let sound_name = self.sound_strings.intern_owned(full);
                let sound_id = self.intern_sound_id(0, heard.sound_id);
                let emitter_path = match spot {
                    Some(s) => self.sound_strings.intern_owned(state.dom.full_name(reflection, s.parent)),
                    None => 0,
                };
                (self.last_voice, spot.is_some().then_some(spot), sound_name, sound_id, emitter_path)
            }
            Change::Stop | Change::End => match self.voices.remove(&id) {
                None => (0, None, self.sound_strings.intern_owned(state.dom.full_name(reflection, id)), self.intern_sound_id(0, heard.sound_id), 0),
                Some(voice) => {
                    if matches!(voice.placed, Some(Some(_))) {
                        self.placed_voices -= 1;
                    }
                    let (sound_name, _) = self.resolve_name(state, reflection, id, voice.sound_name, voice.sound_name_stamp);
                    let sound_id = self.intern_sound_id(voice.sound_id, heard.sound_id);
                    let placed = voice.placed.map(|_| spot);
                    let emitter_path = match placed.flatten() {
                        Some(s) if voice.emitter_parent == Some(s.parent) && voice.emitter_path_stamp == now_stamp => voice.emitter_path,
                        Some(s) => self.sound_strings.intern_owned(state.dom.full_name(reflection, s.parent)),
                        None => 0,
                    };
                    (voice.id, placed, sound_name, sound_id, emitter_path)
                }
            },
            _ => {
                let (cached_name, name_stamp, cached_sid, cached_ep, cached_ep_sym, ep_stamp) = match self.voices.get(&id) {
                    Some(v) => (v.sound_name, v.sound_name_stamp, v.sound_id, v.emitter_parent, v.emitter_path, v.emitter_path_stamp),
                    None => (0, (u64::MAX, u32::MAX), 0, None, 0, (u64::MAX, u32::MAX)),
                };
                let (sound_name, sound_name_stamp) = self.resolve_name(state, reflection, id, cached_name, name_stamp);
                let sound_id = self.intern_sound_id(cached_sid, heard.sound_id);
                let (emitter_parent, emitter_path, emitter_path_stamp) = match spot {
                    Some(s) if cached_ep == Some(s.parent) && ep_stamp == now_stamp => (cached_ep, cached_ep_sym, ep_stamp),
                    Some(s) => (Some(s.parent), self.sound_strings.intern_owned(state.dom.full_name(reflection, s.parent)), now_stamp),
                    None => (cached_ep, cached_ep_sym, ep_stamp),
                };
                let parent_ver = spot.filter(|s| s.kind == EmitterKind::BasePart).map(|s| state.dom.at(s.parent).version);
                let ro_ver = self.roll_off_version;
                let asset_length = state.sounds.kept.get(&id).and_then(|kept| kept.load.length());
                let next_row = self.sound_log.len();
                let next = self.last_voice + 1;
                let voice = self.voices.entry(id).or_insert(Voice {
                    id: next,
                    heard: false,
                    group_volume: heard.group_volume,
                    placed: None,
                    last_row: 0,
                    sound_name,
                    sound_name_stamp,
                    sound_id,
                    emitter_parent,
                    emitter_path,
                    emitter_path_stamp,
                    roll_off_version: u64::MAX,
                    roll_off: ("Inverse", 10.0, 10_000.0),
                    roll_off_idx: NO_INDEX,
                    parent_version: 0,
                    parent_version_valid: false,
                    asset_length: None,
                });
                if voice.id == next {
                    self.last_voice = next;
                }
                voice.heard = match change {
                    Change::Play | Change::Resume => true,
                    Change::Pause => false,
                    _ => voice.heard,
                };
                voice.group_volume = heard.group_volume;
                voice.sound_name = sound_name;
                voice.sound_name_stamp = sound_name_stamp;
                voice.sound_id = sound_id;
                voice.emitter_parent = emitter_parent;
                voice.emitter_path = emitter_path;
                voice.emitter_path_stamp = emitter_path_stamp;
                voice.asset_length = asset_length;
                if let Some(s) = spot {
                    voice.roll_off = (s.mode, s.min, s.max);
                    voice.roll_off_version = ro_ver;
                    voice.roll_off_idx = ro_idx.unwrap_or(NO_INDEX);
                } else {
                    voice.roll_off_idx = NO_INDEX;
                }
                if let Some(pver) = parent_ver {
                    voice.parent_version = pver;
                    voice.parent_version_valid = true;
                } else {
                    voice.parent_version_valid = false;
                }
                let was_placed = matches!(voice.placed, Some(Some(_)));
                if spot.is_some() || voice.placed.is_some() {
                    voice.placed = Some(spot);
                }
                let now_placed = matches!(voice.placed, Some(Some(_)));
                if now_placed && !was_placed {
                    self.placed_voices += 1;
                } else if was_placed && !now_placed {
                    self.placed_voices -= 1;
                }
                voice.last_row = next_row;
                (voice.id, voice.placed, sound_name, sound_id, emitter_path)
            }
        };
        self.spatial |= spot.is_some();
        let playback_region = self.push_region(heard.playback_region);
        let loop_region = self.push_region(heard.loop_region);
        let place = self.push_place(placed.as_ref(), emitter_path, ro_idx);
        self.sound_log.push(SoundRow {
            time: round(state.sched.time_on_frames()),
            volume: round(heard.volume),
            group_volume: round(heard.group_volume),
            speed: round(heard.speed),
            position: round(heard.position),
            frame: 0,
            voice: voice_id,
            sound: sound_name,
            sound_id,
            playback_region,
            loop_region,
            place,
            graph: NO_INDEX,
            event,
            local: change == Change::Local,
            looped: heard.looped,
        });
        // (a copy in a SoundGroup follows that group's gain while it plays: regroup_copies)
        if matches!(change, Change::Local | Change::Removed { .. })
            && let Some(group) = world::sound::copy_group(state, id)
        {
            let start = state.sched.time_on_frames();
            let played = heard.playback_region.map(|(_, end)| end).or_else(|| world::sound::fast_time_length(state, id).filter(|length| *length > 0.0));
            let end = match played {
                Some(played) if heard.speed > 0.0 => start + (played - heard.position).max(0.0) / heard.speed,
                _ => f64::INFINITY,
            };
            let row = self.sound_log.len() - 1;
            // (those that ended go: a group nothing changes keeps no list growing)
            self.grouped_copies.retain(|copy| start < copy.end);
            self.grouped_copies.push(GroupedCopy { group, row, start, from: heard.position, speed: heard.speed, end });
        }
    }

    /// Where `id` is heard from now ([`Spot`]); None when it plays flat (its parent is no BasePart or Attachment).
    fn spot(&mut self, state: &State, reflection: &crate::Reflection, engine: EngineRef<'_>, id: InstanceId) -> Option<Spot> {
        let parent = state.dom.parent_of(id)?;
        self.spot_from(state, reflection, engine, id, parent)
    }

    /// Where `id` is heard from with `parent` as its parent ([`Inner::spot`]).
    fn spot_from(&mut self, state: &State, reflection: &crate::Reflection, engine: EngineRef<'_>, id: InstanceId, parent: InstanceId) -> Option<Spot> {
        let names = self.spot_names.as_ref()?;
        let (part_class, attachment_class, cframe_name) = (names.part, names.attachment, names.cframe);
        let class = reflection.class(state.dom.at(parent).class);
        let (kind, position) = if class.is_a(part_class) {
            (EmitterKind::BasePart, part_position(state, cframe_name, parent))
        } else if class.is_a(attachment_class) {
            let at = match engine {
                EngineRef::Ref(e) => world::world_cframe(state, e, parent).translation,
                EngineRef::Weak(w) => {
                    let e = w.upgrade()?;
                    world::world_cframe(state, &e, parent).translation
                }
            };
            (EmitterKind::Attachment, [round(at.x as f64), round(at.y as f64), round(at.z as f64)])
        } else {
            return None;
        };
        let names = self.spot_names.as_ref()?;
        let (mode, min, max) = read_roll_off(state, reflection, names, id);
        let (scale, doppler, factor) = self.service_sound_settings(state);
        Some(Spot { kind, parent, position, mode, min, max, scale, doppler, factor })
    }

    /// The side-table index of an AudioPlayer row's `ears` / `effects` ([`GraphExtra`]), or [`NO_INDEX`] when it has neither (its
    /// row is a Sound's in form)
    fn push_graph(&mut self, extra: GraphExtra) -> u32 {
        if extra.ears.is_none() && extra.effects == 0 {
            return NO_INDEX;
        }
        if self.sound_graph.last() == Some(&extra) {
            return self.sound_graph.len() as u32 - 1;
        }
        self.sound_graph.push(extra);
        self.sound_graph.len() as u32 - 1
    }

    /// An AudioPlayer voice's row ([`graph_frame`])
    fn push_graph_row(&mut self, time: f64, voice: u32, last: &GraphLast, position: f64, event: SoundEvent, graph: u32) {
        let playback_region = self.push_region(last.playback_region.map(|[a, b]| (a, b)));
        let loop_region = self.push_region(last.loop_region.map(|[a, b]| (a, b)));
        self.sound_log.push(SoundRow {
            time,
            volume: last.volume,
            group_volume: last.group_volume,
            speed: last.speed,
            position,
            frame: 0,
            voice,
            sound: last.sound,
            sound_id: last.sound_id,
            playback_region,
            loop_region,
            place: NO_INDEX,
            graph,
            event,
            local: false,
            looped: last.looped,
        });
    }

    /// A `set` that only places a heard voice anew (its emitter moved, its roll-off or SoundService's RolloffScale changed, it went
    /// flat or into a part): its last row's state, where a reader that started the voice from that row has its playhead now
    /// ([`advanced`], unrounded: a reader that starts the voice again from each row plays on without a seam), placed at `spot`.
    fn moved(&mut self, state: &State, reflection: &crate::Reflection, id: InstanceId, time: f64, spot: Option<Spot>) {
        let now_stamp = (state.dom.structure_version, state.dom.name_version);
        let ro_ver = self.roll_off_version;
        let ro_idx = spot.map(|s| {
            self.intern_roll_off(RollOff {
                mode: s.mode,
                min: s.min,
                max: s.max,
                scale: s.scale,
                doppler: s.doppler,
                factor: s.factor,
            })
        });
        let Some(voice) = self.voices.get_mut(&id) else { return };
        let Some(&last) = self.sound_log.get(voice.last_row) else { return };
        let (sound_name, sound_name_stamp) = if voice.sound_name_stamp == now_stamp {
            (voice.sound_name, now_stamp)
        } else {
            (self.sound_strings.intern_owned(state.dom.full_name(reflection, id)), now_stamp)
        };
        let (emitter_parent, emitter_path, emitter_path_stamp) = match spot {
            Some(s) if voice.emitter_parent == Some(s.parent) && voice.emitter_path_stamp == now_stamp => (voice.emitter_parent, voice.emitter_path, now_stamp),
            Some(s) => (Some(s.parent), self.sound_strings.intern_owned(state.dom.full_name(reflection, s.parent)), now_stamp),
            None => (voice.emitter_parent, voice.emitter_path, voice.emitter_path_stamp),
        };
        let length = if last.looped || last.playback_region != NO_INDEX {
            match voice.asset_length {
                some @ Some(_) => some,
                None => {
                    let loaded = state.sounds.kept.get(&id).and_then(|kept| kept.load.length());
                    voice.asset_length = loaded;
                    loaded
                }
            }
        } else {
            None
        };
        let position = advanced(&last, &self.sound_regions, time, length);
        let placed = Some(spot);
        let place = self.sound_places.len() as u32;
        match spot {
            None => self.sound_places.push(RowPlace { position: [0.0; 3], path: 0, roll_off: NO_INDEX, kind: EmitterKind::None }),
            Some(s) => self.sound_places.push(RowPlace { position: s.position, path: emitter_path, roll_off: ro_idx.unwrap_or(NO_INDEX), kind: s.kind }),
        }
        let next = self.sound_log.len();
        let parent_ver = spot.filter(|s| s.kind == EmitterKind::BasePart).map(|s| state.dom.at(s.parent).version);
        let was_placed = matches!(voice.placed, Some(Some(_)));
        let now_placed = spot.is_some();
        if now_placed && !was_placed {
            self.placed_voices += 1;
        } else if was_placed && !now_placed {
            self.placed_voices -= 1;
        }
        voice.placed = placed;
        voice.last_row = next;
        voice.sound_name = sound_name;
        voice.sound_name_stamp = sound_name_stamp;
        voice.emitter_parent = emitter_parent;
        voice.emitter_path = emitter_path;
        voice.emitter_path_stamp = emitter_path_stamp;
        if let Some(s) = spot {
            voice.roll_off = (s.mode, s.min, s.max);
            voice.roll_off_version = ro_ver;
            voice.roll_off_idx = ro_idx.unwrap_or(NO_INDEX);
        } else {
            voice.roll_off_idx = NO_INDEX;
        }
        if let Some(pver) = parent_ver {
            voice.parent_version = pver;
            voice.parent_version_valid = true;
        } else {
            voice.parent_version_valid = false;
        }
        self.sound_log.push(SoundRow {
            time,
            volume: last.volume,
            group_volume: last.group_volume,
            speed: last.speed,
            position,
            frame: 0,
            voice: last.voice,
            sound: sound_name,
            sound_id: last.sound_id,
            playback_region: last.playback_region,
            loop_region: last.loop_region,
            place,
            graph: NO_INDEX,
            event: SoundEvent::Set,
            local: last.local,
            looped: last.looped,
        });
    }

    /// A SoundGroup's Volume or place changed: a `set` for each open voice whose group gain it changed, in voice order, then for
    /// each copy whose group's gain it changed ([`Inner::regroup_copies`]).
    fn regroup(&mut self, state: &State, reflection: &crate::Reflection, weak: &Weak<Engine>) {
        let mut changed: Vec<(u32, InstanceId)> =
            self.voices.iter().filter(|(id, voice)| world::sound::group_volume(state, **id) != voice.group_volume).map(|(&id, voice)| (voice.id, id)).collect();
        crate::sort::ord(&mut changed);
        for (_, id) in changed {
            self.hear(state, reflection, weak, id, world::sound::Change::Set);
        }
        if !self.grouped_copies.is_empty() {
            self.regroup_copies(state);
        }
    }

    /// The copies playing in a SoundGroup ([`GroupedCopy`]) whose group's gain changed: a `set` of each, its last row's with that
    /// gain and the playhead it has now, in voice order. A copy whose played part ended is let go; so is one whose group left the
    /// DataModel, after its `set` to no group (a 0.747 client's copy plays without one from then on, the group put back or not).
    #[inline(never)]
    fn regroup_copies(&mut self, state: &State) {
        let now = state.sched.time_on_frames();
        let mut copies = std::mem::take(&mut self.grouped_copies);
        copies.retain_mut(|copy| {
            if now >= copy.end {
                return false;
            }
            let gain = world::sound::copy_gain(state, copy.group);
            let last = self.sound_log[copy.row];
            let group_volume = round(gain.unwrap_or(1.0));
            if group_volume != last.group_volume {
                copy.row = self.sound_log.len();
                let position = round(copy.from + (now - copy.start) * copy.speed);
                self.sound_log.push(SoundRow { time: round(now), group_volume, position, frame: 0, event: SoundEvent::Set, ..last });
            }
            gain.is_some()
        });
        self.grouped_copies = copies;
    }
}

/// The sound log at a sample (`frame`): the first seeds a voice for each Sound heard before the recorder could hear it start; a
/// frame that ran over its length moved every heard playhead on with time() (it ran ahead of the frames), a `set` of each heard
/// voice where it is now; the rows since the last sample are this frame's.
fn sound_frame(inner: &mut Inner, state: &State, engine: &Engine, frame: u32) {
    if !inner.sounds_seeded {
        inner.sounds_seeded = true;
        let mut heard: Vec<InstanceId> = state.sounds.kept.iter().filter(|(id, kept)| kept.advancing && !inner.voices.contains_key(*id)).map(|(&id, _)| id).collect();
        crate::sort::ord(&mut heard);
        for id in heard {
            inner.hear_with(state, &engine.reflection, EngineRef::Ref(engine), id, world::sound::Change::Resume);
        }
        inner.game_ahead = state.sched.game_ahead();
    }
    let ahead = state.sched.game_ahead();
    if ahead != inner.game_ahead {
        inner.game_ahead = ahead;
        let mut heard: Vec<(u32, InstanceId)> = inner.voices.iter().filter(|(_, voice)| voice.heard).map(|(&id, voice)| (voice.id, id)).collect();
        crate::sort::ord(&mut heard);
        for (_, id) in heard {
            inner.hear_with(state, &engine.reflection, EngineRef::Ref(engine), id, world::sound::Change::Set);
        }
    }
    place_voices(inner, state, engine);
    graph_frame(inner, state, engine);
    for row in &mut inner.sound_log[inner.sound_framed..] {
        row.frame = frame;
    }
    inner.sound_framed = inner.sound_log.len();
}

/// The AudioPlayers heard through the audio graph at a sample (services/audio.rs graph_voices): each one's flat part and its part
/// through emitters and listeners are voices of their own; one that starts writes a `play`, one whose gain, speed, loop, regions,
/// asset, ears or effects changed or whose playhead jumped a `set`, one no longer heard a `stop` (an `end` at its natural end). A
/// spatial part's row has `groupVolume` 0 and its `ears`, so a reader that knows no ears hears nothing of it. A recording without an
/// AudioPlayer costs a counter read here, and its log is what it was.
fn graph_frame(inner: &mut Inner, state: &State, engine: &Engine) {
    if inner.graph_open.is_empty() && !crate::services::audio::any_players(state) {
        return;
    }
    let reflection = &engine.reflection;
    let voices = crate::services::audio::graph_voices(state, engine);
    let time = round(state.sched.time_on_frames());
    let by_player: FxHashMap<InstanceId, usize> = voices.iter().enumerate().map(|(index, voice)| (voice.player, index)).collect();
    let heard = |player: InstanceId, spatial: bool| {
        by_player.get(&player).is_some_and(|&index| if spatial { voices[index].ears.is_some() } else { voices[index].flat.is_some() })
    };
    // (those no longer heard close first, in the order they opened)
    let open = std::mem::take(&mut inner.graph_open);
    let mut kept = Vec::with_capacity(open.len());
    for entry in open {
        if heard(entry.player, entry.spatial) {
            kept.push(entry);
            continue;
        }
        let ended = crate::services::audio::ended(state, entry.player);
        let event = if ended { SoundEvent::End } else { SoundEvent::Stop };
        let graph = inner.push_graph(entry.last.extra);
        let played = entry.position + (time - entry.time) * entry.last.speed;
        let position = round(if ended { played.min(entry.until) } else { played });
        inner.push_graph_row(time, entry.voice, &entry.last, position, event, graph);
    }
    inner.graph_open = kept;
    let mut opened: FxHashMap<(InstanceId, bool), usize> =
        inner.graph_open.iter().enumerate().map(|(index, entry)| ((entry.player, entry.spatial), index)).collect();
    let stamp = (state.dom.structure_version, state.dom.name_version);
    for voice in &voices {
        // its strings, built again only when a name, the tree or its asset changed
        let (sound, sound_id) = match inner.graph_names.get(&voice.player) {
            Some(names) if names.stamp == stamp && *names.asset == *voice.asset.as_bytes() => (names.sound, names.sound_id),
            _ => {
                let sound = inner.sound_strings.intern_owned(state.dom.full_name(reflection, voice.player));
                let sound_id = inner.sound_strings.intern(&String::from_utf8_lossy(voice.asset.as_bytes()));
                inner.graph_names.insert(voice.player, GraphNames { stamp, asset: voice.asset.as_bytes().into(), sound, sound_id });
                (sound, sound_id)
            }
        };
        let effects = if voice.effects.is_empty() {
            0
        } else {
            let joined = voice.effects.iter().map(|&class| reflection.class(class).name.to_string()).collect::<Vec<_>>().join(",");
            inner.sound_strings.intern_owned(joined)
        };
        for spatial in [false, true] {
            let Some(group_volume) = (if spatial { voice.ears.map(|_| 0.0) } else { voice.flat }) else { continue };
            let ears = if spatial { voice.ears.map(|[left, right]| [round(left), round(right)]) } else { None };
            let last = GraphLast {
                volume: round(voice.volume),
                group_volume: round(group_volume),
                speed: round(voice.speed),
                looped: voice.looped,
                playback_region: voice.playback_region.map(|[a, b]| [round(a), round(b)]),
                loop_region: voice.loop_region.map(|[a, b]| [round(a), round(b)]),
                sound,
                sound_id,
                extra: GraphExtra { ears, effects },
            };
            let position = round(voice.position);
            let (event, number) = match opened.get(&(voice.player, spatial)).map(|&index| &mut inner.graph_open[index]) {
                None => {
                    inner.last_voice += 1;
                    opened.insert((voice.player, spatial), inner.graph_open.len());
                    inner.graph_open.push(GraphOpen {
                        player: voice.player,
                        spatial,
                        voice: inner.last_voice,
                        epoch: voice.epoch,
                        last,
                        position,
                        time,
                        until: voice.until,
                    });
                    (SoundEvent::Play, inner.last_voice)
                }
                Some(entry) if entry.epoch != voice.epoch || entry.last != last => {
                    (entry.epoch, entry.last, entry.position, entry.time, entry.until) = (voice.epoch, last, position, time, voice.until);
                    (SoundEvent::Set, entry.voice)
                }
                Some(entry) => {
                    // (no row: where it ends may be known only now its asset has loaded)
                    entry.until = voice.until;
                    continue;
                }
            };
            let graph = inner.push_graph(last.extra);
            inner.push_graph_row(time, number, &last, position, event, graph);
        }
    }
    // (the strings of players no longer heard go)
    if inner.graph_names.len() > voices.len() {
        inner.graph_names.retain(|player, _| by_player.contains_key(player));
    }
}

/// Where the heard voices are heard from at a sample (#80 D): each one heard from a part or an attachment, and each that moved in
/// the hierarchy since the last sample, placed again; a `set` for each placed anew ([`Inner::moved`]), in voice order. A voice
/// that keeps still, or that never was heard from a part or an attachment and did not move, costs nothing here.
fn place_voices(inner: &mut Inner, state: &State, engine: &Engine) {
    if inner.placed_voices == 0 && inner.reparented.is_empty() {
        return;
    }
    let reparented = std::mem::take(&mut inner.reparented);
    if inner.voices.is_empty() {
        return;
    }
    // SoundService settings and Sound roll-off version are shared by every placed voice this frame.
    let service_vals = inner.service_sound_settings(state);
    let ro_ver = inner.roll_off_version;
    let mut look = std::mem::take(&mut inner.place_scratch);
    look.clear();
    if inner.placed_voices > 0 {
        for (&id, voice) in &inner.voices {
            if voice.heard && let Some(Some(prev)) = voice.placed {
                // Unchanged BasePart + unchanged Sound roll-off + unchanged SoundService: guaranteed identical Spot (skip before sorting).
                if prev.kind == EmitterKind::BasePart
                    && state.dom.parent_of(id) == Some(prev.parent)
                    && voice.parent_version_valid
                    && voice.parent_version == state.dom.at(prev.parent).version
                    && voice.roll_off_version == ro_ver
                    && prev.scale == service_vals.0
                    && prev.doppler == service_vals.1
                    && prev.factor == service_vals.2
                {
                    continue;
                }
                look.push((voice.id, id));
            }
        }
    }
    let has_reparented = !reparented.is_empty();
    for id in reparented {
        if let Some(voice) = inner.voices.get(&id)
            && voice.heard
            && !matches!(voice.placed, Some(Some(_)))
        {
            look.push((voice.id, id));
        }
    }
    if look.is_empty() {
        inner.place_scratch = look;
        return;
    }
    crate::sort::ord(&mut look);
    if has_reparented {
        look.dedup();
    }
    let time = round(state.sched.time_on_frames());
    let now_stamp = (state.dom.structure_version, state.dom.name_version);
    let reflection = &engine.reflection;
    for &(_, id) in &look {
        let Some(names) = inner.spot_names.as_ref() else { break };
        let cframe_name = names.cframe;
        enum Check {
            Done,
            Moved(Option<Spot>),
            General,
        }
        let check = {
            let Inner { voices, sound_log, sound_places, sound_regions, spatial, .. } = inner;
            if let Some(voice) = voices.get_mut(&id)
                && let Some(Some(prev)) = voice.placed
                && prev.kind == EmitterKind::BasePart
                && state.dom.parent_of(id) == Some(prev.parent)
            {
                let parent_ver = state.dom.at(prev.parent).version;
                let position = part_position(state, cframe_name, prev.parent);
                let (mode, min, max) = if voice.roll_off_version == ro_ver {
                    voice.roll_off
                } else {
                    read_roll_off(state, reflection, names, id)
                };
                let same_ro = (mode, min, max) == (prev.mode, prev.min, prev.max)
                    && prev.scale == service_vals.0
                    && prev.doppler == service_vals.1
                    && prev.factor == service_vals.2;
                if same_ro && position == prev.position {
                    voice.parent_version = parent_ver;
                    voice.parent_version_valid = true;
                    voice.roll_off = (mode, min, max);
                    voice.roll_off_version = ro_ver;
                    Check::Done
                } else if same_ro
                    && voice.sound_name_stamp == now_stamp
                    && voice.emitter_parent == Some(prev.parent)
                    && voice.emitter_path_stamp == now_stamp
                    && voice.roll_off_idx != NO_INDEX
                    && let Some(&last) = sound_log.get(voice.last_row)
                {
                    // Fused fast path for a moving BasePart whose Sound name, emitter path, roll-off, and SoundService
                    // settings are unchanged: single `voices` lookup, cached asset length, 40-byte `RowPlace` push.
                    let length = if last.looped || last.playback_region != NO_INDEX {
                        match voice.asset_length {
                            some @ Some(_) => some,
                            None => {
                                let loaded = state.sounds.kept.get(&id).and_then(|kept| kept.load.length());
                                voice.asset_length = loaded;
                                loaded
                            }
                        }
                    } else {
                        None
                    };
                    let play_pos = advanced(&last, sound_regions, time, length);
                    let place = sound_places.len() as u32;
                    sound_places.push(RowPlace {
                        position,
                        path: voice.emitter_path,
                        roll_off: voice.roll_off_idx,
                        kind: EmitterKind::BasePart,
                    });
                    let next = sound_log.len();
                    voice.placed = Some(Some(Spot { position, ..prev }));
                    voice.last_row = next;
                    voice.parent_version = parent_ver;
                    voice.parent_version_valid = true;
                    voice.roll_off_version = ro_ver;
                    *spatial = true;
                    sound_log.push(SoundRow {
                        time,
                        position: play_pos,
                        frame: 0,
                        place,
                        event: SoundEvent::Set,
                        ..last
                    });
                    Check::Done
                } else {
                    Check::Moved(Some(Spot {
                        kind: EmitterKind::BasePart,
                        parent: prev.parent,
                        position,
                        mode,
                        min,
                        max,
                        scale: service_vals.0,
                        doppler: service_vals.1,
                        factor: service_vals.2,
                    }))
                }
            } else {
                Check::General
            }
        };
        match check {
            Check::Done => continue,
            Check::Moved(spot) => {
                inner.spatial |= spot.is_some();
                inner.moved(state, reflection, id, time, spot);
            }
            Check::General => {
                let spot = inner.spot(state, reflection, EngineRef::Ref(engine), id);
                let Some(voice) = inner.voices.get(&id) else { continue };
                if (spot.is_some() || voice.placed.is_some()) && voice.placed.as_ref().and_then(Option::as_ref) != spot.as_ref() {
                    inner.spatial |= spot.is_some();
                    inner.moved(state, reflection, id, time, spot);
                }
            }
        }
    }
    inner.place_scratch = look;
}

/// events.json's `listener`: where the recorded world hears from now (world/sound.rs [`world::sound::Listener`], read as a 0.747
/// client hears: the frame's CurrentCamera, a CFrame given, an object's position turned as the camera is, an object's CFrame; a
/// Model's pivot), an entry where it changed. An object that is gone leaves the last entry standing.
fn listen(inner: &mut Inner, state: &State, engine: &Engine, camera: Affine3A) {
    use world::sound::Listener;
    let cframe_name = inner.spot_names.as_ref().map_or_else(|| world::cframe_name(engine), |names| names.cframe);
    let object = |id: InstanceId| -> Option<Affine3A> {
        let class = state.dom.get(id)?.class;
        if engine.reflection.is_a(class, "BasePart") {
            Some(frame::affine_of(state.dom.raw_get(id, cframe_name)))
        } else if engine.reflection.is_a(class, "Model") {
            Some(world::model_pivot(state, engine, id))
        } else {
            None
        }
    };
    let cframe = match &state.sounds.listener {
        Listener::Camera => Some(camera),
        Listener::CFrame(cframe) => Some(**cframe),
        Listener::ObjectPosition(id) => object(*id).map(|at| Affine3A { matrix3: camera.matrix3, translation: at.translation }),
        Listener::ObjectCFrame(id) => object(*id),
    };
    let Some(cframe) = cframe.filter(finite_affine) else { return };
    if inner.last_listener_cframe.is_some_and(|last| same_affine_bits(&last, &cframe)) {
        return;
    }
    inner.last_listener_cframe = Some(cframe);
    let numbers = cframe_numbers(&cframe);
    if inner.listener.last().is_none_or(|(_, last)| *last != numbers) {
        inner.listener.push((round(state.sched.time_on_frames()), numbers));
    }
}

fn time_of(inner: &Inner, frame: u32) -> f64 {
    if let Some(&at) = inner.times.as_ref().and_then(|times| times.get((frame as usize).wrapping_sub(1))) {
        return round(at);
    }
    round(frame as f64 / inner.fps.max(1.0))
}

fn class_name(engine: &Engine, class: ClassId) -> &str {
    &engine.reflection.class(class).name
}

fn is_a(engine: &Engine, class: ClassId, name: &str) -> bool {
    engine.reflection.is_a(class, name)
}

/// The tracked properties of a class, each paired with its precomputed `content_sibling` (if any).
fn tracked(inner: &mut Inner, engine: &Engine, class: ClassId) -> TrackedList {
    if let Some(found) = inner.tracked.get(&class) {
        return found.clone();
    }
    let mut list: Vec<(NameId, Track, Option<NameId>)> = Vec::new();
    for (owner, properties) in VISUAL {
        if !is_a(engine, class, owner) {
            continue;
        }
        for (property, track) in properties.iter() {
            if let Some(name) = engine.reflection.name_id(property) {
                inner.property_names.insert(name, property.to_string());
                let engine_only = crate::reflection::ENGINE_ONLY.contains(property);
                if engine.reflection.class_property(class, name).is_some() || *track == Track::Attachment || engine_only {
                    let sibling = engine.reflection.content_sibling(class, name);
                    list.retain(|(n, _, _)| *n != name);
                    list.push((name, *track, sibling));
                }
            }
        }
    }
    let list: Arc<[(NameId, Track, Option<NameId>)]> = list.into();
    inner.tracked.insert(class, list.clone());
    list
}

/// The instance references the scene file holds for a class: its serialized Ref properties (a beam's
/// and a trail's attachments, a model's PrimaryPart, a GUI's Adornee, a constraint's parts).
fn reference_names(inner: &mut Inner, engine: &Engine, class: ClassId) -> Arc<[NameId]> {
    if let Some(found) = inner.reference_names.get(&class) {
        return found.clone();
    }
    let mut names: Vec<NameId> = Vec::new();
    let player = class_name(engine, class) == "Player";
    for (property, data_type) in encode::serialized_properties(class_name(engine, class)) {
        if !matches!(data_type, rbx_reflection::DataType::Value(dom::VariantType::Ref)) || matches!(&*property, "Parent") || (player && PLAYER_REFS.contains(&&*property)) {
            continue;
        }
        if let Some(name) = engine.reflection.name_id(&property) {
            inner.property_names.insert(name, property.to_string());
            names.push(name);
        }
    }
    let names: Arc<[NameId]> = names.into();
    inner.reference_names.insert(class, names.clone());
    names
}

/// Records an instance reference's value at `frame` when it changed (the latest in a frame wins).
fn change_reference(record: &mut Record, slot: usize, now: Option<InstanceId>, frame: u32) {
    let (name, last) = record.refs[slot];
    if last == now {
        return;
    }
    record.refs[slot].1 = now;
    match record.ref_changes.iter_mut().rev().take_while(|change| change.0 == frame).find(|change| change.1 == name) {
        Some(change) => change.2 = now,
        None => record.ref_changes.push((frame, name, now)),
    }
}

/// Whether a part is Glass: past Transparency 1 Glass still draws, bending and hiding what is behind
/// it, when a Highlight is under it (measured with ror: Balls at Transparency 1, 1.5 and 3 with
/// disabled Highlights), and effects can keep a disabled Highlight under their distortion bubbles. Transparency 1 does not hide it: it leaves the world instead.
fn is_glass(state: &State, engine: &Engine, id: InstanceId) -> bool {
    let (Some(name), Some(glass)) = (engine.reflection.name_id("Material"), engine.reflection.enum_item("Material", "Glass")) else {
        return false;
    };
    state.dom.raw_get(id, name).and_then(Value::as_enum) == Some(glass)
}

fn visibility_of(engine: &Engine, class: ClassId) -> Visibility {
    let name = class_name(engine, class);
    if is_a(engine, class, "BasePart") || is_a(engine, class, "Decal") {
        Visibility::Transparency
    } else if SWITCHABLE.iter().any(|c| is_a(engine, class, c)) || is_a(engine, class, "Light") {
        Visibility::Switch { clear: CLEARABLE.contains(&name) }
    } else if name == "SurfaceAppearance" {
        Visibility::Detach
    } else if is_a(engine, class, "LayerCollector") || name == "UIStroke" || name == "UIGradient" {
        Visibility::Enabled
    } else if is_a(engine, class, "GuiObject") {
        Visibility::Visible
    } else if MODIFIERS.iter().any(|c| is_a(engine, class, c)) {
        Visibility::Detach
    } else {
        Visibility::None
    }
}

/// Whether `id` was in the world at the last walk (and is recorded).
#[inline]
fn is_present(inner: &Inner, id: &InstanceId) -> bool {
    inner.by_id.get(id).is_some_and(|&index| inner.present.get(index).copied().unwrap_or(false))
}

fn walk_of(inner: &mut Inner, engine: &Engine, class: ClassId) -> Walk {
    // (known per class: a walk asks for each of a map's 20,000 instances)
    let slot = class as usize;
    if inner.walks_by_class.len() <= slot {
        inner.walks_by_class.resize(slot + 1, None);
    }
    *inner.walks_by_class[slot].get_or_insert_with(|| {
        if SKIPPED.iter().any(|c| is_a(engine, class, c)) {
            Walk::Skip
        } else if CLOSED.iter().any(|c| is_a(engine, class, c)) {
            Walk::Closed
        } else {
            Walk::Open
        }
    })
}

/// A ViewportFrame's CurrentCamera, when it has one.
fn viewport_camera(state: &State, engine: &Engine, frame: InstanceId) -> Option<InstanceId> {
    let name = engine.reflection.name_id("CurrentCamera")?;
    state.dom.raw_get(frame, name).and_then(Value::as_instance).filter(|&camera| state.dom.get(camera).is_some())
}

/// A camera as a ViewportFrame saves it: (property, file value, playback value) of CameraCFrame and
/// CameraFieldOfView (a window's skewed CFrame kept as it is).
fn camera_values(state: &State, engine: &Engine, camera: InstanceId) -> Vec<(NameId, Variant, Json)> {
    let mut values = Vec::new();
    let read = |name: &str| engine.reflection.name_id(name).and_then(|n| state.dom.raw_get(camera, n));
    if let Some(name) = engine.reflection.name_id("CameraCFrame") {
        let transform = frame::affine_of(read("CFrame"));
        values.push((name, Variant::CFrame(frame::from_affine(&transform)), cframe_json(&transform)));
    }
    if let (Some(name), Some(fov)) = (engine.reflection.name_id("CameraFieldOfView"), read("FieldOfView").and_then(Value::as_number)) {
        values.push((name, Variant::Float32(fov as f32), json!(round(fov))));
    }
    values
}

/// A Camera in the world, outside any GUI (`id` is in the Workspace): not recorded itself, but what is parented to it is drawn
/// in the world as Roblox draws it (local-only content, such as a game's client-only world folders), recorded as roots. Measured
/// on a rendered 0.747 client (roblox-sim): the children of a Camera in the Workspace draw whether it is the CurrentCamera or
/// not, a direct child of the Workspace or in a Folder; a camera out of the Workspace draws none, the CurrentCamera too.
fn is_world_camera(state: &State, engine: &Engine, id: InstanceId) -> bool {
    if !is_a(engine, state.dom.at(id).class, "Camera") {
        return false;
    }
    let workspace = engine.world().workspace;
    let mut at = state.dom.parent_of(id);
    while let Some(node) = at {
        if node == workspace {
            return true;
        }
        if is_a(engine, state.dom.at(node).class, "GuiBase") {
            return false;
        }
        at = state.dom.parent_of(node);
    }
    false
}

/// The Workspace's Terrain: its voxels are not recorded, but what is parented to it is drawn in the
/// world as Roblox draws it (measured in a capture Studio 2026-10-17: a Neon part and its particles
/// under workspace.Terrain draw), recorded as roots. Effect modules can clone their meshes into it.
fn is_drawn_terrain(state: &State, engine: &Engine, id: InstanceId) -> bool {
    let world = engine.world();
    state.dom.parent_of(id) == Some(world.workspace) && is_a(engine, state.dom.at(id).class, "Terrain")
}

/// What finds the Terrain's Clouds: the Clouds and Terrain classes and the Workspace.
#[derive(Clone, Copy)]
struct TerrainClouds {
    clouds: ClassId,
    terrain: ClassId,
    workspace: InstanceId,
}

impl TerrainClouds {
    fn of(engine: &Engine) -> Option<Self> {
        Some(Self { clouds: engine.reflection.class_id("Clouds")?, terrain: engine.reflection.class_id("Terrain")?, workspace: engine.world().workspace })
    }

    /// Whether `id` is a Clouds in the Workspace's Terrain: the Terrain's clouds, whatever its name
    /// (Roblox's documentation: a Clouds draws only as the Terrain's child).
    fn holds(self, state: &State, id: InstanceId) -> bool {
        let Some(instance) = state.dom.get(id).filter(|instance| instance.class == self.clouds) else { return false };
        instance.parent.and_then(|parent| state.dom.get(parent)).is_some_and(|terrain| terrain.class == self.terrain && terrain.parent == Some(self.workspace))
    }
}

/// Transparency as drawn: LocalTransparencyModifier over Transparency.
struct HotNames {
    transparency: Option<NameId>,
    local_modifier: Option<NameId>,
    cframe: Option<NameId>,
    fov: Option<NameId>,
    current_camera: Option<NameId>,
}

fn hot_names(reflection: &crate::Reflection) -> Option<&'static HotNames> {
    static CACHE: std::sync::OnceLock<(u64, HotNames)> = std::sync::OnceLock::new();
    let id = reflection.unique();
    if let Some((cached_id, names)) = CACHE.get() {
        return (*cached_id == id).then_some(names);
    }
    if crate::Reflection::shared().ok().is_none_or(|shared| shared.unique() != id) {
        return None;
    }
    let (cached_id, names) = CACHE.get_or_init(|| {
        (
            id,
            HotNames {
                transparency: reflection.name_id("Transparency"),
                local_modifier: reflection.name_id("LocalTransparencyModifier"),
                cframe: reflection.name_id("CFrame"),
                fov: reflection.name_id("FieldOfView"),
                current_camera: reflection.name_id("CurrentCamera"),
            },
        )
    });
    (*cached_id == id).then_some(names)
}

#[inline]
fn effective_transparency(state: &State, engine: &Engine, id: InstanceId) -> f64 {
    let (t_id, m_id) = match hot_names(&engine.reflection) {
        Some(n) => (n.transparency, n.local_modifier),
        None => (engine.reflection.name_id("Transparency"), engine.reflection.name_id("LocalTransparencyModifier")),
    };
    let t = t_id.and_then(|n| state.dom.number(id, n)).unwrap_or(0.0);
    let m = m_id.and_then(|n| state.dom.number(id, n)).unwrap_or(0.0);
    1.0 - (1.0 - t) * (1.0 - m)
}

/// A part's or decal's LocalTransparencyModifier (0 for anything else).
fn local_modifier(state: &State, engine: &Engine, id: InstanceId) -> f64 {
    let m_id = match hot_names(&engine.reflection) {
        Some(n) => n.local_modifier,
        None => engine.reflection.name_id("LocalTransparencyModifier"),
    };
    m_id.and_then(|n| state.dom.number(id, n)).unwrap_or(0.0)
}

/// The value a tracked property is recorded as (None: it cannot be played back).
fn current(state: &State, engine: &Engine, id: InstanceId, name: NameId, track: Track) -> Option<Json> {
    if track == Track::Effective {
        return Some(json!(round(effective_transparency(state, engine, id))));
    }
    // a Content property is a view of its string asset id (MeshPart.TextureContent: TextureID)
    let class = state.dom.at(id).class;
    if let Some(sibling) = engine.reflection.content_sibling(class, name) {
        let uri = state.dom.raw_get(id, sibling).and_then(|value| match value {
            Value::String(uri) => Some(uri.to_string()),
            _ => None,
        }).unwrap_or_default();
        // (a relative local file as the file the engine read: encode::local_uri)
        return Some(json!(encode::local_uri(engine, &uri).unwrap_or(uri)));
    }
    // (what a client draws: a styled property's styled value, ST3)
    let value = drawn(state, id, name)?;
    let content = matches!(value, Value::Content(_))
        || engine.reflection.class_property(class, name).is_some_and(|property| property.engine_type == crate::reflection::EngineType::ContentId);
    match to_json(engine, value)? {
        Json::String(uri) if content => Some(json!(encode::local_uri(engine, &uri).unwrap_or(uri))),
        other => Some(other),
    }
}

/// The tracked Content views of a string asset id a script wrote (TextureID: TextureContent), which
/// the write changed too.
fn content_views(inner: &mut Inner, engine: &Engine, class: ClassId, written: NameId) -> Vec<(NameId, Track)> {
    tracked(inner, engine, class).iter().copied().filter_map(|(name, track, sibling)| (sibling == Some(written)).then_some((name, track))).collect()
}

/// Two positions or rotations apart (a moved CFrame).
fn differs(a: &Affine3A, b: &Affine3A) -> bool {
    (a.translation - b.translation).abs().max_element() > 1e-4 || (a.matrix3 - b.matrix3).to_cols_array().iter().any(|v| v.abs() > 1e-5)
}

/// Where an attachment is drawn: a bone where its Transform puts it (TransformedWorldCFrame), as an
/// Animator's pose moves the skinned meshes it drives.
fn drawn_cframe(state: &State, engine: &Engine, id: InstanceId) -> Affine3A {
    if is_a(engine, state.dom.at(id).class, "Bone") { world::transformed_world_cframe(state, engine, id) } else { world::world_cframe(state, engine, id) }
}

/// A bone its own Transform moves off its CFrame.
fn posed_bone(state: &State, engine: &Engine, id: InstanceId) -> bool {
    is_a(engine, state.dom.at(id).class, "Bone")
        && engine.reflection.name_id("Transform").is_some_and(|name| differs(&frame::affine_of(state.dom.raw_get(id, name)), &Affine3A::IDENTITY))
}

fn finite_affine(transform: &Affine3A) -> bool {
    transform.matrix3.is_finite() && transform.translation.is_finite()
}

/// A unique name for a copy under `parent` (the file's roots for None): siblings sharing a name
/// get `~2`, `~3`, ... so every playback path names one instance.
fn unique_name(inner: &mut Inner, parent: Option<usize>, name: &str) -> String {
    use std::fmt::Write;
    let entry = inner.names.entry(parent).or_default();
    if !entry.used.contains(name) {
        let owned = name.to_string();
        entry.used.insert(owned.clone());
        return owned;
    }
    let mut count = entry.next.get(name).copied().unwrap_or(2);
    let mut candidate = String::with_capacity(name.len() + 8);
    loop {
        candidate.clear();
        candidate.push_str(name);
        candidate.push('~');
        let _ = write!(&mut candidate, "{count}");
        if !entry.used.contains(&candidate) {
            break;
        }
        count += 1;
    }
    entry.used.insert(candidate.clone());
    if let Some(slot) = entry.next.get_mut(name) {
        *slot = count + 1;
    } else {
        entry.next.insert(name.to_string(), count + 1);
    }
    candidate
}

/// A name as a step of a playback path (ror's path syntax: quoted when dots, brackets or edge
/// spaces would split or trim it).
fn segment(name: &str) -> String {
    if name.is_empty() || name.contains(['.', '[', ']']) || name.starts_with(' ') || name.ends_with(' ') {
        let quote = if name.contains('"') { '\'' } else { '"' };
        format!("[{quote}{name}{quote}]")
    } else {
        name.to_string()
    }
}

fn join(path: Option<&str>, name: &str) -> String {
    let piece = segment(name);
    match path {
        None => piece,
        Some(path) if piece.starts_with('[') => format!("{path}{piece}"),
        Some(path) => format!("{path}.{piece}"),
    }
}

/// Precomputes the per-class reflection and tracking metadata once per `ClassId` so `snapshot`
/// and `appear` avoid repeated `rbx_reflection_database` walks, sorting, and string interning.
fn snapshot_plan(inner: &mut Inner, engine: &Engine, class: ClassId) -> Arc<SnapshotPlan> {
    if let Some(found) = inner.plans.get(&class) {
        return found.clone();
    }
    let class_name = class_name(engine, class);
    // the builder sets the name, the parent and the class, and the attributes and tags are written below
    let reserved = |property: &str| matches!(property, "Parent" | "Name" | "ClassName" | "Tags" | "Attributes" | "Source");
    let mut serialized = Vec::new();
    let mut serialized_names: FxHashSet<&str> = FxHashSet::default();
    for (property, data_type) in encode::serialized_properties(class_name) {
        // (a player's Character and Team: written from what the recorder follows, PlayerTrack)
        if reserved(&property) || (class_name == "Player" && PLAYER_REFS.contains(&&*property)) {
            continue;
        }
        // a view whose value lives in another property: UICorner's CornerRadius reads TopLeftRadius
        // (services/mod.rs, measured); a Humanoid's Health is saved as Health_XML, as Studio saves it
        let own = engine.reflection.name_id(&property);
        let stored = match (class_name, &*property) {
            ("UICorner", "CornerRadius") => K::TopLeftRadius as NameId,
            ("IntConstrainedValue" | "DoubleConstrainedValue", "value") => K::Value as NameId,
            (_, "Health_XML") => match engine.reflection.name_id("Health") {
                Some(health) => health,
                None => continue,
            },
            _ => match own {
                Some(name) => name,
                None => continue,
            },
        };
        let name = own.unwrap_or(stored);
        let sibling = engine.reflection.content_sibling(class, name);
        let is_ref = matches!(data_type, rbx_reflection::DataType::Value(dom::VariantType::Ref));
        let dom_name = ustr(&property);
        serialized_names.insert(dom_name.as_str());
        serialized.push(SerializedProp { dom_name, stored, sibling, data_type, is_ref });
    }
    // serialized in Studio's dump but unknown to rbx-dom's database (every property of a class it does
    // not know, such as UIShadow, Name among them)
    let info = engine.reflection.class(class);
    let mut extra_raw: Vec<(&str, NameId, crate::reflection::EngineType)> = info
        .properties
        .iter()
        .filter_map(|(&name, &index)| {
            let property = engine.reflection.property(index);
            let text = engine.reflection.name(name);
            (property.serialized
                && !reserved(text)
                && encode::dom_property(class_name, text).is_none()
                && !serialized_names.contains(text))
            .then_some((text, name, property.engine_type))
        })
        .collect();
    crate::sort::by(&mut extra_raw, |a, b| a.0.cmp(b.0));
    let extra: Vec<ExtraProp> = extra_raw
        .into_iter()
        .map(|(text, name, engine_type)| ExtraProp {
            dom_name: ustr(text),
            name,
            sibling: engine.reflection.content_sibling(class, name),
            engine_type,
        })
        .collect();
    let known_attrs = encode::dom_property(class_name, "Attributes").is_some();
    let tracked_list = tracked(inner, engine, class);
    let transp = transparency_name(engine);
    let tracked_props: Vec<TrackedProp> = tracked_list
        .iter()
        .filter(|&&(_, track, _)| !matches!(track, Track::Motion | Track::Attachment))
        .map(|&(name, track, sibling)| TrackedProp {
            name,
            track,
            sibling: if track == Track::Effective { None } else { sibling },
            is_content_id: engine
                .reflection
                .class_property(class, name)
                .is_some_and(|property| property.engine_type == crate::reflection::EngineType::ContentId),
            file_key: if track == Track::Effective { transp } else { name },
        })
        .collect();
    let plan = Arc::new(SnapshotPlan {
        serialized,
        extra,
        known_attrs,
        visibility: visibility_of(engine, class),
        is_part: is_a(engine, class, "BasePart"),
        is_attachment: is_a(engine, class, "Attachment"),
        is_bone: is_a(engine, class, "Bone"),
        is_viewport: class_name == "ViewportFrame",
        is_explosion: class_name == "Explosion",
        tracked: tracked_props,
    });
    inner.plans.insert(class, plan.clone());
    plan
}

/// The copy of `id` as it is now: its serialized properties (as rbx-dom names and stores them, then
/// those only Studio's newer dump serializes, such as a UICorner's per-corner radii), references,
/// attributes and tags.
#[inline(never)]
fn snapshot(state: &State, engine: &Engine, id: InstanceId, plan: &SnapshotPlan) -> (Vec<(Ustr, Variant)>, Vec<(Ustr, InstanceId)>) {
    let mut properties = Vec::with_capacity(plan.serialized.len() + plan.extra.len());
    let mut references = Vec::new();
    for prop in &plan.serialized {
        if prop.is_ref {
            if let Some(Value::Instance(target)) = state.dom.raw_get(id, prop.stored) {
                references.push((prop.dom_name, *target));
            }
            continue;
        }
        let variant = if let Some(sibling) = prop.sibling
            && let Some(Value::String(uri)) = state.dom.raw_get(id, sibling)
        {
            encode::content_uri_to_variant(uri, prop.data_type)
        } else {
            drawn(state, id, prop.stored).and_then(|value| encode::to_variant(engine, value, prop.data_type, &|_| None))
        };
        if let Some(mut variant) = variant {
            encode::localize(engine, &mut variant);
            properties.push((prop.dom_name, variant));
        }
    }
    for prop in &plan.extra {
        let variant = if let Some(sibling) = prop.sibling
            && let Some(Value::String(uri)) = state.dom.raw_get(id, sibling)
        {
            Some(encode::content_uri_untyped(uri))
        } else {
            drawn(state, id, prop.name).and_then(|value| encode::untyped_variant(engine, value, prop.engine_type))
        };
        if let Some(mut variant) = variant {
            encode::localize(engine, &mut variant);
            properties.push((prop.dom_name, variant));
        }
    }
    let instance = state.dom.at(id);
    // what the model it came from held that the engine does not model (a mesh's physics data, ...)
    if let Some(unmodeled) = &instance.cold().unmodeled {
        for (name, mut value) in unmodeled.iter() {
            if !properties.iter().any(|(property, _)| property.as_str() == name) {
                encode::localize(engine, &mut value);
                properties.push((ustr(name), value));
            }
        }
    }
    // rbx-binary writes attributes and tags only through its database's Instance entry
    if plan.known_attrs && !instance.cold().attributes.is_empty() {
        let mut attributes = dom::Attributes::new();
        for (key, value) in &instance.cold().attributes {
            if let Some(variant) = attribute_variant(engine, value) {
                attributes.insert(key.to_str_lossy().into_owned(), variant);
            }
        }
        properties.push((ustr("Attributes"), Variant::Attributes(attributes)));
    }
    if plan.known_attrs && !instance.cold().tags.is_empty() {
        let tags: Vec<String> = instance.cold().tags.iter().map(|t| t.to_str_lossy().into_owned()).collect();
        properties.push((ustr("Tags"), Variant::Tags(tags.into())));
    }
    (properties, references)
}

pub(crate) fn attribute_variant(engine: &Engine, value: &Value) -> Option<Variant> {
    Some(match value {
        Value::Bool(b) => Variant::Bool(*b),
        Value::Number(n) => Variant::Float64(*n),
        Value::String(s) => Variant::String(s.to_str_lossy().into_owned()),
        Value::Vector3(v) => Variant::Vector3(*v),
        Value::Vector2(v) => Variant::Vector2(*v),
        Value::Color3(c) => Variant::Color3(*c),
        Value::UDim(u) => Variant::UDim(*u),
        Value::UDim2(u) => Variant::UDim2(*u),
        Value::Rect(r) => Variant::Rect(*r),
        Value::NumberRange(r) => Variant::NumberRange(*r),
        Value::NumberSequence(s) => Variant::NumberSequence((**s).clone()),
        Value::ColorSequence(s) => Variant::ColorSequence((**s).clone()),
        Value::EnumItem(item) => Variant::Enum(dom::Enum::from_u32(engine.reflection.enum_item_info(*item).value as u32)),
        Value::Dom(v) => (**v).clone(),
        _ => return None,
    })
}

/// Records a change of `name` at the current frame (the latest value in a frame wins).
fn change(record: &mut Record, name: NameId, track: Track, value: Json, frame: u32) {
    let previous = record.last.get(&name).or_else(|| record.file.get(&name));
    if previous == Some(&value) {
        return;
    }
    record.last.insert(name, value.clone());
    let list = match record.changes.iter_mut().find(|(n, _, _)| *n == name) {
        Some((_, _, list)) => list,
        None => {
            record.changes.push((name, track, Vec::new()));
            &mut record.changes.last_mut().unwrap().2
        }
    };
    match list.last_mut() {
        Some(last) if last.0 == frame => last.1 = value,
        _ => list.push((frame, value)),
    }
}

fn add_motion(record: &mut Record, frame: u32, cframe: Affine3A, warnings: &mut Vec<String>) {
    if !finite_affine(&cframe) {
        let warning = format!("a CFrame with a NaN or an infinity was written to {}: it is drawn where it last was", record.path);
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
        return;
    }
    if let Some(last) = record.motion.last_mut() {
        if last.0 == frame {
            last.1 = cframe;
            return;
        }
    }
    let previous = record.motion.last().map(|(_, c)| *c).or(record.rest).unwrap_or(Affine3A::IDENTITY);
    if !differs(&previous, &cframe) {
        return;
    }
    let last_frame = record.motion.last().map(|(f, _)| *f);
    if frame > record.appear && last_frame.is_none_or(|f| f + 1 < frame) {
        record.motion.push((frame - 1, previous));
    }
    record.motion.push((frame, cframe));
}

/// Where a carrier was at each frame of `from..to`: its track's last key at or before the frame, else its rest (a
/// frame it has neither for is left out). None when it has neither at `from`, where the carried offset is taken.
///
/// The key before `from` is found by halving and the keys after it are walked once, forward: the frames and the keys
/// are each passed once. Looked for from the track's end for every frame, a carrier with a key a frame cost the frames
/// times the keys (an attachment that starts its own track ten minutes into a recording, on a part that moved all the
/// while: 36,000 frames against 36,000 keys). A track's keys are in the order of their frames; one that is not is
/// searched as before.
fn carrier_history(motion: &[(u32, Affine3A)], rest: Option<Affine3A>, from: u32, to: u32) -> Option<Vec<(u32, Affine3A)>> {
    if !motion.windows(2).all(|pair| pair[0].0 <= pair[1].0) {
        let at = |f: u32| motion.iter().rev().find(|(key, _)| *key <= f).map(|(_, cframe)| *cframe).or(rest);
        at(from)?;
        return Some((from..to).filter_map(|f| at(f).map(|cframe| (f, cframe))).collect());
    }
    // (the first key after `from`: of several keys of one frame the last is the frame's, as the search from the end found it)
    let mut next = motion.partition_point(|(key, _)| *key <= from);
    let mut current = if next > 0 { motion[next - 1].1 } else { rest? };
    let mut history = Vec::with_capacity(to.saturating_sub(from) as usize);
    for f in from..to {
        while next < motion.len() && motion[next].0 <= f {
            current = motion[next].1;
            next += 1;
        }
        history.push((f, current));
    }
    Some(history)
}

/// An attachment or bone whose own track starts after it appeared (a Transform first set later, an
/// AnimationTrack starting mid-recording): until then it rode what carries it (the nearest ancestor
/// part, or an ancestor attachment with a track of its own) at the offset it appeared at. Its track
/// gets those frames, so the playback does not hold it at its first sample while its part moves.
fn backfill_carried(inner: &mut Inner, state: &State, engine: &Engine, index: usize, frame: u32) {
    let record = &inner.records[index];
    if !record.attachment || !record.motion.is_empty() || frame <= record.appear + 1 {
        return;
    }
    let Some(rest) = record.rest else { return };
    let appear = record.appear;
    let mut carrier = None;
    let mut current = state.dom.parent_of(record.id);
    while let Some(id) = current {
        let class = state.dom.at(id).class;
        let part = is_a(engine, class, "BasePart");
        if !part && !is_a(engine, class, "Attachment") {
            break;
        }
        if let Some(&found) = inner.by_id.get(&id) {
            if part || !inner.records[found].motion.is_empty() {
                carrier = Some(found);
                break;
            }
        }
        current = state.dom.parent_of(id);
    }
    let Some(carrier) = carrier else { return };
    let carried = &inner.records[carrier];
    if carried.motion.is_empty() {
        return;
    }
    let Some(history) = carrier_history(&carried.motion, carried.rest, appear, frame) else { return };
    let Some(&(_, base)) = history.first() else { return };
    let offset = base.inverse() * rest;
    let keys: Vec<(u32, Affine3A)> = history.into_iter().map(|(f, cframe)| (f, cframe * offset)).collect();
    let mut warnings = std::mem::take(&mut inner.warnings);
    for (f, cframe) in keys {
        add_motion(&mut inner.records[index], f, cframe, &mut warnings);
    }
    inner.warnings = warnings;
    if let Some(stream) = inner.stream.as_deref_mut() {
        stream.mark_motion(index);
    }
}

/// The parent record an instance's copy goes under: its parent's record, the file's roots for
/// the Workspace's children, Lighting's folder for Lighting's children; None when it is not
/// recorded at all (its parent was not).
fn parent_slot(inner: &Inner, state: &State, engine: &Engine, id: InstanceId) -> Option<(Option<usize>, bool)> {
    if let Some(adornee) = inner.adorned.get(&id) {
        return inner.by_id.get(adornee).map(|&index| (Some(index), inner.records[index].lighting_child));
    }
    if inner.screens.contains_key(&id) || inner.held.contains_key(&id) {
        return Some((None, false));
    }
    let parent = placed_parent(state, engine, id)?;
    // (most instances' parent is recorded: the Workspace, the drawn camera and Lighting never are)
    if let Some(&index) = inner.by_id.get(&parent) {
        return Some((Some(index), inner.records[index].lighting_child));
    }
    let world = engine.world();
    if Some(parent) == inner.drawn_camera && is_a(engine, state.dom.at(id).class, "PostEffect") {
        // a post effect in the camera draws exactly as one in Lighting (measured in Studio
        // 2026-10-17: a Camera's BloomEffect and ColorCorrectionEffect matched the Lighting's); only the CurrentCamera's,
        // wherever it is (a rendered 0.747 client: one under a camera with no parent made current drew, one under another
        // camera in the Workspace did not)
        return Some((None, true));
    }
    if parent == world.workspace || is_world_camera(state, engine, parent) || is_drawn_terrain(state, engine, parent) {
        return Some((None, false));
    }
    let lighting = super::services::find_service(engine, world.game, "Lighting");
    if Some(parent) == lighting {
        return Some((None, true));
    }
    inner.by_id.get(&parent).map(|&index| (Some(index), inner.records[index].lighting_child))
}

/// The instance an instance draws under: an adorned GUI's adornee, a ScreenGui's PlayerGui (whatever
/// Folder of it holds it), else its parent.
fn drawn_parent(inner: &Inner, state: &State, engine: &Engine, id: InstanceId) -> Option<InstanceId> {
    inner.adorned.get(&id).or_else(|| inner.screens.get(&id)).copied().or_else(|| placed_parent(state, engine, id))
}

/// The nearest instance above `id` that is not a Studio-only placeholder the recording passes over (one that draws; a folder or
/// model is drawn once something the run made is under it, [`push_holders`]).
fn placed_parent(state: &State, engine: &Engine, id: InstanceId) -> Option<InstanceId> {
    let mut parent = state.dom.parent_of(id)?;
    while state.dom.at(parent).has(flags::STUDIO_ONLY) && !holds(state, engine, parent) {
        parent = state.dom.parent_of(parent)?;
    }
    Some(parent)
}

/// A placeholder of a class that only holds what is under it (a folder, a model): drawn for what the run put in it.
fn holds(state: &State, engine: &Engine, id: InstanceId) -> bool {
    let class = state.dom.at(id).class;
    is_a(engine, class, "Folder") || is_a(engine, class, "Model")
}

/// Before `id` (not a placeholder), the placeholder folders and models above it that hold it, outermost first, once a walk
/// (parents first, as the walk lists everything).
fn push_holders(state: &State, engine: &Engine, id: InstanceId, now: &mut Vec<Listed>, listed: &mut Vec<InstanceId>, holders: &mut FxHashSet<InstanceId>) {
    let mut chain: Vec<InstanceId> = Vec::new();
    let mut at = state.dom.parent_of(id);
    while let Some(parent) = at.filter(|&parent| state.dom.at(parent).has(flags::STUDIO_ONLY)) {
        if holds(state, engine, parent) && !holders.contains(&parent) {
            chain.push(parent);
        }
        at = state.dom.parent_of(parent);
    }
    for &holder in chain.iter().rev() {
        holders.insert(holder);
        now.push(Listed::Instance(holder));
        listed.push(holder);
    }
}

/// A new record for `id`, appearing at the current frame.
fn appear(inner: &mut Inner, state: &State, engine: &Engine, id: InstanceId, parent: Option<usize>, lighting: bool) -> usize {
    let frame = inner.frame;
    let class = state.dom.at(id).class;
    let name = state.dom.at(id).name.to_str_lossy().into_owned();
    let lighting_root = lighting && parent.is_none();
    let screen = parent.is_none() && inner.screens.contains_key(&id);
    // (a player, a team or a stat: kept under the scene's Players or Teams)
    let held_root = if parent.is_none() { inner.held.get(&id).copied() } else { None };
    let holder = held_root.or_else(|| parent.and_then(|p| inner.records[p].holder));
    let unique = if lighting_root {
        unique_name(inner, Some(usize::MAX), &name)
    } else if screen {
        unique_name(inner, Some(usize::MAX - 1), &name)
    } else if let Some(root) = held_root {
        unique_name(inner, Some(if root == PLAYERS { usize::MAX - 2 } else { usize::MAX - 3 }), &name)
    } else {
        unique_name(inner, parent, &name)
    };
    let path = if lighting_root {
        join(Some(LIGHTING_FOLDER), &unique)
    } else if screen {
        join(Some(PLAYER_GUI), &unique)
    } else if let Some(root) = held_root {
        join(Some(root), &unique)
    } else {
        join(parent.map(|p| inner.records[p].path.as_str()), &unique)
    };
    let plan = snapshot_plan(inner, engine, class);
    let (properties, references) = snapshot(state, engine, id, &plan);
    let refs = reference_names(inner, engine, class).iter().map(|&name| (name, state.dom.raw_get(id, name).and_then(Value::as_instance))).collect();
    let visibility = if lighting_root {
        Visibility::Lighting
    } else if holder.is_some() {
        Visibility::Detach
    } else {
        plan.visibility
    };
    let visibility = if visibility == Visibility::Transparency && is_glass(state, engine, id) { Visibility::Detach } else { visibility };
    let is_part = plan.is_part;
    let is_attachment = plan.is_attachment;
    let rest = (is_part || is_attachment).then(|| world::world_cframe(state, engine, id));
    let mut record = Record {
        id,
        class,
        class_name: class_name(engine, class).to_string(),
        name: unique,
        path,
        parent,
        appear: frame,
        visibility,
        properties,
        references,
        file: FxHashMap::default(),
        last: FxHashMap::default(),
        changes: Vec::new(),
        emits: Vec::new(),
        clears: Vec::new(),
        refs,
        ref_changes: Vec::new(),
        rest: rest.filter(finite_affine),
        motion: Vec::new(),
        physics_from: None,
        physics_steered: false,
        parents: Vec::new(),
        parent_id: drawn_parent(inner, state, engine, id),
        home: if screen {
            PLAYER_GUI.to_string()
        } else if let Some(root) = held_root {
            root.to_string()
        } else {
            parent.map(|p| inner.records[p].path.clone()).unwrap_or_default()
        },
        lighting_child: lighting,
        screen,
        attachment: is_attachment,
        holder,
    };
    if rest.is_some_and(|r| !finite_affine(&r)) {
        inner.warnings.push(format!("{} appeared at a NaN or infinite CFrame: it is drawn where it next moves", record.path));
    }
    // a ViewportFrame's camera as Roblox files keep it: its CameraCFrame and CameraFieldOfView (the
    // CurrentCamera reference is not saved), followed as the camera moves (sample_changes)
    if plan.is_viewport {
        let index = inner.records.len();
        if let Some(camera) = viewport_camera(state, engine, id) {
            inner.viewports.entry(camera).or_default().push(index);
            for (name, variant, json) in camera_values(state, engine, camera) {
                let key = ustr(engine.reflection.name(name));
                record.properties.retain(|(property, _)| *property != key);
                record.properties.push((key, variant));
                record.file.insert(name, json);
            }
        }
    }
    // the file's values of what is tracked
    for prop in &plan.tracked {
        let value = if prop.track == Track::Effective {
            // the file holds the Transparency the client draws: files don't keep LocalTransparencyModifier, and a client draws
            // and shadows a part (and a decal) at 1 - (1 - T)(1 - M) (measured in a 0.747 client: ror P16 SH-2)
            let drawn = effective_transparency(state, engine, id);
            if local_modifier(state, engine, id) != 0.0 {
                let key = ustr("Transparency");
                match record.properties.iter_mut().find(|(property, _)| *property == key) {
                    Some(slot) => slot.1 = Variant::Float32(drawn as f32),
                    None => record.properties.push((key, Variant::Float32(drawn as f32))),
                }
            }
            Some(json!(round(drawn)))
        } else if let Some(sibling) = prop.sibling {
            let uri = state.dom.raw_get(id, sibling).and_then(|value| match value {
                Value::String(uri) => Some(uri.to_string()),
                _ => None,
            }).unwrap_or_default();
            Some(json!(encode::local_uri(engine, &uri).unwrap_or(uri)))
        } else if let Some(raw) = drawn(state, id, prop.name) {
            let content = prop.is_content_id || matches!(raw, Value::Content(_));
            to_json(engine, raw).map(|encoded| match encoded {
                Json::String(uri) if content => json!(encode::local_uri(engine, &uri).unwrap_or(uri)),
                other => other,
            })
        } else {
            None
        };
        if let Some(value) = value {
            record.file.insert(prop.file_key, value);
        }
    }
    // a player's DisplayName is set by the playback at the frame it appears: the scene file keeps none (rbx-dom does not
    // serialize it)
    let player = held_root == Some(PLAYERS);
    if player && let Some(display) = engine.reflection.name_id("DisplayName") {
        record.file.remove(&display);
        if let Some(value) = state.dom.raw_get(id, display).and_then(|raw| to_json(engine, raw)) {
            change(&mut record, display, Track::Plain, value, frame);
        }
    }
    // a FaceControls' values are set by the playback at the frame it appears: the scene file keeps none (Roblox does
    // not save them), so ror reads 0 for each until a set
    if is_a(engine, class, "FaceControls") {
        for prop in &plan.tracked {
            if record.file.get(&prop.file_key).and_then(Json::as_f64).is_some_and(|value| value != 0.0)
                && let Some(value) = record.file.remove(&prop.file_key)
            {
                change(&mut record, prop.file_key, Track::Plain, value, frame);
            }
        }
    }
    // hidden in the file until it appears, then shown by the playback (a Lighting child is kept in the
    // file's ~Lighting folder, so the playback moves it into Lighting even from the first frame)
    if frame > 0 || matches!(record.visibility, Visibility::Lighting) {
        hide_in_file(&mut record, engine);
        show(&mut record, state, engine, frame);
    }
    if plan.is_explosion && frame > 0 {
        record.emits.push((frame, 1.0, None));
    }
    // an attachment hanging off something that is not a part is not carried by a part's motion
    if is_attachment && !state.dom.parent_of(id).is_some_and(|p| is_a(engine, state.dom.at(p).class, "BasePart") || is_a(engine, state.dom.at(p).class, "Attachment")) {
        inner.sampled.insert(inner.records.len());
    }
    // a bone posed before it appears: the file holds its CFrame without the Transform
    if plan.is_bone && posed_bone(state, engine, id) {
        inner.sampled.insert(inner.records.len());
    }
    let index = inner.records.len();
    inner.records.push(record);
    inner.by_id.insert(id, index);
    if player {
        inner.players.push(PlayerTrack { record: index, refs: Default::default() });
    }
    index
}

fn transparency_name(engine: &Engine) -> NameId {
    hot_names(&engine.reflection).and_then(|n| n.transparency).unwrap_or_else(|| engine.reflection.name_id("Transparency").expect("Transparency"))
}

fn enabled_name(engine: &Engine) -> NameId {
    engine.reflection.name_id("Enabled").expect("Enabled")
}

fn visible_name() -> NameId {
    K::Visible as NameId
}

/// The file holds the copy hidden (it appears later).
fn hide_in_file(record: &mut Record, engine: &Engine) {
    let set = |record: &mut Record, property: &str, variant: Variant, name: NameId, encoded: Json| {
        let key = ustr(property);
        record.properties.retain(|(p, _)| *p != key);
        record.properties.push((key, variant));
        record.file.insert(name, encoded);
    };
    match record.visibility {
        Visibility::Transparency => set(record, "Transparency", Variant::Float32(1.0), transparency_name(engine), json!(1.0)),
        Visibility::Switch { .. } | Visibility::Enabled => set(record, "Enabled", Variant::Bool(false), enabled_name(engine), json!(false)),
        Visibility::Visible => set(record, "Visible", Variant::Bool(false), visible_name(), json!(false)),
        Visibility::Detach => record.parents.push((0, None, String::new())),
        Visibility::Lighting | Visibility::None => {}
    }
}

/// The playback shows the copy as it is now (at its appearance, or coming back).
fn show(record: &mut Record, state: &State, engine: &Engine, frame: u32) {
    match record.visibility {
        Visibility::Transparency => change(record, transparency_name(engine), Track::Plain, json!(round(effective_transparency(state, engine, record.id))), frame),
        Visibility::Switch { .. } => {
            let on = state.dom.boolean(record.id, enabled_name(engine)).unwrap_or(true);
            change(record, enabled_name(engine), Track::Enabled, json!(on), frame);
        }
        Visibility::Enabled => {
            let on = state.dom.boolean(record.id, enabled_name(engine)).unwrap_or(true);
            change(record, enabled_name(engine), Track::Plain, json!(on), frame);
        }
        Visibility::Visible => {
            let on = state.dom.boolean(record.id, visible_name()).unwrap_or(true);
            change(record, visible_name(), Track::Plain, json!(on), frame);
        }
        Visibility::Lighting => record.parents.push((frame, None, "Lighting".into())),
        Visibility::Detach => {
            let home = record.home.clone();
            record.parents.push((frame, record.parent, home));
        }
        Visibility::None => {}
    }
}

/// The playback hides the copy (it left the world).
fn hide(record: &mut Record, engine: &Engine, frame: u32) {
    match record.visibility {
        Visibility::Transparency => change(record, transparency_name(engine), Track::Plain, json!(1.0), frame),
        Visibility::Switch { clear } => {
            change(record, enabled_name(engine), Track::Enabled, json!(false), frame);
            if clear {
                record.clears.push(frame);
            }
        }
        Visibility::Enabled => change(record, enabled_name(engine), Track::Plain, json!(false), frame),
        Visibility::Visible => change(record, visible_name(), Track::Plain, json!(false), frame),
        Visibility::Lighting => record.parents.push((frame, None, LIGHTING_FOLDER.into())),
        Visibility::Detach => record.parents.push((frame, None, String::new())),
        Visibility::None => {}
    }
}

/// Every tracked property of a record as it is now (a copy coming back, whose writes while it
/// was away were not seen).
fn resample(inner: &mut Inner, state: &State, engine: &Engine, index: usize) {
    let frame = inner.frame;
    let class = inner.records[index].class;
    let id = inner.records[index].id;
    let mut action_dirty = false;
    let mut motion_dirty = false;
    for slot in 0..inner.records[index].refs.len() {
        let now = state.dom.raw_get(id, inner.records[index].refs[slot].0).and_then(Value::as_instance);
        change_reference(&mut inner.records[index], slot, now, frame);
        action_dirty = true;
    }
    for &(name, track, _) in tracked(inner, engine, class).iter() {
        match track {
            Track::Motion => {
                let cframe = world::world_cframe(state, engine, id);
                let mut warnings = std::mem::take(&mut inner.warnings);
                add_motion(&mut inner.records[index], frame, cframe, &mut warnings);
                inner.warnings = warnings;
                motion_dirty = true;
            }
            Track::Attachment => {
                inner.sampled.insert(index);
            }
            Track::Effective => {}
            _ => {
                if let Some(value) = current(state, engine, id, name, track) {
                    change(&mut inner.records[index], name, track, value, frame);
                    action_dirty = true;
                }
            }
        }
    }
    if let Some(stream) = inner.stream.as_deref_mut() {
        if action_dirty {
            stream.mark_action(index);
        }
        if motion_dirty {
            stream.mark_motion(index);
        }
    }
}

fn sample(inner: &mut Inner, engine: &Rc<Engine>) {
    let state = engine.state.borrow();
    let world = engine.world();
    let lighting = super::services::find_service(engine, world.game, "Lighting");
    // (the run's Lighting as the first sample finds it, when the scene states it: what the harness's setup wrote is in it, as it
    // is in the playback's sets at frame 0, and so is what a loopback client took from its server at the join)
    if inner.states_lighting
        && inner.starting_lighting.is_none()
        && let Some(id) = lighting
    {
        inner.starting_lighting = Some(starting_lighting(inner, &state, engine, id));
    }
    // (no parent changed anywhere since the last walk, no Adornee was written and the same camera is
    // drawn: the world holds what it held, where it was, so nothing appears, comes back, moves or leaves)
    stage_moves(inner, &state, engine);
    inner.drawn_camera = drawn_camera(&state, engine);
    let walk = inner.walk_always || inner.adornee_written || inner.walked != Some((state.dom.structure_version, inner.drawn_camera));
    if walk {
        crate::timing::time("frames: sample: walk", || walk_world(inner, &state, engine, lighting));
        inner.walked = Some((state.dom.structure_version, inner.drawn_camera));
        inner.adornee_written = false;
    }
    crate::timing::time("frames: sample: changes", || sample_changes(inner, &state, engine, lighting));
    // (styled GUI: the pseudo-instances a client draws)
    if !inner.pseudo.is_empty() || !inner.pseudo_dirty.is_empty() {
        sample_pseudo(inner, &state, engine, walk);
    }
    if inner.client {
        player_references(inner, &state);
        core_gui_switches(inner, &state);
    }
}

/// What each kept player's Character and Team name as the frame leaves them ([`PlayerTrack`]): the records of the model and the
/// team, which this frame's walk made when they entered the scene in it.
fn player_references(inner: &mut Inner, state: &State) {
    let frame = inner.frame;
    for slot in 0..inner.players.len() {
        let record = inner.players[slot].record;
        if !inner.present.get(record).copied().unwrap_or(false) {
            continue;
        }
        let id = inner.records[record].id;
        for which in 0..PLAYER_REFS.len() {
            let Some(name) = inner.player_refs[which] else { continue };
            let named = state.dom.raw_get(id, name).and_then(Value::as_instance).and_then(|target| inner.by_id.get(&target).copied());
            let list = &mut inner.players[slot].refs[which];
            if list.last().is_none_or(|&(_, last)| last != named) {
                list.push((frame, named));
            }
        }
    }
}

/// The core GUI switches as the frame leaves them ([`Inner::core_gui`]), kept when they changed.
fn core_gui_switches(inner: &mut Inner, state: &State) {
    let switches = &state.core_gui;
    let topbar = switches.topbar_enabled();
    let changed = match inner.core_gui.last() {
        None => true,
        Some((_, last, last_topbar)) => *last_topbar != topbar || inner.core_gui_items.iter().zip(last).any(|((item, _), &on)| switches.enabled(*item) != on),
    };
    if changed {
        let enabled = inner.core_gui_items.iter().map(|(item, _)| switches.enabled(*item)).collect();
        let frame = inner.frame;
        inner.core_gui.push((frame, enabled, topbar));
    }
}

/// The place's own look leaving Lighting and coming back: a sky, atmosphere or post effect the
/// recording never showed (there before the run, or gone before a frame showed it) taken out takes
/// the stage's of its class with it, as a cutscene that parks the map's look does;
/// one from before the run put back brings them back (one the run made is recorded when it comes).
fn stage_moves(inner: &mut Inner, state: &State, engine: &Engine) {
    for (id, class, into) in std::mem::take(&mut inner.lighting_moves) {
        if !LIGHTING_CHILDREN.iter().any(|name| is_a(engine, class, name)) {
            continue;
        }
        let placeholder = state.dom.get(id).is_some_and(|instance| instance.has(flags::STUDIO_ONLY));
        let own = if into { inner.ignored.contains(&id) || placeholder } else { !inner.by_id.contains_key(&id) };
        let name = class_name(engine, class);
        let shown = inner.stage.iter().rev().find(|(_, stage, _)| stage == name).is_none_or(|(_, _, shown)| *shown);
        if own && shown != into {
            inner.stage.push((inner.frame, name.to_string(), into));
        }
    }
}

/// Appearances, comings back, moves inside the world and departures since the last walk.
///
/// A subtree of the Workspace whose shape did not change since the last walk ([`Segment`]) is not walked again: what that walk
/// listed of it is taken as it was, its records found where they were. It holds no instance whose place in the recording depends
/// on what is above the subtree (a Studio-only placeholder, a bundle's root, a Camera or the Terrain), its root's parent is the
/// one it had and holds the record it held, and every record in it was in the world at the last walk: the walk would list the
/// same instances in the same order and find each recorded, in the world and under the parent it has, which changes nothing
/// ([`check_walk`] holds a walk to that, in tests).
#[inline(never)]
fn walk_world(inner: &mut Inner, state: &State, engine: &Rc<Engine>, lighting: Option<InstanceId>) {
    let world = engine.world();
    let frame = inner.frame;
    // (the shape epoch this walk sees the tree in: a subtree marked in it or later changed after this walk listed it)
    let epoch = state.dom.next_shape_epoch();
    let last_walk = inner.walks;
    // (a walk after the drawn camera changed, an Adornee was written or with styled pseudo-instances lists everything again)
    let reuse = !inner.adornee_written && inner.segment_camera == Some(inner.drawn_camera) && !crate::styles::has_pseudo(state);
    #[cfg(test)]
    let reuse = reuse && !inner.whole_walks;
    inner.segment_camera = Some(inner.drawn_camera);

    // What is in the world now, parents first: each instance, or a kept segment in its subtree's place
    let mut now: Vec<Listed> = std::mem::take(&mut inner.walk_buffer);
    now.clear();
    // (every instance the walk lists, a kept segment's included, in the same order)
    let mut listed: Vec<InstanceId> = std::mem::take(&mut inner.listed_buffer);
    listed.clear();
    let mut stack: Vec<Visit> = state.dom.children_of(world.workspace).iter().rev().map(|&id| Visit::Enter(id, Above::World)).collect();
    // (the placeholder folders and models of this walk drawn for what is under them)
    let mut holders: FxHashSet<InstanceId> = FxHashSet::default();
    // (the subtrees walked whole that may be kept: their roots and where they start in `now` and `listed`, and the segments
    // directly inside them)
    let mut open: Vec<Open> = Vec::new();
    let mut made: Vec<Made> = Vec::new();
    while let Some(visit) = stack.pop() {
        let (id, above) = match visit {
            Visit::Enter(id, above) => (id, above),
            Visit::Exit => {
                let done = open.pop().expect("an exit closes an open subtree");
                let len = listed.len() - done.listed;
                if let Some(parent) = open.last_mut() {
                    parent.tainted |= done.tainted;
                }
                if !done.tainted && len >= MIN_SEGMENT {
                    if let Some(parent) = open.last_mut() {
                        parent.nested.push(done.id);
                    }
                    made.push(Made { id: done.id, parent: done.parent, parent_record: done.parent_record, entries: done.entry..now.len(), listed: done.listed..listed.len(), nested: done.nested });
                }
                continue;
            }
        };
        let class = state.dom.at(id).class;
        let walk = walk_of(inner, engine, class);
        if walk == Walk::Skip {
            if is_world_camera(state, engine, id) {
                // (a post effect of a camera that is not the CurrentCamera draws nothing)
                let current = Some(id) == inner.drawn_camera;
                stack.extend(state.dom.children_of(id).iter().rev().copied().filter(|&child| current || !is_a(engine, state.dom.at(child).class, "PostEffect")).map(|child| Visit::Enter(child, Above::Placed)));
                taint(&mut open);
            } else if is_drawn_terrain(state, engine, id) {
                stack.extend(state.dom.children_of(id).iter().rev().map(|&child| Visit::Enter(child, Above::Placed)));
                taint(&mut open);
            } else if is_a(engine, class, "Camera") || is_a(engine, class, "Terrain") {
                taint(&mut open);
            }
            continue;
        }
        // (a Studio-only placeholder is not drawn for itself, whenever it was built; what the run put in it is, under the
        // placeholder folders and models above it)
        let instance = state.dom.at(id);
        if instance.has(flags::STUDIO_ONLY) || instance.has(flags::BUNDLE_ROOT) {
            taint(&mut open);
        }
        if instance.has(flags::STUDIO_ONLY) {
            if walk == Walk::Open {
                stack.extend(state.dom.children_of(id).iter().rev().map(|&child| Visit::Enter(child, Above::Placed)));
            }
            continue;
        }
        // (a subtree whose shape is as the last walk found it: kept as it was)
        let parent_record = (above == Above::World).then(|| parent_record(inner, state, world.workspace, id)).flatten();
        if reuse && walk == Walk::Open && let Some(parent_record) = parent_record {
            let kept = inner.segments.get(&id).filter(|segment| {
                segment.walk == last_walk && state.dom.shape_mark(id) < segment.epoch && state.dom.parent_of(id) == Some(segment.parent) && segment.parent_record == parent_record
            });
            if let Some(segment) = kept {
                listed.extend_from_slice(&segment.ids);
                now.push(Listed::Kept(id));
                if let Some(parent) = open.last_mut() {
                    parent.nested.push(id);
                }
                continue;
            }
        }
        push_holders(state, engine, id, &mut now, &mut listed, &mut holders);
        let entry = now.len();
        now.push(Listed::Instance(id));
        listed.push(id);
        if walk == Walk::Open {
            let children = state.dom.children_of(id);
            if let Some(parent_record) = parent_record {
                open.push(Open { id, parent: state.dom.parent_of(id).expect("a walked instance has a parent"), parent_record, entry, listed: listed.len() - 1, tainted: false, nested: Vec::new() });
                stack.push(Visit::Exit);
                stack.extend(children.iter().rev().map(|&child| Visit::Enter(child, Above::World)));
            } else {
                stack.extend(children.iter().rev().map(|&child| Visit::Enter(child, above)));
            }
        }
    }
    // a CurrentCamera out of the world still draws its post effects (a rendered 0.747 client: a ColorCorrectionEffect under a
    // camera with no parent made current drew), nothing else under it
    if let Some(camera) = inner.drawn_camera
        && !state.dom.is_descendant_of(camera, world.workspace)
    {
        for &child in state.dom.children_of(camera).iter().filter(|&&child| is_a(engine, state.dom.at(child).class, "PostEffect")) {
            now.push(Listed::Instance(child));
            listed.push(child);
        }
    }
    // SurfaceGuis and BillboardGuis in the local player's PlayerGui adorned to something in the world
    // draw there as if parented to it (a portal window can host its SurfaceGui in PlayerGui); its
    // ScreenGuis, in it or a Folder of it, draw on the screen (a cutscene's fade)
    inner.adorned.clear();
    inner.screens.clear();
    if let Some(player_gui) = world.local_player.and_then(|player| state.dom.children_of(player).iter().copied().find(|&c| is_a(engine, state.dom.at(c).class, "PlayerGui"))) {
        // (what the walk found so far, each instance stamped by slot with its generation and this walk: stamped only once a GUI
        // here names an Adornee)
        let mut stamps = std::mem::take(&mut inner.drawn_stamps);
        let token = u64::from(inner.walks + 1);
        let stamp = |id: InstanceId| u64::from(id.generation) << 32 | token;
        let mut stamped = false;
        let adornee_name = engine.reflection.name_id("Adornee");
        // (instance, inside a ScreenGui)
        let mut guis: Vec<(InstanceId, bool)> = state.dom.children_of(player_gui).iter().rev().map(|&c| (c, false)).collect();
        while let Some((id, in_screen)) = guis.pop() {
            let class = state.dom.at(id).class;
            let adorned = (is_a(engine, class, "SurfaceGuiBase") || is_a(engine, class, "BillboardGui"))
                .then(|| adornee_name.and_then(|name| state.dom.raw_get(id, name)).and_then(Value::as_instance))
                .flatten()
                .filter(|adornee| {
                    if !stamped {
                        stamped = true;
                        for &id in &listed {
                            let slot = id.index as usize;
                            if stamps.len() <= slot {
                                stamps.resize(slot + 1, 0);
                            }
                            stamps[slot] = stamp(id);
                        }
                    }
                    stamps.get(adornee.index as usize) == Some(&stamp(*adornee))
                });
            let screen = !in_screen && class_name(engine, class) == "ScreenGui";
            if let Some(adornee) = adorned {
                inner.adorned.insert(id, adornee);
            } else if screen {
                inner.screens.insert(id, player_gui);
            } else {
                guis.extend(state.dom.children_of(id).iter().rev().map(|&c| (c, in_screen)));
                continue;
            }
            // the GUI's subtree; a world GUI inside a ScreenGui is looked at on its own
            let mut subtree = vec![id];
            while let Some(item) = subtree.pop() {
                let item_class = state.dom.at(item).class;
                let walk = walk_of(inner, engine, item_class);
                if walk == Walk::Skip {
                    continue;
                }
                if screen && item != id && (is_a(engine, item_class, "SurfaceGuiBase") || is_a(engine, item_class, "BillboardGui")) {
                    guis.push((item, true));
                    continue;
                }
                now.push(Listed::Instance(item));
                listed.push(item);
                if walk == Walk::Open {
                    subtree.extend(state.dom.children_of(item).iter().rev().copied());
                }
            }
        }
        inner.drawn_stamps = stamps;
    }
    if let Some(lighting) = lighting {
        let mut stack: Vec<InstanceId> = state
            .dom
            .children_of(lighting)
            .iter()
            .rev()
            .copied()
            .filter(|&c| {
                !inner.ignored.contains(&c)
                    && !state.dom.at(c).has(flags::STUDIO_ONLY)
                    && LIGHTING_CHILDREN.iter().any(|name| is_a(engine, state.dom.at(c).class, name))
            })
            .collect();
        while let Some(id) = stack.pop() {
            now.push(Listed::Instance(id));
            listed.push(id);
            stack.extend(state.dom.children_of(id).iter().rev().copied());
        }
    }
    // a client's players, the local player first, with the stats its player list shows, and the teams
    inner.held.clear();
    if inner.client {
        let from = listed.len();
        walk_players(inner, state, engine, &mut listed);
        now.extend(listed[from..].iter().map(|&id| Listed::Instance(id)));
    }
    #[cfg(test)]
    {
        check_walk(inner, state, engine, lighting, &now, &listed).unwrap_or_else(|problem| panic!("frame {frame}: {problem}"));
        inner.kept_walks += u32::from(now.iter().any(|entry| matches!(entry, Listed::Kept(_))));
    }
    inner.walks += 1;
    let walk = inner.walks;
    let mut found: Vec<usize> = Vec::with_capacity(inner.present_list.len() + 16);
    // (where each listed entry's records start in `found`, for the segments this walk keeps)
    let mut found_at: Vec<usize> = Vec::with_capacity(if made.is_empty() { 0 } else { now.len() + 1 });

    // Appearances, comings back and moves inside the world
    for &entry in &now {
        if !made.is_empty() {
            found_at.push(found.len());
        }
        let id = match entry {
            Listed::Instance(id) => id,
            Listed::Kept(root) => {
                keep_segment(inner, &mut found, root, walk);
                continue;
            }
        };
        let Some((parent, in_lighting)) = parent_slot(inner, state, engine, id) else {
            // (recorded and in the world, though drawn under nothing now: still there)
            if let Some(&index) = inner.by_id.get(&id) {
                mark_seen(inner, &mut found, index, walk);
            }
            continue;
        };
        // (an instance appearing or coming back with pseudo-instances: their copies follow, sample_pseudo)
        if !crate::styles::pseudo(state, id).is_empty() {
            inner.pseudo_dirty.insert(id);
        }
        match inner.by_id.get(&id).copied() {
            None => {
                let index = appear(inner, state, engine, id, parent, in_lighting);
                mark_seen(inner, &mut found, index, walk);
            }
            Some(index) => {
                let current_parent = drawn_parent(inner, state, engine, id);
                if inner.records[index].parent_id != current_parent && !in_lighting {
                    let screen = parent.is_none() && inner.screens.contains_key(&id);
                    let held = parent.is_none().then(|| inner.held.get(&id).copied()).flatten();
                    let path = if screen {
                        PLAYER_GUI.to_string()
                    } else if let Some(holder) = held {
                        holder.to_string()
                    } else {
                        parent.map(|p| inner.records[p].path.clone()).unwrap_or_default()
                    };
                    inner.records[index].parents.push((frame, parent, path.clone()));
                    inner.records[index].parent_id = current_parent;
                    inner.records[index].home = path;
                    if let Some(stream) = inner.stream.as_deref_mut() {
                        stream.mark_action(index);
                    }
                }
                if !inner.present.get(index).copied().unwrap_or(false) {
                    show(&mut inner.records[index], state, engine, frame);
                    if let Some(stream) = inner.stream.as_deref_mut() {
                        stream.mark_action(index);
                    }
                    resample(inner, state, engine, index);
                }
                mark_seen(inner, &mut found, index, walk);
            }
        }
    }
    // The subtrees walked whole this time, kept for the next walks
    if !made.is_empty() {
        found_at.push(found.len());
        for segment in made {
            let records = found[found_at[segment.entries.start]..found_at[segment.entries.end]].to_vec();
            let ids = listed[segment.listed].to_vec();
            inner.segments.insert(segment.id, Segment { epoch, walk, parent: segment.parent, parent_record: segment.parent_record, ids, records, nested: segment.nested });
        }
    }
    // (segments no walk found since the last one: their subtrees left or changed)
    if inner.segments.len() > 64 && walk.is_multiple_of(64) {
        inner.segments.retain(|_, segment| segment.walk == walk);
    }
    // Departures: what was there at the last walk and is not now
    let previous = std::mem::replace(&mut inner.present_list, found);
    for &index in &previous {
        if inner.seen[index] != walk {
            inner.present[index] = false;
            hide(&mut inner.records[index], engine, frame);
            if let Some(stream) = inner.stream.as_deref_mut() {
                stream.mark_action(index);
            }
        }
    }
    let found = std::mem::take(&mut inner.present_list);
    for &index in &found {
        inner.present[index] = true;
    }
    inner.present_list = found;
    inner.walk_buffer = now;
    inner.listed_buffer = listed;
}

/// The fewest instances a subtree lists for the walk to keep it as a [`Segment`]
const MIN_SEGMENT: usize = 32;

/// A subtree of the Workspace as a walk listed it ([`walk_world`]): kept for the next walks while its shape stays as it was.
struct Segment {
    /// The shape epoch of the walk that listed it (dom.rs shape marks): a mark of its root in it or later is a change since
    epoch: u32,
    /// The last walk that found it (listed it, or took it as it was)
    walk: u32,
    /// Its root's parent and that parent's record (None: the Workspace)
    parent: InstanceId,
    parent_record: Option<usize>,
    /// What the walk listed of it, in order, and the records it found there
    ids: Vec<InstanceId>,
    records: Vec<usize>,
    /// The roots of the segments directly inside it, found with it
    nested: Vec<InstanceId>,
}

/// A walk's entry ([`walk_world`]): an instance to look at, or a kept segment's root
#[derive(Clone, Copy, Debug)]
enum Listed {
    Instance(InstanceId),
    Kept(InstanceId),
}

/// What is above an instance the walk visits: the Workspace and recorded instances only ([`Above::World`]), or a placeholder, a
/// Camera or the Terrain somewhere above it ([`Above::Placed`]: nothing below one is kept as a segment)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Above {
    World,
    Placed,
}

#[derive(Clone, Copy, Debug)]
enum Visit {
    Enter(InstanceId, Above),
    /// The last open subtree is done
    Exit,
}

/// A subtree the walk is listing whole ([`walk_world`])
struct Open {
    id: InstanceId,
    parent: InstanceId,
    parent_record: Option<usize>,
    /// Where it starts in the walk's entries and in its list
    entry: usize,
    listed: usize,
    /// It holds what cannot be kept (a placeholder, a bundle's root, a Camera, the Terrain)
    tainted: bool,
    nested: Vec<InstanceId>,
}

/// A subtree the walk listed whole, to be kept ([`Segment`])
struct Made {
    id: InstanceId,
    parent: InstanceId,
    parent_record: Option<usize>,
    entries: std::ops::Range<usize>,
    listed: std::ops::Range<usize>,
    nested: Vec<InstanceId>,
}

/// Every open subtree holds what cannot be kept
fn taint(open: &mut [Open]) {
    for subtree in open {
        subtree.tainted = true;
    }
}

/// The record of the parent of `id`, a child of the Workspace or of a recorded instance in it: Some(None) for the Workspace, None
/// when the parent is not recorded (nothing under it is kept)
fn parent_record(inner: &Inner, state: &State, workspace: InstanceId, id: InstanceId) -> Option<Option<usize>> {
    let parent = state.dom.parent_of(id)?;
    if parent == workspace {
        return Some(None);
    }
    inner.by_id.get(&parent).map(|&index| Some(index))
}

/// The kept segment of `root`, found again: its records are in the world, and it and the segments inside it were found by this
/// walk
fn keep_segment(inner: &mut Inner, found: &mut Vec<usize>, root: InstanceId, walk: u32) {
    let Some(segment) = inner.segments.get_mut(&root) else { return };
    let records = std::mem::take(&mut segment.records);
    let mut nested = segment.nested.clone();
    segment.walk = walk;
    for &index in &records {
        mark_seen(inner, found, index, walk);
    }
    if let Some(segment) = inner.segments.get_mut(&root) {
        segment.records = records;
    }
    while let Some(inside) = nested.pop() {
        if let Some(segment) = inner.segments.get_mut(&inside) {
            segment.walk = walk;
            nested.extend_from_slice(&segment.nested);
        }
    }
}

/// A walk that lists the world as [`walk_world`] did before it kept segments, every instance looked at
#[cfg(test)]
fn walked_whole(inner: &mut Inner, state: &State, engine: &Rc<Engine>, lighting: Option<InstanceId>, listed_after: &[InstanceId]) -> Vec<InstanceId> {
    let world = engine.world();
    let mut now: Vec<InstanceId> = Vec::new();
    let mut stack: Vec<InstanceId> = state.dom.children_of(world.workspace).iter().rev().copied().collect();
    let mut holders: FxHashSet<InstanceId> = FxHashSet::default();
    let mut ignored = Vec::new();
    while let Some(id) = stack.pop() {
        let class = state.dom.at(id).class;
        let walk = walk_of(inner, engine, class);
        if walk == Walk::Skip {
            if is_world_camera(state, engine, id) {
                let current = Some(id) == inner.drawn_camera;
                stack.extend(state.dom.children_of(id).iter().rev().copied().filter(|&child| current || !is_a(engine, state.dom.at(child).class, "PostEffect")));
            } else if is_drawn_terrain(state, engine, id) {
                stack.extend(state.dom.children_of(id).iter().rev().copied());
            }
            continue;
        }
        if state.dom.at(id).has(flags::STUDIO_ONLY) {
            if walk == Walk::Open {
                stack.extend(state.dom.children_of(id).iter().rev().copied());
            }
            continue;
        }
        push_holders(state, engine, id, &mut ignored, &mut now, &mut holders);
        now.push(id);
        if walk == Walk::Open {
            stack.extend(state.dom.children_of(id).iter().rev().copied());
        }
    }
    let _ = lighting;
    // (the camera's post effects, the PlayerGui's, Lighting's and the players' entries come after the Workspace's, listed the same
    // way by both walks: taken from the walk under test)
    let workspace_len = now.len();
    now.extend_from_slice(&listed_after[workspace_len.min(listed_after.len())..]);
    now
}

/// Holds a walk with kept segments ([`walk_world`]) to the walk of everything: the same list, and every instance of a kept segment
/// recorded, in the world at the last walk, under the parent its record has and without pseudo-instances (looking at it would have
/// changed nothing)
#[cfg(test)]
fn check_walk(inner: &mut Inner, state: &State, engine: &Rc<Engine>, lighting: Option<InstanceId>, now: &[Listed], listed: &[InstanceId]) -> Result<(), String> {
    let kept: Vec<InstanceId> = now.iter().filter_map(|entry| if let Listed::Kept(root) = entry { Some(*root) } else { None }).collect();
    if kept.is_empty() {
        return Ok(());
    }
    // (the Workspace's part of the list ends where the walk of everything's does: the rest is the same code's)
    let whole = walked_whole(inner, state, engine, lighting, listed);
    if whole != listed {
        let at = whole.iter().zip(listed).position(|(a, b)| a != b).unwrap_or(whole.len().min(listed.len()));
        let name = |list: &[InstanceId]| list.get(at).map(|&id| state.dom.full_name(&engine.reflection, id)).unwrap_or_default();
        return Err(format!("the walk with kept segments listed {} instances, the walk of everything {}; they part at {at}: {} and {}", listed.len(), whole.len(), name(listed), name(&whole)));
    }
    for root in kept {
        let segment = &inner.segments[&root];
        for &id in &segment.ids {
            let Some(&index) = inner.by_id.get(&id) else { return Err(format!("{id:?} in a kept segment is not recorded")) };
            if !inner.present.get(index).copied().unwrap_or(false) {
                return Err(format!("{id:?} in a kept segment was not in the world"));
            }
            if parent_slot(inner, state, engine, id).is_none() {
                return Err(format!("{id:?} in a kept segment has no parent record"));
            }
            if inner.records[index].parent_id != drawn_parent(inner, state, engine, id) {
                return Err(format!("{id:?} in a kept segment moved"));
            }
            if !crate::styles::pseudo(state, id).is_empty() {
                return Err(format!("{id:?} in a kept segment has pseudo-instances"));
            }
            if !segment.records.contains(&index) {
                return Err(format!("{id:?}'s record is not among its kept segment's"));
            }
        }
    }
    Ok(())
}

/// The Players service's Players (the local player first), each one's `leaderstats` and the [`STATS`] in it, and the Teams
/// service's Teams, onto the walk's list; the Players and Teams into [`Inner::held`].
fn walk_players(inner: &mut Inner, state: &State, engine: &Rc<Engine>, now: &mut Vec<InstanceId>) {
    let world = engine.world();
    if let Some(players) = super::services::find_service(engine, world.game, "Players") {
        let mut list: Vec<InstanceId> = state.dom.children_of(players).iter().copied().filter(|&child| is_a(engine, state.dom.at(child).class, "Player")).collect();
        if let Some(at) = world.local_player.and_then(|local| list.iter().position(|&player| player == local)) {
            let local = list.remove(at);
            list.insert(0, local);
        }
        for player in list {
            inner.held.insert(player, PLAYERS);
            now.push(player);
            let Some(stats) = state.dom.children_of(player).iter().copied().find(|&child| state.dom.at(child).name.as_bytes() == b"leaderstats") else { continue };
            now.push(stats);
            now.extend(state.dom.children_of(stats).iter().copied().filter(|&child| STATS.contains(&class_name(engine, state.dom.at(child).class))));
        }
    }
    if let Some(teams) = super::services::find_service(engine, world.game, "Teams") {
        for &team in state.dom.children_of(teams) {
            if is_a(engine, state.dom.at(team).class, "Team") {
                inner.held.insert(team, TEAMS);
                now.push(team);
            }
        }
    }
}

/// Record `index` is in the world at walk `walk` (once per walk).
#[inline]
fn mark_seen(inner: &mut Inner, found: &mut Vec<usize>, index: usize, walk: u32) {
    if inner.seen.len() <= index {
        inner.seen.resize(index + 1, 0);
        inner.present.resize(index + 1, false);
    }
    if inner.seen[index] != walk {
        inner.seen[index] = walk;
        found.push(index);
    }
}

/// What changed in the world this frame: property writes, emits and clears, attachments that move by
/// their own CFrame, sounds, the camera.
#[inline(never)]
fn sample_changes(inner: &mut Inner, state: &State, engine: &Rc<Engine>, lighting: Option<InstanceId>) {
    let frame = inner.frame;

    // Property writes of what was already there
    let dirty = std::mem::take(&mut inner.dirty);
    inner.dirty_set.clear();
    let lighting_id = lighting;
    let camera_names = match hot_names(&engine.reflection) {
        Some(n) => (n.cframe, n.fov, n.current_camera),
        None => (engine.reflection.name_id("CFrame"), engine.reflection.name_id("FieldOfView"), engine.reflection.name_id("CurrentCamera")),
    };
    for (id, name) in dirty {
        // a moved camera moves the ViewportFrames that look through it; a frame given another camera
        // looks through that one
        if (Some(name) == camera_names.0 || Some(name) == camera_names.1) && let Some(frames) = inner.viewports.get(&id).cloned() {
            for index in frames {
                if inner.present.get(index).copied().unwrap_or(false) {
                    for (property, _, json) in camera_values(state, engine, id) {
                        change(&mut inner.records[index], property, Track::Plain, json, frame);
                    }
                    if let Some(stream) = inner.stream.as_deref_mut() {
                        stream.mark_action(index);
                    }
                }
            }
            continue;
        }
        if Some(name) == camera_names.2 && let Some(&index) = inner.by_id.get(&id) {
            if let Some(camera) = viewport_camera(state, engine, id) {
                let entry = inner.viewports.entry(camera).or_default();
                if !entry.contains(&index) {
                    entry.push(index);
                }
                for (property, _, json) in camera_values(state, engine, camera) {
                    change(&mut inner.records[index], property, Track::Plain, json, frame);
                }
                if let Some(stream) = inner.stream.as_deref_mut() {
                    stream.mark_action(index);
                }
            }
            continue;
        }
        let clouds = inner.terrain_clouds.is_some_and(|found| found.holds(state, id));
        if Some(id) == lighting_id || clouds {
            if let Some(mut record) = if clouds { inner.clouds.take() } else { inner.lighting.take() } {
                // (ClockTime is a view of TimeOfDay, which a write of either stores: services/clock.rs; ror plays ClockTime)
                let clock_time = engine.reflection.name_id("ClockTime");
                if !clouds && Some(name) == engine.reflection.name_id("TimeOfDay") && let Some(clock_time) = clock_time {
                    if tracked(inner, engine, record.class).iter().any(|(n, _, _)| *n == clock_time) {
                        let hours = crate::services::clock::clock(crate::services::clock::seconds(state.dom.raw_get(id, name)));
                        if let Some(value) = to_json(engine, &Value::Number(hours)) {
                            change(&mut record, clock_time, Track::Plain, value, frame);
                        }
                    }
                } else if let Some(&(_, track, _)) = tracked(inner, engine, record.class).iter().find(|(n, _, _)| *n == name) {
                    match current(&state, engine, id, name, track) {
                        Some(value) => change(&mut record, name, track, value, frame),
                        None => {
                            inner.unsupported.insert(format!("{}.{}", record.class_name, engine.reflection.name(name)));
                        }
                    }
                }
                *if clouds { &mut inner.clouds } else { &mut inner.lighting } = Some(record);
            }
            continue;
        }
        let Some(&index) = inner.by_id.get(&id) else { continue };
        if !inner.present.get(index).copied().unwrap_or(false) || inner.records[index].appear >= frame {
            continue;
        }
        let class = inner.records[index].class;
        // an instance reference written after it appeared (a beam given its attachments once parented)
        if let Some(slot) = inner.records[index].refs.iter().position(|&(reference, _)| reference == name) {
            let now = state.dom.raw_get(id, name).and_then(Value::as_instance);
            change_reference(&mut inner.records[index], slot, now, frame);
            if let Some(stream) = inner.stream.as_deref_mut() {
                stream.mark_action(index);
            }
            continue;
        }
        if !inner.tracked.contains_key(&class) {
            let _ = tracked(inner, engine, class);
        }
        let (found_track, has_views) = {
            let list = &inner.tracked[&class];
            let mut found = None;
            let mut views = false;
            for &(n, track, sibling) in list.iter() {
                if n == name {
                    found = Some(track);
                }
                if sibling == Some(name) {
                    views = true;
                }
            }
            (found, views)
        };
        if has_views {
            for (view, track) in content_views(inner, engine, class, name) {
                if let Some(value) = current(state, engine, id, view, track) {
                    change(&mut inner.records[index], view, track, value, frame);
                    if let Some(stream) = inner.stream.as_deref_mut() {
                        stream.mark_action(index);
                    }
                }
            }
        }
        let Some(track) = found_track else { continue };
        match track {
            Track::Motion => {
                // `Track::Motion` is only ever `BasePart.CFrame`, whose world CFrame is its own `CFrame`.
                let cframe = frame::affine_of(state.dom.raw_get(id, name));
                let mut warnings = std::mem::take(&mut inner.warnings);
                add_motion(&mut inner.records[index], frame, cframe, &mut warnings);
                inner.warnings = warnings;
                if let Some(stream) = inner.stream.as_deref_mut() {
                    stream.mark_motion(index);
                }
                if inner.records[index].physics_from.is_none() && state.gravity.moved(id) {
                    inner.records[index].physics_from = Some(frame);
                }
                if state.gravity.steered(id) {
                    inner.records[index].physics_steered = true;
                }
            }
            Track::Attachment => {
                inner.sampled.insert(index);
            }
            Track::Effective => {
                let value = json!(round(effective_transparency(&state, engine, id)));
                change(&mut inner.records[index], transparency_name(engine), Track::Plain, value, frame);
                if let Some(stream) = inner.stream.as_deref_mut() {
                    stream.mark_action(index);
                }
            }
            _ => match current(&state, engine, id, name, track) {
                Some(value) => {
                    change(&mut inner.records[index], name, track, value, frame);
                    if let Some(stream) = inner.stream.as_deref_mut() {
                        stream.mark_action(index);
                    }
                }
                None => {
                    let label = format!("{}.{}", inner.records[index].class_name, engine.reflection.name(name));
                    inner.unsupported.insert(label);
                }
            },
        }
    }

    // Emits and clears of what is in the world
    for (id, count, from) in std::mem::take(&mut inner.emits) {
        if let Some(&index) = inner.by_id.get(&id) {
            if is_present(inner, &id) {
                inner.records[index].emits.push((frame, count, from));
                if let Some(stream) = inner.stream.as_deref_mut() {
                    stream.mark_action(index);
                }
            }
        }
    }
    for id in std::mem::take(&mut inner.clears) {
        if let Some(&index) = inner.by_id.get(&id) {
            if is_present(inner, &id) {
                inner.records[index].clears.push(frame);
                if let Some(stream) = inner.stream.as_deref_mut() {
                    stream.mark_action(index);
                }
            }
        }
    }

    // Attachments that move by their own CFrame (parents first: a track starting late backfills
    // from what carried it, which may itself have just started)
    let mut sampled: Vec<usize> = inner.sampled.iter().copied().collect();
    crate::sort::ord(&mut sampled);
    for index in sampled {
        let id = inner.records[index].id;
        if is_present(inner, &id) {
            backfill_carried(inner, &state, engine, index, frame);
            let cframe = drawn_cframe(&state, engine, id);
            let mut warnings = std::mem::take(&mut inner.warnings);
            add_motion(&mut inner.records[index], frame, cframe, &mut warnings);
            inner.warnings = warnings;
            if let Some(stream) = inner.stream.as_deref_mut() {
                stream.mark_motion(index);
            }
        }
    }

    // Sounds: the rows since the last sample were taken at their changes (Inner::hear); this sample seeds, reconciles and dates them
    sound_frame(inner, state, engine, frame);

    // The camera the frame is drawn from, when it moves or another takes its place (shared with `listen`)
    let (cframe, fov) = camera_view(state, engine, inner.drawn_camera, inner.spot_names.as_ref());
    // (and, once a voice has been heard from a part or an attachment, where the world hears from)
    if inner.spatial {
        listen(inner, state, engine, cframe);
    }
    let moved = inner.camera.last().is_none_or(|(_, last, last_fov)| differs(last, &cframe) || (last_fov - fov).abs() > 1e-3);
    if moved && finite_affine(&cframe) {
        inner.camera.push((frame, cframe, fov));
    }
}

/// The camera a client draws the frame from: the Workspace's CurrentCamera as the render step left it, wherever it is (in the
/// Workspace, in a folder of it, with no parent, destroyed); None when it is nil. Measured on a rendered 0.747 client (roblox-sim:
/// each camera looking at a wall of its own colour, a marker whose colour flips each render step): a camera made current in a
/// render step draws that frame, with that step's world; one with no parent made current in every render step draws every
/// frame, though the simulation step puts another in its place each frame.
fn drawn_camera(_state: &State, engine: &Engine) -> Option<InstanceId> {
    world::camera::current(engine)
}

/// What the frame is drawn through: the camera's CFrame and FieldOfView; with no CurrentCamera, a new Camera's (measured: a
/// client with a nil CurrentCamera at its render step draws from (0, 20, 20) looking at the origin, as a new Camera's view,
/// whatever camera it drew from before and whichever the simulation step made current).
fn camera_view(state: &State, engine: &Engine, camera: Option<InstanceId>, spot_names: Option<&SpotNames>) -> (Affine3A, f64) {
    let cframe_name = spot_names.map_or_else(|| world::cframe_name(engine), |names| names.cframe);
    let fov_name = spot_names.map_or_else(|| engine.reflection.name_id("FieldOfView"), |names| names.fov);
    match camera {
        Some(camera) => {
            let cframe = frame::affine_of(state.dom.raw_get(camera, cframe_name));
            (cframe, fov_name.and_then(|n| state.dom.number(camera, n)).unwrap_or(70.0))
        }
        None => {
            let class = engine.reflection.class_id("Camera");
            let read = |name: NameId| class.and_then(|class| engine.reflection.default_value(class, name));
            let cframe = frame::affine_of(read(cframe_name).as_ref());
            (cframe, fov_name.and_then(read).and_then(|value| value.as_number()).unwrap_or(70.0))
        }
    }
}

/// What a client draws of a property: its styled value where a style gives it (styles::styled), else what it holds
#[inline]
fn drawn(state: &State, id: InstanceId, name: NameId) -> Option<&Value> {
    crate::styles::styled(state, id, name).or_else(|| state.dom.raw_get(id, name))
}

/// The pseudo-instances (styles::pseudo) of the recorded instances: each a copy of its class under its instance's copy, made when
/// it appears, its tracked values changed as they change, parented out while its instance is gone or no rule makes it. A real
/// child of the class draws instead of it (as a client draws: measured for a UISizeConstraint, style_pseudo.luau). The instances
/// looked at: those whose pseudo-instances the pass changed (it tells the property hooks of each one made, so a new instance's
/// come that way), and when the world was walked (`walked`: instances may have come or gone) those that have copies.
fn sample_pseudo(inner: &mut Inner, state: &State, engine: &Engine, walked: bool) {
    let owners: Vec<InstanceId> = if walked {
        let mut owners: Vec<InstanceId> = inner.pseudo.keys().copied().chain(inner.pseudo_dirty.drain()).collect();
        owners.sort_unstable_by_key(|id| (id.index, id.generation));
        owners.dedup();
        owners
    } else {
        let mut owners: Vec<InstanceId> = inner.pseudo_dirty.drain().collect();
        owners.sort_unstable_by_key(|id| (id.index, id.generation));
        owners
    };
    for owner in owners {
        pseudo_records(inner, state, engine, owner);
    }
}

fn pseudo_records(inner: &mut Inner, state: &State, engine: &Engine, owner: InstanceId) {
    let frame = inner.frame;
    let owner_index = inner.by_id.get(&owner).copied().filter(|&index| inner.present.get(index).copied().unwrap_or(false));
    let live = state.dom.get(owner).is_some();
    let wanted: Vec<&crate::styles::Pseudo> = match owner_index {
        Some(_) if live => crate::styles::pseudo(state, owner)
            .iter()
            .filter(|pseudo| !state.dom.children_of(owner).iter().any(|&child| state.dom.at(child).class == pseudo.class))
            .collect(),
        _ => Vec::new(),
    };
    let mut held = inner.pseudo.remove(&owner).unwrap_or_default();
    // (gone: parented out until it comes back)
    for (class, index, shown) in held.iter_mut() {
        if *shown && !wanted.iter().any(|pseudo| pseudo.class == *class) {
            *shown = false;
            hide(&mut inner.records[*index], engine, frame);
            if let Some(stream) = inner.stream.as_deref_mut() {
                stream.mark_action(*index);
            }
        }
    }
    for pseudo in wanted {
        let class = pseudo.class;
        let value_of = |name: NameId| pseudo.get(name).or_else(|| state.dom.defaults.get(class, name));
        match held.iter_mut().find(|(held_class, _, _)| *held_class == class) {
            None => {
                let Some(parent) = owner_index else { continue };
                let index = pseudo_appear(inner, state, engine, owner, parent, pseudo);
                held.push((class, index, true));
            }
            Some((_, index, shown)) => {
                let index = *index;
                let mut touched = false;
                if !*shown {
                    *shown = true;
                    show(&mut inner.records[index], state, engine, frame);
                    touched = true;
                }
                for &(name, track, _) in tracked(inner, engine, class).iter() {
                    if matches!(track, Track::Motion | Track::Attachment | Track::Effective) {
                        continue;
                    }
                    if let Some(json) = value_of(name).and_then(|value| to_json(engine, value)) {
                        change(&mut inner.records[index], name, track, json, frame);
                        touched = true;
                    }
                }
                if touched && let Some(stream) = inner.stream.as_deref_mut() {
                    stream.mark_action(index);
                }
            }
        }
    }
    if !held.is_empty() {
        inner.pseudo.insert(owner, held);
    }
}

/// A new copy of a pseudo-instance under its instance's copy (record `parent`), appearing at the current frame
fn pseudo_appear(inner: &mut Inner, state: &State, engine: &Engine, owner: InstanceId, parent: usize, pseudo: &crate::styles::Pseudo) -> usize {
    let frame = inner.frame;
    let class = pseudo.class;
    let class_name = class_name(engine, class).to_string();
    let unique = unique_name(inner, Some(parent), &class_name);
    let path = join(Some(inner.records[parent].path.as_str()), &unique);
    let plan = snapshot_plan(inner, engine, class);
    let value_of = |name: NameId| pseudo.get(name).or_else(|| state.dom.defaults.get(class, name));
    let mut properties = Vec::with_capacity(plan.serialized.len() + plan.extra.len());
    for prop in plan.serialized.iter().filter(|prop| !prop.is_ref) {
        if let Some(mut variant) = value_of(prop.stored).and_then(|value| encode::to_variant(engine, value, prop.data_type, &|_| None)) {
            encode::localize(engine, &mut variant);
            properties.push((prop.dom_name, variant));
        }
    }
    for prop in &plan.extra {
        if let Some(mut variant) = value_of(prop.name).and_then(|value| encode::untyped_variant(engine, value, prop.engine_type)) {
            encode::localize(engine, &mut variant);
            properties.push((prop.dom_name, variant));
        }
    }
    let mut file = FxHashMap::default();
    for prop in &plan.tracked {
        if let Some(json) = value_of(prop.name).and_then(|value| to_json(engine, value)) {
            file.insert(prop.file_key, json);
        }
    }
    let home = inner.records[parent].path.clone();
    let mut record = Record {
        id: owner,
        class,
        class_name,
        name: unique,
        path,
        parent: Some(parent),
        appear: frame,
        visibility: Visibility::Detach,
        properties,
        references: Vec::new(),
        file,
        last: FxHashMap::default(),
        changes: Vec::new(),
        emits: Vec::new(),
        clears: Vec::new(),
        refs: Vec::new(),
        ref_changes: Vec::new(),
        rest: None,
        motion: Vec::new(),
        physics_from: None,
        physics_steered: false,
        parents: Vec::new(),
        parent_id: Some(owner),
        home,
        lighting_child: false,
        screen: false,
        attachment: false,
        holder: None,
    };
    if frame > 0 {
        hide_in_file(&mut record, engine);
        show(&mut record, state, engine, frame);
    }
    inner.records.push(record);
    inner.records.len() - 1
}


/// The record of a look the renderer's stage draws: Lighting's own properties (`id` Lighting), the
/// Terrain's Clouds (`id` the Workspace holding them). It holds no values from before the run: the
/// engine's instance stands in for the place's, so every write of the run is a change, and a property
/// holds the stage's value until the run first writes it.
fn stage_record(id: InstanceId, class: ClassId, class_name: &str, path: &str) -> Record {
    Record {
        id,
        class,
        class_name: class_name.into(),
        name: class_name.into(),
        path: path.into(),
        parent: None,
        appear: 0,
        visibility: Visibility::None,
        properties: Vec::new(),
        references: Vec::new(),
        file: FxHashMap::default(),
        last: FxHashMap::default(),
        changes: Vec::new(),
        emits: Vec::new(),
        clears: Vec::new(),
        refs: Vec::new(),
        ref_changes: Vec::new(),
        rest: None,
        motion: Vec::new(),
        physics_from: None,
        physics_steered: false,
        parents: Vec::new(),
        parent_id: None,
        home: String::new(),
        lighting_child: false,
        screen: false,
        attachment: false,
        holder: None,
    }
}

/// Whether nothing of a place stands for the run's Lighting, which the recording then states ([`LIGHTING`]): the run has no
/// Studio hierarchy snapshot, and its Lighting, as the place was mounted, holds nothing a place gives it (every value its class's
/// default, no attribute, tag, child or value the engine does not model), nor does the Workspace's Terrain hold a Clouds. That is
/// a run of a harness alone, of roots or a Rojo project that give Lighting nothing, or of a place that saves none or one at a new
/// Lighting's values (a client of such a place reads ree's defaults, which are a 0.747 client's: reflection.rs
/// `default_supplement`). Any other place's Lighting is ror's stage (`--lighting-from`), as before. A loopback run's place is its
/// server's (a client has none of it before it joins); asked before the run's harness runs.
fn unplaced_lighting(engine: &Rc<Engine>) -> bool {
    let place = engine.peer_server().map_or_else(|| engine.clone(), |(_, server)| server);
    let game = place.world().game;
    let Some(lighting) = super::services::find_service(&place, game, "Lighting") else { return true };
    let state = place.state.borrow();
    if state.project.has_studio() {
        return false;
    }
    let instance = state.dom.at(lighting);
    let cold = instance.cold();
    if !instance.children.is_empty() || !cold.attributes.is_empty() || !cold.tags.is_empty() || cold.unmodeled.is_some() {
        return false;
    }
    let class = instance.class;
    if instance.props.iter().any(|(name, value)| !crate::dom::compute_default(&place.reflection, class, name).is_some_and(|default| default.same(value))) {
        return false;
    }
    let (Some(terrain), Some(clouds)) = (place.reflection.class_id("Terrain"), place.reflection.class_id("Clouds")) else { return true };
    let workspace = place.world().workspace;
    !state.dom.at(workspace).children.iter().any(|&child| state.dom.at(child).class == terrain && state.dom.at(child).children.iter().any(|&inside| state.dom.at(inside).class == clouds))
}

/// The scene's [`LIGHTING`]: Lighting's values as a place file holds them, those Studio's dump serializes (not ClockTime, a
/// view of TimeOfDay, whose stored value ree never updates: TimeOfDay holds the time, as a place file's does), but those a place's
/// own file would give it and a run does not (its UniqueId and HistoryId, written by the file that saved it) and its Technology
/// (no script reads it, so no client's has been measured; ror draws by LightingStyle and keeps its own).
fn starting_lighting(inner: &mut Inner, state: &State, engine: &Engine, id: InstanceId) -> Vec<(Ustr, Variant)> {
    let class = state.dom.at(id).class;
    let plan = snapshot_plan(inner, engine, class);
    let (properties, _) = snapshot(state, engine, id, &plan);
    let studio_serializes = |name: &str| engine.reflection.name_id(name).and_then(|name| engine.reflection.class_property(class, name)).is_none_or(|property| property.serialized);
    properties.into_iter().filter(|(name, _)| !matches!(name.as_str(), "UniqueId" | "HistoryId" | "Technology") && studio_serializes(name.as_str())).collect()
}

// Output

/// The scene: every record's copy as it appeared, parents first; references pointed at copies.
/// A UniqueId another copy has already (clones keep their template's) is replaced with one made
/// from it and a count, before rbx-dom would replace it with a random one: the same run writes the
/// same bytes.
#[inline(never)]
fn scene(inner: &Inner) -> Result<Vec<u8>, String> {
    let mut dom = WeakDom::new(InstanceBuilder::new("DataModel"));
    let root = dom.root_ref();
    let mut refs: Vec<dom::Ref> = Vec::with_capacity(inner.records.len());
    let mut lighting_folder: Option<dom::Ref> = None;
    let mut player_gui: Option<dom::Ref> = None;
    let mut held_folders: [Option<dom::Ref>; 2] = [None, None];
    let mut roots: Vec<dom::Ref> = Vec::new();
    let mut unique_ids: FxHashSet<dom::UniqueId> = FxHashSet::default();
    let mut next_index = 0u32;
    let unique_id_key = ustr("UniqueId");
    // (a streaming recorder's own roots come after its first take's records, where its takes put them: stream.rs)
    let tail_at = inner.stream.as_ref().and_then(|stream| stream.first_take).unwrap_or(inner.records.len());
    for (index, record) in inner.records.iter().enumerate() {
        if index == tail_at {
            roots.extend(file_roots(inner).into_iter().map(|builder| dom.insert(root, builder)));
        }
        let parent = match record.parent {
            Some(index) => refs[index],
            None if record.lighting_child => *lighting_folder.get_or_insert_with(|| {
                let folder = dom.insert(root, InstanceBuilder::new("Folder").with_name(LIGHTING_FOLDER));
                roots.push(folder);
                folder
            }),
            None if record.screen => *player_gui.get_or_insert_with(|| {
                let gui = dom.insert(root, InstanceBuilder::new("PlayerGui").with_name(PLAYER_GUI));
                roots.push(gui);
                gui
            }),
            None if record.holder.is_some() => {
                let (slot, class, name) = if record.holder == Some(PLAYERS) { (0, "Players", PLAYERS) } else { (1, "Teams", TEAMS) };
                *held_folders[slot].get_or_insert_with(|| {
                    let folder = dom.insert(root, InstanceBuilder::new(class).with_name(name));
                    roots.push(folder);
                    folder
                })
            }
            None => root,
        };
        let builder = InstanceBuilder::new(record.class_name.as_str())
            .with_name(record.name.as_str())
            .with_properties(record.properties.iter().map(|&(property, ref value)| {
                let value = match value {
                    // (rbx-dom keeps only the UniqueId property unique)
                    Variant::UniqueId(id) if property == unique_id_key && !unique_ids.insert(*id) => {
                        let unique = loop {
                            let candidate = dom::UniqueId::new(next_index, id.time(), id.random());
                            next_index = next_index.wrapping_add(1);
                            if unique_ids.insert(candidate) {
                                break candidate;
                            }
                        };
                        Variant::UniqueId(unique)
                    }
                    other => other.clone(),
                };
                (property, value)
            }));
        let referent = dom.insert(parent, builder);
        if parent == root {
            roots.push(referent);
        }
        refs.push(referent);
    }
    for (index, record) in inner.records.iter().enumerate() {
        for &(property, target) in &record.references {
            let target = inner.by_id.get(&target).map(|&i| refs[i]).unwrap_or_else(dom::Ref::none);
            if let Some(instance) = dom.get_by_ref_mut(refs[index]) {
                instance.properties.insert(property, Variant::Ref(target));
            }
        }
    }
    // the players' Character and Team: what they named when the player appeared (the playback sets the later ones)
    for track in &inner.players {
        for (which, name) in PLAYER_REFS.iter().enumerate() {
            let named = track.refs[which].first().and_then(|&(_, record)| record).map_or_else(dom::Ref::none, |index| refs[index]);
            if let Some(instance) = dom.get_by_ref_mut(refs[track.record]) {
                instance.properties.insert(ustr(name), Variant::Ref(named));
            }
        }
    }
    if tail_at >= inner.records.len() {
        roots.extend(file_roots(inner).into_iter().map(|builder| dom.insert(root, builder)));
    }
    let mut bytes = Vec::with_capacity(inner.records.len().saturating_mul(128));
    rbx_binary::to_writer(&mut bytes, &dom, &roots).map_err(|e| format!("scene.rbxm: {e}"))?;
    Ok(bytes)
}

/// The scene file's own roots after the records: the core GUI switches as the first sample found them, and the run's Lighting
/// as it started, when no place's stands for it (the playback's Lighting sets play on it).
fn file_roots(inner: &Inner) -> Vec<InstanceBuilder> {
    let mut roots = Vec::new();
    if let Some((_, enabled, topbar)) = inner.core_gui.first() {
        let switches = inner.core_gui_items.iter().zip(enabled).map(|((_, name), &on)| (ustr(name), Variant::Bool(on))).chain([(ustr("TopbarEnabled"), Variant::Bool(*topbar))]);
        roots.push(InstanceBuilder::new("StarterGui").with_name(STARTER_GUI).with_properties(switches));
    }
    if let Some(properties) = &inner.starting_lighting {
        roots.push(InstanceBuilder::new("Lighting").with_name(LIGHTING).with_properties(properties.iter().cloned()));
    }
    roots
}

/// How far a motion track's line may stray from a dropped key's position, in studs. A fixed distance: a bound that
/// grew with the distance from the origin let a part 400 studs out stray 0.08 studs, which reads as a shake when the
/// camera (keyed far more finely) follows that part.
const MOTION_POSITION_STUDS: f64 = 2e-3;

/// What a motion key's numbers may stray by: its position by a fixed distance, its rotation by a proportion.
#[inline]
fn motion_allowance(component: usize, value: f64) -> f64 {
    if component < 3 { MOTION_POSITION_STUDS } else { 2e-4 * (1.0 + value.abs()) }
}

/// Typed playback JSON records with fields in exact alphabetical key order (matching `serde_json::Map`).
#[derive(Serialize)]
struct EnabledAction<'a> {
    at: f64,
    class: &'a str,
    enabled: bool,
    target: &'a str,
}

#[derive(Serialize)]
struct TimeScaleAction<'a> {
    at: f64,
    class: &'a str,
    target: &'a str,
    #[serde(rename = "timeScale")]
    time_scale: &'a Json,
}

struct SingleField<'a, V: Serialize>(&'a str, &'a V);

impl<V: Serialize> Serialize for SingleField<'_, V> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(self.0, self.1)?;
        map.end()
    }
}

#[derive(Serialize)]
struct SetAction<'a, V: Serialize> {
    at: f64,
    set: SingleField<'a, V>,
    target: &'a str,
}

#[derive(Serialize)]
struct EmitAction<'a> {
    at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cframe: Option<[f64; 12]>,
    class: &'a str,
    emit: u64,
    #[serde(rename = "partSize", skip_serializing_if = "Option::is_none")]
    part_size: Option<[f64; 3]>,
    target: &'a str,
}

#[derive(Serialize)]
struct ClearAction<'a> {
    at: f64,
    class: &'a str,
    clear: bool,
    target: &'a str,
}

#[derive(Serialize)]
struct ParentAction<'a> {
    at: f64,
    parent: &'a str,
    target: &'a str,
}

#[derive(Serialize)]
struct StageAction<'a> {
    at: f64,
    class: &'a str,
    parent: &'a str,
    target: &'a str,
}

#[derive(Serialize)]
struct TweenKey<'a> {
    at: f64,
    value: &'a Json,
}

#[derive(Serialize)]
struct TweenTrack<'a> {
    keys: &'a [TweenKey<'a>],
    property: &'a str,
    target: &'a str,
}

#[derive(Serialize)]
pub(super) struct MotionKey {
    pub(super) at: f64,
    pub(super) cframe: [f64; 12],
}

/// Whether the keys strictly between `anchor` and `index + 1` all lie on the straight line between those two, each
/// within its allowance: the reducers' test, as it is written. Everything else in them only answers it sooner.
#[inline]
fn motion_fits(keys: &[MotionKey], anchor: usize, index: usize) -> bool {
    #[cfg(test)]
    REPLAYED.with(|count| count.set(count.get() + (index - anchor) as u64));
    let a = &keys[anchor].cframe;
    let b = &keys[index + 1].cframe;
    let ta = keys[anchor].at;
    let tb = keys[index + 1].at;
    (anchor + 1..=index).all(|between| {
        let v = &keys[between].cframe;
        let alpha = (keys[between].at - ta) / (tb - ta).max(1e-9);
        (0..12).all(|c| (a[c] + (b[c] - a[c]) * alpha - v[c]).abs() <= motion_allowance(c, v[c]))
    })
}

/// [`motion_fits`] of a tween's keys, whose values are `values` (a key without numbers, or with another count of them
/// than the anchor's, fits nothing)
#[cfg(test)]
#[inline]
fn tween_fits(keys: &[TweenKey], values: &[Option<Vec<f64>>], anchor: usize, index: usize) -> bool {
    #[cfg(test)]
    REPLAYED.with(|count| count.set(count.get() + (index - anchor) as u64));
    let (a, b) = (&values[anchor], &values[index + 1]);
    let (ta, tb) = (keys[anchor].at, keys[index + 1].at);
    match (a, b) {
        (Some(a), Some(b)) if a.len() == b.len() => (anchor + 1..=index).all(|between| {
            let Some(v) = &values[between] else { return false };
            if v.len() != a.len() {
                return false;
            }
            let alpha = (keys[between].at - ta) / (tb - ta).max(1e-9);
            v.iter().zip(a.iter().zip(b.iter())).all(|(v, (a, b))| (a + (b - a) * alpha - v).abs() <= tween_allowance(0, *v))
        }),
        _ => false,
    }
}

/// What a tween key's numbers may stray by: a proportion
#[inline]
fn tween_allowance(_component: usize, value: f64) -> f64 {
    1e-4 * (1.0 + value.abs())
}

#[cfg(test)]
thread_local! {
    /// How many between-keys this thread's reducers tested by the test itself ([`motion_fits`], [`tween_fits`]): what
    /// the cone could not answer
    static REPLAYED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// What answers a reducer's test ([`motion_fits`]) for a run of keys after one anchor without testing every key between
/// again: for each component, the slopes of the lines from the anchor that pass every between-key within its allowance.
///
/// A reducer keeps an anchor and asks, for each next key, whether the line from the anchor to it passes all the keys
/// between. Asked by the test, a run of n keys that all fit costs n²/2 tests of a between-key (a part that moves
/// straight, or stands still under a carrier, for ten minutes at 60 Hz: 36,000 keys, 648 million tests). But a
/// between-key (t, v ± e) only bounds the slope of the line: (v - e - a) / (t - ta) <= s <= (v + e - a) / (t - ta),
/// and the bounds of all the keys between are one interval, which takes each new key in constant time.
///
/// The test's answer is one of floating point: it is the sign of a rounded sum against a rounded allowance, and the
/// slope form rounds otherwise. So the cone keeps two intervals a component, one inside the exact one by a margin and
/// one outside it, and answers only what both rounding paths agree on: a slope in every inner interval fits, a slope
/// outside an outer interval does not, and anything between is not answered here: the caller runs the test itself.
/// The margin is far above what either path's rounding can move the compared value by (a few units in the last place
/// of the largest value of the component and of its allowance: [`Cone::over`]) and far below any allowance, so an
/// unanswered test takes a key within about 1e-12 of its allowance. Keys whose times do not rise, an end key less than
/// the test's own 1e-9 after the anchor, and numbers that are not finite are not answered either.
struct Cone {
    /// Each component's margin
    margin: Vec<f64>,
    /// The anchor's time, and the time of the last key taken in
    anchor_at: f64,
    last_at: f64,
    inner_low: Vec<f64>,
    inner_high: Vec<f64>,
    outer_low: Vec<f64>,
    outer_high: Vec<f64>,
    /// Nothing is answered for this anchor any more
    unsure: bool,
    /// Nothing is answered at all: a margin that is not finite
    unusable: bool,
}

impl Cone {
    /// A cone for keys of `dims` components whose values are `values` (every key's, of the whole track) and whose
    /// allowances `allowance` gives.
    ///
    /// The margin of a component is 128 epsilon (256 units of rounding) of three times its largest magnitude plus its
    /// largest allowance. The test's compared value, `a + (b - a) * ((t - ta) / (tb - ta)) - v`, is off its exact value
    /// by less than 9 units of rounding of `|a| + |b| + |v|` (seven roundings, each of a term no larger than that), and
    /// the slope form's comparison, taken to the same scale, by less than 8 units of `|a| + |b| + |v| + e`: under 17
    /// in all where the margin is 256.
    fn over<'a>(dims: usize, values: impl Iterator<Item = &'a [f64]>, allowance: fn(usize, f64) -> f64) -> Cone {
        let mut largest = vec![0.0f64; dims];
        let mut allowed = vec![0.0f64; dims];
        let mut unusable = false;
        for value in values {
            for (component, &number) in value.iter().enumerate().take(dims) {
                let allowance = allowance(component, number);
                unusable |= !number.is_finite() || !allowance.is_finite();
                largest[component] = largest[component].max(number.abs());
                allowed[component] = allowed[component].max(allowance.abs());
            }
        }
        let margin: Vec<f64> = (0..dims).map(|component| 128.0 * f64::EPSILON * (3.0 * largest[component] + allowed[component]) + 1e-300).collect();
        unusable |= margin.iter().any(|margin| !margin.is_finite());
        Cone {
            margin,
            anchor_at: 0.0,
            last_at: 0.0,
            inner_low: vec![f64::NEG_INFINITY; dims],
            inner_high: vec![f64::INFINITY; dims],
            outer_low: vec![f64::NEG_INFINITY; dims],
            outer_high: vec![f64::INFINITY; dims],
            unsure: unusable,
            unusable,
        }
    }

    /// A new anchor, at the time `at`: no key between yet
    fn reset(&mut self, at: f64) {
        self.anchor_at = at;
        self.last_at = at;
        self.unsure = self.unusable || !at.is_finite();
        self.inner_low.fill(f64::NEG_INFINITY);
        self.inner_high.fill(f64::INFINITY);
        self.outer_low.fill(f64::NEG_INFINITY);
        self.outer_high.fill(f64::INFINITY);
    }

    /// Takes in the between-key `value` at the time `at`, for the anchor whose value is `anchor`
    fn add(&mut self, anchor: &[f64], at: f64, value: &[f64], allowance: fn(usize, f64) -> f64) {
        if self.unsure {
            return;
        }
        let elapsed = at - self.anchor_at;
        if !(at > self.last_at && elapsed > 0.0 && elapsed.is_finite()) {
            self.unsure = true;
            return;
        }
        self.last_at = at;
        let normal_or_zero = |v: f64| v.is_finite() && (v == 0.0 || v.abs() >= f64::MIN_POSITIVE);
        for component in 0..anchor.len().min(self.margin.len()) {
            let (allowed, margin) = (allowance(component, value[component]), self.margin[component]);
            let offset = value[component] - anchor[component];
            let inner = ((offset - allowed + margin) / elapsed, (offset + allowed - margin) / elapsed);
            let outer = ((offset - allowed - margin) / elapsed, (offset + allowed + margin) / elapsed);
            if !(normal_or_zero(inner.0) && normal_or_zero(inner.1) && normal_or_zero(outer.0) && normal_or_zero(outer.1)) {
                self.unsure = true;
                return;
            }
            self.inner_low[component] = self.inner_low[component].max(inner.0);
            self.inner_high[component] = self.inner_high[component].min(inner.1);
            self.outer_low[component] = self.outer_low[component].max(outer.0);
            self.outer_high[component] = self.outer_high[component].min(outer.1);
        }
    }

    /// Whether the line from the anchor (`anchor`) to the key `end` at the time `at` passes every key taken in, as the
    /// test itself answers; None where that is not certain
    fn decide(&self, anchor: &[f64], at: f64, end: &[f64]) -> Option<bool> {
        if self.unsure {
            return None;
        }
        let span = at - self.anchor_at;
        // (the test's own floor on the span, and keys in the order of their times: a between-key is then no later than
        // the end, which the margin's bound takes for granted)
        if !(at > self.last_at && span > 1e-9 && span.is_finite()) {
            return None;
        }
        let mut fits = true;
        for component in 0..anchor.len().min(self.margin.len()) {
            let slope = (end[component] - anchor[component]) / span;
            if !(slope.is_finite() && (slope == 0.0 || slope.abs() >= f64::MIN_POSITIVE)) {
                return None;
            }
            if slope < self.outer_low[component] || slope > self.outer_high[component] {
                return Some(false);
            }
            fits &= slope >= self.inner_low[component] && slope <= self.inner_high[component];
        }
        fits.then_some(true)
    }
}

/// Drops motion keys a straight line between their neighbours reproduces, directly on `[f64; 12]`. The keys kept are
/// those [`motion_fits`] decides, key by key; a [`Cone`] answers it for all but the keys at the very edge of their
/// allowance, so a track costs its length and not its length squared.
fn reduce_motion(keys: Vec<MotionKey>) -> Vec<MotionKey> {
    if keys.len() <= 2 {
        return keys;
    }
    let mut cone = Cone::over(12, keys.iter().map(|key| &key.cframe[..]), motion_allowance);
    let mut kept = Vec::with_capacity(keys.len().min(64));
    kept.push(MotionKey { at: keys[0].at, cframe: keys[0].cframe });
    let mut anchor = 0usize;
    cone.reset(keys[0].at);
    for index in 1..keys.len() - 1 {
        cone.add(&keys[anchor].cframe, keys[index].at, &keys[index].cframe, motion_allowance);
        let fits = match cone.decide(&keys[anchor].cframe, keys[index + 1].at, &keys[index + 1].cframe) {
            Some(fits) => fits,
            None => motion_fits(&keys, anchor, index),
        };
        if !fits {
            kept.push(MotionKey { at: keys[index].at, cframe: keys[index].cframe });
            anchor = index;
            cone.reset(keys[index].at);
        }
    }
    let last = &keys[keys.len() - 1];
    kept.push(MotionKey { at: last.at, cframe: last.cframe });
    kept
}

/// Drops tween keys a straight line between their neighbours reproduces, without cloning `Json` values: the keys
/// [`tween_fits`] decides, answered by a [`Cone`] as [`reduce_motion`]'s are.
#[cfg(test)]
fn reduce_tween<'a>(keys: Vec<TweenKey<'a>>, values: &[Option<Vec<f64>>]) -> Vec<TweenKey<'a>> {
    if keys.len() <= 2 {
        return keys;
    }
    let dims = values.iter().flatten().map(Vec::len).max().unwrap_or(0);
    let mut cone = Cone::over(dims, values.iter().flatten().map(|value| &value[..]), tween_allowance);
    let mut kept = Vec::with_capacity(keys.len().min(64));
    kept.push(TweenKey { at: keys[0].at, value: keys[0].value });
    let mut anchor = 0usize;
    // (a run whose anchor, or one of whose between-keys, has no numbers or another count of them: nothing fits it)
    let mut dead = values[0].is_none();
    cone.reset(keys[0].at);
    for index in 1..keys.len() - 1 {
        if !dead {
            match (&values[anchor], &values[index]) {
                (Some(a), Some(v)) if v.len() == a.len() => cone.add(a, keys[index].at, v, tween_allowance),
                _ => dead = true,
            }
        }
        let fits = !dead
            && match (&values[anchor], &values[index + 1]) {
                (Some(a), Some(b)) if a.len() == b.len() => match cone.decide(a, keys[index + 1].at, b) {
                    Some(fits) => fits,
                    None => tween_fits(&keys, values, anchor, index),
                },
                _ => false,
            };
        if !fits {
            kept.push(TweenKey { at: keys[index].at, value: keys[index].value });
            anchor = index;
            dead = values[index].is_none();
            cone.reset(keys[index].at);
        }
    }
    let last = &keys[keys.len() - 1];
    kept.push(TweenKey { at: last.at, value: last.value });
    kept
}

#[inline]
fn push_numbers_exact(value: &Json, expected: usize, out: &mut Vec<f64>) -> bool {
    fn flatten(value: &Json, out: &mut Vec<f64>) -> bool {
        match value {
            Json::Number(n) => {
                out.push(n.as_f64().unwrap_or_default());
                true
            }
            Json::Array(items) => items.iter().all(|item| flatten(item, out)),
            _ => false,
        }
    }
    let start = out.len();
    flatten(value, out) && out.len() - start == expected
}

fn tween_fits_flat(keys: &[TweenKey], shape: usize, flat: &[f64], offsets: &[u32], anchor: usize, index: usize) -> bool {
    #[cfg(test)]
    REPLAYED.with(|count| count.set(count.get() + (index - anchor) as u64));
    let (oa, ob) = (offsets[anchor], offsets[index + 1]);
    if oa == u32::MAX || ob == u32::MAX {
        return false;
    }
    let a = &flat[oa as usize * shape..(oa as usize + 1) * shape];
    let b = &flat[ob as usize * shape..(ob as usize + 1) * shape];
    let (ta, tb) = (keys[anchor].at, keys[index + 1].at);
    let span = (tb - ta).max(1e-9);
    (anchor + 1..=index).all(|between| {
        let ov = offsets[between];
        if ov == u32::MAX {
            return false;
        }
        let v = &flat[ov as usize * shape..(ov as usize + 1) * shape];
        let alpha = (keys[between].at - ta) / span;
        v.iter().zip(a.iter().zip(b.iter())).all(|(v, (a, b))| (a + (b - a) * alpha - v).abs() <= tween_allowance(0, *v))
    })
}

/// Flat-buffer equivalent of [`reduce_tween`] (zero per-key `Vec<f64>` allocations).
fn reduce_tween_flat<'a>(keys: Vec<TweenKey<'a>>, shape: usize, flat: &[f64], offsets: &[u32]) -> Vec<TweenKey<'a>> {
    if keys.len() <= 2 {
        return keys;
    }
    let mut cone = Cone::over(
        shape,
        offsets.iter().filter(|&&o| o != u32::MAX).map(|&o| &flat[o as usize * shape..(o as usize + 1) * shape]),
        tween_allowance,
    );
    let mut kept = Vec::with_capacity(keys.len().min(64));
    kept.push(TweenKey { at: keys[0].at, value: keys[0].value });
    let mut anchor = 0usize;
    let mut dead = offsets[0] == u32::MAX;
    cone.reset(keys[0].at);
    for index in 1..keys.len() - 1 {
        if !dead {
            let (oa, ov) = (offsets[anchor], offsets[index]);
            if oa != u32::MAX && ov != u32::MAX {
                let a = &flat[oa as usize * shape..(oa as usize + 1) * shape];
                let v = &flat[ov as usize * shape..(ov as usize + 1) * shape];
                cone.add(a, keys[index].at, v, tween_allowance);
            } else {
                dead = true;
            }
        }
        let fits = !dead && {
            let (oa, ob) = (offsets[anchor], offsets[index + 1]);
            if oa != u32::MAX && ob != u32::MAX {
                let a = &flat[oa as usize * shape..(oa as usize + 1) * shape];
                let b = &flat[ob as usize * shape..(ob as usize + 1) * shape];
                match cone.decide(a, keys[index + 1].at, b) {
                    Some(fits) => fits,
                    None => tween_fits_flat(&keys, shape, flat, offsets, anchor, index),
                }
            } else {
                false
            }
        };
        if !fits {
            kept.push(TweenKey { at: keys[index].at, value: keys[index].value });
            anchor = index;
            dead = offsets[index] == u32::MAX;
            cone.reset(keys[index].at);
        }
    }
    let last = &keys[keys.len() - 1];
    kept.push(TweenKey { at: last.at, value: last.value });
    kept
}

fn has_moving_carrier_cached(inner: &Inner, start: usize, state: &mut [u8]) -> bool {
    let mut ancestor = inner.records[start].parent;
    let mut path = [0usize; 32];
    let mut depth = 0usize;
    let result = loop {
        let Some(above) = ancestor else { break false };
        match state[above] {
            1 => break false,
            2 => break true,
            _ => {}
        }
        let carrier = &inner.records[above];
        if !carrier.motion.is_empty() && carrier.rest.is_some() {
            state[above] = 2;
            break true;
        }
        if depth < path.len() {
            path[depth] = above;
            depth += 1;
        }
        ancestor = carrier.parent;
    };
    let mark = if result { 2 } else { 1 };
    for &idx in &path[..depth] {
        state[idx] = mark;
    }
    result
}

#[cfg(test)]
fn reduce(keys: Vec<Json>, field: &str, allowance: fn(usize, f64) -> f64) -> Vec<Json> {
    if keys.len() <= 2 {
        return keys;
    }
    let numbers = |key: &Json| key.get(field).and_then(encode::numbers);
    let mut kept = vec![keys[0].clone()];
    let mut anchor = 0usize;
    for index in 1..keys.len() - 1 {
        let (a, b) = (numbers(&keys[anchor]), numbers(&keys[index + 1]));
        let (ta, tb) = (keys[anchor]["at"].as_f64().unwrap_or(0.0), keys[index + 1]["at"].as_f64().unwrap_or(0.0));
        let fits = match (&a, &b) {
            (Some(a), Some(b)) if a.len() == b.len() => (anchor + 1..=index).all(|between| {
                let Some(v) = numbers(&keys[between]) else { return false };
                if v.len() != a.len() {
                    return false;
                }
                let alpha = (keys[between]["at"].as_f64().unwrap_or(0.0) - ta) / (tb - ta).max(1e-9);
                v.iter().enumerate().all(|(c, v)| (a[c] + (b[c] - a[c]) * alpha - v).abs() <= allowance(c, *v))
            }),
            _ => false,
        };
        if !fits {
            kept.push(keys[index].clone());
            anchor = index;
        }
    }
    kept.push(keys[keys.len() - 1].clone());
    kept
}

/// The playback (ror's README "Playback").
#[inline(never)]
fn playback(inner: &Inner) -> Playback {
    let mut actions: Vec<(f64, Box<[u8]>)> = Vec::new();
    let mut tweens: Vec<Box<[u8]>> = Vec::new();
    let mut motion: Vec<Box<[u8]>> = Vec::new();
    // (Lighting's and the Terrain's Clouds' values before the run's first write are the stage's: ror's `{"initial": true}`)
    let stage = json!({ "initial": true });
    let records = inner.records.iter().map(|record| (record, false)).chain(inner.lighting.iter().chain(inner.clouds.iter()).map(|record| (record, true)));
    for (record, staged) in records {
        let target = record.path.as_str();
        for (name, track, list) in &record.changes {
            let property = inner.property_names.get(name).map_or("", String::as_str);
            match track {
                Track::Enabled => {
                    for (frame, value) in list {
                        let at = time_of(inner, *frame);
                        actions.push((at, serialize_element(&EnabledAction { at, class: &record.class_name, enabled: value.as_bool() == Some(true), target })));
                    }
                    continue;
                }
                Track::TimeScale => {
                    for (frame, value) in list {
                        let at = time_of(inner, *frame);
                        actions.push((at, serialize_element(&TimeScaleAction { at, class: &record.class_name, target, time_scale: value })));
                    }
                    continue;
                }
                _ => {}
            }
            let continuous = !matches!(track, Track::Stepped) && list.windows(2).any(|pair| pair[1].0 == pair[0].0 + 1);
            let flat_list: Option<(usize, Vec<f64>)> = if continuous {
                if let Some(first_nums) = numbers(&list[0].1) {
                    let shape = first_nums.len();
                    let mut flat = Vec::with_capacity(list.len() * shape);
                    flat.extend_from_slice(&first_nums);
                    let mut ok = true;
                    for (_, v) in &list[1..] {
                        if !push_numbers_exact(v, shape, &mut flat) {
                            ok = false;
                            break;
                        }
                    }
                    ok.then_some((shape, flat))
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((shape, flat_list)) = flat_list {
                let (initial, initial_nums): (Option<&Json>, Option<Vec<f64>>) = if staged {
                    (Some(&stage), None)
                } else {
                    match record.file.get(name) {
                        Some(v) => match numbers(v) {
                            Some(n) if n.len() == shape => (Some(v), Some(n)),
                            _ => (None, None),
                        },
                        None => (None, None),
                    }
                };
                let mut keys: Vec<TweenKey<'_>> = Vec::with_capacity(list.len() * 2);
                // Flat storage for per-key numeric vectors (`u32::MAX` = None, else index into `key_flat` in units of `shape`)
                let mut key_offsets: Vec<u32> = Vec::with_capacity(list.len() * 2);
                let mut key_flat: Vec<f64> = Vec::with_capacity((list.len() * 2 + 1) * shape);
                let mut prev_frame: Option<u32> = None;
                let mut prev_val: Option<&Json> = initial;
                let mut prev_off: u32 = match &initial_nums {
                    Some(n) => {
                        key_flat.extend_from_slice(n);
                        0
                    }
                    None => u32::MAX,
                };
                for (i, (frame, value)) in list.iter().enumerate() {
                    let gap = match prev_frame {
                        None => *frame > 0,
                        Some(last) => last + 1 < *frame,
                    };
                    if gap {
                        if let Some(held) = prev_val {
                            keys.push(TweenKey { at: time_of(inner, frame - 1), value: held });
                            key_offsets.push(prev_off);
                        }
                    }
                    let off = (key_flat.len() / shape.max(1)) as u32;
                    key_flat.extend_from_slice(&flat_list[i * shape..(i + 1) * shape]);
                    keys.push(TweenKey { at: time_of(inner, *frame), value });
                    key_offsets.push(off);
                    prev_frame = Some(*frame);
                    prev_val = Some(value);
                    prev_off = off;
                }
                let keys = reduce_tween_flat(keys, shape, &key_flat, &key_offsets);
                tweens.push(serialize_element(&TweenTrack { keys: &keys, property, target }));
            } else {
                for (frame, value) in list {
                    let at = time_of(inner, *frame);
                    actions.push((at, serialize_element(&SetAction { at, set: SingleField(property, value), target })));
                }
            }
        }
        // each burst with where its emitter was at the call (a client spawns it from where the emitter is at the frame's particle
        // step, after the frame's render-step bindings, which ror reads at the action's time; a burst after the frame's render
        // carries the next frame's time, as the sample after it is that frame's: docs/engine.md "Recorder")
        for (frame, count, from) in &record.emits {
            let count = count.round();
            if count > 0.0 {
                let at = time_of(inner, *frame);
                let (cframe, part_size) = match from.filter(|from| finite_affine(&from.cframe)) {
                    Some(from) => (
                        Some(encode::cframe_numbers(&from.cframe)),
                        from.part_size.filter(|size| size.is_finite()).map(|size| [round(size.x as f64), round(size.y as f64), round(size.z as f64)]),
                    ),
                    None => (None, None),
                };
                actions.push((at, serialize_element(&EmitAction { at, cframe, class: &record.class_name, emit: count as u64, part_size, target })));
            }
        }
        // instance references written after it appeared: the path of the instance named, or none
        for (frame, name, named) in &record.ref_changes {
            let property = inner.property_names.get(name).map_or("", String::as_str);
            let target_path: Option<&str> = named.and_then(|named| inner.by_id.get(&named)).map(|&found| inner.records[found].path.as_str());
            let at = time_of(inner, *frame);
            actions.push((at, serialize_element(&SetAction { at, set: SingleField(property, &target_path), target })));
        }
        for frame in &record.clears {
            let at = time_of(inner, *frame);
            actions.push((at, serialize_element(&ClearAction { at, class: &record.class_name, clear: true, target })));
        }
        for (frame, _, path) in &record.parents {
            let at = time_of(inner, *frame);
            actions.push((at, serialize_element(&ParentAction { at, parent: path, target })));
        }
        if !record.motion.is_empty() {
            let mut keys: Vec<MotionKey> = Vec::with_capacity(record.motion.len() * 2);
            let mut prev_frame: Option<u32> = None;
            let mut prev_val: Option<[f64; 12]> = None;
            for (frame, cframe) in &record.motion {
                let gap = match prev_frame {
                    None => *frame > 0,
                    Some(last) => last + 1 < *frame,
                };
                if gap {
                    if let Some(held) = prev_val {
                        keys.push(MotionKey { at: time_of(inner, frame - 1), cframe: held });
                    }
                }
                let val = encode::cframe_numbers(cframe);
                keys.push(MotionKey { at: time_of(inner, *frame), cframe: val });
                prev_frame = Some(*frame);
                prev_val = Some(val);
            }
            let keys = reduce_motion(keys);
            let physics_from = record.physics_from.filter(|_| !record.physics_steered).map(|frame| time_of(inner, frame));
            motion.push(serialize_motion_bytes(&keys, physics_from, target));
        }
    }
    for (frame, class, shown) in &inner.stage {
        let at = time_of(inner, *frame);
        actions.push((at, serialize_element(&StageAction { at, class, parent: if *shown { "Lighting" } else { "" }, target: "Lighting" })));
    }
    // a player's Character or Team naming another: the path of its copy, or none
    for track in &inner.players {
        let target = inner.records[track.record].path.as_str();
        for (which, property) in PLAYER_REFS.iter().enumerate() {
            for &(frame, record) in track.refs[which].iter().skip(1) {
                let at = time_of(inner, frame);
                let named: Option<&str> = record.map(|index| inner.records[index].path.as_str());
                actions.push((at, serialize_element(&SetAction { at, set: SingleField(property, &named), target })));
            }
        }
    }
    // a core GUI switch turned: each one that changed
    for pair in inner.core_gui.windows(2) {
        let ((_, before, topbar_before), (frame, now, topbar)) = (&pair[0], &pair[1]);
        let at = time_of(inner, *frame);
        for (((_, name), was), is) in inner.core_gui_items.iter().zip(before).zip(now) {
            if was != is {
                actions.push((at, serialize_element(&SetAction { at, set: SingleField(name, is), target: STARTER_GUI })));
            }
        }
        if topbar_before != topbar {
            actions.push((at, serialize_element(&SetAction { at, set: SingleField("TopbarEnabled", topbar), target: STARTER_GUI })));
        }
    }
    // a part that stays put under a part that moves stays put (ror carries what is under a moving part);
    // an attachment or a bone (an Attachment) is never pinned: it goes where its part goes
    let mut carrier_state = vec![0u8; inner.records.len()];
    for (index, record) in inner.records.iter().enumerate() {
        if record.motion.is_empty()
            && !record.attachment
            && let Some(rest) = record.rest
            && has_moving_carrier_cached(inner, index, &mut carrier_state)
        {
            motion.push(serialize_still_motion_bytes(&encode::cframe_numbers(&rest), &record.path));
        }
    }
    // (stable: equal times keep the order they were made in)
    crate::sort::by(&mut actions, |a, b| a.0.total_cmp(&b.0));
    let frames = ((inner.fps - 60.0).abs() > 1e-9 || inner.times.is_some()).then(|| Json::Array((0..=inner.frame).map(|f| json!(time_of(inner, f))).collect()));
    Playback { actions, tweens, motion, frames }
}

/// events.json without its sound log (`sounds` holds `[]`: [`write_events`] fills it via [`write_sound_rows_to`]).
#[inline(never)]
fn events(engine: &Engine) -> Json {
    let state = engine.state.borrow();
    let output: Vec<Json> = state.output.entries.iter().map(event_json).collect();
    json!({ "output": output, "soundVersion": SOUND_VERSION, "sounds": [] })
}

/// Fast path for `f64` values that are exact multiples of `1e-5` (as produced by `round`) within `ryu`'s
/// fixed-point decimal range `[1e-5, 1_000_000.0]`. Guarded by exact round-trip bit equality
/// `((scaled as f64) / 100_000.0).to_bits() == abs.to_bits()`, so `-0.0`, NaN, ±inf, subnormals,
/// unrounded values, and values outside `[1e-5, 1_000_000.0]` fall back to `CompactFormatter`.
#[inline]
fn format_fixed5(bits: u64) -> Option<([u8; 24], usize)> {
    let abs = f64::from_bits(bits & !(1u64 << 63));
    if !(1e-5..=1_000_000.0).contains(&abs) {
        return None;
    }
    let scaled = (abs * 100_000.0 + 0.5) as u64;
    if ((scaled as f64) / 100_000.0).to_bits() != abs.to_bits() {
        return None;
    }
    let mut tmp = [0u8; 24];
    let mut pos = 0usize;
    if (bits >> 63) != 0 {
        tmp[pos] = b'-';
        pos += 1;
    }
    let int_part = scaled / 100_000;
    let frac_part = (scaled % 100_000) as u32;
    if int_part == 0 {
        tmp[pos] = b'0';
        pos += 1;
    } else {
        let mut digits = [0u8; 8];
        let mut n = 0usize;
        let mut v = int_part;
        while v > 0 {
            digits[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
        while n > 0 {
            n -= 1;
            tmp[pos] = digits[n];
            pos += 1;
        }
    }
    tmp[pos] = b'.';
    pos += 1;
    if frac_part == 0 {
        tmp[pos] = b'0';
        pos += 1;
    } else {
        let mut f = frac_part;
        let mut d = [0u8; 5];
        d[4] = b'0' + (f % 10) as u8;
        f /= 10;
        d[3] = b'0' + (f % 10) as u8;
        f /= 10;
        d[2] = b'0' + (f % 10) as u8;
        f /= 10;
        d[1] = b'0' + (f % 10) as u8;
        f /= 10;
        d[0] = b'0' + f as u8;
        let mut len = 5usize;
        while len > 1 && d[len - 1] == b'0' {
            len -= 1;
        }
        tmp[pos..pos + len].copy_from_slice(&d[..len]);
        pos += len;
    }
    Some((tmp, pos))
}

#[inline]
fn write_fixed5(buf: &mut Vec<u8>, bits: u64) -> bool {
    let Some((tmp, pos)) = format_fixed5(bits) else {
        return false;
    };
    buf.extend_from_slice(&tmp[..pos]);
    true
}

/// Formats `f64` identically to `serde_json::Serializer::serialize_f64` (`CompactFormatter` + non-finite as `null`),
/// fast-pathing common exact bit patterns and 5-decimal rounded values via [`write_fixed5`].
#[inline]
fn write_json_f64(buf: &mut Vec<u8>, value: f64) {
    use serde_json::ser::Formatter;
    let bits = value.to_bits();
    if bits == 0.0f64.to_bits() {
        buf.extend_from_slice(b"0.0");
    } else if bits == 1.0f64.to_bits() {
        buf.extend_from_slice(b"1.0");
    } else if bits == (-1.0f64).to_bits() {
        buf.extend_from_slice(b"-1.0");
    } else if bits == 0.5f64.to_bits() {
        buf.extend_from_slice(b"0.5");
    } else if bits == (-0.0f64).to_bits() {
        buf.extend_from_slice(b"-0.0");
    } else if !write_fixed5(buf, bits) {
        if value.is_finite() {
            let _ = serde_json::ser::CompactFormatter.write_f64(buf, value);
        } else {
            buf.extend_from_slice(b"null");
        }
    }
}

#[inline]
fn write_json_u32(buf: &mut Vec<u8>, value: u32) {
    use serde_json::ser::Formatter;
    let _ = serde_json::ser::CompactFormatter.write_u32(buf, value);
}

#[inline]
fn write_sound_region(buf: &mut Vec<u8>, idx: u32, regions: &[[f64; 2]]) {
    if idx == NO_INDEX {
        buf.extend_from_slice(b"null");
    } else {
        let [min, max] = regions[idx as usize];
        buf.push(b'[');
        write_json_f64(buf, min);
        buf.push(b',');
        write_json_f64(buf, max);
        buf.push(b']');
    }
}

/// A row of the sound log or an entry of the listener as events.json holds it: one line, four spaces in, compact
/// (`serde_json::to_vec`'s bytes). The file around them stays pretty; a JSON reader sees the values a pretty row held (the
/// same keys in the same order, the same numbers), in about 60 % of the bytes.
#[cfg(test)]
fn compact_line<T: Serialize>(value: &T, out: &mut Vec<u8>) {
    let start = out.len();
    out.extend_from_slice(b"    ");
    if serde_json::to_writer(&mut *out, value).is_err() {
        out.truncate(start + 4);
    }
}

/// A by-voice head of [`SoundRowWriter`]: the key it was written for and where its bytes lie in `heads` (`from..to`).
type Head<K> = Option<(K, (u32, u32))>;

/// Per-voice cache of a complete `,"emitter":{...}` JSON fragment: only populated into `heads` on the second
/// sighting of the same `row.place` so still fading placed voices copy preformatted bytes while moving voices
/// never grow `heads`.
#[derive(Clone, Copy)]
enum EmitterCache {
    None,
    SeenOnce(u32),
    Cached { place: u32, from: u32, to: u32 },
}

/// Direct sound row formatter producing byte-identical output to `compact_line(&SoundRowSer)` while reusing pre-escaped
/// unique strings and caching repeated per-frame `(time, frame)`, `(groupVolume, playbackSpeed)`, `timePosition`, and
/// `rollOff*`/`dopplerScale`/`distanceFactor` tails across adjacent rows, and per voice what its rows repeat (`voice` to
/// `volume`'s key; the emitter prefix, and full emitter on repeated stationary place).
struct SoundRowWriter {
    escaped: Vec<Vec<u8>>,
    time_frame_key: Option<(u64, u32)>,
    time_frame_buf: Vec<u8>,
    group_speed_key: Option<(u64, u64)>,
    group_speed_buf: Vec<u8>,
    pos_key: Option<u64>,
    pos_buf: Vec<u8>,
    roll_off_key: Option<u32>,
    roll_off_buf: Vec<u8>,
    /// By voice: where in `heads` its `","voice":V,"local":L,"sound":S,"soundId":I,"volume":` is, for `(local, sound, soundId)`
    voice_heads: Vec<Head<(bool, u32, u32)>>,
    /// By voice: where in `heads` its `,"emitter":{"kind":K,"path":P,"position":[` is, for `(kind, path)`
    emitter_heads: Vec<Head<(EmitterKind, u32)>>,
    /// By voice: 2nd-sighting cache of the complete `,"emitter":{...}` fragment keyed by `row.place`
    emitter_full: Vec<EmitterCache>,
    /// The by-voice heads' bytes, one after another (a copy's one row adds its own without an allocation of its own)
    heads: Vec<u8>,
}

impl SoundRowWriter {
    fn new(strings: &SoundStrings) -> Self {
        let escaped = strings.list.iter().map(|s| serde_json::to_vec(s).unwrap_or_else(|_| b"\"\"".to_vec())).collect();
        SoundRowWriter {
            escaped,
            time_frame_key: None,
            time_frame_buf: Vec::with_capacity(96),
            group_speed_key: None,
            group_speed_buf: Vec::with_capacity(96),
            pos_key: None,
            pos_buf: Vec::with_capacity(32),
            roll_off_key: None,
            roll_off_buf: Vec::with_capacity(256),
            voice_heads: Vec::new(),
            emitter_heads: Vec::new(),
            emitter_full: Vec::new(),
            heads: Vec::with_capacity(4096),
        }
    }

    /// The slot of `voice` in a by-voice cache (voices are numbered from 1 up, so the table stays as long as the voices).
    #[inline]
    fn slot<T>(table: &mut Vec<Option<T>>, voice: u32) -> &mut Option<T> {
        let at = voice as usize;
        if at >= table.len() {
            table.resize_with(at + 1, || None);
        }
        &mut table[at]
    }

    #[inline]
    fn slot_emitter(table: &mut Vec<EmitterCache>, voice: u32) -> &mut EmitterCache {
        let at = voice as usize;
        if at >= table.len() {
            table.resize(at + 1, EmitterCache::None);
        }
        &mut table[at]
    }

    fn write_row(&mut self, buf: &mut Vec<u8>, row: &SoundRow, inner: &Inner) {
        let tf_key = (row.time.to_bits(), row.frame);
        if self.time_frame_key != Some(tf_key) {
            self.time_frame_key = Some(tf_key);
            self.time_frame_buf.clear();
            self.time_frame_buf.extend_from_slice(b"    {\"time\":");
            write_json_f64(&mut self.time_frame_buf, row.time);
            self.time_frame_buf.extend_from_slice(b",\"frame\":");
            write_json_u32(&mut self.time_frame_buf, row.frame);
            self.time_frame_buf.extend_from_slice(b",\"event\":\"");
        }
        buf.extend_from_slice(&self.time_frame_buf);
        buf.extend_from_slice(row.event.as_str().as_bytes());
        let head_key = (row.local, row.sound, row.sound_id);
        let (from, to) = match Self::slot(&mut self.voice_heads, row.voice) {
            Some((key, range)) if *key == head_key => *range,
            head => {
                let bytes = &mut self.heads;
                let from = bytes.len() as u32;
                bytes.extend_from_slice(b"\",\"voice\":");
                write_json_u32(bytes, row.voice);
                bytes.extend_from_slice(if row.local { b",\"local\":true,\"sound\":" } else { b",\"local\":false,\"sound\":" });
                bytes.extend_from_slice(&self.escaped[row.sound as usize]);
                bytes.extend_from_slice(b",\"soundId\":");
                bytes.extend_from_slice(&self.escaped[row.sound_id as usize]);
                bytes.extend_from_slice(b",\"volume\":");
                let range = (from, bytes.len() as u32);
                *head = Some((head_key, range));
                range
            }
        };
        buf.extend_from_slice(&self.heads[from as usize..to as usize]);
        write_json_f64(buf, row.volume);
        let gs_key = (row.group_volume.to_bits(), row.speed.to_bits());
        if self.group_speed_key != Some(gs_key) {
            self.group_speed_key = Some(gs_key);
            self.group_speed_buf.clear();
            self.group_speed_buf.extend_from_slice(b",\"groupVolume\":");
            write_json_f64(&mut self.group_speed_buf, row.group_volume);
            self.group_speed_buf.extend_from_slice(b",\"playbackSpeed\":");
            write_json_f64(&mut self.group_speed_buf, row.speed);
            self.group_speed_buf.extend_from_slice(b",\"timePosition\":");
        }
        buf.extend_from_slice(&self.group_speed_buf);
        let pos_bits = row.position.to_bits();
        if self.pos_key != Some(pos_bits) {
            self.pos_key = Some(pos_bits);
            self.pos_buf.clear();
            write_json_f64(&mut self.pos_buf, row.position);
        }
        buf.extend_from_slice(&self.pos_buf);
        if row.playback_region == NO_INDEX && row.loop_region == NO_INDEX {
            buf.extend_from_slice(if row.looped {
                b",\"looped\":true,\"playbackRegion\":null,\"loopRegion\":null"
            } else {
                b",\"looped\":false,\"playbackRegion\":null,\"loopRegion\":null"
            });
        } else {
            buf.extend_from_slice(if row.looped { b",\"looped\":true,\"playbackRegion\":" } else { b",\"looped\":false,\"playbackRegion\":" });
            write_sound_region(buf, row.playback_region, &inner.sound_regions);
            buf.extend_from_slice(b",\"loopRegion\":");
            write_sound_region(buf, row.loop_region, &inner.sound_regions);
        }
        if row.place != NO_INDEX {
            let place = &inner.sound_places[row.place as usize];
            if place.kind == EmitterKind::None {
                buf.extend_from_slice(b",\"emitter\":null");
            } else {
                let slot = Self::slot_emitter(&mut self.emitter_full, row.voice);
                match *slot {
                    EmitterCache::Cached { place: cached_place, from, to } if cached_place == row.place => {
                        buf.extend_from_slice(&self.heads[from as usize..to as usize]);
                    }
                    EmitterCache::SeenOnce(prev_place) if prev_place == row.place => {
                        let bytes = &mut self.heads;
                        let from = bytes.len() as u32;
                        bytes.extend_from_slice(b",\"emitter\":{\"kind\":\"");
                        bytes.extend_from_slice(place.kind.as_str().as_bytes());
                        bytes.extend_from_slice(b"\",\"path\":");
                        bytes.extend_from_slice(&self.escaped[place.path as usize]);
                        bytes.extend_from_slice(b",\"position\":[");
                        write_json_f64(bytes, place.position[0]);
                        bytes.push(b',');
                        write_json_f64(bytes, place.position[1]);
                        bytes.push(b',');
                        write_json_f64(bytes, place.position[2]);
                        bytes.extend_from_slice(b"]}");
                        let to = bytes.len() as u32;
                        *slot = EmitterCache::Cached { place: row.place, from, to };
                        buf.extend_from_slice(&self.heads[from as usize..to as usize]);
                    }
                    _ => {
                        *slot = EmitterCache::SeenOnce(row.place);
                        let head_key = (place.kind, place.path);
                        let (from, to) = match Self::slot(&mut self.emitter_heads, row.voice) {
                            Some((key, range)) if *key == head_key => *range,
                            head => {
                                let bytes = &mut self.heads;
                                let from = bytes.len() as u32;
                                bytes.extend_from_slice(b",\"emitter\":{\"kind\":\"");
                                bytes.extend_from_slice(place.kind.as_str().as_bytes());
                                bytes.extend_from_slice(b"\",\"path\":");
                                bytes.extend_from_slice(&self.escaped[place.path as usize]);
                                bytes.extend_from_slice(b",\"position\":[");
                                let range = (from, bytes.len() as u32);
                                *head = Some((head_key, range));
                                range
                            }
                        };
                        buf.extend_from_slice(&self.heads[from as usize..to as usize]);
                        write_json_f64(buf, place.position[0]);
                        buf.push(b',');
                        write_json_f64(buf, place.position[1]);
                        buf.push(b',');
                        write_json_f64(buf, place.position[2]);
                        buf.extend_from_slice(b"]}");
                    }
                }
            }
            if place.roll_off != NO_INDEX {
                if self.roll_off_key != Some(place.roll_off) {
                    let ro = inner.sound_roll_offs[place.roll_off as usize];
                    self.roll_off_key = Some(place.roll_off);
                    self.roll_off_buf.clear();
                    self.roll_off_buf.extend_from_slice(b",\"rollOffMode\":\"");
                    self.roll_off_buf.extend_from_slice(ro.mode.as_bytes());
                    self.roll_off_buf.extend_from_slice(b"\",\"rollOffMinDistance\":");
                    write_json_f64(&mut self.roll_off_buf, ro.min);
                    self.roll_off_buf.extend_from_slice(b",\"rollOffMaxDistance\":");
                    write_json_f64(&mut self.roll_off_buf, ro.max);
                    self.roll_off_buf.extend_from_slice(b",\"rollOffScale\":");
                    write_json_f64(&mut self.roll_off_buf, ro.scale);
                    self.roll_off_buf.extend_from_slice(b",\"dopplerScale\":");
                    write_json_f64(&mut self.roll_off_buf, ro.doppler);
                    self.roll_off_buf.extend_from_slice(b",\"distanceFactor\":");
                    write_json_f64(&mut self.roll_off_buf, ro.factor);
                }
                buf.extend_from_slice(&self.roll_off_buf);
            }
        }
        if row.graph != NO_INDEX {
            let extra = inner.sound_graph[row.graph as usize];
            if let Some([left, right]) = extra.ears {
                buf.extend_from_slice(b",\"ears\":[");
                write_json_f64(buf, left);
                buf.push(b',');
                write_json_f64(buf, right);
                buf.push(b']');
            }
            if extra.effects != 0 {
                buf.extend_from_slice(b",\"effects\":[");
                for (index, name) in inner.sound_strings.get(extra.effects).split(',').enumerate() {
                    if index > 0 {
                        buf.push(b',');
                    }
                    buf.push(b'"');
                    buf.extend_from_slice(name.as_bytes());
                    buf.push(b'"');
                }
                buf.push(b']');
            }
        }
        buf.push(b'}');
    }
}

/// Streams the sound log's rows directly into `file` as the JSON `sounds` array (`[]` when empty, else one compact row a
/// line, four spaces in: [`compact_line`]) using a reusable 256 KB buffer instead of materializing the whole file in memory.
#[inline(never)]
fn write_sound_rows_to(inner: &Inner, file: &mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()> {
    use std::io::Write;
    if inner.sound_log.is_empty() {
        return file.write_all(b"[]");
    }
    const FLUSH_AT: usize = 256 * 1024;
    let mut writer = SoundRowWriter::new(&inner.sound_strings);
    let mut buf = Vec::with_capacity(FLUSH_AT + 2048);
    buf.extend_from_slice(b"[\n");
    for (index, row) in inner.sound_log.iter().enumerate() {
        if index > 0 {
            buf.extend_from_slice(b",\n");
        }
        writer.write_row(&mut buf, row, inner);
        if buf.len() >= FLUSH_AT {
            file.write_all(&buf)?;
            buf.clear();
        }
    }
    buf.extend_from_slice(b"\n  ]");
    file.write_all(&buf)
}

/// The summary; `(errors, warns)`: the output lines of those kinds.
#[inline(never)]
fn summary(inner: &Inner, (errors, warns): (usize, usize), playback: &Playback, mut extra: Map<String, Json>) -> Json {
    // (a timing check's: the work each sampled frame did, ms at desktop prices, the first sample's being everything before it)
    if let Some(totals) = &inner.frame_work {
        let mut last = 0.0;
        let work: Vec<Json> = totals
            .iter()
            .map(|total| {
                let frame = (total - last) * 1000.0;
                last = *total;
                json!((frame * 1e6).round() / 1e6)
            })
            .collect();
        extra.insert("frame_work_ms".into(), Json::Array(work));
    }
    let mut activity: Vec<(u32, usize)> = Vec::new();
    let mut bump = |frame: u32, count: usize| match activity.iter_mut().find(|(f, _)| *f == frame) {
        Some((_, c)) => *c += count,
        None => activity.push((frame, count)),
    };
    // (the players, teams and stats a client's recording keeps are no instances drawn: a summary counts the world's)
    for record in inner.records.iter().filter(|record| record.holder.is_none()) {
        if record.appear > 0 {
            bump(record.appear, 1);
        }
        for (frame, count, _) in &record.emits {
            bump(*frame, *count as usize);
        }
    }
    crate::sort::ord(&mut activity);
    let count = |key: &str| match key {
        "actions" => playback.actions.len(),
        "tweens" => playback.tweens.len(),
        _ => playback.motion.len(),
    };
    extra.insert("frames".into(), json!(inner.frame + 1));
    extra.insert("fps".into(), json!(inner.fps));
    extra.insert("duration".into(), json!(time_of(inner, inner.frame)));
    extra.insert("instances".into(), json!(inner.records.iter().filter(|record| record.holder.is_none()).count()));
    extra.insert("actions".into(), json!(count("actions")));
    extra.insert("tweens".into(), json!(count("tweens")));
    extra.insert("motion".into(), json!(count("motion")));
    extra.insert("emits".into(), json!(inner.records.iter().map(|r| r.emits.len()).sum::<usize>()));
    // (the starts heard: plays, resumes, local plays)
    extra.insert("sounds".into(), json!(inner.sound_log.iter().filter(|row| matches!(row.event, SoundEvent::Play | SoundEvent::Resume)).count()));
    extra.insert("errors".into(), json!(errors));
    extra.insert("warnings".into(), json!(warns));
    extra.insert("recorderWarnings".into(), json!(inner.warnings));
    let mut unsupported: Vec<&String> = inner.unsupported.iter().collect();
    crate::sort::ord(&mut unsupported);
    extra.insert("unsupported".into(), json!(unsupported));
    extra.insert("activity".into(), Json::Array(activity.into_iter().map(|(frame, count)| json!({ "at": time_of(inner, frame), "count": count })).collect()));
    Json::Object(extra)
}

#[cfg(test)]
mod sound_writer_tests {
    use super::*;

    /// Verifies that `SoundRowWriter` produces bytes identical to `compact_line(&SoundRowSer)` across every
    /// event variant, region combination, spatial/null emitter, roll-off mode, escaped string, special float, and
    /// cache hit/miss transition.
    #[test]
    fn sound_row_writer_matches_serde_json_byte_for_byte() {
        let mut inner = Inner::default();
        let s_plain = inner.sound_strings.intern("Workspace.Speaker.Tone");
        let s_escaped = inner.sound_strings.intern("Workspace.\"Quote\"\\Slash\nLine\tTab\x01End");
        let s_id = inner.sound_strings.intern("rbxassetid://9100000101");
        let s_part = inner.sound_strings.intern("Workspace.Part\"1\"\\A");
        let s_att = inner.sound_strings.intern("Workspace.Post.Bell");
        let r0 = inner.push_region(Some((0.1, 0.4)));
        let r1 = inner.push_region(Some((0.2, 0.33)));
        let ro_part = inner.intern_roll_off(RollOff { mode: "Linear", min: 4.0, max: 40.0, scale: 1.0, doppler: 1.0, factor: 3.33 });
        let ro_att = inner.intern_roll_off(RollOff { mode: "InverseTapered", min: 10.0, max: 10000.0, scale: 0.5, doppler: 2.0, factor: 10.0 });
        let p_null = inner.sound_places.len() as u32;
        inner.sound_places.push(RowPlace { position: [0.0; 3], path: 0, roll_off: NO_INDEX, kind: EmitterKind::None });
        let p_part = inner.sound_places.len() as u32;
        inner.sound_places.push(RowPlace { position: [0.0, -0.0, -20.12345], path: s_part, roll_off: ro_part, kind: EmitterKind::BasePart });
        let p_att = inner.sound_places.len() as u32;
        inner.sound_places.push(RowPlace { position: [f64::NAN, f64::INFINITY, f64::NEG_INFINITY], path: s_att, roll_off: ro_att, kind: EmitterKind::Attachment });

        let rows = vec![
            SoundRow {
                time: 0.01667, volume: 0.5, group_volume: 1.0, speed: 1.0, position: 0.0,
                frame: 1, voice: 1, sound: s_plain, sound_id: s_id,
                playback_region: NO_INDEX, loop_region: NO_INDEX, place: NO_INDEX, graph: NO_INDEX,
                event: SoundEvent::Play, local: false, looped: false,
            },
            // Same (time, frame), (group_volume, speed), and flat: exercises cache hits.
            SoundRow {
                time: 0.01667, volume: 0.25, group_volume: 1.0, speed: 1.0, position: -0.0,
                frame: 1, voice: 2, sound: s_escaped, sound_id: 0,
                playback_region: r0, loop_region: r1, place: p_part, graph: NO_INDEX,
                event: SoundEvent::Set, local: true, looped: true,
            },
            // Same roll_off and time/frame: exercises roll_off cache hit.
            SoundRow {
                time: 0.01667, volume: 1.0, group_volume: 1.0, speed: 1.0, position: 1.5,
                frame: 1, voice: 3, sound: s_plain, sound_id: s_id,
                playback_region: r0, loop_region: NO_INDEX, place: p_part, graph: NO_INDEX,
                event: SoundEvent::Resume, local: false, looped: true,
            },
            // Changed (time, frame), (group_volume, speed), roll_off, and non-finite floats.
            SoundRow {
                time: 0.03333, volume: f64::NAN, group_volume: 0.5, speed: 2.0, position: f64::INFINITY,
                frame: 2, voice: 4, sound: s_plain, sound_id: s_id,
                playback_region: NO_INDEX, loop_region: r1, place: p_att, graph: NO_INDEX,
                event: SoundEvent::Pause, local: false, looped: false,
            },
            SoundRow {
                time: 0.05, volume: 0.0, group_volume: 0.5, speed: 2.0, position: 12.34567,
                frame: 3, voice: 5, sound: s_escaped, sound_id: s_id,
                playback_region: NO_INDEX, loop_region: NO_INDEX, place: p_null, graph: NO_INDEX,
                event: SoundEvent::Stop, local: false, looped: false,
            },
            SoundRow {
                time: 0.06667, volume: 0.5, group_volume: 1.0, speed: 1.0, position: 2.0,
                frame: 4, voice: 6, sound: s_plain, sound_id: s_id,
                playback_region: NO_INDEX, loop_region: NO_INDEX, place: NO_INDEX, graph: NO_INDEX,
                event: SoundEvent::End, local: false, looped: false,
            },
            // Voice 2 again: renamed (head misses), in attachment (SeenOnce), repeated (Cached build), repeated again (Cached hit), then moved to part (cache invalidated).
            SoundRow {
                time: 0.08333, volume: 0.25, group_volume: 1.0, speed: 1.0, position: 0.5,
                frame: 5, voice: 2, sound: s_plain, sound_id: 0,
                playback_region: NO_INDEX, loop_region: NO_INDEX, place: p_att, graph: NO_INDEX,
                event: SoundEvent::Set, local: true, looped: true,
            },
            SoundRow {
                time: 0.08333, volume: 0.2, group_volume: 1.0, speed: 1.0, position: 0.5,
                frame: 5, voice: 2, sound: s_plain, sound_id: 0,
                playback_region: NO_INDEX, loop_region: NO_INDEX, place: p_att, graph: NO_INDEX,
                event: SoundEvent::Set, local: true, looped: true,
            },
            SoundRow {
                time: 0.08333, volume: 0.15, group_volume: 1.0, speed: 1.0, position: 0.5,
                frame: 5, voice: 2, sound: s_plain, sound_id: 0,
                playback_region: NO_INDEX, loop_region: NO_INDEX, place: p_att, graph: NO_INDEX,
                event: SoundEvent::Set, local: true, looped: true,
            },
            SoundRow {
                time: 0.08333, volume: 0.1, group_volume: 1.0, speed: 1.0, position: 0.5,
                frame: 5, voice: 2, sound: s_plain, sound_id: 0,
                playback_region: NO_INDEX, loop_region: NO_INDEX, place: p_part, graph: NO_INDEX,
                event: SoundEvent::Set, local: true, looped: true,
            },
            // Voice 3 back in the part, its id gone (head misses on soundId alone), then flat (no emitter head)
            SoundRow {
                time: 0.1, volume: 1.0, group_volume: 1.0, speed: 1.0, position: 1.6,
                frame: 6, voice: 3, sound: s_plain, sound_id: 0,
                playback_region: NO_INDEX, loop_region: NO_INDEX, place: p_part, graph: NO_INDEX,
                event: SoundEvent::Set, local: false, looped: true,
            },
            SoundRow {
                time: 0.1, volume: 1.0, group_volume: 1.0, speed: 1.0, position: 1.6,
                frame: 6, voice: 3, sound: s_plain, sound_id: 0,
                playback_region: NO_INDEX, loop_region: NO_INDEX, place: p_null, graph: NO_INDEX,
                event: SoundEvent::Set, local: false, looped: true,
            },
        ];

        let mut writer = SoundRowWriter::new(&inner.sound_strings);
        for (i, row) in rows.iter().enumerate() {
            let mut expected = Vec::new();
            compact_line(&SoundRowSer(row, &inner), &mut expected);
            let mut got = Vec::new();
            writer.write_row(&mut got, row, &inner);
            assert_eq!(
                String::from_utf8_lossy(&got),
                String::from_utf8_lossy(&expected),
                "row {i} mismatch"
            );
            // (a reader of the row as it was written before, pretty, reads the same values)
            let mut pretty = Vec::new();
            indented_serialize(&SoundRowSer(row, &inner), &mut pretty);
            assert_eq!(serde_json::from_slice::<Json>(&got).unwrap(), serde_json::from_slice::<Json>(&pretty).unwrap(), "row {i} reads otherwise");
        }
    }

    /// Verifies `write_json_f64` (including `write_fixed5`) against `serde_json::to_vec` bit-for-bit across
    /// every 5-decimal multiple in `[-10.0, 10.0]` (`2,000,001` values), large multiples up to `±1_000_000.0`,
    /// ±1 ULP perturbations, subnormals, `-0.0`, NaN (both signs), ±inf, and extreme finite values.
    #[test]
    fn write_json_f64_matches_serde_json_bit_for_bit() {
        let mut got = Vec::with_capacity(32);
        let mut expected = Vec::with_capacity(32);
        let mut check = |v: f64| {
            got.clear();
            expected.clear();
            write_json_f64(&mut got, v);
            serde_json::to_writer(&mut expected, &v).unwrap();
            assert_eq!(
                got, expected,
                "write_json_f64 mismatch for v={v:?} (bits=0x{:016x}): got={} expected={}",
                v.to_bits(),
                String::from_utf8_lossy(&got),
                String::from_utf8_lossy(&expected)
            );
        };
        for k in -1_000_000i64..=1_000_000i64 {
            check((k as f64) / 100_000.0);
        }
        let edges: &[f64] = &[
            0.0, -0.0, 1.0, -1.0, 0.5, -0.5,
            f64::NAN, -f64::NAN, f64::INFINITY, f64::NEG_INFINITY,
            f64::MIN_POSITIVE, -f64::MIN_POSITIVE, f64::from_bits(1), f64::from_bits((1u64 << 63) | 1),
            f64::MAX, f64::MIN,
            1e-6, -1e-6, 9e-6, -9e-6, 1e-5, -1e-5, 1.00001e-5, 9.99999e-5, 1e-4, -1e-4,
            99_999.999_99, -99_999.999_99, 100_000.0, -100_000.0,
            999_999.999_99, -999_999.999_99, 1_000_000.0, -1_000_000.0,
            1_000_000.000_01, -1_000_000.000_01, 1e7, -1e7, 1e15, 1e16, 1e20, 1e-20,
            1.0 / 3.0, -1.0 / 3.0, std::f64::consts::PI, -std::f64::consts::E,
            0.01667, 0.03333, 3.33, 10_000.0,
        ];
        for &v in edges {
            check(v);
            if v.is_finite() {
                let bits = v.to_bits();
                if let Some(next) = bits.checked_add(1) {
                    check(f64::from_bits(next));
                }
                if let Some(prev) = bits.checked_sub(1) {
                    check(f64::from_bits(prev));
                }
            }
        }
    }

    /// Verifies `write_listener_entry` matches `serde_json` (`compact_line`) byte-for-byte including special floats.
    #[test]
    fn write_listener_entry_matches_serde_json_byte_for_byte() {
        #[derive(Serialize)]
        struct Entry<'a> {
            cframe: &'a [f64; 12],
            time: f64,
        }
        let cases: &[(f64, [f64; 12])] = &[
            (0.0, [0.0, 1.0, -1.0, 0.5, -0.0, 10.12345, -20.54321, 0.00001, -0.00001, 1000.0, 0.0, 1.0]),
            (0.01667, [1.0, 2.0, 3.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]),
            (f64::NAN, [f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -0.0, 1e-6, 1e7, 0.33333, -0.66667, 0.0, 1.0, -1.0, 0.5]),
        ];
        for &(time, ref cframe) in cases {
            let mut expected = Vec::new();
            compact_line(&Entry { cframe, time }, &mut expected);
            let mut got = Vec::new();
            write_listener_entry(&mut got, time, cframe);
            assert_eq!(String::from_utf8_lossy(&got), String::from_utf8_lossy(&expected));
        }
    }

    #[test]
    fn hot_names_cache_only_uses_shared_reflection_and_ignores_distinct_instances() {
        let own = crate::Reflection::load().unwrap();
        let shared = crate::Reflection::shared().unwrap();
        assert_ne!(own.unique(), shared.unique());
        assert!(hot_names(&own).is_none(), "private reflection must not populate or match shared cache");
        let cached = hot_names(&shared).expect("shared reflection must populate cache");
        assert_eq!(cached.cframe, shared.name_id("CFrame"));
        drop(own);
        let own2 = crate::Reflection::load().unwrap();
        assert_ne!(own2.unique(), shared.unique());
        assert!(hot_names(&own2).is_none(), "distinct reflection must never collide with cached entry");
        assert!(hot_names(&shared).is_some());
    }
}
