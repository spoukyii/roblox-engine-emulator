//! An animation clip as an AnimationTrack plays it: each joint's keys, the named keyframes and the
//! markers. Read from a model file (a downloaded animation asset, rbx-dom) or from the engine's own
//! instances (KeyframeSequenceProvider:RegisterKeyframeSequence), through [`Tree`]: a
//! KeyframeSequence here, a CurveAnimation in [`super::curve_clip`].
//!
//! A Pose names the joint it moves by its own name and its parent Pose's: a Motor6D whose Part0 and
//! Part1 have those names, else a Bone of the Pose's name whose parent has the parent Pose's name
//! (a bone under a renamed part is not posed). A Pose of weight 0 only holds the
//! hierarchy together (the Animation Editor writes them for parents without a key of their own).
//! Between two keys of a joint the value moves by the earlier key's easing; after the last key it
//! holds, and before the first a sequence that is not packed leaves the joint at rest ([`sample`]).
//! The easing (legacy Cubic, Elastic and Bounce run In and Out the other way round from
//! TweenService's; CubicV2 fixed it for Cubic) is [`ease`], fitted to a 0.747 client's values.

use std::borrow::Cow;
use std::rc::Rc;
use std::sync::{OnceLock, atomic::{AtomicU64, Ordering}};

use glam::{Affine3A, Quat, Vec3A};
use rustc_hash::FxHashMap;

static NEXT_CLIP_ID: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_clip_id() -> u64 {
    NEXT_CLIP_ID.fetch_add(1, Ordering::Relaxed)
}

/// Enum.AnimationPriority values (Core is the lowest priority despite its value).
pub const PRIORITY_ACTION: u32 = 2;

/// A priority's rank, lowest first: Core, Idle, Movement, Action, Action2, Action3, Action4.
pub fn priority_rank(value: u32) -> u32 {
    match value {
        1000 => 0,
        value => value + 1,
    }
}

// Enum.PoseEasingStyle
const LINEAR: u32 = 0;
const CONSTANT: u32 = 1;
const ELASTIC: u32 = 2;
const CUBIC: u32 = 3;
const BOUNCE: u32 = 4;
const CUBIC_V2: u32 = 5;
/// Not a PoseEasingStyle: a key sampled from a CurveAnimation's curves ([`super::curve_clip`]), one of 30 a second
/// from 0 s, found by its index ([`sampled`]).
pub const SAMPLED: u32 = u32::MAX;
/// A sample of a clip too long for 30 a second: found by its time, the translation moving in a line to the next
/// and the rotation as the normalized mix of the two quaternions.
pub const SAMPLED_COARSE: u32 = u32::MAX - 1;
/// A key of a packed KeyframeSequence ([`pack`]): it goes to the next in a line.
pub const PACKED: u32 = u32::MAX - 2;
// Enum.PoseEasingDirection
const IN: u32 = 0;
const OUT: u32 = 1;

#[derive(Clone, Copy, Debug)]
pub struct Key {
    pub time: f32,
    pub translation: Vec3A,
    pub rotation: Quat,
    pub style: u32,
    pub direction: u32,
}

/// One joint's keys, sorted by time.
#[derive(Clone, Debug)]
pub struct JointTrack {
    /// The parent Pose's name ("" for a top-level Pose)
    pub parent: String,
    pub name: String,
    pub keys: Vec<Key>,
    /// Whether the track turns the joint. A CurveAnimation's joint without a Rotation curve does
    /// not: it leaves the joint's rotation to the other tracks (its translation counts all the same).
    pub rotation: bool,
}

/// A number a clip drives that is no joint's: a FaceControls property, by its name.
#[derive(Clone, Debug)]
pub struct ValueTrack {
    pub name: String,
    pub keys: Vec<ValueKey>,
}

#[derive(Clone, Copy, Debug)]
pub struct ValueKey {
    pub time: f32,
    /// A NumberPose's Value as it is (a double), a FloatCurve's sample
    pub value: f64,
    pub style: u32,
    pub direction: u32,
}

/// A KeyframeMarker: its Keyframe's time, its name and Value.
#[derive(Clone, Debug)]
pub struct Marker {
    pub time: f32,
    pub name: String,
    /// The Value's bytes (Studio keeps any, a zero byte too)
    pub value: Vec<u8>,
    /// Which MarkerCurve of a CurveAnimation it is in, in the order the clip holds them (0 for a KeyframeMarker): a
    /// step fires one curve's markers before the next curve's
    pub curve: u32,
}

#[derive(Clone, Debug)]
pub struct Clip {
    /// Unique id of this decoded clip (for rig bindings and pose/sample caches)
    pub id: u64,
    /// Every joint track shares identical key count and times (so [`ClipBracket`] computes the bracket once per clip)
    pub uniform_times: bool,
    /// The last keyframe's time
    pub length: f32,
    /// KeyframeSequence.Loop
    pub looped: bool,
    /// KeyframeSequence.Priority (an Enum.AnimationPriority value)
    pub priority: u32,
    pub joints: Vec<JointTrack>,
    /// Keyframes not named "Keyframe" (KeyframeReached), by time
    pub keyframes: Vec<(f32, String)>,
    /// Every keyframe by name and time (GetTimeOfKeyframe)
    pub names: Vec<(f32, String)>,
    pub markers: Vec<Marker>,
    /// Read from a CurveAnimation: a joint is found by its own name alone, and the track knows no
    /// keyframe names (GetTimeOfKeyframe refuses)
    pub curve: bool,
    /// A KeyframeSequence that plays from its packed form ([`evenly_keyed`], [`pack`])
    pub even: bool,
    /// The FaceControls properties it drives: a CurveAnimation's FloatCurves in a Folder named FaceControls, wherever
    /// that is in the clip, each named after its property; a KeyframeSequence's NumberPoses in such a Folder in a
    /// Pose (measured, Studio 0.747: the rig's FaceControls instance, the one of that name, takes them)
    pub face: Vec<ValueTrack>,
}

impl Default for Clip {
    fn default() -> Self {
        Clip {
            id: next_clip_id(),
            uniform_times: false,
            length: 0.0,
            looped: false,
            priority: 0,
            joints: Vec::new(),
            keyframes: Vec::new(),
            names: Vec::new(),
            markers: Vec::new(),
            curve: false,
            even: false,
            face: Vec::new(),
        }
    }
}

/// What a clip is read from: a model file's instances or the engine's.
pub trait Tree {
    type Node: Copy;
    fn class(&self, node: Self::Node) -> &str;
    fn name(&self, node: Self::Node) -> String;
    fn children(&self, node: Self::Node) -> Vec<Self::Node>;
    fn number(&self, node: Self::Node, property: &str) -> Option<f64>;
    fn boolean(&self, node: Self::Node, property: &str) -> Option<bool>;
    fn cframe(&self, node: Self::Node, property: &str) -> Option<Affine3A>;
    /// An enum property's value
    fn enumeration(&self, node: Self::Node, property: &str) -> Option<u32>;
    fn string(&self, node: Self::Node, property: &str) -> Option<String>;
    /// A string property's bytes as they are
    fn text(&self, node: Self::Node, property: &str) -> Option<Vec<u8>> {
        self.string(node, property).map(String::into_bytes)
    }
    /// A binary string property's bytes (a curve's `ValuesAndTimes`)
    fn bytes(&self, _node: Self::Node, _property: &str) -> Option<Vec<u8>> {
        None
    }
    /// Borrowed node name when available (avoids per-node `String` allocation)
    fn name_cow(&self, node: Self::Node) -> Cow<'_, str> {
        Cow::Owned(self.name(node))
    }
    /// Visits children in order without allocating a `Vec`
    fn with_children(&self, node: Self::Node, f: &mut dyn FnMut(Self::Node)) {
        for child in self.children(node) {
            f(child);
        }
    }
    /// Borrows a binary string property's bytes without copying
    fn with_bytes<R>(&self, node: Self::Node, property: &str, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        self.bytes(node, property).map(|bytes| f(&bytes))
    }
}

/// The first animation clip at or below `root`, a KeyframeSequence or a CurveAnimation (true).
pub fn clip_node<T: Tree>(tree: &T, root: T::Node) -> Result<(T::Node, bool), String> {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match tree.class(node) {
            "KeyframeSequence" => return Ok((node, false)),
            "CurveAnimation" => return Ok((node, true)),
            _ => stack.extend(tree.children(node).into_iter().rev()),
        }
    }
    Err("the asset holds no KeyframeSequence or CurveAnimation".into())
}

/// The first animation clip at or below `root` when it is a KeyframeSequence; an error names what
/// was found instead.
pub fn sequence_node<T: Tree>(tree: &T, root: T::Node) -> Result<T::Node, String> {
    match clip_node(tree, root)? {
        (node, false) => Ok(node),
        (node, true) => Err(format!("{:?} is a CurveAnimation, not a KeyframeSequence", tree.name(node))),
    }
}

impl Clip {
    /// The clip of the first KeyframeSequence or CurveAnimation at or below `root` ([`clip_node`]).
    pub fn find<T: Tree>(tree: &T, root: T::Node) -> Result<Clip, String> {
        clip_node(tree, root).map(|(node, curve)| Self::of(tree, node, curve))
    }

    /// The clip of `node`, a CurveAnimation (`curve`) or a KeyframeSequence.
    pub fn of<T: Tree>(tree: &T, node: T::Node, curve: bool) -> Clip {
        if curve { super::curve_clip::clip(tree, node) } else { Self::from_sequence(tree, node) }
    }

    pub fn from_sequence<T: Tree>(tree: &T, sequence: T::Node) -> Clip {
        let mut clip = Clip {
            looped: tree.boolean(sequence, "Loop").unwrap_or(true),
            priority: tree.enumeration(sequence, "Priority").unwrap_or(PRIORITY_ACTION),
            ..Clip::default()
        };
        let mut joints: Vec<JointTrack> = Vec::new();
        let mut joint_by_name: FxHashMap<String, usize> = FxHashMap::default();
        let mut face_by_name: FxHashMap<String, usize> = FxHashMap::default();
        let empty_parent: Rc<str> = Rc::from("");
        // The keyframe (by its place in the sequence) each named keyframe and marker is of: packing moves them with it
        let (mut named_of, mut marker_of) = (Vec::new(), Vec::new());
        // Whether every NumberPose eases Linear, whatever its Weight: one that does not keeps the sequence from being packed
        let mut numbers_linear = true;
        let mut stack: Vec<(T::Node, Rc<str>)> = Vec::new();
        let mut face_folders: Vec<T::Node> = Vec::new();
        let mut keyframes_list: Vec<T::Node> = Vec::new();
        tree.with_children(sequence, &mut |child| {
            if tree.class(child) == "Keyframe" {
                keyframes_list.push(child);
            }
        });
        for keyframe in keyframes_list {
            let ordinal = clip.names.len();
            let time = tree.number(keyframe, "Time").unwrap_or(0.0) as f32;
            clip.length = clip.length.max(time);
            let name_cow = tree.name_cow(keyframe);
            if name_cow.as_ref() != "Keyframe" {
                let owned = name_cow.into_owned();
                clip.keyframes.push((time, owned.clone()));
                named_of.push(ordinal);
                clip.names.push((time, owned));
            } else {
                clip.names.push((time, name_cow.into_owned()));
            }
            stack.clear();
            face_folders.clear();
            tree.with_children(keyframe, &mut |child| match tree.class(child) {
                "Pose" => stack.push((child, empty_parent.clone())),
                "KeyframeMarker" => {
                    clip.markers.push(Marker {
                        time,
                        name: tree.name(child),
                        value: tree.text(child, "Value").unwrap_or_default(),
                        curve: 0,
                    });
                    marker_of.push(ordinal);
                }
                "Folder" if tree.name_cow(child).as_ref() == "FaceControls" => face_folders.push(child),
                _ => {}
            });
            // (measured, a 0.747 playing client: a NumberPose of Weight 0 drives nothing, as a Pose of Weight 0 moves nothing;
            // face_linear_weight0 and face_middle_weight0 in tools/parity/probes/animation_clips.luau)
            let mut number_poses = |clip: &mut Clip, numbers_linear: &mut bool, folder: T::Node| {
                tree.with_children(folder, &mut |number| {
                    if tree.class(number) != "NumberPose" {
                        return;
                    }
                    let style = tree.enumeration(number, "EasingStyle").unwrap_or(LINEAR);
                    *numbers_linear &= style == LINEAR;
                    if tree.number(number, "Weight").unwrap_or(1.0) <= 0.0 {
                        return;
                    }
                    let key = ValueKey {
                        time,
                        value: tree.number(number, "Value").unwrap_or(0.0),
                        style,
                        direction: tree.enumeration(number, "EasingDirection").unwrap_or(IN),
                    };
                    let name = tree.name_cow(number);
                    if let Some(&idx) = face_by_name.get(name.as_ref()) {
                        clip.face[idx].keys.push(key);
                    } else {
                        let owned = name.into_owned();
                        let idx = clip.face.len();
                        face_by_name.insert(owned.clone(), idx);
                        clip.face.push(ValueTrack { name: owned, keys: vec![key] });
                    }
                });
            };
            for &folder in &face_folders {
                number_poses(&mut clip, &mut numbers_linear, folder);
            }
            while let Some((pose, parent)) = stack.pop() {
                let name = tree.name_cow(pose);
                let mut pose_rc: Option<Rc<str>> = None;
                let mut child_face: Vec<T::Node> = Vec::new();
                tree.with_children(pose, &mut |child| match tree.class(child) {
                    "Pose" => {
                        let p = pose_rc.get_or_insert_with(|| Rc::from(name.as_ref())).clone();
                        stack.push((child, p));
                    }
                    "Folder" if tree.name_cow(child).as_ref() == "FaceControls" => child_face.push(child),
                    _ => {}
                });
                for folder in child_face {
                    number_poses(&mut clip, &mut numbers_linear, folder);
                }
                if tree.number(pose, "Weight").unwrap_or(1.0) <= 0.0 {
                    continue;
                }
                let cframe = tree.cframe(pose, "CFrame").unwrap_or(Affine3A::IDENTITY);
                let key = Key {
                    time,
                    translation: cframe.translation,
                    rotation: Quat::from_mat3a(&cframe.matrix3).normalize(),
                    style: tree.enumeration(pose, "EasingStyle").unwrap_or(LINEAR),
                    direction: tree.enumeration(pose, "EasingDirection").unwrap_or(IN),
                };
                if let Some(&idx) = joint_by_name.get(name.as_ref()) {
                    if joints[idx].parent == *parent {
                        joints[idx].keys.push(key);
                    } else if let Some(joint) = joints.iter_mut().find(|joint| joint.name == name.as_ref() && joint.parent == *parent) {
                        joint.keys.push(key);
                    } else {
                        joints.push(JointTrack { parent: parent.to_string(), name: name.into_owned(), keys: vec![key], rotation: true });
                    }
                } else {
                    let owned = name.into_owned();
                    let idx = joints.len();
                    joint_by_name.insert(owned.clone(), idx);
                    joints.push(JointTrack { parent: parent.to_string(), name: owned, keys: vec![key], rotation: true });
                }
            }
        }
        clip.even = evenly_keyed(&clip.names, &joints, &clip.face, numbers_linear);
        clip.joints = joints;
        // (packed before the sort: a packed joint has a key in every keyframe, in the sequence's order)
        if clip.even {
            pack(&mut clip, &named_of, &marker_of);
        }
        for joint in &mut clip.joints {
            crate::sort::by(&mut joint.keys, |a, b| a.time.total_cmp(&b.time));
        }
        for track in &mut clip.face {
            crate::sort::by(&mut track.keys, |a, b| a.time.total_cmp(&b.time));
        }
        crate::sort::by(&mut clip.keyframes, |a, b| a.0.total_cmp(&b.0));
        crate::sort::by(&mut clip.markers, |a, b| a.time.total_cmp(&b.time));
        clip.uniform_times = clip.even
            && clip.joints.first().is_some_and(|first| {
                !first.keys.is_empty()
                    && first.keys.iter().all(|key| key.style == PACKED)
                    && clip.joints[1..].iter().all(|joint| {
                        joint.keys.len() == first.keys.len()
                            && joint.keys.iter().zip(&first.keys).all(|(a, b)| a.time.to_bits() == b.time.to_bits() && a.style == PACKED)
                    })
            });
        clip
    }

    /// Precomputed keyframe bracket for `self` at `time` when all joints share identical key times.
    #[inline]
    pub fn bracket(&self, time: f32) -> ClipBracket {
        if !self.uniform_times {
            return ClipBracket::General;
        }
        let Some(first) = self.joints.first() else { return ClipBracket::General };
        let keys = &first.keys;
        if keys.is_empty() {
            return ClipBracket::General;
        }
        if keys[0].style == SAMPLED {
            let place = time * super::curve_clip::SAMPLE_RATE;
            let whole = place.floor();
            let last = keys.len() - 1;
            if !(whole >= 0.0) {
                return ClipBracket::Sampled { a: 0, b: 0, mix: 0.0, hold_first: true };
            }
            let mut mix = place - whole;
            if mix < 1e-5 {
                mix = 0.0;
            }
            let index = (whole as usize).min(last);
            return ClipBracket::Sampled { a: index, b: (index + 1).min(last), mix, hold_first: false };
        }
        if !self.even {
            return ClipBracket::General;
        }
        if time.is_nan() {
            return ClipBracket::EvenHold { idx: keys.len() - 1 };
        }
        let next = keys.partition_point(|key| key.time <= time);
        if next == 0 {
            return ClipBracket::EvenHold { idx: 0 };
        }
        if next == keys.len() {
            return ClipBracket::EvenHold { idx: keys.len() - 1 };
        }
        let (a, b) = (&keys[next - 1], &keys[next]);
        let span = b.time - a.time;
        if span <= 0.0 {
            return ClipBracket::EvenHold { idx: next };
        }
        let alpha = ((time - a.time) / span).clamp(0.0, 1.0);
        ClipBracket::EvenMix { a: next - 1, b: next, alpha }
    }

    /// The earliest keyframe named `name` (one whose time is no number is never found: [`pack`]).
    pub fn time_of(&self, name: &str) -> Option<f32> {
        self.names.iter().filter(|(t, n)| n == name && !t.is_nan()).map(|(t, _)| *t).reduce(f32::min)
    }
}

/// Whether Studio 0.747 plays a KeyframeSequence from a packed form ([`pack`]) and not from its keys as they are.
/// Measured with a joint 1000 studs out, whose packed 4 studs read 3.9979248: it does when every gap between two
/// keyframes is within a tenth of the first gap (in float32: gaps of 1 and 1.1 s are, of 1 and 1.105 s are not, of
/// 1.1, 1 and 1 s are, seven of 1 s and then 8.1 - 7 are not), every posed joint has a Pose with a Weight in every
/// keyframe, and each of those Poses eases Linear (the EasingDirection is nothing to it, nor a Pose of Weight 0). One
/// keyframe is packed too, and so are keyframes all at one time (two at 0 s, two at 1 s), but not two at 1 s and one
/// at 2 s (gaps of 0 and 1). An asset's sequence is packed as a registered one is. NumberPoses count as Poses do (a
/// FaceControls value with a weighted NumberPose in some keyframes and not all: not packed), but each NumberPose must
/// ease Linear whatever its Weight (`numbers_linear`: one Cubic or Constant NumberPose of Weight 0 keeps it unpacked).
/// Measured on a 0.747 playing client and server with clips made for it (tools/parity/clips, animation_clips.luau).
fn evenly_keyed(keyframes: &[(f32, String)], joints: &[JointTrack], face: &[ValueTrack], numbers_linear: bool) -> bool {
    let mut times: Vec<f32> = keyframes.iter().map(|(time, _)| *time).collect();
    crate::sort::by(&mut times, f32::total_cmp);
    let first = times.get(1).map_or(0.0, |second| second - times[0]);
    times.windows(2).all(|pair| (pair[1] - pair[0] - first).abs() <= first * 0.1)
        && joints.iter().all(|joint| joint.keys.len() == times.len() && joint.keys.iter().all(|key| key.style == LINEAR))
        && numbers_linear
        && face.iter().all(|track| track.keys.len() == times.len())
}

/// How many steps a packed translation has each side of 0, and a packed quaternion component.
const PACKED_TRANSLATION: f32 = 32767.0;
const PACKED_ROTATION: f32 = 16383.0;

/// Makes `clip` the packed form Studio 0.747 plays an evenly keyed KeyframeSequence from (measured; 452 rotations and
/// 150 translations agree to float32's last digits):
/// - keyframe `i` of `n` moves to `i * Length / (n - 1)` s, its name and markers with it, so keyframes at 0, 0.5 and
///   1.05 s play at 0, 0.525 and 1.05 s (GetTimeOfKeyframe gives 0.524999976) and keyframes at 0.1, 0.6 and 1.1 s at
///   0, 0.55 and 1.1 s;
/// - a joint's translations are rounded down to steps of `M / 32767`, `M` the largest size of any of its translations'
///   components in the clip: with 1000 studs on one axis 3 studs on another play as 2.99081397, -3 as -3.0213325 and
///   500 as 499.984741;
/// - a rotation keeps its three smaller quaternion components, each cut towards 0 to steps of `sqrt(2) / 32766`, and
///   takes the largest from them: 0.7 rad about X plays as 0.699953356 rad.
/// Between two keys such a clip mixes the quaternions and normalizes ([`sample`]).
///
/// Measured on a 0.747 playing client and server (animation_clips.luau): keyframes at one time take their places in the
/// sequence's order (two at 1 s play at 0 and 1 s). Keys before 0 s move too (-1, 0 and 1 s play at 0, 0.5 and 1 s, the
/// Length being the last key's time), so a sequence whose keys all lie at or before 0 s has Length 0 and every keyframe
/// at 0 s: it plays the first keyframe's pose, and its first step fires that keyframe's markers and name once, nothing
/// of the others ([`super::advance`]). The one keyframe of a sequence of one is at `0 * Length / 0` s, no number:
/// GetTimeOfKeyframe finds no keyframe of its name, while its pose holds everywhere and its name and markers fire where
/// they did. `named_of` and `marker_of` say which keyframe, by its place in the sequence, each of `clip.keyframes` and
/// `clip.markers` is of; every joint and FaceControls value has one key in each keyframe, in that order.
fn pack(clip: &mut Clip, named_of: &[usize], marker_of: &[usize]) {
    let count = clip.names.len();
    let mut order: Vec<usize> = (0..count).collect();
    crate::sort::by(&mut order, |&a, &b| clip.names[a].0.total_cmp(&clip.names[b].0));
    let mut place = vec![0f32; count];
    for (index, &ordinal) in order.iter().enumerate() {
        place[ordinal] = index as f32;
    }
    if count > 1 {
        let step = clip.length / (count - 1) as f32;
        let at = |ordinal: usize| place[ordinal] * step;
        for joint in &mut clip.joints {
            joint.keys.iter_mut().enumerate().for_each(|(ordinal, key)| key.time = at(ordinal));
        }
        for track in &mut clip.face {
            track.keys.iter_mut().enumerate().for_each(|(ordinal, key)| key.time = at(ordinal));
        }
        clip.names.iter_mut().enumerate().for_each(|(ordinal, entry)| entry.0 = at(ordinal));
        clip.keyframes.iter_mut().zip(named_of).for_each(|(entry, &ordinal)| entry.0 = at(ordinal));
        clip.markers.iter_mut().zip(marker_of).for_each(|(marker, &ordinal)| marker.time = at(ordinal));
    } else if let Some(only) = clip.names.first_mut() {
        only.0 = f32::NAN;
    }
    for joint in &mut clip.joints {
        let most = joint.keys.iter().fold(0f32, |most, key| most.max(key.translation.abs().max_element()));
        for key in &mut joint.keys {
            key.style = PACKED;
            if most > 0.0 {
                // (5000 studs come back as 5000.00049: the step count times M, then over 32767, in float32)
                key.translation = (key.translation / most * PACKED_TRANSLATION).floor() * most / PACKED_TRANSLATION;
            }
            let step = std::f32::consts::SQRT_2 / (2.0 * PACKED_ROTATION);
            let mut q = key.rotation.to_array();
            let largest = (0..4).fold(0, |largest, index| if q[index].abs() > q[largest].abs() { index } else { largest });
            let sign = if q[largest] < 0.0 { -1.0 } else { 1.0 };
            let mut rest = 0.0;
            for index in (0..4).filter(|&index| index != largest) {
                q[index] = (q[index] * sign / step).trunc() * step;
                rest += q[index] * q[index];
            }
            q[largest] = (1.0 - rest).max(0.0).sqrt();
            key.rotation = Quat::from_array(q);
        }
    }
    if count > 1 && clip.length <= 0.0 {
        // (every keyframe at 0 s: the first one's alone)
        let first = order[0];
        for joint in &mut clip.joints {
            let kept = joint.keys[first];
            joint.keys = vec![kept];
        }
        for track in &mut clip.face {
            let kept = track.keys[first];
            track.keys = vec![kept];
        }
        let mut named = named_of.iter();
        clip.keyframes.retain(|_| named.next() == Some(&first));
        let mut marked = marker_of.iter();
        clip.markers.retain(|_| marked.next() == Some(&first));
    }
}

/// The first coefficients of Abramowitz and Stegun's 4.4.45, `acos(x) = sqrt(1 - x) * (a0 + a1 x + a2 x^2 + a3 x^3)`,
/// good to 7e-5 rad.
const ARC_COSINE: [f32; 4] = [1.570_728_8, -0.212_114_4, 0.074_261_0, -0.018_729_3];

/// A sampled rotation as Animator:StepAnimations gives it to the joint (measured, Studio 0.747's edit session): turned into an
/// axis and an angle and back, the angle by [`ARC_COSINE`] and the axis by dividing through `sqrt(1 - w^2)`. So a
/// constant 0.6 rad about X plays as 0.60000138 rad and 2.85 rad as 2.850123 rad, for an EulerRotationCurve and a
/// RotationCurve alike, and a Pose of 1 rad in a KeyframeSequence as 1.0000431 rad; the curves' own members do not
/// show it. 120 measured
/// rotations about several axes agree with this within 4e-7 per matrix entry (the last one or two digits follow
/// Studio's own float32 sine and cosine, which this does not copy). A running game's frame step does not (a 0.747 playing
/// client and server: 0.6 rad of a curve reads 0.599999964, a Pose of 1 rad 1, packed or not; animation_clips.luau), but for
/// an AnimationConstraint's, which goes through it once ([`super::pose_rig`]).
pub fn through_angle(rotation: Quat) -> Quat {
    let q = if rotation.w < 0.0 { -rotation } else { rotation };
    let w = q.w.min(1.0);
    let sine = (1.0 - w * w).sqrt();
    if !(sine > 0.0) {
        return q;
    }
    let [a0, a1, a2, a3] = ARC_COSINE;
    let half = (((a3 * w + a2) * w + a1) * w + a0) * (1.0 - w).sqrt();
    let (turned, cosine) = (half.sin(), half.cos());
    Quat::from_xyzw(q.x / sine * turned, q.y / sine * turned, q.z / sine * turned, cosine)
}

/// A CurveAnimation's joint at `time` seconds from its 30 samples a second, as Studio 0.747 plays one (1814 measured
/// translations of clips from 0.5 s to 10 s agree to the last digit): sample `k` is the curves' value at
/// float32(k * float32(1/30)) s, held at the clip's Length; the place between two is float32(time * 30), whose
/// whole part is the earlier sample and whose fraction `s`, taken as 0 below 1e-5, mixes the two as
/// `a * (1 - s) + b * s`. So a line from 0 to 10 over 1 s reads 7.00000048 at 0.7 s, and a constant 1000 reads
/// 999.999939 at 0.03 s. Rotations mix the same way as quaternions, normalized, then go through [`through_angle`] when
/// `turn` (Animator:StepAnimations).
fn sampled(keys: &[Key], time: f32, turn: bool) -> (Quat, Vec3A) {
    let place = time * super::curve_clip::SAMPLE_RATE;
    let whole = place.floor();
    let last = keys.len() - 1;
    let turned = |rotation: Quat| if turn { through_angle(rotation) } else { rotation };
    if !(whole >= 0.0) {
        return (turned(keys[0].rotation), keys[0].translation);
    }
    let mut mix = place - whole;
    if mix < 1e-5 {
        mix = 0.0;
    }
    let index = (whole as usize).min(last);
    let (a, b) = (&keys[index], &keys[(index + 1).min(last)]);
    let translation = a.translation * (1.0 - mix) + b.translation * mix;
    let towards = if a.rotation.dot(b.rotation) < 0.0 { -b.rotation } else { b.rotation };
    let rotation = if mix == 0.0 { a.rotation } else { (a.rotation * (1.0 - mix) + towards * mix).normalize() };
    (turned(rotation), translation)
}

/// A [`ValueTrack`]'s value at `time` seconds, found as a joint's translation is ([`sample`], [`sampled`]). A sequence that is
/// not packed mixes its NumberPoses' values in double and rounds the result (measured, a 0.747 playing client: 0.2 to 0.8 at a
/// quarter reads 0.349999994, where float32 gives 0.350000024; a Constant one's later 0.2 reads 0.200000003, not 0.199999988);
/// a packed one and a curve's samples mix in float32.
pub fn sample_value(keys: &[ValueKey], time: f32, even: bool) -> f32 {
    let last = keys.len() - 1;
    if keys[0].style == SAMPLED {
        let place = time * super::curve_clip::SAMPLE_RATE;
        let whole = place.floor();
        if !(whole >= 0.0) {
            return keys[0].value as f32;
        }
        let mut mix = place - whole;
        if mix < 1e-5 {
            mix = 0.0;
        }
        let index = (whole as usize).min(last);
        return keys[index].value as f32 * (1.0 - mix) + keys[(index + 1).min(last)].value as f32 * mix;
    }
    let next = keys.partition_point(|key| key.time <= time);
    if next == 0 {
        return keys[0].value as f32;
    }
    if next == keys.len() || time.is_nan() {
        return keys[last].value as f32;
    }
    let (a, b) = (&keys[next - 1], &keys[next]);
    let span = b.time - a.time;
    if span <= 0.0 {
        return b.value as f32;
    }
    if even || a.style == SAMPLED_COARSE {
        let (from, to) = (a.value as f32, b.value as f32);
        return from + (to - from) * ease(a.style, a.direction, ((time - a.time) / span).clamp(0.0, 1.0));
    }
    let eased = ease(a.style, a.direction, (1.0 - (b.time - time) / span).clamp(0.0, 1.0)) as f64;
    (a.value + (b.value - a.value) * eased) as f32
}

/// Precomputed keyframe bracket for a clip at one time ([`Clip::bracket`]).
#[derive(Clone, Copy)]
pub enum ClipBracket {
    Sampled { a: usize, b: usize, mix: f32, hold_first: bool },
    EvenHold { idx: usize },
    EvenMix { a: usize, b: usize, alpha: f32 },
    General,
}

/// [`sample`] using a [`ClipBracket`] computed once for the clip (bit-identical to [`sample`]).
#[inline]
pub fn sample_bracketed(keys: &[Key], time: f32, even: bool, bracket: ClipBracket, turn: bool) -> (Quat, Vec3A) {
    let turned = |rotation: Quat| if turn { through_angle(rotation) } else { rotation };
    match bracket {
        ClipBracket::Sampled { a, b, mix, hold_first } => {
            if hold_first {
                return (turned(keys[0].rotation), keys[0].translation);
            }
            let (a, b) = (&keys[a], &keys[b]);
            let translation = a.translation * (1.0 - mix) + b.translation * mix;
            let towards = if a.rotation.dot(b.rotation) < 0.0 { -b.rotation } else { b.rotation };
            let rotation = if mix == 0.0 { a.rotation } else { (a.rotation * (1.0 - mix) + towards * mix).normalize() };
            (turned(rotation), translation)
        }
        ClipBracket::EvenHold { idx } => (turned(keys[idx].rotation), keys[idx].translation),
        ClipBracket::EvenMix { a, b, alpha } => {
            let (a, b) = (&keys[a], &keys[b]);
            let towards = if a.rotation.dot(b.rotation) < 0.0 { -b.rotation } else { b.rotation };
            let rotation = if alpha == 0.0 { a.rotation } else { (a.rotation * (1.0 - alpha) + towards * alpha).normalize() };
            (turned(rotation), a.translation + (b.translation - a.translation) * alpha)
        }
        ClipBracket::General => sample(keys, time, even, turn),
    }
}

/// A joint's offset (rotation, translation) at `time` seconds; `even` is the clip's ([`Clip::even`]), `turn` whether
/// rotations go through [`through_angle`] (Animator:StepAnimations; a running game's frame step does not). A time that
/// is no number gives a KeyframeSequence's last key (measured).
pub fn sample(keys: &[Key], time: f32, even: bool, turn: bool) -> (Quat, Vec3A) {
    if keys[0].style == SAMPLED {
        return sampled(keys, time, turn);
    }
    let coarse = keys[0].style == SAMPLED_COARSE;
    let turned = |rotation: Quat| if coarse || !turn { rotation } else { through_angle(rotation) };
    if time.is_nan() {
        let last = &keys[keys.len() - 1];
        return (turned(last.rotation), last.translation);
    }
    let next = keys.partition_point(|key| key.time <= time);
    if next == 0 {
        // (measured, a 0.747 playing client and server: a sequence that is not packed leaves a joint at rest before its
        // first key; keyframes at 1, 1 and 2 s read 0 at 0 and 0.5 s, animation_clips.luau. A packed one holds it)
        if !even && !coarse {
            return (Quat::IDENTITY, Vec3A::ZERO);
        }
        return (turned(keys[0].rotation), keys[0].translation);
    }
    if next == keys.len() {
        let last = &keys[keys.len() - 1];
        return (turned(last.rotation), last.translation);
    }
    let (a, b) = (&keys[next - 1], &keys[next]);
    let span = b.time - a.time;
    if span <= 0.0 {
        return (turned(b.rotation), b.translation);
    }
    if a.style == SAMPLED_COARSE {
        let alpha = ((time - a.time) / span).clamp(0.0, 1.0);
        let towards = if a.rotation.dot(b.rotation) < 0.0 { -b.rotation } else { b.rotation };
        return ((a.rotation * (1.0 - alpha) + towards * alpha).normalize(), a.translation.lerp(b.translation, alpha));
    }
    // (measured in float32, Studio 0.747: the translation is the earlier key's plus the fraction's share of the
    // difference. In a clip that is not evenly keyed the fraction is 1 less what is left of the span: 88 of 90 poses
    // of two such clips agree to the last digit, so 0.1 s of a line from 0 to 2.5 over 0.25 s reads 0.99999994. In an
    // even one it is the time passed over the span: 45 of 45 poses of a line from 0 to 10 over 1 s)
    // The rotation goes the short way round at an even turning rate, or in a packed clip as the normalized mix of
    // the two quaternions (2 rad about X over 1 s reads 0.46675 rad at 0.25 s packed), and then through
    // [`through_angle`] as a curve's does when `turn`.
    if even {
        let alpha = ((time - a.time) / span).clamp(0.0, 1.0);
        let towards = if a.rotation.dot(b.rotation) < 0.0 { -b.rotation } else { b.rotation };
        let rotation = if alpha == 0.0 { a.rotation } else { (a.rotation * (1.0 - alpha) + towards * alpha).normalize() };
        return (turned(rotation), a.translation + (b.translation - a.translation) * alpha);
    }
    let alpha = ease(a.style, a.direction, (1.0 - (b.time - time) / span).clamp(0.0, 1.0));
    (turned(a.rotation.slerp(b.rotation, alpha)), a.translation + (b.translation - a.translation) * alpha)
}

/// A Pose's easing from its key to the next (measured, Studio 0.747, at a quarter and at 0.6 of the way for each
/// style and direction). Cubic's directions are the other way round: its In starts fast. Constant holds the later
/// key's pose from the start with In, the earlier key's to the end with Out, and changes half way with InOut.
///
/// The float32 forms were fitted to a 0.747 playing client's poses at 19 fractions of the way for each style and direction
/// (tools/parity/clips, animation_clips.luau; the sine and powers rounded from double, as the client's are): a style is a
/// curve mirrored, `1 - curve(1 - alpha)`. Cubic mirrors the cubic of the same direction worked in double (In `u^3`, Out
/// `1 - (1-u)^3`, InOut half of each), CubicV2 the one of the other direction in float32 (InOut's second half its Out), Elastic
/// In its Out (`2^(-10u) sin((u - p/4) 2pi / p) + 1`, `p` 0.3) and InOut Penner's InOut of period 0.45; all 19 of each but
/// Elastic InOut (18). Bounce's In and Out were right as they were; its InOut is right but for three values in its first half.
pub fn ease(style: u32, direction: u32, alpha: f32) -> f32 {
    let mirrored = |curve: &dyn Fn(f32) -> f32| 1.0 - curve(1.0 - alpha);
    match style {
        LINEAR => alpha,
        CONSTANT => match direction {
            IN => (alpha > 0.0) as u32 as f32,
            OUT => (alpha >= 1.0) as u32 as f32,
            _ => (alpha >= 0.5) as u32 as f32,
        },
        CUBIC => mirrored(&|u| cubic_wide(direction, u)),
        CUBIC_V2 => mirrored(&|u| match direction {
            IN => 1.0 - cube(1.0 - u),
            OUT => cube(u),
            _ if u < 0.5 => cube(u * 2.0) * 0.5,
            _ => 0.5 + (1.0 - cube(1.0 - (u * 2.0 - 1.0))) * 0.5,
        }),
        // (Bounce's InOut is its own curve: its second half is its first again from half way up, 0.6 of the way reads 0.53)
        BOUNCE if direction != IN && direction != OUT => {
            if alpha < 0.5 { bounce_in(alpha * 2.0) * 0.5 } else { 0.5 + bounce_in(alpha * 2.0 - 1.0) * 0.5 }
        }
        ELASTIC => match direction {
            IN => mirrored(&elastic_out),
            OUT => elastic_out(alpha),
            _ => mirrored(&elastic_in_out),
        },
        BOUNCE => match direction {
            IN => bounce_in(alpha),
            _ => 1.0 - bounce_in(1.0 - alpha),
        },
        _ => alpha,
    }
}

/// A float32 cube rounded once, as the client's is.
fn cube(x: f32) -> f32 {
    let x = x as f64;
    (x * x * x) as f32
}

/// The cubic tween of `direction` (In `u^3`, Out `1 - (1-u)^3`, InOut half of each), worked in double.
fn cubic_wide(direction: u32, u: f32) -> f32 {
    let u = u as f64;
    let cube = |x: f64| x * x * x;
    (match direction {
        IN => cube(u),
        OUT => 1.0 - cube(1.0 - u),
        _ if u < 0.5 => cube(2.0 * u) / 2.0,
        _ => 1.0 - cube(2.0 * (1.0 - u)) / 2.0,
    }) as f32
}

/// `2^power` and `sin(angle)` rounded from double.
fn power_of_two(power: f32) -> f32 {
    (power as f64).exp2() as f32
}

fn sine(angle: f32) -> f32 {
    (angle as f64).sin() as f32
}

/// Elastic Out of period 0.3: `2^(-10u) sin((u - p/4) 2pi / p) + 1`, in float32.
fn elastic_out(u: f32) -> f32 {
    if u <= 0.0 || u >= 1.0 {
        return u.clamp(0.0, 1.0);
    }
    let period = 0.3f32;
    power_of_two(-10.0 * u) * sine((u - period / 4.0) * std::f32::consts::TAU / period) + 1.0
}

/// Penner's Elastic InOut of period 0.45, in float32.
fn elastic_in_out(u: f32) -> f32 {
    if u <= 0.0 || u >= 1.0 {
        return u.clamp(0.0, 1.0);
    }
    let (period, along) = (0.45f32, u * 2.0 - 1.0);
    let wave = sine((along - period / 4.0) * std::f32::consts::TAU / period);
    if along < 0.0 { -0.5 * power_of_two(10.0 * along) * wave } else { power_of_two(-10.0 * along) * wave * 0.5 + 1.0 }
}

fn bounce_in(alpha: f32) -> f32 {
    1.0 - bounce_out(1.0 - alpha)
}

fn bounce_out(alpha: f32) -> f32 {
    let (n, d) = (7.5625, 2.75);
    if alpha < 1.0 / d {
        n * alpha * alpha
    } else if alpha < 2.0 / d {
        let x = alpha - 1.5 / d;
        n * x * x + 0.75
    } else if alpha < 2.5 / d {
        let x = alpha - 2.25 / d;
        n * x * x + 0.9375
    } else {
        let x = alpha - 2.625 / d;
        n * x * x + 0.984375
    }
}

// Model files (rbx-dom)

pub struct FileTree<'a>(pub &'a rbx_dom_weak::WeakDom);

impl<'a> FileTree<'a> {
    fn property(&self, node: rbx_dom_weak::types::Ref, property: &str) -> Option<&'a rbx_dom_weak::types::Variant> {
        self.0.get_by_ref(node)?.properties.get(&rbx_dom_weak::ustr(property))
    }
}

impl Tree for FileTree<'_> {
    type Node = rbx_dom_weak::types::Ref;

    fn class(&self, node: Self::Node) -> &str {
        self.0.get_by_ref(node).map_or("", |instance| instance.class.as_str())
    }

    fn name(&self, node: Self::Node) -> String {
        self.0.get_by_ref(node).map_or_else(String::new, |instance| instance.name.clone())
    }

    fn children(&self, node: Self::Node) -> Vec<Self::Node> {
        self.0.get_by_ref(node).map_or_else(Vec::new, |instance| instance.children().to_vec())
    }

    fn number(&self, node: Self::Node, property: &str) -> Option<f64> {
        use rbx_dom_weak::types::Variant;
        match self.property(node, property)? {
            Variant::Float32(value) => Some(*value as f64),
            Variant::Float64(value) => Some(*value),
            Variant::Int32(value) => Some(*value as f64),
            Variant::Int64(value) => Some(*value as f64),
            _ => None,
        }
    }

    fn boolean(&self, node: Self::Node, property: &str) -> Option<bool> {
        match self.property(node, property)? {
            rbx_dom_weak::types::Variant::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn cframe(&self, node: Self::Node, property: &str) -> Option<Affine3A> {
        match self.property(node, property)? {
            rbx_dom_weak::types::Variant::CFrame(cframe) => Some(crate::world::frame::to_affine(cframe)),
            _ => None,
        }
    }

    fn enumeration(&self, node: Self::Node, property: &str) -> Option<u32> {
        match self.property(node, property)? {
            rbx_dom_weak::types::Variant::Enum(item) => Some(item.to_u32()),
            _ => None,
        }
    }

    fn string(&self, node: Self::Node, property: &str) -> Option<String> {
        match self.property(node, property)? {
            rbx_dom_weak::types::Variant::String(value) => Some(value.clone()),
            _ => None,
        }
    }

    fn bytes(&self, node: Self::Node, property: &str) -> Option<Vec<u8>> {
        use rbx_dom_weak::types::Variant;
        match self.property(node, property)? {
            Variant::BinaryString(value) => Some(AsRef::<[u8]>::as_ref(value).to_vec()),
            Variant::SharedString(value) => Some(value.data().to_vec()),
            Variant::String(value) => Some(value.as_bytes().to_vec()),
            _ => None,
        }
    }

    fn name_cow(&self, node: Self::Node) -> Cow<'_, str> {
        Cow::Borrowed(self.0.get_by_ref(node).map_or("", |instance| instance.name.as_str()))
    }

    fn with_children(&self, node: Self::Node, f: &mut dyn FnMut(Self::Node)) {
        if let Some(instance) = self.0.get_by_ref(node) {
            for &child in instance.children() {
                f(child);
            }
        }
    }

    fn with_bytes<R>(&self, node: Self::Node, property: &str, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        use rbx_dom_weak::types::Variant;
        let slice: &[u8] = match self.property(node, property)? {
            Variant::BinaryString(value) => value.as_ref(),
            Variant::SharedString(value) => value.data(),
            Variant::String(value) => value.as_bytes(),
            _ => return None,
        };
        Some(f(slice))
    }
}

/// How long a clip is, whether it loops and its priority, without reading its poses.
pub fn header<T: Tree>(tree: &T, node: T::Node, curve: bool) -> (f32, bool, u32) {
    let length = if curve {
        super::curve_clip::length(tree, node)
    } else {
        tree.children(node).into_iter().filter(|&child| tree.class(child) == "Keyframe").map(|child| tree.number(child, "Time").unwrap_or(0.0) as f32).fold(0.0, f32::max)
    };
    (length, tree.boolean(node, "Loop").unwrap_or(true), tree.enumeration(node, "Priority").unwrap_or(PRIORITY_ACTION))
}

struct AnimPropIds {
    time: Option<crate::NameId>,
    weight: Option<crate::NameId>,
    cframe: Option<crate::NameId>,
    easing_style: Option<crate::NameId>,
    easing_direction: Option<crate::NameId>,
    value: Option<crate::NameId>,
    looped: Option<crate::NameId>,
    priority: Option<crate::NameId>,
    values_and_times: Option<crate::NameId>,
    rotation_order: Option<crate::NameId>,
}

impl AnimPropIds {
    fn build(reflection: &crate::Reflection) -> Self {
        Self {
            time: reflection.name_id("Time"),
            weight: reflection.name_id("Weight"),
            cframe: reflection.name_id("CFrame"),
            easing_style: reflection.name_id("EasingStyle"),
            easing_direction: reflection.name_id("EasingDirection"),
            value: reflection.name_id("Value"),
            looped: reflection.name_id("Loop"),
            priority: reflection.name_id("Priority"),
            values_and_times: reflection.name_id("ValuesAndTimes"),
            rotation_order: reflection.name_id("RotationOrder"),
        }
    }
}

#[inline]
fn anim_prop_ids(reflection: &crate::Reflection) -> Option<&'static AnimPropIds> {
    static CACHE: OnceLock<(u64, AnimPropIds)> = OnceLock::new();
    let id = reflection.unique();
    if let Some((cached_id, ids)) = CACHE.get() {
        return (*cached_id == id).then_some(ids);
    }
    if crate::Reflection::shared().ok().is_none_or(|shared| shared.unique() != id) {
        return None;
    }
    let (cached_id, ids) = CACHE.get_or_init(|| (id, AnimPropIds::build(reflection)));
    (*cached_id == id).then_some(ids)
}

#[inline]
fn anim_prop_id(reflection: &crate::Reflection, property: &str) -> Option<crate::NameId> {
    if let Some(ids) = anim_prop_ids(reflection) {
        match property {
            "Time" => return ids.time,
            "Weight" => return ids.weight,
            "CFrame" => return ids.cframe,
            "EasingStyle" => return ids.easing_style,
            "EasingDirection" => return ids.easing_direction,
            "Value" => return ids.value,
            "Loop" => return ids.looped,
            "Priority" => return ids.priority,
            "ValuesAndTimes" => return ids.values_and_times,
            "RotationOrder" => return ids.rotation_order,
            _ => {}
        }
    }
    reflection.name_id(property)
}

// An instance tree kept as data (a clip as it was when registered)

pub struct KeptView<'a> {
    pub tree: &'a crate::instance::KeptTree,
    pub reflection: &'a crate::Reflection,
}

impl KeptView<'_> {
    #[inline]
    fn value(&self, node: u32, property: &str) -> Option<&crate::value::Value> {
        let name = anim_prop_id(self.reflection, property)?;
        self.tree.nodes()[node as usize].props.get(name)
    }
}

impl Tree for KeptView<'_> {
    type Node = u32;

    fn class(&self, node: Self::Node) -> &str {
        self.reflection.class(self.tree.nodes()[node as usize].class).name.as_ref()
    }

    fn name(&self, node: Self::Node) -> String {
        self.tree.nodes()[node as usize].name.to_str_lossy().into_owned()
    }

    fn children(&self, node: Self::Node) -> Vec<Self::Node> {
        self.tree.nodes()[node as usize].children.clone()
    }

    fn number(&self, node: Self::Node, property: &str) -> Option<f64> {
        self.value(node, property)?.as_number()
    }

    fn boolean(&self, node: Self::Node, property: &str) -> Option<bool> {
        self.value(node, property)?.as_bool()
    }

    fn cframe(&self, node: Self::Node, property: &str) -> Option<Affine3A> {
        Some(crate::world::frame::affine_of(Some(self.value(node, property)?)))
    }

    fn enumeration(&self, node: Self::Node, property: &str) -> Option<u32> {
        let item = self.value(node, property)?.as_enum()?;
        Some(self.reflection.enum_item_info(item).value as u32)
    }

    fn string(&self, node: Self::Node, property: &str) -> Option<String> {
        Some(self.value(node, property)?.as_str()?.to_str_lossy().into_owned())
    }

    fn text(&self, node: Self::Node, property: &str) -> Option<Vec<u8>> {
        Some(self.value(node, property)?.as_str()?.as_bytes().to_vec())
    }

    fn bytes(&self, node: Self::Node, property: &str) -> Option<Vec<u8>> {
        Some(self.value(node, property)?.as_str()?.as_bytes().to_vec())
    }

    fn name_cow(&self, node: Self::Node) -> Cow<'_, str> {
        self.tree.nodes()[node as usize].name.to_str_lossy()
    }

    fn with_children(&self, node: Self::Node, f: &mut dyn FnMut(Self::Node)) {
        for &child in &self.tree.nodes()[node as usize].children {
            f(child);
        }
    }

    fn with_bytes<R>(&self, node: Self::Node, property: &str, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        Some(f(self.value(node, property)?.as_str()?.as_bytes()))
    }
}

// The engine's instances

pub struct EngineTree<'a> {
    pub state: &'a crate::State,
    pub reflection: &'a crate::Reflection,
}

impl EngineTree<'_> {
    #[inline]
    fn value(&self, node: crate::InstanceId, property: &str) -> Option<&crate::value::Value> {
        let name = anim_prop_id(self.reflection, property)?;
        self.state.dom.raw_get(node, name)
    }
}

impl Tree for EngineTree<'_> {
    type Node = crate::InstanceId;

    fn class(&self, node: Self::Node) -> &str {
        self.state.dom.get(node).map_or("", |instance| self.reflection.class(instance.class).name.as_ref())
    }

    fn name(&self, node: Self::Node) -> String {
        self.state.dom.get(node).map_or_else(String::new, |instance| instance.name.to_str_lossy().into_owned())
    }

    fn children(&self, node: Self::Node) -> Vec<Self::Node> {
        self.state.dom.children_of(node).to_vec()
    }

    fn number(&self, node: Self::Node, property: &str) -> Option<f64> {
        self.value(node, property)?.as_number()
    }

    fn boolean(&self, node: Self::Node, property: &str) -> Option<bool> {
        self.value(node, property)?.as_bool()
    }

    fn cframe(&self, node: Self::Node, property: &str) -> Option<Affine3A> {
        let value = self.value(node, property)?;
        Some(crate::world::frame::affine_of(Some(value)))
    }

    fn enumeration(&self, node: Self::Node, property: &str) -> Option<u32> {
        let item = self.value(node, property)?.as_enum()?;
        Some(self.reflection.enum_item_info(item).value as u32)
    }

    fn string(&self, node: Self::Node, property: &str) -> Option<String> {
        Some(self.value(node, property)?.as_str()?.to_str_lossy().into_owned())
    }

    fn text(&self, node: Self::Node, property: &str) -> Option<Vec<u8>> {
        Some(self.value(node, property)?.as_str()?.as_bytes().to_vec())
    }

    fn bytes(&self, node: Self::Node, property: &str) -> Option<Vec<u8>> {
        Some(self.value(node, property)?.as_str()?.as_bytes().to_vec())
    }

    fn name_cow(&self, node: Self::Node) -> Cow<'_, str> {
        self.state.dom.get(node).map_or(Cow::Borrowed(""), |instance| instance.name.to_str_lossy())
    }

    fn with_children(&self, node: Self::Node, f: &mut dyn FnMut(Self::Node)) {
        for &child in self.state.dom.children_of(node) {
            f(child);
        }
    }

    fn with_bytes<R>(&self, node: Self::Node, property: &str, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        Some(f(self.value(node, property)?.as_str()?.as_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anim_prop_cache_only_uses_shared_reflection_and_ignores_distinct_instances() {
        let own = crate::Reflection::load().unwrap();
        let shared = crate::Reflection::shared().unwrap();
        assert_ne!(own.unique(), shared.unique());
        assert!(anim_prop_ids(&own).is_none(), "private reflection must not populate or match shared cache");
        assert_eq!(anim_prop_id(&own, "Time"), own.name_id("Time"));
        assert!(anim_prop_ids(&shared).is_some(), "shared reflection must populate cache");
        assert_eq!(anim_prop_id(&shared, "CFrame"), shared.name_id("CFrame"));
        drop(own);
        let own2 = crate::Reflection::load().unwrap();
        assert_ne!(own2.unique(), shared.unique());
        assert!(anim_prop_ids(&own2).is_none(), "distinct reflection must never collide with cached entry");
        assert_eq!(anim_prop_id(&own2, "CFrame"), own2.name_id("CFrame"));
    }
}
