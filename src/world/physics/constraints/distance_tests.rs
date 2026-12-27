//! The constraints distance.rs, torsion.rs and animation.rs simulate, as their reference pages describe them
//! (https://create.roblox.com/docs/reference/engine/classes/RodConstraint and beside it).
#[allow(unused_imports)]
use r_engine::lua::stand_ins::StandInInScript as _;
#[allow(unused_imports)]
use r_engine::world::physics::terrain::GroundInWorld as _;
use super::tests::check;

/// r-engine public issue 102: a rod, a rope, a spring, a torsion spring and a plane hold what they join; a disabled one holds nothing
#[test]
fn each_constraint_holds_what_it_joins_and_a_disabled_one_nothing() {
    check(r#"
        workspace.Gravity = 196.2
        local function hung(kind, x, enabled, set)
            local a, b, joint, u = pair(kind, true, nil)
            a.Position, b.Position = Vector3.new(x, 400, 0), Vector3.new(x, 396, 0)
            joint.Enabled = enabled
            set(joint, u)
            return b, joint
        end
        local kinds = {
            RodConstraint = function(j) j.Length = 4 end,
            RopeConstraint = function(j) j.Length = 4 end,
            SpringConstraint = function(j) j.FreeLength, j.Stiffness, j.Damping = 4, 4000, 400 end,
            PlaneConstraint = function(_, u) u.CFrame = CFrame.new(0, -4, 0) * CFrame.Angles(0, 0, math.pi / 2) end,
        }
        local held, loose, x = {}, {}, 0
        for kind, set in kinds do
            x += 20
            held[kind], loose[kind] = hung(kind, x, true, set), hung(kind, x + 200, false, set)
        end
        step(60)
        for kind, b in held do
            assert(math.abs(b.Position.Y - 396) < 0.5, kind .. " let go: " .. tostring(b.Position))
            assert(loose[kind].Position.Y < 330, kind .. " holds while disabled: " .. tostring(loose[kind].Position))
        end
    "#);
}

/// Studio 0.751 (recording physics-probes/eng-phys/constraint_rules/2026-12-17-085533-1b58ff): an AnimationConstraint's MaxForce
/// limits the force along each axis, so mass 8 pulled along 0.6, 0.8, 0 with MaxForce 80 speeds up by 14.1 a second, and by 10 along X
#[test]
fn an_animation_constraint_s_max_force_limits_each_axis() {
    check(r#"
        local function pulled(goal)
            local _, b, joint = pair("AnimationConstraint", true)
            joint.IsKinematic, joint.MaxForce, joint.AngularStrength, joint.Transform = false, 80, 0, CFrame.new(goal)
            step(6)
            local before = b.AssemblyLinearVelocity.Magnitude
            step(30)
            return (b.AssemblyLinearVelocity.Magnitude - before) * 2
        end
        near(pulled(Vector3.new(300, 400, 0)), 14.14, 0.3)
        near(pulled(Vector3.new(500, 0, 0)), 10, 0.3)
    "#);
}

/// Studio 0.751 (tools/parity/probes/animation_constraints.luau, studio_animation_joint.luau): an AnimationConstraint that is not
/// kinematic reads Active false when it is made, true once a step has run, false while it is disabled; a kinematic one at once
#[test]
fn an_animation_constraint_is_active_from_its_first_step() {
    check(r#"
        local _, _, joint = pair("AnimationConstraint", true)
        joint.IsKinematic = false
        assert(joint.Active == false, "before a step")
        step(2)
        assert(joint.Active == true, "after a step")
        joint.Enabled = false
        assert(joint.Active == false, "disabled")
        step(2)
        assert(joint.Active == false, "disabled, after a step")
        joint.Enabled = true
        step(2)
        assert(joint.Active == true, "enabled again")
        local _, _, rigid = pair("AnimationConstraint", true)
        rigid.IsKinematic = true
        assert(rigid.Active == true, "a kinematic one")
        rigid.Enabled = false
        assert(rigid.Active == false, "a kinematic one, disabled")
    "#);
}

/// Studio 0.751 (recording physics-probes/eng-phys/constraint_motion/2026-12-17-094229-2ffbae): its MaxTorque limits the torque
/// about each of Attachment0's axes, so a moment of inertia of 16/3 turns faster by 15 a second about Y and by 21.2 about 1, 1, 0
#[test]
fn an_animation_constraint_s_max_torque_limits_each_axis() {
    check(r#"
        local function turned(axis)
            local _, b, joint = pair("AnimationConstraint", true)
            joint.IsKinematic, joint.MaxTorque, joint.LinearStrength, joint.Transform = false, 80, 0, CFrame.fromAxisAngle(axis.Unit, 3)
            step(6)
            local before = b.AssemblyAngularVelocity.Magnitude
            step(12)
            return (b.AssemblyAngularVelocity.Magnitude - before) * 5
        end
        near(turned(Vector3.new(0, 1, 0)), 15, 0.5)
        near(turned(Vector3.new(1, 1, 0)), 21.2, 0.7)
    "#);
}

/// "The attachments can move closer together than this length", and a winch reels them in at a quarter of WinchSpeed
#[test]
fn a_rope_goes_slack_and_its_winch_reels_in() {
    check(r#"
        local _, b, rope = pair("RopeConstraint", true)
        b.Position = Vector3.new(6, 40, 0)
        rope.Length = 10
        b.AssemblyLinearVelocity = Vector3.new(-2, 0, 0)
        step(30)
        near(b.Position.X, 5, 0.1)
        b.AssemblyLinearVelocity = Vector3.new(30, 0, 0)
        step(60)
        near(rope.CurrentDistance, 10, 0.1)
        -- (hung up: a rope only pulls, so without a load the block would coast on past the winch's target)
        workspace.Gravity = 100
        b.CFrame, b.AssemblyLinearVelocity = CFrame.new(0, 30, 0), Vector3.zero
        rope.WinchEnabled, rope.WinchTarget, rope.WinchSpeed, rope.WinchForce, rope.WinchResponsiveness = true, 9, 8, 1e6, 200
        step(15)
        near(rope.Length, 9.5, 0.05)
        step(105)
        near(rope.Length, 9, 0.02)
        near(rope.CurrentDistance, 9, 0.2)
    "#);
}

/// A spring with no Damping keeps swinging with the energy it started with; MaxForce caps its pull
#[test]
fn a_spring_keeps_its_energy_and_its_maximum_force() {
    check(r#"
        local _, b, spring = pair("SpringConstraint", true)
        b.Position = Vector3.new(8, 40, 0)
        spring.FreeLength, spring.Stiffness, spring.Damping = 6, 800, 0
        local low, high = math.huge, 0
        step(60)
        for _ = 1, 60 do
            step(1)
            low, high = math.min(low, spring.CurrentLength), math.max(high, spring.CurrentLength)
        end
        near(low, 4, 0.15)
        near(high, 8, 0.15)
        spring.Enabled = false
        b.AssemblyLinearVelocity, b.Position = Vector3.zero, Vector3.new(30, 40, 0)
        spring.MaxForce, spring.Enabled = 80, true
        step(30)
        near(b.AssemblyLinearVelocity.X, -5, 0.2)
    "#);
}

/// A torsion spring turns the secondary axes together; its cone holds them within MaxAngle
#[test]
fn a_torsion_spring_brings_its_secondary_axes_together() {
    check(r#"
        local _, b, spring = pair("TorsionSpringConstraint", true, CFrame.identity)
        b.CFrame = CFrame.new(0, 40, 0) * CFrame.Angles(0.8, 0, 0)
        spring.Stiffness, spring.Damping, spring.MaxTorque = 2000, 200, 1e6
        step(1)
        assert(spring.CurrentAngle > 30, tostring(spring.CurrentAngle))
        step(120)
        near(spring.CurrentAngle, 0, 1)
        spring.Stiffness, spring.Damping, spring.LimitsEnabled, spring.MaxAngle = 0, 0, true, 20
        b.AssemblyAngularVelocity = Vector3.new(3, 0, 0)
        step(60)
        assert(spring.CurrentAngle < 22, tostring(spring.CurrentAngle))
    "#);
}

/// A rod's LimitAngle0 keeps it from leaning further from Attachment0's X axis
#[test]
fn a_rod_stops_at_its_limit_angle() {
    check(r#"
        local _, b, rod = pair("RodConstraint", true)
        b.Position = Vector3.new(6, 40, 0)
        rod.Length, rod.LimitsEnabled, rod.LimitAngle0, rod.LimitAngle1 = 6, true, 30, 180
        b.AssemblyLinearVelocity = Vector3.new(0, 6, 0)
        step(90)
        near((b.Position - Vector3.new(0, 40, 0)).Magnitude, 6, 0.05)
        near(math.deg(math.atan2(b.Position.Y - 40, b.Position.X)), 30, 1.5)
    "#);
}

/// Studio 0.751, centred two-stud cubes spinning at 2 rad/s. At either attachment the first stop leaves
/// about 0.79 rad/s of spin and 0.79 studs/s of sideways travel, even when the rod is five times as long.
#[test]
fn a_rod_cone_trades_spin_for_tangential_speed_at_either_end() {
    check(r#"
        local function spin(length, swap)
            local a, b, rod, u, v = pair("RodConstraint", true, CFrame.Angles(0, math.pi, 0))
            b.Position = a.Position + Vector3.xAxis * length
            if swap then rod.Attachment0, rod.Attachment1 = v, u end
            rod.Length, rod.LimitsEnabled = length, true
            rod.LimitAngle0, rod.LimitAngle1 = if swap then 30 else 179, if swap then 179 else 30
            b.AssemblyAngularVelocity = Vector3.zAxis * 2
            return function()
                local along = b.Position - a.Position
                near(along.Magnitude, length, 0.02)
                near(b.AssemblyAngularVelocity.Z, 0.79, 0.02)
                near(b.AssemblyLinearVelocity:Dot(Vector3.zAxis:Cross(along.Unit)), 0.79, 0.02)
                return math.deg(v.WorldAxis:Angle(-along))
            end
        end
        local short, long, swapped = spin(2, false), spin(10, false), spin(10, true)
        step(30)
        local small, large = short(), long()
        near(small, 31.7, 0.4)
        near(large, 35.0, 0.6)
        near(swapped(), large, 0.01)
    "#);
}
