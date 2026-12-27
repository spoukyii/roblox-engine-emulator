//! What the crate `motion` has of `world::physics::humanoid`, which itself is in `motion`

use super::*;
use glam::Vec3;

/// Methods of `Controllers` that need what only this crate and those above it have
pub(crate) trait ControllersInMotion: ::core::marker::Sized {
    fn sync(&mut self, engine: &Engine, state: &mut State, input: Input);
}

impl ControllersInMotion for Controllers {
    fn sync(&mut self, engine: &Engine, state: &mut State, input: Input) {
        let Some(holder) = state.dom.at(input.id).parent else { return };
        let n = &self.names;
        let size = |id| state.dom.raw_get(id, n.size).and_then(frame::vector_of).unwrap_or(Vec3::ZERO);
        let root_size = size(input.root);
        let legs = input.legs.map(|leg| leg.map_or(0.0, |id| size(id).y));
        let number = |name, default| state.dom.number(input.id, name).unwrap_or(default) as f32;
        let gravity = state.dom.number(engine.world().workspace, n.gravity).unwrap_or(196.2) as f32;
        // (Players.UseStrafingAnimations: an R15 character keeps "their current facing direction instead of rotating to face whichever
        // direction they move")
        let strafes = input.is_r15 && crate::services::service_in(engine, state, "Players").and_then(|players| state.dom.boolean(players, n.strafing)) == Some(true);
        let drive = Drive { root: input.root, state: input.state, can_support: input.can_support, walk: input.walk, speed: number(n.walk_speed, 16.0),
            size: root_size, clearance: motion::clearance(root_size.y, number(n.hip, 0.0), legs),
            rotates: state.dom.boolean(input.id, n.auto_rotate) != Some(false) && !strafes, slope_cos: number(n.slope, 89.0).clamp(0.0, 89.0).to_radians().cos(),
            launch: motion::launch_speed(input.power_mode, input.jump, gravity), is_r15: input.is_r15, gravity };
        let idx = self.index(input.id);
        let group = super::super::group_index(state, input.root, n.group).map_or(0, |g| 1 << g);
        // (pair_margin: `follow`, after every sync)
        let sensor = Sensor { pair_margin: false, group, material_name: n.material, truss: n.truss };
        match idx {
            Some(i) => {
                if self.rigs[i].holder != holder {
                    self.holders[self.rigs[i].holder.index as usize] -= 1;
                    self.add_holder(holder);
                    self.rigs[i].holder = holder;
                }
                let r = &mut self.rigs[i];
                let previous = r.drive;
                if drive.clearance != previous.clearance {
                    if let Some(track) = self.translation.rider(i) { track.height_changed(previous.clearance, drive.clearance); }
                    r.lowering = (drive.clearance < previous.clearance && previous.clearance <= drive.material_reach(true) && r.floor.is_some())
                        .then_some(r.floor_part).flatten();
                    r.onset = r.lowering.is_some() || drive.clearance > previous.clearance && r.support_speed.is_some();
                    r.rise = (r.onset && r.lowering.is_none()).then_some(0);
                } else { r.onset = false; }
                r.pair_speed = None;
                if previous.state != drive.state || previous.root != drive.root {
                    r.change_state(drive.state);
                }
                r.drive = drive;
                r.sensor = sensor;
                r.settings_dirty = false;
                r.input_frame = state.sched.frame;
                if previous.root != drive.root { self.watch_root(i, Some(previous.root)); }
                if previous != drive { rows::wake(state, input.root); }
            }
            None => {
                scale::placed(state, input.id);
                // In all four awake-state-machine takes, detaching or disabling
                // a Humanoid preserved its last FloorMaterial until it sensed again.
                let floor = state.dom.raw_get(input.id, self.names.floor).and_then(Value::as_enum).filter(|m| *m != self.names.air);
                let slot = input.id.index as usize;
                if self.slots.len() <= slot { self.slots.resize(slot + 1, usize::MAX); }
                self.slots[slot] = self.rigs.len();
                self.add_holder(holder);
                self.rigs.push(Rig { id: input.id, holder, drive, sensor, feedback: Feedback::default(), launch_pending: drive.state == JUMPING,
                    jumped_from_climb: false, floor, material_frame: None, walk_plane: None, saw_air: false, touchdown_brake: false,
                    in_range: false, floor_part: None, sensed_floor: None, floor_offset: Vec3::ZERO, floor_velocity: Vec3::ZERO, planar_floor_velocity: Vec3::ZERO,
                    relative: Vec3::ZERO, changed: false, reported_speed: 0.0, pushed: None, root_arm: Vec3::ZERO,
                    binding: activity::Binding::default(), first_observation: None,
                    parts_frame: None,
                    support_speed: None, impulse_lift: None, lowering: None, onset: false, pair_speed: None, rise: None,
                    rate: translation::Rate::default(), turning: motion::Turning::default(),
                    settings_dirty: false, input_frame: state.sched.frame,
                });
                self.translation.added(self.rigs.len());
                self.watch_root(self.rigs.len() - 1, None);
                // Reattaching the controller restores the suspension, even
                // when the passive assembly settled with no movement input.
                rows::wake(state, input.root);
            }
        }
    }
}
