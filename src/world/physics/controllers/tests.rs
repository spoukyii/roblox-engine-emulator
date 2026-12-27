#[allow(unused_imports)]
use r_engine::lua::stand_ins::StandInInScript as _;
#[allow(unused_imports)]
use r_engine::world::physics::terrain::GroundInWorld as _;
use crate::{Options, RunContext, world::tests::check_with};

fn check(source: &str) {
    check_in(RunContext::Client, source);
}

fn check_in(run_context: RunContext, source: &str) {
    let setup = r#"
            local post = game:GetService("RunService").PostSimulation
            local function step(n) for _ = 1, n do post:Wait() end end
            local function near(actual, wanted, tolerance)
                assert(math.abs(actual - wanted) < tolerance, tostring(actual) .. " versus " .. tostring(wanted))
            end
            local function block(position, size, anchored)
                local p = Instance.new("Part")
                p.Size, p.CFrame, p.Anchored = size, CFrame.new(position), anchored
                p.CustomPhysicalProperties = PhysicalProperties.new(1, 1, 0)
                p.Parent = workspace
                return p
            end
            local function rig(kind, position)
                local root = block(position, Vector3.new(2, 2, 2), false)
                local manager, moves = Instance.new("ControllerManager"), Instance.new(kind)
                local sensor = Instance.new("ControllerPartSensor")
                sensor.SearchDistance, sensor.Parent = 10, root
                moves.Parent = manager
                manager.RootPart, manager.ActiveController, manager.GroundSensor = root, moves, sensor
                manager.FacingDirection = Vector3.new(0, 0, -1)
                manager.Parent = workspace
                return root, manager, moves
            end
        "#;
    check_with(Options { physics: true, mode: "play".into(), run_context, ..Options::default() }, &format!("{setup}\n{source}"), 10.0);
}

/// Studio 0.751: a two-stud root at offset 2 acquires just below 3.2 studs of clearance,
/// keeps the floor out to 4, and can rise to its rest height without gaining upward speed.
#[test]
fn a_walker_finds_and_keeps_a_floor_without_a_named_sensor() {
    check(r#"
            workspace.Gravity = 0
            local function walker(x, height, size, speed)
                block(Vector3.new(x, 99, 0), Vector3.new(6, 2, 8), true)
                local root, manager, moves = rig("GroundController", Vector3.new(x, 100 + size/2 + height, 0))
                root.CanCollide, root.Size = false, Vector3.new(2, size, 1)
                root.AssemblyLinearVelocity = Vector3.yAxis * speed
                moves.GroundOffset, manager.GroundSensor = 2, nil
                return root, moves
            end
            local low, rises = walker(0, 0.5, 2, 0)
            local high, reaches = walker(10, 3.19, 2, 0)
            local _, misses = walker(20, 3.21, 2, 0)
            local _, tall = walker(30, 3.59, 4, 0)
            local _, fast = walker(40, 4.3, 2, 105)
            local _, slow = walker(50, 4.3, 2, 99)
            assert(not reaches.Active)
            step(1)
            assert(rises.Active and reaches.Active and not misses.Active and tall.Active)
            assert(fast.Active and not slow.Active)
            assert(low.Position.Y > 101.5)
            near(low.AssemblyLinearVelocity.Y, 0, 0.001)
            high.Position = Vector3.new(10, 104.99, 0)
            step(2)
            assert(reaches.Active)
            high.Position = Vector3.new(10, 105.01, 0)
            step(20)
            assert(not reaches.Active)
            near(low.Position.Y, 102.98, 0.01)
        "#);
}

/// A walker on a floor that moves goes with it, and pushes a floor that is free down with its weight
#[test]
fn a_walker_stands_on_a_moving_and_on_a_free_floor() {
    check(r#"
            local belt = block(Vector3.new(0, 100, 0), Vector3.new(200, 2, 20), true)
            belt.AssemblyLinearVelocity = Vector3.new(6, 0, 0)
            local rider, _, moves = rig("GroundController", Vector3.new(0, 105, 0))
            moves.GroundOffset = 3
            step(90)
            near(rider.AssemblyLinearVelocity.X, 6, 0.2)
            near(rider.Position.Y, 105, 0.05)
            local raft = block(Vector3.new(0, 300, 0), Vector3.new(20, 1, 20), false)
            local hold = Instance.new("AlignPosition")
            hold.Mode, hold.Position, hold.MaxForce = Enum.PositionAlignmentMode.OneAttachment, raft.Position, 400 * 196.2 + 500
            hold.Attachment0, hold.Parent = Instance.new("Attachment", raft), raft
            step(60)
            near(raft.Position.Y, 300, 0.1)
            local _, _, stands = rig("GroundController", Vector3.new(0, 304.5, 0))
            stands.GroundOffset = 3
            step(60)
            assert(raft.Position.Y < 299, "the raft carries no weight: " .. tostring(raft.Position))
        "#);
}

/// A root that comes to rest sleeps, and one whose controller is taken away falls
#[test]
fn a_root_falls_when_its_controller_or_its_floor_goes() {
    check(r#"
            local floor = block(Vector3.new(0, 100, 0), Vector3.new(20, 2, 20), true)
            local root, manager, moves = rig("GroundController", Vector3.new(0, 105, 0))
            moves.GroundOffset = 3
            step(150)
            near(root.Position.Y, 105, 0.05)
            manager.ActiveController = nil
            -- (caught again in the air: a root that has landed rests a twentieth of a stud in its floor, right where its sensor
            -- starts, and whether the floor is found then is not measured)
            step(6)
            assert(root.Position.Y < 104.5, "still held: " .. tostring(root.Position))
            manager.ActiveController = moves
            step(150)
            near(root.Position.Y, 105, 0.1)
            floor:Destroy()
            step(60)
            assert(root.Position.Y < 95, "held by nothing: " .. tostring(root.Position))
            assert(not moves.Active)
        "#);
}

/// Studio 0.751 (recording physics-probes/eng-phys/controller_rules/2026-12-17-085533-b4473f): an AirController that has been
/// active reads Active true from then on, and a SwimController's goes back to false
#[test]
fn an_air_controller_stays_active() {
    check(r#"
            workspace.Gravity = 0
            local root, manager, air = rig("AirController", Vector3.new(0, 300, 0))
            local swim = Instance.new("SwimController")
            swim.Parent = manager
            step(5)
            assert(air.Active and not swim.Active)
            manager.ActiveController = swim
            step(5)
            assert(air.Active and swim.Active)
            manager.ActiveController = nil
            step(5)
            assert(air.Active and not swim.Active)
            manager.RootPart = nil
            air.Parent = nil
            step(5)
            assert(air.Active)
            local never = Instance.new("AirController")
            never.Parent = manager
            step(5)
            assert(not never.Active)
        "#);
}

/// The same recording: a root turned 10 degrees from its truss climbs at 1.4, 7.9, -0.2 for a MovingDirection of 0, 0, -1 at
/// BaseMoveSpeed 8, and stays turned
#[test]
fn a_climber_moves_the_way_its_root_faces() {
    check(r#"
            workspace.Gravity = 196.2
            local truss = Instance.new("TrussPart")
            truss.Size, truss.CFrame, truss.Anchored, truss.Parent = Vector3.new(2, 40, 2), CFrame.new(0, 300, -3.5), true, workspace
            local root, manager, moves = rig("ClimbController", Vector3.new(0, 300, 0))
            root.CFrame = CFrame.new(0, 300, 0) * CFrame.Angles(0, math.rad(10), 0)
            local sensor = root:FindFirstChildOfClass("ControllerPartSensor")
            sensor.SensorMode = Enum.SensorMode.Ladder
            manager.GroundSensor, manager.ClimbSensor = nil, sensor
            manager.BaseMoveSpeed, manager.MovingDirection = 8, Vector3.new(0, 0, -1)
            step(20)
            assert(moves.Active)
            local speed = root.AssemblyLinearVelocity
            near(speed.X, 1.37, 0.1)
            near(speed.Y, 7.88, 0.1)
            near(speed.Z, -0.24, 0.1)
            near(root.CFrame.LookVector.X, -math.sin(math.rad(10)), 0.01)
        "#);
}

/// Studio 0.751, a stationary two-stud cube with a 20 degree lean stops after about half a second,
/// still tilted. A faster one stays awake. The balance speed limits the turn even at a large lean.
#[test]
fn a_climber_can_fall_asleep_mid_turn() {
    check(r#"
            local function climb(x, angle, speed)
                local truss = Instance.new("TrussPart")
                truss.Size, truss.Position, truss.Anchored, truss.Parent = Vector3.new(2, 80, 2), Vector3.new(x, 300, -4), true, workspace
                local root, manager, moves = rig("ClimbController", Vector3.new(x, 300, -1))
                root.CFrame *= CFrame.Angles(0, 0, math.rad(angle))
                local sensor = manager.GroundSensor
                sensor.SensorMode, sensor.SearchDistance = Enum.SensorMode.Ladder, 6
                manager.GroundSensor, manager.ClimbSensor = nil, sensor
                moves.MoveMaxForce, moves.BalanceMaxTorque, moves.BalanceSpeed = 100000, 100000, speed
                return root
            end
            local slow, fast = climb(0, 20, 0.25), climb(20, 45, 0.30)
            step(15)
            near(slow.AssemblyAngularVelocity.Z, -0.25, 0.001)
            near(fast.AssemblyAngularVelocity.Z, -0.30, 0.001)
            step(27)
            near(slow.AssemblyAngularVelocity.Magnitude, 0, 1e-5)
            near(math.deg(slow.CFrame.UpVector:Angle(Vector3.yAxis)), 12.5, 0.5)
            near(fast.AssemblyAngularVelocity.Z, -0.30, 0.001)
        "#);
}

/// Studio 0.751 (recordings physics-probes/eng-phys/sensor_ladder_reach/2026-12-17-084917-f623fc and fit_floors/2026-12-17-070010-157f15):
/// a ladder sensor reaches 1.5 SearchDistances from its part's centre, and a floor sensor starts lower under a part that leans
#[test]
fn a_sensor_reaches_as_far_as_studio_s() {
    check(r#"
            local function ladder(x, face)
                local truss = Instance.new("TrussPart")
                truss.Size, truss.CFrame, truss.Anchored, truss.Parent = Vector3.new(2, 20, 2), CFrame.new(x, 300, -face - 1), true, workspace
                local sensor = Instance.new("ControllerPartSensor")
                sensor.SensorMode, sensor.SearchDistance = Enum.SensorMode.Ladder, 2
                sensor.Parent = block(Vector3.new(x, 300, 0), Vector3.new(2, 2, 1), true)
                return sensor.SensedPart == truss
            end
            assert(ladder(0, 2.9), "a truss 2.9 away is out of reach")
            assert(not ladder(40, 3.1), "a truss 3.1 away is in reach")
            local function floor(x, depth)
                local under = block(Vector3.new(x, 500 - depth - 0.5, 0), Vector3.new(16, 1, 16), true)
                local sensor = Instance.new("ControllerPartSensor")
                sensor.SearchDistance = 3
                local part = block(Vector3.new(x, 500, 0), Vector3.new(2, 2, 1), true)
                part.CFrame *= CFrame.Angles(0, 0, math.rad(60))
                sensor.Parent = part
                return sensor.SensedPart == under
            end
            assert(not floor(100, 1.15), "a floor 1.15 under a leaning part is found")
            assert(floor(140, 1.3), "a floor 1.3 under a leaning part is not found")
            assert(floor(180, 4.15), "a floor 4.15 under a leaning part is not found")
            assert(not floor(220, 4.3), "a floor 4.3 under a leaning part is found")
        "#);
}

/// Studio 0.751 (recording physics-probes/eng-phys/controller_rules/2026-12-17-094229-e1d5e7): an AirController leaves a root at
/// rest facing as it does, and turns it to FacingDirection once MovingDirection moves it
#[test]
fn an_air_controller_turns_a_root_that_moves() {
    check(r#"
            workspace.Gravity = 0
            local root, manager = rig("AirController", Vector3.new(0, 300, 0))
            manager.FacingDirection = Vector3.new(1, 0, 0)
            step(120)
            assert(root.CFrame.LookVector.Z < -0.999, "a root at rest turned: " .. tostring(root.CFrame.LookVector))
            manager.MovingDirection = Vector3.new(0, 0.01, 0)
            step(180)
            assert(root.CFrame.LookVector.X > 0.99, "a moving root did not turn: " .. tostring(root.CFrame.LookVector))
        "#);
}

/// Studio 0.751 (recording physics-probes/eng-phys/sensor_floor_lean/2026-12-17-094229-5fd714): where a floor sensor starts under
/// parts of two sizes that lean about Z and about X
#[test]
fn a_floor_sensor_starts_lower_under_a_part_that_leans() {
    check(r#"
            local x = 0
            local function floor(size, turn, depth)
                x += 40
                local under = block(Vector3.new(x, 500 - depth - 0.5, 0), Vector3.new(16, 1, 16), true)
                local sensor = Instance.new("ControllerPartSensor")
                sensor.SearchDistance = 3
                local part = block(Vector3.new(x, 500, 0), size, true)
                part.CFrame *= turn
                sensor.Parent = part
                return sensor.SensedPart == under
            end
            local function starts(size, turn, first)
                assert(not floor(size, turn, first - 0.05), "a floor found over " .. first)
                assert(floor(size, turn, first), "no floor found at " .. first)
            end
            local small, tall = Vector3.new(2, 2, 1), Vector3.new(2, 4, 1)
            local function z(degrees) return CFrame.Angles(0, 0, math.rad(degrees)) end
            local function about_x(degrees) return CFrame.Angles(math.rad(degrees), 0, 0) end
            starts(small, z(30), 1.15)
            starts(small, z(70), 1.2)
            starts(small, about_x(50), 0.85)
            starts(small, about_x(90), 0.5)
            starts(tall, z(50), 1.85)
            starts(tall, z(80), 1.25)
            starts(tall, about_x(30), 1.75)
            starts(tall, about_x(70), 1.05)
        "#);
}

/// Studio 0.751 (recording physics-probes/eng-phys/sensor_reads/2026-12-17-094229-780965): a sensor that has been read, or
/// has seen a step, keeps its outputs until its own inputs change
#[test]
fn a_sensor_keeps_its_outputs_until_its_own_inputs_change() {
    check_in(RunContext::Server, r#"
            local function sensor(x)
                local made = Instance.new("ControllerPartSensor")
                made.SearchDistance = 5
                local part = block(Vector3.new(x, 300, 0), Vector3.new(2, 2, 1), true)
                made.Parent = part
                return made, part
            end
            local function floor(x) return block(Vector3.new(x, 297, 0), Vector3.new(8, 1, 8), true) end
            local new = sensor(0)
            local under = floor(0)
            assert(new.SensedPart == under, "a new sensor misses a floor made right after it")
            local late = sensor(40)
            step(2)
            floor(40)
            assert(late.SensedPart == nil, "a sensor found a floor made after a step")
            late.SearchDistance = 5
            assert(late.SensedPart == nil, "the same SearchDistance looked again")
            late.SearchDistance = 6
            assert(late.SensedPart ~= nil, "another SearchDistance did not look again")
            local moved, part = sensor(80)
            assert(moved.SensedPart == nil)
            local under = floor(80)
            step(2)
            assert(moved.SensedPart == nil, "a sensor that was read found a floor made later")
            part.CFrame += Vector3.new(0, 0.01, 0)
            assert(moved.SensedPart == under, "a moved part did not look again")
            under.CFrame -= Vector3.new(0, 50, 0)
            step(2)
            assert(moved.SensedPart == under, "a floor that moved away was noticed")
            local manual = sensor(120)
            manual.UpdateType = Enum.SensorUpdateType.Manual
            step(2)
            floor(120)
            step(2)
            assert(manual.SensedPart == nil)
            manual.UpdateType = Enum.SensorUpdateType.OnRead
            assert(manual.SensedPart ~= nil, "back on OnRead it did not look")
            -- (recording parity-server/docs_sensor_update_type/2026-12-17-111012-60e89f: one that was read before it went Manual
            -- keeps what a script wrote once it is OnRead again)
            local written, holder = sensor(160)
            local slab = floor(160)
            assert(written.SensedPart == slab)
            written.UpdateType = Enum.SensorUpdateType.Manual
            slab:Destroy()
            step(2)
            written.SensedPart = holder
            step(2)
            written.UpdateType = Enum.SensorUpdateType.OnRead
            assert(written.SensedPart == holder, "back on OnRead it looked again")
        "#);
}

/// The client defers standalone sensors until their first read, even across several steps.
#[test]
fn a_client_sensor_takes_its_first_sample_on_read() {
    check(r#"
            local p = block(Vector3.new(0, 300, 0), Vector3.new(2, 2, 1), true)
            local first, other = Instance.new("ControllerPartSensor"), Instance.new("ControllerPartSensor")
            first.SearchDistance, first.Parent = 5, p
            other.SearchDistance, other.Parent = 5, p
            assert(first.SensedPart == nil)
            step(3)
            local floor = block(Vector3.new(0, 297, 0), Vector3.new(8, 1, 8), true)
            assert(other.SensedPart == floor)
            assert(first.SensedPart == nil)
            first.SearchDistance = 6
            assert(first.SensedPart == floor)
        "#);
}

/// Studio 0.751, thin posts tilted with the footprint. The front tapers past the two front corners.
#[test]
fn a_floor_sensor_sweeps_its_tapered_front_in_the_roots_frame() {
    check(r#"
            local function finds(yaw, x, z)
                local at = CFrame.new(0, 300, 0) * CFrame.Angles(0, yaw, 0)
                local root = block(Vector3.zero, Vector3.new(2, 2, 1), true)
                local post = block(Vector3.zero, Vector3.new(0.04, 1, 0.04), true)
                root.CFrame, post.CFrame = at, at * CFrame.new(x, -2.5, z)
                local sensor = Instance.new("ControllerPartSensor")
                sensor.SearchDistance, sensor.Parent = 4, root
                local sensed = sensor.SensedPart == post
                if sensed then
                    near(sensor.HitFrame.Position.Y, 298, 0.001)
                    assert(sensor.HitNormal.Y > 0.7)
                end
                root:Destroy()
                post:Destroy()
                return sensed
            end
            for _, yaw in { 0, math.pi/6, math.pi/2 } do
                assert(finds(yaw, 0.6, -0.6) and not finds(yaw, 0.7, -0.6))
                assert(finds(yaw, 0.2, -0.7) and not finds(yaw, 0.3, -0.7))
                assert(not finds(yaw, 0.6, 0.6))
            end
        "#);
}

#[test]
fn a_classic_floor_sensor_prefers_its_centre_and_averages_normals() {
    check(r#"
            local root = block(Vector3.new(0, 300, 0), Vector3.new(2, 2, 1), true)
            local outer = block(Vector3.new(0, 297.5, -0.8), Vector3.new(0.28, 1, 0.28), true)
            outer.CFrame *= CFrame.Angles(0, 0, math.rad(15))
            local sensor = Instance.new("ControllerPartSensor")
            sensor.SensorMode, sensor.SearchDistance, sensor.Parent = Enum.SensorMode.ClassicFloor, 4, root
            assert(sensor.SensedPart == nil)
            local centre = block(Vector3.new(0, 296.5, 0), Vector3.new(0.1, 1, 0.1), true)
            block(Vector3.new(0.8, 298, 0.4), Vector3.new(0.1, 1, 0.1), true)
            sensor.SearchDistance = 5
            assert(sensor.SensedPart == centre)
            near(sensor.HitFrame.Position.Y, 297, 0.001)
            near(sensor.HitNormal.X, -math.sin(math.rad(7.5)), 0.001)
        "#);
}

/// Studio 0.751 (recording physics-probes/eng-phys/swim_turns/2026-12-17-101753-06f1e5): a swimming root lying on its side rolls
/// about its length until its right side is level, which the Roll properties limit, and turns its top to a new FacingDirection
/// about its own Z axis, which the Pitch properties limit
#[test]
fn a_swim_controller_rolls_about_its_length() {
    check(r#"
            workspace.Gravity = 0
            local function swimmer(x, turned, facing, change)
                local root = Instance.new("Part")
                root.Size = Vector3.new(2, 2, 2)
                root.CanCollide = false
                root.CFrame = CFrame.new(x, 300, 0) * turned
                root.Parent = workspace
                local manager = Instance.new("ControllerManager")
                manager.RootPart, manager.BaseTurnSpeed, manager.FacingDirection = root, 5, facing
                local swim = Instance.new("SwimController")
                swim.PitchMaxTorque, swim.PitchSpeedFactor, swim.RollMaxTorque, swim.RollSpeedFactor = 100000, 1, 100000, 1
                for name, value in change or {} do swim[name] = value end
                swim.Parent = manager
                manager.ActiveController = swim
                manager.Parent = workspace
                return root
            end
            -- lying with its top ahead, and turned a quarter about its length
            local side = CFrame.Angles(-math.pi / 2, 0, 0) * CFrame.Angles(0, math.pi / 2, 0)
            local ahead = Vector3.new(0, 0, -1)
            local rolls, held = swimmer(0, side, ahead), swimmer(20, side, ahead, { RollMaxTorque = 0 })
            -- lying with its top ahead, and told to face its right
            local lying = CFrame.Angles(-math.pi / 2, 0, 0)
            local turns, free, stays = swimmer(40, lying, Vector3.xAxis), swimmer(60, lying, Vector3.xAxis, { RollMaxTorque = 0 }), swimmer(80, lying, Vector3.xAxis, { PitchMaxTorque = 0 })
            step(150)
            assert(rolls.CFrame.LookVector.Y < -0.999 and rolls.CFrame.UpVector.Z < -0.999, `it did not roll level: {rolls.CFrame.LookVector}`)
            assert(math.abs(held.CFrame.RightVector.Y) > 0.999, `it rolled with no roll torque: {held.CFrame.RightVector}`)
            assert(turns.CFrame.UpVector.X > 0.999 and free.CFrame.UpVector.X > 0.999, `it did not turn its top: {turns.CFrame.UpVector} {free.CFrame.UpVector}`)
            assert(stays.CFrame.UpVector.Z < -0.999, `it turned its top with no pitch torque: {stays.CFrame.UpVector}`)
        "#);
}

/// Studio 0.751: swimming along +Z keeps the roots awake. A 0.08 degree heading error stays put,
/// a 0.12 degree error starts a turn, and a right-angle turn stops even with a slow roll.
#[test]
fn a_swimmer_brakes_inside_the_heading_tolerance_with_available_torque() {
    check(r#"
            workspace.Gravity = 0
            local function swimmer(x, angle, torque)
                local root, manager, swim = rig("SwimController", Vector3.new(x, 300, 0))
                root.CFrame *= CFrame.Angles(-math.pi/2, 0, 0)
                manager.BaseTurnSpeed, manager.MovingDirection = 5, Vector3.zAxis
                manager.FacingDirection = CFrame.Angles(0, -math.rad(angle), 0).LookVector
                swim.PitchMaxTorque, swim.PitchSpeedFactor, swim.RollMaxTorque, swim.RollSpeedFactor = torque, 1, 100000, 0.1
                return root
            end
            local inside, outside = swimmer(0, 0.08, 100000), swimmer(10, 0.12, 100000)
            local turn, coasts = swimmer(20, 90, 100000), swimmer(30, 0.05, 0)
            coasts.AssemblyAngularVelocity = Vector3.yAxis * 0.1
            step(2)
            near(inside.AssemblyAngularVelocity.Magnitude, 0, 1e-5)
            assert(outside.AssemblyAngularVelocity.Magnitude > 0.001)
            step(58)
            assert(turn.CFrame.UpVector.X > 0.999)
            near(turn.AssemblyAngularVelocity.Magnitude, 0, 1e-5)
            assert(coasts.AssemblyAngularVelocity.Y > 0.09)
        "#);
}

/// Studio 0.751 (recording physics-probes/eng-phys/controller_rules/2026-12-17-094229-e1d5e7): a ladder sensor on a part turned
/// 10 degrees from a truss finds it and reports the way back along its own look; turned 30 degrees its rays miss the truss
#[test]
fn a_ladder_sensor_turned_from_its_truss() {
    check(r#"
            local function ladder(x, degrees)
                local truss = Instance.new("TrussPart")
                truss.Size, truss.CFrame, truss.Anchored, truss.Parent = Vector3.new(2, 80, 2), CFrame.new(x, 300, -3), true, workspace
                local sensor = Instance.new("ControllerPartSensor")
                sensor.SensorMode, sensor.SearchDistance = Enum.SensorMode.Ladder, 10
                local part = block(Vector3.new(x, 300, 0), Vector3.new(2, 2, 1), true)
                part.CFrame *= CFrame.Angles(0, math.rad(degrees), 0)
                sensor.Parent = part
                return sensor, truss
            end
            local turned, truss = ladder(0, 10)
            assert(turned.SensedPart == truss, "a truss turned 10 degrees is not found")
            assert((turned.HitNormal - Vector3.new(0.174, 0, 0.985)).Magnitude < 0.002, tostring(turned.HitNormal))
            assert((turned.HitFrame.Position - Vector3.new(-0.35, 298.4, -2)).Magnitude < 0.02, tostring(turned.HitFrame.Position))
            assert(ladder(40, 20).SensedPart ~= nil, "a truss turned 20 degrees is not found")
            assert(ladder(80, 30).SensedPart == nil, "a truss turned 30 degrees is found")
        "#);
}
