#[allow(unused_imports)]
use r_engine::lua::shared_table::TrieInLualib as _;
#[allow(unused_imports)]
use r_engine::lua::stand_ins::StandInInScript as _;
#[allow(unused_imports)]
use r_engine::world::physics::terrain::GroundInWorld as _;
use std::rc::Rc;
use crate::{Engine, Options, RunContext, lua, world::tests::run};

pub(super) const RIG: &str = r#"
    local function part(parent, name, size, pos, collide)
        local p = Instance.new("Part")
        p.Name, p.Size, p.CFrame, p.CanCollide = name, size, CFrame.new(pos), collide
        p.Parent = parent
        return p
    end
    local floor = part(workspace, "Floor", Vector3.new(128, 1, 128), Vector3.new(0, -0.5, 0), true)
    floor.Anchored, floor.Material = true, Enum.Material.Concrete
    local model = Instance.new("Model")
    local root = part(model, "HumanoidRootPart", Vector3.new(2, 2, 1), Vector3.new(0, 3, 0), false)
    root.RootPriority = 127
    local function limb(name, size, offset, parent, joint)
        local p = part(model, name, size, root.Position + offset, name == "Torso" or name == "Head")
        local m = Instance.new("Motor6D")
        m.Name, m.Part0, m.Part1, m.C0, m.Parent = joint, parent, p, parent.CFrame:ToObjectSpace(p.CFrame), parent
        return p
    end
    local torso = limb("Torso", Vector3.new(2,2,1), Vector3.zero, root, "RootJoint")
    limb("Head", Vector3.new(2,1,1), Vector3.new(0,1.5,0), torso, "Neck")
    for _, sign in {-1, 1} do
        local side = if sign < 0 then "Left" else "Right"
        limb(side .. " Arm", Vector3.new(1,2,1), Vector3.new(sign * 1.5,0,0), torso, side .. " Shoulder")
        limb(side .. " Leg", Vector3.new(1,2,1), Vector3.new(sign * 0.5,-2,0), torso, side .. " Hip")
    end
    local h = Instance.new("Humanoid")
    h.RigType, h.Parent = Enum.HumanoidRigType.R6, model
    model.PrimaryPart, model.Parent = root, workspace
    local post = game:GetService("RunService").PostSimulation
    local function frames(n) for _ = 1, n do post:Wait() end end
"#;

fn scene(context: RunContext) -> (Rc<Engine>, mlua::Lua) {
    let engine = Engine::new(Options { physics: true, mode: "play".into(), run_context: context, local_player: false, ..Options::default() }).unwrap();
    let lua = mlua::Lua::new();
    lua::start(&lua, &engine).unwrap();
    (engine, lua)
}

fn check(context: RunContext, case: &str) {
    let (engine, lua) = scene(context);
    run(&lua, &engine, &format!("{RIG}\nframes(75)\n{case}"));
}

#[test]
fn a_rider_created_in_pre_simulation_caches_its_first_floor_read() {
    // Studio 0.751: two new rigs on the same new floor. Only one read
    // FloorMaterial before physics. Both fell freely in the first callback.
    for early in [false, true] {
        let (engine, lua) = scene(RunContext::Server);
        run(&lua, &engine, &format!(r#"
            game:GetService("RunService").PreSimulation:Wait()
            {RIG}
            if {early} then assert(h.FloorMaterial == Enum.Material.Air) end
            post:Wait()
            assert(root.AssemblyLinearVelocity.Y < 0)
            local first = if {early} then Enum.Material.Air else Enum.Material.Concrete
            assert(h.FloorMaterial == first, tostring(h.FloorMaterial))
            post:Wait()
            assert(h.FloorMaterial == Enum.Material.Concrete)
        "#));
    }
}

#[test]
fn a_ledge_among_the_five_walk_rays_holds_their_mean_height() {
    // Readings of 2026-12-23 (two Roblox 0.751 play tests): a character that stood with one of the five
    // rays over a one-stud box stood 0.2 stud up, and one standing beside a box its rays miss stood on the floor.
    for context in [RunContext::Server, RunContext::Client] {
        check(context, r#"
            local floor = Instance.new("Part")
            floor.Name, floor.Anchored, floor.Size, floor.Position, floor.Parent = "LedgeFloor", true, Vector3.new(60, 1, 60), Vector3.new(500, -.5, 0), workspace
            local box = Instance.new("Part")
            box.Name, box.Anchored, box.Size, box.Parent = "LedgeBox", true, Vector3.new(8, 1, 6), workspace
            for _, case in { { 3.7, .2 }, { 3.3, .4 }, { 2.9, .6 }, { 3.9, 0 } } do
                box.Position = Vector3.new(500, .5, case[1])
                root.CFrame = CFrame.new(500, h.HipHeight + 3 + case[2], 0)
                root.AssemblyLinearVelocity = Vector3.zero
                frames(90)
                local up = root.Position.Y - 3 - h.HipHeight
                assert(math.abs(up - case[2]) < .002, `{case[1]}: {up}`)
            end
        "#);
    }
}

#[test]
fn a_camera_relative_client_turns_its_own_character_with_the_camera() {
    // Readings of 2026-12-23 and 24 (two Studio 0.751 play tests each, parity/rui_rotation_type_3 to _10): from the frame's Stepped on the
    // root faces the way from the camera to its Focus, whole at once at every angle, walking or still; AutoRotate off holds it.
    let options = Options { physics: true, mode: "play".into(), run_context: RunContext::Client, local_player: true, ..Options::default() };
    let engine = Engine::new(options).unwrap();
    let lua = mlua::Lua::new();
    lua::start(&lua, &engine).unwrap();
    run(&lua, &engine, &format!("{RIG}\nframes(75)\n{}", r#"
        local player = game:GetService("Players").LocalPlayer
        player.Character = model
        local settings = UserSettings():GetService("UserGameSettings")
        local camera = workspace.CurrentCamera
        camera.CameraType = Enum.CameraType.Scriptable
        camera.CameraSubject = h
        local turn, pitch = 0, -20
        local function yaw() return math.deg(math.atan2(-root.CFrame.LookVector.X, -root.CFrame.LookVector.Z)) end
        local function off(by) return math.abs((yaw() - turn + 540) % 360 - 180 - (by or 0)) end
        local at
        game:GetService("RunService").PreSimulation:Connect(function() at = off() end)
        local function to(by, tilt)
            turn, pitch = (turn + by) % 360, tilt or -20
            camera.CFrame = CFrame.new(root.Position) * CFrame.Angles(0, math.rad(turn), 0) * CFrame.Angles(math.rad(pitch), 0, 0) * CFrame.new(0, 0, 12)
            camera.Focus = CFrame.new(root.Position)
            post:Wait()
        end
        to(60)
        assert(at > 59, `turned as MovementRelative: {at}`)
        settings.RotationType = Enum.RotationType.CameraRelative
        to(0)
        frames(30)
        local told = 0
        root:GetPropertyChangedSignal("CFrame"):Connect(function() told += 1 end)
        -- (the motor holds half the turn for the frame's four ticks: 1.7453 rad/s after the first for 60 degrees)
        for by, spin in { [0] = 0, [5.7] = 0, [5.75] = .3548, [30] = 1.851, [60] = 3.702, [170] = 10.49, [-100] = -6.171 } do
            to(by)
            assert(at < .01, `{by}: {at}`)
            assert(math.abs(root.AssemblyAngularVelocity.Y - spin) < .01, `{by}: spin {root.AssemblyAngularVelocity.Y}`)
            frames(30)
            assert(off() < .01, `{by} at rest: {off()}`)
        end
        to(40, 80)
        assert(at < .01, `looking up: {at}`)
        -- the place of Focus counts, not the camera's look: a camera 3 studs aside of 12 turns it 14.04 degrees more
        to(0, 0)
        camera.CFrame *= CFrame.new(3, 0, 0)
        frames(30)
        assert(math.abs(off() - math.deg(math.atan2(3, 12))) < .01, `a camera aside: {off()}`)
        camera.Focus = camera.CFrame * CFrame.new(0, 0, -5)
        frames(30)
        assert(off() < .01, `a Focus straight ahead: {off()}`)
        camera.CFrame = CFrame.new(root.Position + Vector3.new(0, 4, 0)) * CFrame.Angles(0, 1, 0)
        camera.Focus = CFrame.new(root.Position)
        frames(30)
        assert(root.CFrame.LookVector:Dot(Vector3.zAxis) > .9999, `a camera right above it: {root.CFrame.LookVector}`)
        to(0)
        frames(30)
        h:Move(Vector3.new(1, 0, 0))
        frames(30)
        assert(off() < .01 and root.AssemblyLinearVelocity.X > 15, `walking aside: {off()}, {root.AssemblyLinearVelocity}`)
        to(90)
        assert(at < .01, `walking: {at}`)
        h:Move(Vector3.zero)
        frames(20)
        local reached
        h.MoveToFinished:Connect(function(done) reached = done end)
        h:MoveTo(root.Position + Vector3.new(4, 0, 0))
        frames(5)
        to(-70)
        assert(at < .01 and reached == nil, `walking to a point: {at}, {reached}`)
        frames(60)
        assert(reached == true, `the walk after a turn: {reached}`)
        assert(told == 0, `Changed {told} times`)
        frames(20)
        h.AutoRotate = false
        to(45)
        assert(math.abs(at - 45) < .01, `AutoRotate off: {at}`)
        h.AutoRotate = true
        to(0)
        assert(at < .01, `AutoRotate on: {at}`)
        frames(30)
        -- only its own Humanoid as the subject turns it
        for _, subject in { root, model.Head, workspace.Terrain } do
            camera.CameraSubject = subject
            to(40)
            assert(math.abs(at - 40) < .01, `subject {subject}: {at}`)
            camera.CameraSubject = h
            to(0)
            assert(at < .01, `subject its Humanoid after {subject}: {at}`)
            frames(30)
        end
        h.Sit = true
        frames(5)
        to(60)
        assert(h:GetState() == Enum.HumanoidStateType.Seated and math.abs(at - 60) < 1, `{h:GetState()}: {at}`)
        h.Sit = false
        frames(60)
        for _, state in { Enum.HumanoidStateType.Physics, Enum.HumanoidStateType.FallingDown } do
            h:ChangeState(state)
            to(50)
            assert(h:GetState() == state and at < .01, `{state}, {h:GetState()}: {at}`)
            h:ChangeState(Enum.HumanoidStateType.GettingUp)
            frames(60)
        end
        settings.RotationType = Enum.RotationType.MovementRelative
        to(70)
        assert(at > 69, `MovementRelative again: {at}`)
    "#));
}

#[test]
fn walking_batch_dead_heads_still_recover_on_motion_after_detaching() {
    // A death that broke the joints gives the model's head CanCollide back
    // each step, a replacement's too. With BreakJointsOnDeath off it never
    // does, neck or not (dead-head-triggers quiet-*, dead-head-conditions
    // keep-*), nor once the Humanoid is gone.
    let case = r#"
        frames(4)
        local old = model.Head
        if scenario == 1 then old.CanCollide = false end
        h.BreakJointsOnDeath = scenario ~= 2
        h.Health = 0
        frames(4)
        assert(h:GetState() == Enum.HumanoidStateType.Dead)
        local head = old
        if scenario == 2 then
            head.CanCollide = false
            frames(2)
            assert(not head.CanCollide)
            model.Torso.Neck:Destroy()
        elseif scenario == 3 or scenario == 4 then
            head.CanCollide = false
            if scenario == 4 then h:Destroy() end
        elseif scenario == 5 then
            old.Name = "Original"
            head = part(model, "Head", Vector3.new(2,1,1), Vector3.new(10,4,0), false)
        end
        frames(3)
        assert(head.CanCollide == (scenario ~= 2 and scenario ~= 4), tostring(scenario))
    "#;
    for mode in ["0", "1", "check"] {
        let job = crate::env_track::Job::new([("R_ENGINE_MOTION_HOOKS", Some(mode))]).unwrap();
        let _here = crate::env_track::enter(Some(job));
        for scenario in 1..=5 {
            let engine = Engine::new(Options { physics: true, mode: "play".into(),
                run_context: RunContext::Server, local_player: false, ..Options::default() }).unwrap();
            let lua = mlua::Lua::new();
            lua::start(&lua, &engine).unwrap();
            run(&lua, &engine, &format!("{RIG}\nlocal scenario = {scenario}\n{case}"));
        }
    }
}

/// Studio 0.747 and 0.749, a server and a client: measure-humanoid/dead-head-collision, -triggers, -conditions and -edges,
/// and limb-choice for which of several heads.
#[test]
fn a_corpse_breaks_its_joints_and_gives_its_current_head_its_collision_back() {
    let case = r#"
        local function head(name, at)
            return part(model, name, Vector3.new(2,1,1), Vector3.new(at or 10,4,0), false)
        end
        local old = model.Head
        local fired = 0
        old:GetPropertyChangedSignal("CanCollide"):Connect(function() fired += 1 end)
        local function die() h.Health = 0 frames(3) assert(h:GetState() == Enum.HumanoidStateType.Dead) end
        local function reads(p, want, what) assert(p.CanCollide == want, case .. ": " .. what) end
        if case == "before death" then
            old.CanCollide = false
            die()
            reads(old, true, "broken joints")
            assert(fired == 2, "its Changed: " .. fired)
        elseif case == "joints kept" then
            h.BreakJointsOnDeath = false
            old.CanCollide = false
            die()
            reads(old, false, "at death")
            model.Torso.Neck:Destroy()
            old.Color = Color3.new(1, 0, 0)
            old.CanCollide = true
            old.CanCollide = false
            frames(3)
            reads(old, false, "neck gone and written")
            h.BreakJointsOnDeath = true
            frames(2)
            reads(old, true, "the setting back on")
        elseif case == "no write" then
            die()
            old.Name = "Original"
            local new = head("Head")
            new.Anchored = true
            reads(new, false, "inside the call")
            frames(2)
            reads(new, true, "a still replacement")
        elseif case == "joined" then
            die()
            local weld = Instance.new("WeldConstraint")
            weld.Part0, weld.Part1, weld.Parent = root, old, old
            old.CanCollide = false
            frames(2)
            reads(old, true, "on the root")
        elseif case == "joints made after" then
            die()
            local prop = part(workspace, "Prop", Vector3.one, torso.Position + Vector3.new(0,0,3), true)
            local across, arm = Instance.new("WeldConstraint"), Instance.new("Weld")
            across.Part0, across.Part1, across.Parent = torso, prop, workspace
            arm.Part0, arm.Part1, arm.Parent = model["Left Arm"], root, root
            frames(2)
            assert(across.Parent == nil and arm.Parent == nil, "broken again")
            h.BreakJointsOnDeath = false
            across.Parent = workspace
            frames(2)
            assert(across.Parent == workspace, "kept with the setting off")
            h.BreakJointsOnDeath = true
            frames(2)
            assert(across.Parent == nil, "broken with it on")
        elseif case == "under the Workspace" then
            die()
            local other = model:Clone()
            other.Humanoid:Destroy()
            local a, b = part(workspace, "A", Vector3.one, Vector3.new(30,4,0), true), part(workspace, "HumanoidRootPart", Vector3.one, Vector3.new(32,4,0), true)
            h.Parent = workspace
            local weld = Instance.new("WeldConstraint")
            weld.Part0, weld.Part1, weld.Parent = a, b, a
            frames(3)
            assert(weld.Parent == a, "a joint beside it")
        elseif case == "evaluation off" then
            die()
            h.EvaluateStateMachine = false
            old.CanCollide = false
            frames(2)
            reads(old, false, "off")
            h.EvaluateStateMachine = true
            frames(2)
            reads(old, true, "on")
        elseif case == "two heads" then
            die()
            local new = head("Head")
            old.CanCollide = false
            frames(2)
            reads(new, true, "the newer")
            reads(old, false, "the older")
            new.Name = "Spare"
            frames(2)
            reads(old, true, "the one left")
            new.CanCollide = false
            new.Name = "Head"
            frames(2)
            reads(new, false, "a name taken by a rename")
        elseif case == "nested" then
            die()
            old.Name = "Original"
            local inner = Instance.new("Model")
            inner.Parent = model
            local new = part(inner, "Head", Vector3.new(2,1,1), Vector3.new(10,4,0), false)
            frames(2)
            reads(new, false, "in a model of the model")
        elseif case == "came back dead" then
            die()
            model.Parent = nil
            frames(2)
            model.Parent = workspace
            frames(2)
            old.CanCollide = false
            frames(2)
            assert(h:GetState() == Enum.HumanoidStateType.Dead)
            reads(old, false, "another life")
        elseif case == "came back living" then
            model.Parent = nil
            frames(2)
            model.Parent = workspace
            frames(4)
            die()
            old.CanCollide = false
            frames(2)
            reads(old, true, "died here")
        end
    "#;
    for context in [RunContext::Server, RunContext::Client] {
        for name in ["before death", "joints kept", "no write", "joined", "joints made after", "under the Workspace", "evaluation off", "two heads", "nested", "came back dead", "came back living"] {
            let engine = Engine::new(Options { physics: true, mode: "play".into(),
                run_context: context, local_player: false, ..Options::default() }).unwrap();
            let lua = mlua::Lua::new();
            lua::start(&lua, &engine).unwrap();
            run(&lua, &engine, &format!("{RIG}\nframes(75)\nlocal case = '{name}'\n{case}"));
        }
    }
}

/// Studio 0.747 and 0.749, a server and a client: measure-humanoid/limb-entry neck-*.
#[test]
fn a_death_breaks_the_joints_of_a_humanoid_that_had_its_neck() {
    let case = r#"
        local neck = torso.Neck
        local old = model.Head
        local function die() h.Health = 0 frames(3) assert(h:GetState() == Enum.HumanoidStateType.Dead) end
        h.RequiresNeck = case == "needed" or case == "off after"
        frames(2)
        die()
        local broken = case == "needed" or case == "off after"
        assert((neck.Parent == nil) == broken, "joints")
        if case == "off after" then h.RequiresNeck = false elseif case == "on after" then h.RequiresNeck = true end
        frames(1)
        old.CanCollide = false
        local weld = Instance.new("WeldConstraint")
        weld.Part0, weld.Part1, weld.Parent = torso, model["Left Arm"], torso
        frames(3)
        assert(old.CanCollide == (case == "needed"), "head")
        assert((weld.Parent == nil) == (case == "needed"), "a joint made after")
    "#;
    for context in [RunContext::Server, RunContext::Client] {
        for name in ["needed", "not needed", "off after", "on after"] {
            let engine = Engine::new(Options { physics: true, mode: "play".into(),
                run_context: context, local_player: false, ..Options::default() }).unwrap();
            let lua = mlua::Lua::new();
            lua::start(&lua, &engine).unwrap();
            run(&lua, &engine, &format!("{RIG}\nframes(75)\nlocal case = '{name}'\n{case}"));
        }
    }
}

/// Studio 0.747 and 0.749, a server and a client: measure-humanoid/limb-choice and limb-entry.
#[test]
fn a_part_that_becomes_a_limb_takes_the_limbs_collision_flag() {
    let case = r#"
        local fired = 0
        local function limb(name, collide, parent)
            local p = Instance.new("Part")
            p.Name, p.CanCollide, p.Anchored, p.Position = name, collide, true, Vector3.new(10,8,0)
            p:GetPropertyChangedSignal("CanCollide"):Connect(function() fired += 1 end)
            p.Parent = parent or model
            return p
        end
        h.RequiresNeck = false
        if case == "added" then
            assert(not limb("Left Arm", true).CanCollide and not limb("Right Leg", true).CanCollide, "arms and legs, in the call")
            assert(limb("LeftHand", true).CanCollide and limb("Hat", true).CanCollide, "no limb of this rig")
            assert(not limb("Head", false).CanCollide and limb("Head", true).CanCollide, "a head keeps its own")
            assert(limb("Torso", false).CanCollide, "a torso")
            local arm = model["Right Arm"]
            arm.CanCollide = true
            arm.Parent = workspace
            arm.Parent = model
            assert(not arm.CanCollide, "back in the model")
            frames(1)
            assert(fired == 0, "unsignalled")
        elseif case == "renamed" then
            local spare = limb("Spare", true)
            spare.Name = "Left Arm"
            assert(spare.CanCollide, "a rename keeps it")
        elseif case == "dead" then
            h.Health = 0
            frames(3)
            assert(limb("Left Arm", false).CanCollide and limb("Torso", false).CanCollide, "every limb's on")
        elseif case == "unevaluated" then
            h.EvaluateStateMachine = false
            assert(limb("Left Arm", true).CanCollide, "added")
            model.Parent = nil
            model.Parent = workspace
            assert(not model["Left Arm"].CanCollide, "brought in")
        else
            local arm, body = model["Left Arm"], torso
            local rig = case == "humanoid in" and h or model
            rig.Parent = nil
            local second = case == "rig in" and limb("Left Arm", true)
            arm.CanCollide, body.CanCollide = true, false
            assert(arm.CanCollide and not body.CanCollide, "outside")
            if case == "elsewhere" then
                local world = Instance.new("WorldModel")
                world.Parent = workspace
                rig.Parent = world
                assert(arm.CanCollide and not body.CanCollide, "in a WorldModel")
                return
            end
            rig.Parent = if rig == h then model else workspace
            assert(not arm.CanCollide and body.CanCollide and not (second and second.CanCollide), "in the call")
        end
    "#;
    for context in [RunContext::Server, RunContext::Client] {
        for name in ["added", "renamed", "dead", "unevaluated", "rig in", "humanoid in", "elsewhere"] {
            let engine = Engine::new(Options { physics: true, mode: "play".into(),
                run_context: context, local_player: false, ..Options::default() }).unwrap();
            let lua = mlua::Lua::new();
            lua::start(&lua, &engine).unwrap();
            run(&lua, &engine, &format!("{RIG}\nframes(75)\nlocal case = '{name}'\n{case}"));
        }
    }
}

/// Only a part beside an earlier one of its limb's name is listed, however many rigs come after it, and it is let go when it leaves.
#[test]
fn only_doubled_limbs_are_listed() {
    let (engine, lua) = scene(RunContext::Server);
    let listed = |what: &str, want: &[&str]| {
        let state = engine.state.borrow();
        let mut names: Vec<String> = crate::world::humanoid::doubled_limbs(&state).into_iter()
            .map(|part| { let p = state.dom.at(part); format!("{}.{}", state.dom.at(p.parent.unwrap()).name, p.name) }).collect();
        names.sort();
        assert_eq!(names, want, "{what}");
    };
    run(&lua, &engine, &format!("{RIG}\nmodel.Name = 'First'"));
    listed("one rig", &[]);
    run(&lua, &engine, r#"
        local Rig = workspace.First
        local function Make(parent, name)
            local p = Instance.new("Part")
            p.Name, p.Anchored, p.Position, p.Parent = name, true, Vector3.new(0, 9, 0), parent
        end
        Rig.Humanoid.RequiresNeck = false
        Make(Rig, "Head")
        local copy = Rig:Clone()
        copy.Name = "Copy"
        copy:FindFirstChild("Head"):Destroy()
        copy.Parent = workspace
        for i = 1, 20 do
            local another = copy:Clone()
            another.Name = "Rig" .. i
            another.Parent = workspace
            -- (limb by limb too)
            for _, limb in {"Left Arm", "Torso", "Head"} do
                local p = another[limb]
                p.Parent = nil
                p.Parent = another
            end
        end
    "#);
    listed("a second head, then rigs with none", &["First.Head"]);
    run(&lua, &engine, r#"
        local Rig = workspace.First
        local function Make(parent, name)
            local p = Instance.new("Part")
            p.Name, p.Anchored, p.Position, p.Parent = name, true, Vector3.new(0, 9, 0), parent
        end
        Make(workspace.Rig3, "Left Arm")
        Make(workspace.Rig3, "Left Arm")
        Make(workspace.Rig4, "Hat")
    "#);
    listed("the last of three arms", &["First.Head", "Rig3.Left Arm"]);
    run(&lua, &engine, r#"
        local heads = {}
        for _, p in workspace.First:GetChildren() do if p.Name == "Head" then table.insert(heads, p) end end
        heads[2]:Destroy()
    "#);
    listed("the second head gone", &["Rig3.Left Arm"]);
}

/// Studio 0.747 and 0.749, a server and a client: measure-humanoid/limb-choice second-* and r6-*, r15-*.
#[test]
fn a_torso_or_head_without_a_neck_beside_the_first_kills() {
    let case = r#"
        local function lives(want, what) frames(4) assert((h:GetState() ~= Enum.HumanoidStateType.Dead) == want, case .. ": " .. what) end
        local function second(name) return part(model, name, Vector3.one, Vector3.new(10,8,0), true) end
        second(case):Destroy()
        lives(true, "gone in the same frame")
        local spare = second("Spare")
        spare.Name = case
        lives(true, "by a rename")
        spare:Destroy()
        local inner = Instance.new("Model")
        inner.Name, inner.Parent = case, model
        second("Spare").Parent = inner
        lives(true, "no part of the model")
        inner:Destroy()
        local other = if case == "Torso" then model.Head else torso
        local joined = second("Spare")
        joined.CFrame = model[case].CFrame
        local weld = Instance.new("WeldConstraint")
        weld.Part0, weld.Part1, weld.Parent = other, joined, joined
        joined.Parent = nil
        joined.Name = case
        joined.Parent = model
        lives(true, "with a neck of its own")
        second(case).Anchored = true
        lives(false, "without one")
    "#;
    for context in [RunContext::Server, RunContext::Client] {
        for name in ["Torso", "Head"] {
            let engine = Engine::new(Options { physics: true, mode: "play".into(),
                run_context: context, local_player: false, ..Options::default() }).unwrap();
            let lua = mlua::Lua::new();
            lua::start(&lua, &engine).unwrap();
            run(&lua, &engine, &format!("{RIG}\nframes(75)\nlocal case = '{name}'\n{case}"));
        }
    }
}

/// The speeds and depths are the R6 rig's in tools/parity/probes/studio_humanoid_swim.luau (Studio 0.752).
#[test]
fn a_rig_in_terrain_water_swims_floats_and_gets_up() {
    check(RunContext::Server, r#"
        local states, speeds = {}, {}
        h.StateChanged:Connect(function(_, to) table.insert(states, to.Name) end)
        h.Swimming:Connect(function(speed) table.insert(speeds, speed) end)
        workspace.Terrain:FillBlock(CFrame.new(0, 100, 0), Vector3.new(400, 80, 400), Enum.Material.Water)
        local function near(value, wanted, by, what)
            assert(math.abs(value - wanted) <= by, `{what}: {value}, not {wanted}`)
        end
        model:PivotTo(CFrame.new(0, 90, 0))
        frames(60)
        assert(h:GetState() == Enum.HumanoidStateType.Swimming, h:GetState().Name)
        assert(h.FloorMaterial == Enum.Material.Air)
        assert(speeds[1] == 0, tostring(speeds[1]))
        near(root.AssemblyLinearVelocity.Y, 3.01, 0.05, "rises")
        near(root.CFrame.UpVector.Y, 1, 0.01, "upright")
        local rises = root.AssemblyLinearVelocity.Y
        h.Jump = true
        frames(1)
        assert(not h.Jump and h:GetState() == Enum.HumanoidStateType.Swimming)
        near(root.AssemblyLinearVelocity.Y - rises, 1.89, 0.1, "one push up for a Jump")
        frames(1)
        h:Move(Vector3.new(0, 0, -1))
        frames(90)
        near(root.AssemblyLinearVelocity.Z, -13.26, 0.1, "swims forward")
        near(root.CFrame.UpVector.Z, -1, 0.02, "lies along its way")
        near(speeds[#speeds], 13.26, 0.7, "Swimming")
        h:Move(Vector3.new(0, -1, 0))
        frames(90)
        near(root.AssemblyLinearVelocity.Y, -12.46, 0.02, "dives")
        near(root.CFrame.UpVector.Y, -0.898, 0.005, "head down, a slope of a half off")
        near(root.CFrame.UpVector.Z, -0.44, 0.005, "head down, a slope of a half off")
        h:Move(Vector3.zero)
        frames(60)
        model:PivotTo(CFrame.new(0, 90, 0))
        h:Move(Vector3.new(1, 1, 0))
        frames(90)
        near(root.AssemblyLinearVelocity.X, 9.596, 0.02, "swims up and across")
        near(root.AssemblyLinearVelocity.Y, 9.509, 0.02, "swims up and across")
        near(root.CFrame.UpVector.X, 0.866, 0.005, "at 30 degrees")
        near(root.CFrame.LookVector.Y, -0.866, 0.005, "its front down")
        h:Move(Vector3.zero)
        model:PivotTo(CFrame.new(0, 136, 0))
        frames(400)
        near(root.Position.Y, 138.7, 0.05, "floats")
        table.clear(states)
        h.Jump = true
        frames(4)
        assert(states[1] == "Jumping" and states[2] == "Freefall", table.concat(states, " "))
        assert(root.AssemblyLinearVelocity.Y > 30, tostring(root.AssemblyLinearVelocity.Y))
        assert(not model["Left Leg"].CanCollide)
        frames(600)
        near(root.Position.Y, 138.7, 0.05, "floats again")
        assert(model["Left Leg"].CanCollide)
        table.clear(states)
        workspace.Terrain:Clear()
        frames(30)
        assert(table.concat(states, " ") == "GettingUp Running Freefall", table.concat(states, " "))
    "#);
}

/// Every limb of a swimmer collides, so one too heavy to rise stands on its feet, whatever its HipHeight
/// (tools/parity/probes/studio_humanoid_swim.luau).
#[test]
fn a_still_swimmer_rests_on_its_feet() {
    check(RunContext::Server, r#"
        for _, part in model:GetChildren() do
            if part:IsA("BasePart") then part.CustomPhysicalProperties = PhysicalProperties.new(3, 0.3, 0.5) end
        end
        local bottom = Instance.new("Part")
        bottom.Anchored, bottom.Size, bottom.Position = true, Vector3.new(40, 1, 40), Vector3.new(0, 79.5, 0)
        bottom.Parent = workspace
        workspace.Terrain:FillBlock(CFrame.new(0, 100, 0), Vector3.new(80, 40, 80), Enum.Material.Water)
        assert(not model["Left Leg"].CanCollide)
        h.HipHeight = 1.5
        model:PivotTo(CFrame.new(0, 85, 0))
        frames(150)
        assert(h:GetState() == Enum.HumanoidStateType.Swimming, h:GetState().Name)
        for _, name in { "Head", "Torso", "Left Arm", "Right Arm", "Left Leg", "Right Leg" } do
            assert(model[name].CanCollide, name)
        end
        assert(math.abs(root.Position.Y - 83) < 0.06, `rests at {root.Position.Y - 80} over the bottom`)
        workspace.Terrain:Clear()
        frames(60)
        assert(h:GetState() == Enum.HumanoidStateType.Running, h:GetState().Name)
        assert(not model["Left Leg"].CanCollide and not model["Right Arm"].CanCollide and model.Torso.CanCollide)
    "#);
}

/// Swimming switched off: the rig falls through the water; on land a Swimming asked for lasts one step.
#[test]
fn a_rig_swims_only_where_it_may_and_there_is_water() {
    check(RunContext::Server, r#"
        local states = {}
        h.StateChanged:Connect(function(_, to) table.insert(states, to.Name) end)
        h:ChangeState(Enum.HumanoidStateType.Swimming)
        frames(10)
        assert(table.concat(states, " ") == "Swimming GettingUp Running", table.concat(states, " "))
        workspace.Terrain:FillBlock(CFrame.new(0, 100, 0), Vector3.new(400, 80, 400), Enum.Material.Water)
        h:SetStateEnabled(Enum.HumanoidStateType.Swimming, false)
        model:PivotTo(CFrame.new(0, 130, 0))
        frames(30)
        assert(h:GetState() == Enum.HumanoidStateType.Freefall, h:GetState().Name)
        assert(root.AssemblyLinearVelocity.Y < -50, tostring(root.AssemblyLinearVelocity))
    "#);
}

#[test]
fn intact_dead_rig_retains_zero_planar_speed_on_level_feet() {
    check(RunContext::Server, r#"
        h.BreakJointsOnDeath = false
        local speeds = {}
        h.Running:Connect(function(speed) table.insert(speeds, speed) end)
        h.Health = 0
        for _ = 1, 2 do
            task.wait()
            local v = root.AssemblyLinearVelocity
            assert(Vector3.new(v.X, 0, v.Z).Magnitude < 0.005, tostring(v))
        end
        h.Jump = true
        h:ChangeState(Enum.HumanoidStateType.Running)
        frames(3)
        assert(#speeds >= 3, tostring(#speeds))
        for _, speed in speeds do assert(speed < 0.005, tostring(speed)) end
    "#);
}

#[test]
fn intact_dead_rig_tips_when_its_centre_of_mass_is_outside_its_support() {
    check(RunContext::Server, r#"
        h.BreakJointsOnDeath = false
        floor.Size = Vector3.new(0.5, 1, 8)
        floor.Position = Vector3.new(0.75, -0.5, 0)
        h.Health = 0
        frames(4)
        assert(math.abs(root.AssemblyAngularVelocity.Z) > 0.1, tostring(root.AssemblyAngularVelocity))
    "#);
}

#[test]
fn humanoid_senses_the_sharp_mesh_surface_after_edits() {
    use rbx_dom_weak::{InstanceBuilder, WeakDom, types as dom};
    let (engine, lua) = scene(RunContext::Server);
    let bytes = base64::decode(crate::meshes_collision::SHEET_HULL).unwrap();
    let sheet = InstanceBuilder::new("MeshPart").with_name("Sheet").with_property("Anchored", true)
        .with_property("PhysicalConfigData", dom::SharedString::new(bytes))
        .with_property("InitialSize", dom::Vector3::new(6.0, 0.001, 3.0));
    let place = WeakDom::new(InstanceBuilder::new("DataModel").with_child(sheet));
    crate::project::convert_instances(&engine, &place, place.root().children(), Some(engine.world().workspace));
    // The authored Hull sheet has a sharp top 750 studs above its centre at this size.
    // In humanoid-mesh-floor the ball's physical support was another 15 studs lower.
    run(&lua, &engine, &format!(r#"{RIG}
        local sheet = workspace.Sheet
        floor:Destroy()
        local function stand(x, thickness, top)
            sheet.Material = Enum.Material.Metal
            sheet.Size = Vector3.new(12, thickness, 8)
            sheet.CFrame = CFrame.new(x, 20, 0) * CFrame.Angles(0, 0.6, 0)
            model:PivotTo(CFrame.new(x, top + 3, 0))
            root.AssemblyLinearVelocity = Vector3.zero
            frames(44)
            assert(h.FloorMaterial == Enum.Material.Metal, tostring(h.FloorMaterial))
            assert(h:GetState() == Enum.HumanoidStateType.Running, h:GetState().Name)
            assert(math.abs(root.Position.Y - top - 3) < 0.001, tostring(root.Position))
        end
        stand(0, 5, 770)
        sheet.CanCollide = false
        frames(4)
        assert(h.FloorMaterial == Enum.Material.Air)
        sheet.CanCollide = true
        stand(32, 2.5, 395)
        sheet.CFrame += Vector3.xAxis * 40
        frames(4)
        assert(h.FloorMaterial == Enum.Material.Air)
    "#));
}

#[test]
fn humanoid_translation_follows_the_turn_rate_on_an_isolated_floor() {
    for (direction, displacement) in [("Vector3.new(1,0,-1).Unit", 0.0613200), ("Vector3.new(0.5,0,1).Unit", 0.0568644)] {
        let (engine, lua) = scene(RunContext::Server);
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = true;
        // Six-tick birth controls 8 and 163: both motors reached 3.9208984 stud/s.
        // Below 122 degrees the positions used two pairs; above it they used four singles.
        run(&lua, &engine, &format!(r#"{RIG}
            h.WalkSpeed = 4
            frames(75)
            local direction = {direction}
            local start = root.Position
            h:Move(direction)
            repeat post:Wait() until root.AssemblyLinearVelocity:Dot(direction) > 0.1
            local travel = (root.Position - start):Dot(direction)
            assert(math.abs(root.AssemblyLinearVelocity:Dot(direction) - 3.9208984) < 0.00002)
            assert(math.abs(travel - {displacement}) < 0.00002, tostring(travel))
        "#));
    }
}

#[test]
fn a_client_walks_by_pairs_before_during_and_after_character_ownership() {
    // Studio 0.751, client-created R6. Four consecutive one-tick frames
    // ended at 0.02864583 twice, then 0.06131998 twice. A sharp heading
    // instead advanced on every tick and ended at 0.05686442.
    let own = "local player = game:GetService('Players').LocalPlayer\nplayer.Character = model";
    let left = format!("{own}\nframes(30)\nplayer.Character = nil");
    for (character, direction, displacement) in [
        ("", "Vector3.new(1, 0, -1)", 0.0613200),
        (own, "Vector3.new(1, 0, -1)", 0.0613200),
        (left.as_str(), "Vector3.new(1, 0, -1)", 0.0613200),
        ("", "Vector3.new(0.5, 0, 1)", 0.0568644),
    ] {
        let options = Options { physics: true, mode: "play".into(), run_context: RunContext::Client, local_player: true, ..Options::default() };
        let engine = Engine::new(options).unwrap();
        let lua = mlua::Lua::new();
        lua::start(&lua, &engine).unwrap();
        run(&lua, &engine, &format!(r#"{RIG}
            {character}
            h.WalkSpeed = 4
            frames(75)
            local direction = {direction}.Unit
            local start = root.Position
            h:Move(direction)
            repeat post:Wait() until root.AssemblyLinearVelocity:Dot(direction) > 0.1
            local travel = (root.Position - start):Dot(direction)
            assert(math.abs(travel - {displacement}) < 0.00002, tostring(travel))
        "#));
    }
}

#[test]
fn humanoid_landed_counts_the_arrival_callback_on_the_simulation_clock() {
    // In the one-tick Studio drops the last positive time is a float
    // residue after twelve subtractions. In the mixed 5/3/4-tick
    // jump-gravity recording the third callback already enters Running.
    for (arrival, later) in [(1, vec![1; 12]), (5, vec![3, 4])] {
        let (engine, lua) = scene(RunContext::Server);
        run(&lua, &engine, &format!(r#"{RIG}
            frames(75)
            h:ChangeState(Enum.HumanoidStateType.Freefall)
            post:Wait()
            assert(h:GetState() == Enum.HumanoidStateType.Freefall)
        "#));
        let step = |ticks: i32| crate::scheduler::step(&lua, &engine, Some(f64::from(ticks) / 240.0)).unwrap();
        step(arrival);
        for ticks in later {
            run(&lua, &engine, r#"
                local state = workspace.Model.Humanoid:GetState()
                assert(state == Enum.HumanoidStateType.Landed, state.Name)
            "#);
            step(ticks);
        }
        run(&lua, &engine, r#"
            local state = workspace.Model.Humanoid:GetState()
            assert(state == Enum.HumanoidStateType.Running, state.Name)
        "#);
    }
}

#[test]
fn an_isolated_rider_samples_a_gravity_write_inside_the_first_spring_pair() {
    // Studio 0.751, server. The two successive pairs ended at
    // -0.18734387 and -0.02490075 after gravity dropped by 98.1.
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        floor.Position += 32 * Vector3.yAxis
        model:PivotTo(CFrame.new(0, 35, 0))
        frames(75)
        game:GetService("RunService").PreSimulation:Wait()
        workspace.Gravity = 98.1
        post:Wait()
        assert(math.abs(root.Position.Y - 34.9982338) < 0.00001, tostring(root.Position.Y))
        assert(math.abs(root.AssemblyLinearVelocity.Y + 0.02490075) < 0.000001, tostring(root.AssemblyLinearVelocity.Y))
    "#));
}

#[test]
fn anchored_conveyor_velocity_is_sampled_before_pre_simulation() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        h.AutoRotate = false
        frames(75)
        game:GetService("RunService").PreSimulation:Wait()
        floor.AssemblyLinearVelocity = Vector3.xAxis * 12
        post:Wait()
        assert(root.Position.X == 0 and root.AssemblyLinearVelocity.X == 0)
        post:Wait()
        assert(math.abs(root.Position.X - 0.162757933) < 0.000002, tostring(root.Position.X))
        assert(math.abs(root.AssemblyLinearVelocity.X - 11.4490213) < 0.00002)
    "#));
}

#[test]
fn humanoid_walk_speed_selects_the_ground_step_before_traction_builds() {
    // Both shallow-turn-onset takes gave the same first horizontal velocity on
    // the slick floor. The distance and yaw identify the different pose groups.
    for (speed, magnitude, first_x, first_yaw_speed) in [
        (16.0, 1.0, 0.0006841372, -3.60482693), (21.0, 1.0, 0.0006841372, -3.60482693),
        (21.0_f32.next_up(), 1.0, 0.0005701144, -3.27864599),
        (22.0, 1.0, 0.0005701144, -3.27864599), (24.0, 1.0, 0.0005701144, -3.27864599),
        (32.0, 0.625, 0.0006841372, -3.60482693), (32.0, 0.75, 0.0005701144, -3.27864599),
    ] {
        let (engine, lua) = scene(RunContext::Server);
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = true;
        run(&lua, &engine, &format!(r#"{RIG}
            floor.CustomPhysicalProperties = PhysicalProperties.new(0.1, 0, 1, 100, 0)
            h.WalkSpeed = {speed}
            frames(75)
            h:Move(Vector3.new(0.5, 0, -1).Unit * {magnitude})
            repeat post:Wait() until root.AssemblyLinearVelocity.X > 0.01
            assert(math.abs(root.AssemblyLinearVelocity.X - 0.0547309741) < 0.00001)
            assert(math.abs(root.Position.X - {first_x}) < 0.00001, tostring(root.Position.X))
            assert(math.abs(root.AssemblyAngularVelocity.Y - ({first_yaw_speed})) < 0.00002, tostring(root.AssemblyAngularVelocity.Y))
        "#));
    }
}

#[test]
fn humanoid_fractional_move_selects_the_recorded_rate_at_the_speed_boundary() {
    // The two velocity-rounding inputs selected opposite groups in both native
    // takes. Multiplying WalkSpeed by analog strength first reverses both results.
    for (speed, x, z, yaw_speed) in [
        (22, 0.4268856644630432, -0.8537713289260864, -3.27864695),
        (26, -0.5711246728897095, -0.5711246728897095, 6.10641527),
    ] {
        let (engine, lua) = scene(RunContext::Server);
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = true;
        run(&lua, &engine, &format!(r#"{RIG}
            h.WalkSpeed = {speed}
            frames(75)
            h:Move(Vector3.new({x}, 0, {z}))
            repeat post:Wait() until math.abs(root.AssemblyAngularVelocity.Y) > 0.01
            assert(math.abs(root.AssemblyAngularVelocity.Y - ({yaw_speed})) < 0.00002, tostring(root.AssemblyAngularVelocity.Y))
        "#));
    }
}

#[test]
fn humanoids_walking_apart_on_a_shared_floor_keep_their_own_rates() {
    let (engine, lua) = scene(RunContext::Server);
    engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = true;
    run(&lua, &engine, &format!(r#"{RIG}
        floor.CustomPhysicalProperties = PhysicalProperties.new(0.1, 0, 1, 100, 0)
        local twin = model:Clone()
        twin:PivotTo(model:GetPivot() + Vector3.new(16, 0, 0))
        twin.Parent = workspace
        local other, otherRoot = twin.Humanoid, twin.HumanoidRootPart
        h.WalkSpeed, other.WalkSpeed = 16, 24
        frames(75)
        local x1, x2 = root.Position.X, otherRoot.Position.X
        local dir = Vector3.new(0.5, 0, -1).Unit
        h:Move(dir)
        other:Move(dir)
        repeat post:Wait() until root.AssemblyLinearVelocity.X > 0.01
        assert(math.abs(root.Position.X - x1 - 0.0006841372) < 0.00001)
        assert(math.abs(otherRoot.Position.X - x2 - 0.0005701144) < 0.00001)
        assert(math.abs(root.AssemblyAngularVelocity.Y + 3.60482693) < 0.00002)
        assert(math.abs(otherRoot.AssemblyAngularVelocity.Y + 3.27864599) < 0.00002)
        model:Destroy()
        frames(4)
        assert(other.RootPart == otherRoot and otherRoot.AssemblyLinearVelocity.X > 0.1)
    "#));
}

#[test]
fn humanoid_height_decreases_use_the_current_ground_rate() {
    // At 24 studs/s, the 0.04-stud downward pulse used four fine advances.
    // At 16 it used two pairs, even though both lost 3.27 studs/s vertically.
    for (speed, drop) in [(16, 0.040875), (21, 0.0340625), (24, 0.0340625)] {
        let (engine, lua) = scene(RunContext::Server);
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = true;
        run(&lua, &engine, &format!(r#"{RIG}
            h.HipHeight, h.WalkSpeed = 0.04, {speed}
            h:Move(-Vector3.zAxis)
            frames(90)
            local y = root.Position.Y
            assert(math.abs(y - 3.04) < 0.00002)
            h.HipHeight = 0
            repeat post:Wait() until root.AssemblyLinearVelocity.Y < -1
            assert(math.abs(y - root.Position.Y - {drop}) < 0.00002, tostring(y-root.Position.Y))
        "#));
    }
}

#[test]
fn humanoid_above_its_target_pulls_only_when_the_spring_can_stop_its_rise() {
    let (engine, lua) = scene(RunContext::Server);
    engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = true;
    run(&lua, &engine, &format!(r#"{RIG}
        workspace.Gravity = 0
        frames(75)
        for _, case in {{{{6.9230780601501465, false}}, {{6.923078536987305, false}},
                         {{6.923079013824463, true}}, {{6.923079490661621, false}}}} do
            model:PivotTo(CFrame.new(0, 3.5, 0))
            root.AssemblyLinearVelocity = Vector3.new(0, case[1], 0)
            frames(1)
            local vy = root.AssemblyLinearVelocity.Y
            if case[2] then
                assert(vy < 0, tostring(vy))
            else
                assert(math.abs(vy - case[1]) < 0.00001, tostring(vy))
            end
            model:PivotTo(CFrame.new(0, 3, 0))
            root.AssemblyLinearVelocity = Vector3.zero
            frames(3)
        end
    "#));
}

#[test]
fn humanoid_height_rise_accounts_for_the_distribution_of_welded_mass() {
    // Studio 0.751, one tick starting at phase two. The two rigs both
    // weigh 14.6, but the second crosses the inertia threshold.
    for (distance, height, velocity) in [(4.01, 35.642361, 77.083336), (4.02, 35.208332, 50.000008)] {
        let (engine, lua) = scene(RunContext::Server);
        run(&lua, &engine, &format!(r#"{RIG}
            floor.Position += Vector3.yAxis * 32
            model:PivotTo(CFrame.new(0, 35, 0))
            for _, sign in {{-1, 1}} do
                local p = part(model, "Weight", Vector3.one, root.Position + Vector3.xAxis * (sign * {distance}), false)
                p.CustomPhysicalProperties = PhysicalProperties.new(1, 0.3, 0.5)
                local weld = Instance.new("WeldConstraint")
                weld.Part0, weld.Part1, weld.Parent = root, p, p
            end
            frames(75)
            assert(math.abs(root.AssemblyMass - 14.6) < 0.00001, root.AssemblyMass)
            h.HipHeight = 4
        "#));
        crate::scheduler::step(&lua, &engine, Some(1.0 / 240.0)).unwrap();
        run(&lua, &engine, &format!(r#"
            local root = workspace.Model.HumanoidRootPart
            assert(math.abs(root.Position.Y - {height}) < 0.00001, root.Position.Y)
            assert(math.abs(root.AssemblyLinearVelocity.Y - {velocity}) < 0.0001, root.AssemblyLinearVelocity.Y)
        "#));
    }
}

#[test]
fn humanoid_height_rise_keeps_the_pair_that_starts_on_the_last_tick() {
    // Second standing-onset take. Five ticks on the write start three
    // complete pairs. The next callback has three separate spring steps.
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        floor.Position += Vector3.yAxis * 32
        model:PivotTo(CFrame.new(0, 35, 0))
        frames(75)
        assert(root.Position.Y == 35)
        h.HipHeight = 4
    "#));
    for (ticks, height, speed) in [(5, 37.0058861, 76.3017883), (3, 37.7274742, 49.5602875)] {
        crate::scheduler::step(&lua, &engine, Some(f64::from(ticks) / 240.0)).unwrap();
        run(&lua, &engine, &format!(r#"
            local root = workspace.Model.HumanoidRootPart
            assert(math.abs(root.Position.Y - {height}) < 0.00001, root.Position.Y)
            assert(math.abs(root.AssemblyLinearVelocity.Y - {speed}) < 0.0003, root.AssemblyLinearVelocity.Y)
        "#));
    }
    run(&lua, &engine, r#"
        local root = workspace.Model.HumanoidRootPart
        local post = game:GetService("RunService").PostSimulation
        for _ = 1, 75 do post:Wait() end
        local y = root.Position.Y
        assert(math.abs(y - 39) < 0.000005)
        assert(math.abs(root.AssemblyLinearVelocity.Y - 0.00010406) < 0.000001, root.AssemblyLinearVelocity.Y)
        post:Wait()
        assert(root.Position.Y == y)
    "#);
}

#[test]
fn humanoid_large_height_rise_uses_the_standing_spring_through_settling() {
    let (engine, lua) = scene(RunContext::Server);
    engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = true;
    run(&lua, &engine, &format!(r#"{RIG}
        frames(75)
        local begin = root.Position.Y
        h.HipHeight = 4
        repeat post:Wait() until root.AssemblyLinearVelocity.Y > 1
        assert(math.abs(root.Position.Y - begin - 1.3700371) < 0.00005)
        assert(math.abs(root.AssemblyLinearVelocity.Y - 87.3209686) < 0.0003)
        frames(1)
        assert(math.abs(root.Position.Y - begin - 2.5058365) < 0.00006)
        assert(math.abs(root.AssemblyLinearVelocity.Y - 56.280735) < 0.0004)
        frames(45)
        assert(math.abs(root.Position.Y - begin - 4) < 0.00002)
    "#));
}

#[test]
fn humanoid_stop_damps_the_remaining_yaw_on_the_supported_walk_clock() {
    let (engine, lua) = scene(RunContext::Server);
    engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = true;
    run(&lua, &engine, &format!(r#"{RIG}
        h.WalkSpeed = 24
        frames(75)
        h:Move(Vector3.new(0.5, 0, -1).Unit)
        repeat post:Wait() until root.AssemblyAngularVelocity.Y < -1
        frames(2)
        h:Move(Vector3.zero)
        local last = root.AssemblyAngularVelocity.Y
        for _ = 1, 3 do
            post:Wait()
            local current = root.AssemblyAngularVelocity.Y
            if math.abs(current) < 0.5 * math.abs(last) then
                local expected = last * (math.exp(-0.051295/240) - 100/240)^4
                assert(math.abs(current - expected) < 0.00002, tostring(current))
                return
            end
            last = current
        end
        error("no yaw braking after stop")
    "#));
}

#[test]
fn humanoid_sharp_turns_select_the_rise_cadence_on_the_hip_height_write() {
    // At gravity 24 the two native yaw-height-cadence takes fully unloaded the
    // support on the second moving frame: both sides of the threshold lose 0.4.
    for (degrees, first_y, first_speed) in [(121.75, 35.0685005, 4.36613846), (-122.0, 35.0610237, 4.22870255)] {
        let (engine, lua) = scene(RunContext::Server);
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = true;
        run(&lua, &engine, &format!(r#"{RIG}
            floor.Position += Vector3.new(0, 32, 0)
            model:PivotTo(model:GetPivot() + Vector3.new(0, 32, 0))
            workspace.Gravity = 24
            frames(75)
            h:Move(-Vector3.zAxis)
            frames(16)
            game:GetService("RunService").PreSimulation:Wait()
            h.HipHeight = 0.20
            h:Move(CFrame.Angles(0, math.rad({degrees}), 0).LookVector)
            repeat post:Wait() until root.AssemblyLinearVelocity.Y > 1
            assert(math.abs(root.Position.Y - {first_y}) < 0.00003, tostring(root.Position))
            assert(math.abs(root.AssemblyLinearVelocity.Y - {first_speed}) < 0.0002, tostring(root.AssemblyLinearVelocity))
            post:Wait()
            assert(math.abs(root.AssemblyLinearVelocity.Y - ({first_speed} - 0.4)) < 0.0002, tostring(root.AssemblyLinearVelocity))
        "#));
    }
}

#[test]
fn humanoid_translation_keeps_ordinary_motion_at_an_impulse_a_wall_or_a_moving_floor() {
    for edit in [
        "root:ApplyImpulse(Vector3.new(3, 0, 7) * root.AssemblyMass)",
        "floor.AssemblyLinearVelocity = Vector3.new(12, 0, 0)",
        "workspace.Gravity = 0 floor.Anchored = false floor.AssemblyLinearVelocity = Vector3.new(4, 0, 0)",
        "local second = h:Clone() second.Parent = model h.HipHeight = 0.25",
        r#"local upper = model:Clone()
           upper:PivotTo(model:GetPivot() + Vector3.new(0, 5, 0))
           upper.Parent = workspace
           h.HipHeight = 0.25"#,
        r#"local wall = part(workspace, "Wall", Vector3.new(2, 8, 8), root.Position + Vector3.new(1.95, 0, 0), true)
           wall.Anchored = true"#,
    ] {
        let mut states = Vec::new();
        for trial in [false, true] {
            let (engine, lua) = scene(RunContext::Server);
            engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().translation.enabled = trial;
            run(&lua, &engine, &format!(r#"{RIG}
                h.AutoRotate = false
                frames(75)
                game:GetService("RunService").PreSimulation:Wait()
                {edit}
                post:Wait()
            "#));
            let state = engine.state.borrow();
            let scene = state.physics.as_ref().unwrap();
            let model = state.dom.find_child(engine.world().workspace, b"Model").unwrap();
            let root = state.dom.find_child(model, b"HumanoidRootPart").unwrap();
            let id = scene.bodies.find(root).unwrap();
            states.push(super::steady::BodyState::read(&scene.bodies, id).bits());
        }
        assert_eq!(states[0], states[1], "{edit}");
    }
}

#[test]
fn humanoid_restores_pitch_and_roll_on_a_floor_and_in_freefall() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        h.AutoRotate = false
        frames(75)
        local pre = game:GetService("RunService").PreSimulation
        local function sample(axis, base, degrees, expected, initialSpin)
            pre:Wait()
            local pose = CFrame.new(0,base,0) * CFrame.fromAxisAngle(axis, math.rad(degrees))
            model:PivotTo(pose * root.CFrame:ToObjectSpace(model:GetPivot()))
            root.AssemblyLinearVelocity, root.AssemblyAngularVelocity = Vector3.zero, axis * (initialSpin or 0)
            post:Wait()
            local w = root.AssemblyAngularVelocity:Dot(axis)
            assert(math.abs(w - expected) < 0.02, string.format("spin %.6f, expected %.6f", w, expected))
        end
        sample(Vector3.xAxis, 3, 8, -5.770809)
        sample(Vector3.zAxis, 3, 8, -5.770809)
        floor:Destroy()
        h:ChangeState(Enum.HumanoidStateType.Freefall)
        frames(3)
        sample(Vector3.xAxis, 70, 8, -4.663697)
        sample(Vector3.zAxis, 70, 8, -4.663697)
        sample(Vector3.xAxis, 70, 55, -30.122875)
        root.Size = Vector3.new(2, 2, 2)
        for _, part in model:GetChildren() do
            if part:IsA("BasePart") and part ~= root then part.Massless = true end
        end
        frames(3)
        sample(Vector3.zAxis, 70, 0, 13.28632, 80)
        sample((Vector3.xAxis + Vector3.zAxis).Unit, 70, 0, 13.28632, 80)
    "#));
}

#[test]
fn humanoid_idle_rig_sleeps_on_its_floor() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!("{RIG}\nframes(75)\nh:Move(Vector3.zero)\nframes(2)"));
    let state = engine.state.borrow();
    let controls = state.humanoids.control.as_ref().unwrap().borrow();
    let scene = state.physics.as_ref().unwrap();
    let model = state.dom.find_child(engine.world().workspace, b"Model").unwrap();
    let root = state.dom.find_child(model, b"HumanoidRootPart").unwrap();
    let id = scene.bodies.find(root).unwrap();
    let body = &scene.bodies.meta[id];
    let driver = controls.rigs.iter().find(|rig| rig.drive.root == root).unwrap();
    assert!(scene.sleep.sleeping(id), "quiet={} v={} spin={} support={:?} motor={:?} floor={:?} state={} awake={} reframed={} dirty={}",
        body.quiet, scene.bodies.velocity.linear[id], scene.bodies.velocity.spin[id], body.support, driver.support_speed,
        driver.floor_part, driver.drive.state, scene.bodies.awake.len(), scene.reframed.len(), scene.dirty);
    assert_eq!(scene.awake_parts, 7);
}

#[test]
fn humanoid_reports_passive_sleep_and_restores_support_on_registration() {
    check(RunContext::Server, r#"
        local pre = game:GetService("RunService").PreSimulation
        local function count(n)
            assert(workspace:GetNumAwakeParts() == n, string.format("expected %d, got %d", n, workspace:GetNumAwakeParts()))
            assert(h.FloorMaterial == Enum.Material.Concrete, h.FloorMaterial.Name)
        end
        count(7)
        pre:Wait()
        h.EvaluateStateMachine = false
        count(7)
        frames(110)
        count(0)
        local collapsed = root.Position.Y
        assert(collapsed < 1.1)
        pre:Wait()
        h.EvaluateStateMachine = true
        count(0)
        frames(90)
        count(7)
        assert(math.abs(root.Position.Y - 3) < 0.001 and h:GetState() == Enum.HumanoidStateType.Running)
        pre:Wait()
        h.Parent = nil
        count(7)
        assert(h.RootPart == nil)
        frames(1)
        count(7)
        frames(90)
        count(0)
        assert(root.Position.Y < 1.1)
        h.Parent = model
        frames(90)
        count(7)
        assert(h.RootPart == root and math.abs(root.Position.Y - 3) < 0.001)
        root.Anchored = true
        frames(8)
        count(0)
        pre:Wait()
        root.Anchored = false
        count(0)
        frames(1)
        count(7)
        frames(110)
        count(7)
        assert(math.abs(root.Position.Y - 3) < 0.001)
    "#);
}

#[test]
fn humanoids_on_one_assembly_count_each_member_once_after_a_resize() {
    check(RunContext::Server, r#"
        local second = h:Clone()
        second.Name, second.Parent = "Second", model
        local function attach(name, visual)
            local extra = part(model, name, Vector3.one, root.Position, false)
            if visual then extra.CanTouch, extra.CanQuery, extra.Massless = false, false, true end
            local weld = Instance.new("WeldConstraint")
            weld.Part0, weld.Part1, weld.Parent = root, extra, root
            return extra
        end
        local extra = attach("Payload", false)
        frames(85)
        assert(workspace:GetNumAwakeParts() == 8)
        local first, other = attach("VisualA", true), attach("VisualB", true)
        frames(85)
        assert(workspace:GetNumAwakeParts() == 10, "a supported rig lost a welded visual member")
        local pre = game:GetService("RunService").PreSimulation
        pre:Wait()
        root.Anchored = true
        assert(workspace:GetNumAwakeParts() == 0, "anchoring must remove the published contribution immediately")
        post:Wait()
        assert(workspace:GetNumAwakeParts() == 0)
        pre:Wait()
        root.Anchored = false
        assert(workspace:GetNumAwakeParts() == 0)
        post:Wait()
        assert(workspace:GetNumAwakeParts() == 10, "unanchoring must publish all members on the next physics step")
        root.AssemblyLinearVelocity = Vector3.new(4, 0, 0)
        frames(1)
        assert(workspace:GetNumAwakeParts() == 10, "wake counted a visual member twice or omitted it")
        h:Destroy()
        assert(workspace:GetNumAwakeParts() == 10, "the second Humanoid still owns this assembly")
        extra:Destroy()
        first:Destroy()
        frames(85)
        assert(workspace:GetNumAwakeParts() == 8)
        other:Destroy()
        frames(85)
        assert(workspace:GetNumAwakeParts() == 7)
        assert(second.FloorMaterial == Enum.Material.Concrete)
    "#);
}

#[test]
fn humanoids_keep_ground_traction_when_one_walks_into_the_other() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        floor.Position += Vector3.new(0, 32, 0)
        model:PivotTo(model:GetPivot() + Vector3.new(0, 32, 0))
        local target = model:Clone()
        target.Name = "Target"
        target:PivotTo(model:GetPivot() + Vector3.new(7, 0, 0))
        target.Parent = workspace
        frames(35)
        local fell = false
        h.StateChanged:Connect(function(_, state)
            if state == Enum.HumanoidStateType.Freefall then fell = true end
        end)
        h:Move(Vector3.xAxis)
        frames(57)
        local a, b = root.AssemblyLinearVelocity.X, target.HumanoidRootPart.AssemblyLinearVelocity.X
        assert(not fell and h.FloorMaterial == Enum.Material.Concrete, "lost support during side contact")
        -- Both walking/other captures gave 8.00 and 7.99 studs/s at PH92.
        assert(a > 7 and a < 9 and b > 7 and b < 9, string.format("walker %.4f, target %.4f", a, b))
    "#));
}

#[test]
fn humanoid_brakes_against_a_sensed_floor_while_its_suspension_is_unloaded() {
    check(RunContext::Server, r#"
        local pre = game:GetService("RunService").PreSimulation
        pre:Wait()
        root.AssemblyLinearVelocity = Vector3.new(46, 15, 0)
        post:Wait()
        local v = root.AssemblyLinearVelocity
        assert(h.FloorMaterial == Enum.Material.Concrete and h:GetState() == Enum.HumanoidStateType.Running)
        -- external-forces/velocity-idle: four ground-braking ticks and ordinary vertical gravity.
        assert(math.abs(v.X - 29.83614) < 0.001 and math.abs(v.Y - 11.73) < 0.001, tostring(v))
        pre:Wait()
        floor:Destroy()
        post:Wait()
        assert(h.FloorMaterial == Enum.Material.Air and h:GetState() == Enum.HumanoidStateType.Running)
        assert(math.abs(v.X - root.AssemblyLinearVelocity.X - 143/60) < 0.001, tostring(root.AssemblyLinearVelocity))
    "#);
}

#[test]
fn humanoid_oblique_walk_keeps_the_wall_friction_and_contact_turn() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        local smoothRig = model:Clone()
        smoothRig:PivotTo(model:GetPivot() + Vector3.new(0, 0, 40))
        smoothRig.Parent = workspace
        local function wall(z)
            local w = part(workspace, "Wall", Vector3.new(1,8,36), Vector3.new(5,4,z), true)
            w.Anchored, w.Material = true, Enum.Material.Concrete
            return w
        end
        wall(0)
        local smooth = wall(40)
        local p = smooth.CurrentPhysicalProperties
        smooth.CustomPhysicalProperties = PhysicalProperties.new(p.Density, 0, p.Elasticity, 100, p.ElasticityWeight)
        frames(35)
        local direction = Vector3.new(1,0,-0.5)
        h:Move(direction)
        smoothRig.Humanoid:Move(direction)
        frames(57)
        local dryZ, smoothZ = root.AssemblyLinearVelocity.Z, smoothRig.HumanoidRootPart.AssemblyLinearVelocity.Z
        -- Four wall-oblique takes: at PH92 rotating dry rigs slid at −2.36 to
        -- −2.66 studs/s. Smooth rigs slid at −7.113. Both faced into the wall.
        assert(dryZ < 0 and dryZ > smoothZ + 3, string.format("dry %.5f, smooth %.5f", dryZ, smoothZ))
        assert(math.abs(smoothZ + 7.113) < 0.1, tostring(smoothZ))
        for _, r in {{root, smoothRig.HumanoidRootPart}} do
            assert(r.CFrame.LookVector.X > 0.98, tostring(r.CFrame.LookVector))
        end
    "#));
}

#[test]
fn humanoid_blends_ramp_normals_along_the_roots_fore_aft_axis() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        floor.Size, floor.Position = Vector3.new(32, 1, 24), Vector3.new(-16, -0.5, 0)
        local ramp = part(workspace, "Ramp", Vector3.new(32, 1, 24), Vector3.zero, true)
        local angle = math.rad(30)
        ramp.Anchored, ramp.Material = true, Enum.Material.Metal
        ramp.CFrame = CFrame.Angles(0, 0, angle) * CFrame.new(16, -0.5, 0)
        h.AutoRotate, h.WalkSpeed = false, 3.2
        local sideways = model:Clone()
        sideways:PivotTo(CFrame.new(-2.8, 3, 5))
        sideways.Parent = workspace
        local towardRamp = CFrame.Angles(0, -math.pi / 2, 0)
        local deep = model:Clone()
        local deepRoot = deep.HumanoidRootPart
        deepRoot.Size = Vector3.new(2, 2, 2)
        deep:PivotTo(CFrame.new(-2.8, 3, 0) * towardRamp)
        deep.Parent = workspace
        model:PivotTo(CFrame.new(-2.8, 3, -5) * towardRamp)
        frames(40)
        h:Move(Vector3.xAxis)
        sideways.Humanoid:Move(Vector3.xAxis)
        deep.Humanoid:Move(Vector3.xAxis)
        local previous, checked = root.Position.X, 0
        local previousDeep, checkedDeep = deepRoot.Position.X, false
        for _ = 1, 90 do
            post:Wait()
            if previousDeep > -1.32 and previousDeep < -1.15 then
                local normal = (4 * Vector3.yAxis + ramp.CFrame.UpVector).Unit
                assert(math.abs(deepRoot.AssemblyLinearVelocity.X - 3.2 * normal.Y) < 0.001)
                assert(math.abs(root.AssemblyLinearVelocity.X - 3.2) < 0.001)
                checkedDeep = true
            end
            previousDeep = deepRoot.Position.X
            local k = math.round((previous + 0.6) / 0.4) + 1
            if k >= 1 and k <= 4 and math.abs(previous - (-0.6 + (k - 1) * 0.4)) < 0.06 then
                local normal = ((5 - k) * Vector3.yAxis + k * ramp.CFrame.UpVector).Unit
                local vx = root.AssemblyLinearVelocity.X
                assert(math.abs(vx - 3.2 * normal.Y) < 0.001, string.format("at %.3f, k=%d vx=%.6f", previous, k, vx))
                if k == 1 then
                    assert(math.abs(sideways.HumanoidRootPart.AssemblyLinearVelocity.X - 3.2) < 0.001)
                    assert(root.Position.Y > 3.004 and root.Position.Y < 3.04, tostring(root.Position))
                    assert(math.abs(sideways.HumanoidRootPart.Position.Y - 3) < 0.001)
                    assert(h.FloorMaterial == Enum.Material.Concrete)
                end
                checked = bit32.bor(checked, bit32.lshift(1, k - 1))
            end
            previous = root.Position.X
        end
        assert(checked == 15 and checkedDeep, "missing a partial ramp crossing")
    "#));
}

#[test]
fn humanoid_keeps_the_approach_floor_at_the_foot_of_an_incline() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        floor.Size, floor.Position = Vector3.new(30, 1, 30), Vector3.new(-15, -0.5, 8)
        model:PivotTo(CFrame.new(-6, 3, 0))
        local shallow = model:Clone()
        shallow:PivotTo(CFrame.new(-6, 3, 16))
        shallow.Parent = workspace
        local function ramp(degrees, z)
            local p = part(workspace, "Ramp", Vector3.new(54, 1, 10), Vector3.zero, true)
            p.Anchored, p.Material = true, Enum.Material.Metal
            p.CFrame = CFrame.new(0, 0, z) * CFrame.Angles(0, 0, math.rad(degrees)) * CFrame.new(27, -0.5, 0)
        end
        ramp(75, 0)
        ramp(30, 16)
        h.MaxSlopeAngle, shallow.Humanoid.MaxSlopeAngle = 45, 30
        frames(35)
        h:Move(Vector3.xAxis)
        shallow.Humanoid:Move(Vector3.xAxis)
        local reachedRamp = false
        for _ = 1, 100 do
            post:Wait()
            local x, y = root.Position.X, root.Position.Y
            assert(y >= 2.98, string.format("root sank into approach at %.4f, %.4f", x, y))
            if not reachedRamp and x < -0.15 then assert(h.FloorMaterial == Enum.Material.Concrete) end
            if h.FloorMaterial == Enum.Material.Metal then reachedRamp = true end
        end
        assert(reachedRamp and root.Position.X < 2)
        assert(shallow.HumanoidRootPart.Position.X > 12 and shallow.Humanoid.FloorMaterial == Enum.Material.Metal)
    "#));
}

#[test]
fn humanoid_senses_the_catch_floor_without_standing_when_landed_is_disabled() {
    check(RunContext::Server, r#"
        h:SetStateEnabled(Enum.HumanoidStateType.Landed, false)
        floor.Position -= Vector3.new(0, 12, 0)
        local passed = false
        for _ = 1, 55 do
            post:Wait()
            if h:GetState() == Enum.HumanoidStateType.Freefall and h.FloorMaterial == Enum.Material.Concrete
                and root.Position.Y + 12 < 1.9 then passed = true end
        end
        assert(passed, "suspension caught the disabled landing")
    "#);
}

#[test]
fn humanoid_walks_away_from_a_truss_when_its_feet_reach_the_floor() {
    check(RunContext::Server, r#"
        local truss = Instance.new("TrussPart")
        truss.Anchored, truss.Size, truss.Position = true, Vector3.new(2, 20, 2), Vector3.new(0, 10, -5)
        truss.Parent = workspace
        h:Move(-Vector3.zAxis)
        for _ = 1, 120 do
            post:Wait()
            if h:GetState() == Enum.HumanoidStateType.Climbing and h.FloorMaterial == Enum.Material.Air
                and root.Position.Y >= 8 then break end
        end
        assert(h:GetState() == Enum.HumanoidStateType.Climbing and root.Position.Y >= 8)
        h:Move(Vector3.zAxis)
        local walkedOff = false
        for _ = 1, 80 do
            post:Wait()
            if h:GetState() == Enum.HumanoidStateType.Climbing and h.FloorMaterial == Enum.Material.Concrete
                and root.AssemblyLinearVelocity.Z > 6 then walkedOff = true end
            if walkedOff and h:GetState() == Enum.HumanoidStateType.Running and root.Position.Z > 0 then break end
        end
        assert(walkedOff, "no outward drive at the foot of the truss")
        assert(h:GetState() == Enum.HumanoidStateType.Running and root.Position.Z > 0)
        assert(math.abs(root.AssemblyLinearVelocity.Z - 16) < 0.01)
    "#);
}

#[test]
fn humanoid_senses_a_narrow_opening_at_the_measured_floor_relative_heights() {
    // All four climbing-slit-sweep layouts held the root 0.55 stud from the face.
    // Moving a slot by one centimetre or closing it changes the observed entry.
    for (root_y, hip, low, high, climbs) in [
        (2, 0.0, 1.15, 1.16, true), (2, 0.0, 1.16, 1.17, false), (2, 0.0, 3.01, 3.02, true),
        (2, 0.0, 3.01, 3.01, false), (2, 0.0, 3.01, 2.96, false), (2, 0.5, 3.46, 3.47, true),
        (2, 0.0, 3.46, 3.47, false), (3, 0.0, 3.1999985, 3.2000015, false),
    ] {
        let (engine, lua) = scene(RunContext::Server);
        run(&lua, &engine, &format!(r#"{RIG}
            frames(75)
            root.Size = Vector3.new(2, {root_y}, 1)
            h.AutoRotate, h.HipHeight, h.WalkSpeed = false, {hip}, 0
            frames(90)
            local function wall(name, low, high)
                local p = part(workspace, name, Vector3.new(1, high - low, 2), Vector3.new(0, (high + low) / 2, -1.55), true)
                p.Anchored = true
            end
            wall("Lower", 0.5, {low})
            wall("Upper", {high}, 6.1)
            shared.entered = false
            h.StateChanged:Connect(function(_, state) if state == Enum.HumanoidStateType.Climbing then shared.entered = true end end)
            h:Move(-Vector3.zAxis)
            local held = CFrame.new(0, root.Position.Y, 0)
            function shared.hold()
                root.CFrame, root.AssemblyLinearVelocity, root.AssemblyAngularVelocity = held, Vector3.zero, Vector3.zero
            end
        "#));
        // (the recording's root stays exactly there for all 4,202 frames. Standing free it would rise by a fifth of the wall top
        // under its front ray, so it is put back before every tick)
        for _ in 0..24 {
            run(&lua, &engine, "shared.hold()");
            crate::scheduler::step(&lua, &engine, Some(1.0 / 240.0)).unwrap();
        }
        run(&lua, &engine, &format!("assert(shared.entered == {climbs}, `{low} to {high}: {{shared.entered}}`)"));
    }
}

#[test]
fn humanoid_senses_trusses_and_rungs_at_distinct_ranges_along_its_look_vector() {
    check(RunContext::Server, r#"
        local truss = Instance.new("TrussPart")
        truss.Size, truss.Anchored, truss.Position = Vector3.new(2, 14, 2), true, Vector3.new(-6, 7, -1)
        truss.Parent = workspace
        for i = 0, 7 do
            local rung = part(workspace, "Rung", Vector3.new(4, 0.35, 0.6), Vector3.new(6, 0.2 + i * 2, -0.3), true)
            rung.Anchored = true
        end
        h.AutoRotate = false
        local function place(x, distance, yaw, move, climbing)
            local pose = CFrame.new(x, 3, distance) * CFrame.Angles(0, yaw, 0)
            model:PivotTo(pose * root.CFrame:ToObjectSpace(model:GetPivot()))
            root.AssemblyLinearVelocity, root.AssemblyAngularVelocity = Vector3.zero, Vector3.zero
            h:ChangeState(Enum.HumanoidStateType.Running)
            h:Move(move)
            frames(5)
            assert((h:GetState() == Enum.HumanoidStateType.Climbing) == climbing,
                string.format("at %.3f, yaw %.3f, state %s", distance, yaw, h:GetState().Name))
        end
        place(-6, 1.025, 0, Vector3.zero, true)
        place(-6, 1.05, 0, Vector3.zero, false)
        place(6, 0.675, 0, Vector3.zero, true)
        place(6, 0.70, 0, Vector3.zero, false)
        place(6, 0.675, math.pi, -Vector3.zAxis, false)
    "#);
}

#[test]
fn humanoid_climbing_motor_stalls_when_the_head_meets_a_ledge() {
    check(RunContext::Server, r#"
        local truss = Instance.new("TrussPart")
        truss.Size, truss.Anchored, truss.Position = Vector3.new(2, 20, 2), true, Vector3.new(0, 10, -5)
        truss.Parent = workspace
        local ledge = part(workspace, "Ledge", Vector3.new(8, 1, 8), Vector3.new(0, 8.5, -4), true)
        ledge.Anchored = true
        h:Move(-Vector3.zAxis)
        local free = false
        for _ = 1, 70 do
            post:Wait()
            if h:GetState() == Enum.HumanoidStateType.Climbing and root.AssemblyLinearVelocity.Y > 11 then free = true end
            if root.Position.Y > 5.95 then break end
        end
        assert(free and root.Position.Y > 5.95)
        frames(15)
        assert(h:GetState() == Enum.HumanoidStateType.Climbing)
        assert(math.abs(root.Position.Y - 6) < 0.06 and math.abs(root.AssemblyLinearVelocity.Y) < 2,
            string.format("at ledge: y=%.5f vy=%.5f", root.Position.Y, root.AssemblyLinearVelocity.Y))
        ledge:Destroy()
        frames(12)
        assert(root.AssemblyLinearVelocity.Y > 11 and root.Position.Y > 7.5)
    "#);
}

#[test]
fn humanoid_jumps_back_from_a_truss_on_either_face() {
    check(RunContext::Server, r#"
        local truss = Instance.new("TrussPart")
        truss.Anchored, truss.Size, truss.Position = true, Vector3.new(2, 32, 2), Vector3.new(0, 16, 0)
        truss.Parent = workspace
        local function jump(outward, direction, usePower, setting, gravity)
            workspace.Gravity = gravity
            h.UseJumpPower = usePower
            if usePower then h.JumpPower = setting else h.JumpHeight = setting end
            h:Move(Vector3.zero)
            h.Jump = false
            local start = outward * 2.8 + Vector3.new(0, 3, 0)
            model:PivotTo(CFrame.lookAt(start, start - outward))
            root.AssemblyLinearVelocity, root.AssemblyAngularVelocity = Vector3.zero, Vector3.zero
            frames(8)
            h:Move(-outward)
            frames(33)
            h:Move(-outward * direction)
            frames(7)
            assert(h:GetState() == Enum.HumanoidStateType.Climbing)
            h.Jump = true
            for _ = 1, 4 do
                local v = root.AssemblyLinearVelocity
                local back = -root.CFrame.LookVector
                local axis = (Vector3.yAxis + Vector3.new(back.X, 0, back.Z).Unit).Unit
                local speed = if usePower then setting * 1.06 else math.sqrt(2 * gravity * setting)
                local dt = post:Wait()
                if h:GetState() == Enum.HumanoidStateType.Jumping then
                    local want = v + axis * (speed + gravity / 240 - v:Dot(axis)) - Vector3.yAxis * gravity * dt
                    local actual = root.AssemblyLinearVelocity
                    assert((actual - want).Magnitude < 0.003, tostring(actual) .. " expected " .. tostring(want))
                    return
                end
            end
            error("truss jump did not enter Jumping")
        end
        jump(Vector3.zAxis, 1, true, 50, 196.2)
        jump(Vector3.xAxis, -1, false, 3, 98.1)
    "#);
}

#[test]
fn humanoid_samples_its_drive_before_receiving_a_scripted_impulse() {
    check(RunContext::Server, r#"
        local function walker(z)
            local rig = model:Clone()
            rig:PivotTo(model:GetPivot() + Vector3.new(0, 0, z))
            rig.Parent = workspace
            rig.Humanoid.AutoRotate = false
            rig.Humanoid:Move(Vector3.xAxis)
            return rig.HumanoidRootPart
        end
        local running, sideways = walker(8), walker(16)
        frames(30)
        local function near(actual, expected)
            assert((actual - expected).Magnitude < 0.002, tostring(actual) .. " expected " .. tostring(expected))
        end
        local pre = game:GetService("RunService").PreSimulation
        pre:Wait()
        local forward = Vector3.new(46, 15, 0)
        root:ApplyImpulse(forward * root.AssemblyMass)
        running:ApplyImpulse(forward * running.AssemblyMass)
        sideways:ApplyImpulse(Vector3.new(0, 0, 32) * sideways.AssemblyMass)
        near(root.AssemblyLinearVelocity, Vector3.zero)
        near(running.AssemblyLinearVelocity, 16 * Vector3.xAxis)
        near(sideways.AssemblyLinearVelocity, 16 * Vector3.xAxis)
        post:Wait()
        near(root.AssemblyLinearVelocity, Vector3.new(37.918068, 13.364999, 0))
        near(running.AssemblyLinearVelocity, Vector3.new(53.918068, 13.364999, 0))
        near(sideways.AssemblyLinearVelocity, Vector3.new(16, 0, 23.918068))

        h.WalkSpeed = 5
        h:Move(Vector3.xAxis)
        frames(45)
        pre:Wait()
        root.AssemblyLinearVelocity = Vector3.new(3.9774437, 0, 0)
        root:ApplyImpulse(Vector3.xAxis * (3 * root.AssemblyMass))
        post:Wait()
        -- impulse-transfer/ramp-along: the first two drive observations evolve
        -- without the kick. Its residual after the two remaining ticks is 0.421875.
        near(root.AssemblyLinearVelocity, Vector3.new(4.9797783 + 0.421875, 0, 0))
    "#);
}

#[test]
fn humanoid_transfers_a_tenth_of_its_planar_impulse_to_a_free_floor() {
    check(RunContext::Server, r#"
        local pre = game:GetService("RunService").PreSimulation
        workspace.Gravity = 0
        floor.Size = Vector3.new(12, 1, 12)
        floor.CustomPhysicalProperties = PhysicalProperties.new(root.AssemblyMass / 144, 0.7, 0, 0.3, 1)
        floor.Anchored = false
        frames(4)
        pre:Wait()
        local riderMass, plateMass = root.AssemblyMass, floor.AssemblyMass
        root:ApplyImpulse(Vector3.xAxis * (10 * riderMass))
        frames(1)
        local function reaction()
            local transmitted = (10 - root.AssemblyLinearVelocity.X) * riderMass * 0.1
            assert(math.abs(floor.AssemblyLinearVelocity.X * plateMass - transmitted) < 0.001)
        end
        reaction()
        assert(math.abs(root.AssemblyLinearVelocity.X - 0.837989) < 0.003, tostring(root.AssemblyLinearVelocity))
        for _ = 1, 4 do
            local v = root.AssemblyLinearVelocity.X
            local centre = floor.AssemblyCenterOfMass
            local normal = floor.CFrame.UpVector
            local top = floor.Position + normal * (floor.Size.Y * 0.5)
            local point = root.Position - Vector3.yAxis * ((root.Position - top):Dot(normal) / normal.Y)
            local target = (floor.AssemblyLinearVelocity + floor.AssemblyAngularVelocity:Cross(point - centre)).X
            for _ = 1, 4 do v += math.clamp(0.625 * (target - v), -4.040966, 4.040966) end
            frames(1)
            reaction()
            assert(math.abs(root.AssemblyLinearVelocity.X - v) < 0.001, tostring(root.AssemblyLinearVelocity))
        end
    "#);
}

#[test]
fn humanoid_floor_sensor_skips_a_touch_only_floor() {
    check(RunContext::Server, r#"
        local connection = floor.Touched:Connect(function() end)
        frames(4)
        assert(h.FloorMaterial == Enum.Material.Concrete)
        local pre = game:GetService("RunService").PreSimulation
        pre:Wait()
        floor.CanCollide = false
        frames(3)
        assert(h.FloorMaterial == Enum.Material.Air, "touch-only floor supplied support")
        floor.CanCollide = true
        frames(24)
        assert(h.FloorMaterial == Enum.Material.Concrete, "collidable floor failed to regain support")
        connection:Disconnect()
    "#);
}

#[test]
fn humanoid_floor_sensor_uses_the_current_collision_group_matrix() {
    check(RunContext::Server, r#"
        local physics = game:GetService("PhysicsService")
        physics:RegisterCollisionGroup("Rider")
        physics:RegisterCollisionGroup("Deck")
        root.CollisionGroup, floor.CollisionGroup = "Rider", "Deck"
        frames(4)
        local pre = game:GetService("RunService").PreSimulation
        pre:Wait()
        physics:CollisionGroupSetCollidable("Rider", "Deck", false)
        post:Wait()
        assert(h.FloorMaterial == Enum.Material.Air)
        pre:Wait()
        physics:CollisionGroupSetCollidable("Rider", "Deck", true)
        post:Wait()
        assert(h.FloorMaterial == Enum.Material.Concrete)
    "#);
}

#[test]
fn humanoid_waking_one_rig_leaves_sleeping_controllers_out_of_the_motor_batch() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        model.Name = "Original"
        for i = 1, 8 do
            local copy = model:Clone()
            copy.Name = "Sleeper"
            copy:PivotTo(model:GetPivot() + Vector3.new(0, 0, i * 5))
            copy.Parent = workspace
        end
        frames(85)
        assert(workspace:GetNumAwakeParts() == 63)
    "#));
    let control = engine.state.borrow().humanoids.control.clone().unwrap();
    {
        let controls = control.borrow();
        assert_eq!(controls.rigs.len(), 9);
        assert!(!controls.activity.active());
    }
    run(&lua, &engine, r#"
        local h = workspace.Original.Humanoid
        h.AutoRotate = false
        h:Move(Vector3.xAxis)
        local post = game:GetService("RunService").PostSimulation
        for _ = 1, 8 do post:Wait() end
        assert(workspace.Original.HumanoidRootPart.AssemblyLinearVelocity.X == 16)
        assert(workspace:GetNumAwakeParts() == 63)
    "#);
    let state = engine.state.borrow();
    let original = state.dom.find_child(engine.world().workspace, b"Original").unwrap();
    let h = state.dom.find_child(original, b"Humanoid").unwrap();
    assert_eq!(control.borrow().activity.awake, [h]);
}

#[test]
fn humanoid_steady_walk_verifies_full_body_states_and_falls_back_at_an_edge() {
    let (engine, lua) = scene(RunContext::Server);
    let control = engine.state.borrow().humanoids.control.clone().unwrap();
    control.borrow_mut().steady.verify();
    // At density one the floor row cancels one gravity tick exactly in float32.
    // With other masses its accumulated impulse can leave a nonzero vertical speed.
    run(&lua, &engine, &format!(r#"{RIG}
        for _, limb in model:GetChildren() do
            if limb:IsA("BasePart") then limb.CustomPhysicalProperties = PhysicalProperties.new(1, 0.3, 0, 1, 1) end
        end
        frames(75)
    "#));
    let at_rest = control.borrow().steady.verified_frames;
    run(&lua, &engine, r#"
        local h = workspace.Model.Humanoid
        h.AutoRotate = false
        h:Move(Vector3.xAxis)
        local post = game:GetService("RunService").PostSimulation
        for _ = 1, 50 do post:Wait() end
        assert(workspace.Model.HumanoidRootPart.AssemblyLinearVelocity.X == 16)
    "#);
    {
        let c = control.borrow();
        let state = engine.state.borrow();
        let scene = state.physics.as_ref().unwrap();
        let r = c.rigs.iter().find(|r| r.drive.walk.direction == glam::Vec3::X).unwrap();
        let i = scene.bodies.find(r.drive.root).unwrap();
        let b = &scene.bodies;
        assert!(c.steady.verified_frames > at_rest,
            "no moving frame verified: riders={} awake={} pairs={} frame={} input={} state={} pos={} v={} spin={} support={:?} floorv={} refresh={} reframed={} dirty={} sleep_changed={} at_rest={}",
            c.steady.riders.len(), b.awake.len(), scene.broad.pairs.len(), state.sched.frame, r.input_frame, r.drive.state,
            b.pos[i], b.velocity.linear[i], b.velocity.spin[i], r.support_speed, r.floor_velocity, b.meta[i].refresh,
            scene.reframed.len(), scene.dirty, scene.sleep_changed, at_rest);
    }
    run(&lua, &engine, r#"
        local root, h = workspace.Model.HumanoidRootPart, workspace.Model.Humanoid
        local floor = workspace.Floor
        floor.Size, floor.Position = Vector3.new(10,1,16), Vector3.new(root.Position.X, -0.5, 0)
        local post = game:GetService("RunService").PostSimulation
        for _ = 1, 38 do post:Wait() end
        assert(h:GetState() == Enum.HumanoidStateType.Freefall and root.AssemblyLinearVelocity.Y < -1)
    "#);
}

#[test]
fn humanoid_optional_rows_and_steady_motion_match_the_ordinary_solver() {
    let runs = [scene(RunContext::Server), scene(RunContext::Server)];
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().steady.use_ordinary_solver(i == 0);
        run(lua, engine, &format!(r#"{RIG}
            h.AutoRotate = false
            frames(75)
            local f = 0
            game:GetService("RunService").PreSimulation:Connect(function()
                f += 1
                if f == 1 then h:Move(Vector3.xAxis) end
                if f == 30 then h.AutoRotate = true end
                if f == 44 then h:Move(-Vector3.xAxis) end
                if f == 62 then
                    local moving = part(workspace, "Crossing", Vector3.new(2, 2, 2), root.Position + Vector3.new(0,0,3), true)
                    moving.AssemblyLinearVelocity = Vector3.new(0, 0, -32)
                end
                if f == 82 then h:Move(Vector3.zero) h.Jump = true end
                if f == 128 then floor.Position += Vector3.new(0, 0.1, 0) end
            end)
        "#));
    }
    for frame in 1..=140 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let a = runs[0].0.state.borrow();
        let b = runs[1].0.state.borrow();
        let (a, b) = (a.physics.as_ref().unwrap(), b.physics.as_ref().unwrap());
        assert_eq!(a.bodies.pos.len(), b.bodies.pos.len());
        for i in 0..a.bodies.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(&a.bodies, i).bits(), BodyState::read(&b.bodies, i).bits(), "frame {frame}, body {i}");
            assert_eq!(a.sleep.sleeping(i), b.sleep.sleeping(i), "sleep, frame {frame}, body {i}");
        }
    }
}

pub(super) fn walking_scene(context: RunContext) -> (Rc<Engine>, mlua::Lua) {
    let engine = Engine::new(Options {
        physics: true, mode: "play".into(), run_context: context, local_player: false,
        ..Options::default()
    }).unwrap();
    let lua = mlua::Lua::new();
    lua::start(&lua, &engine).unwrap();
    (engine, lua)
}

#[test]
fn walking_batch_matches_ordinary_turns_and_returns_to_contacts() {
    let runs = [walking_scene(RunContext::Server), walking_scene(RunContext::Server)];
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(512, 1, 512)
            local rigs = {{model}}
            for i = 1, 5 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new(i * 0.125, 3.05, i * 6))
                copy.Parent = workspace
                table.insert(rigs, copy)
            end
            for _, rig in rigs do rig.Humanoid:Move(Vector3.xAxis) end
            local f = 0
            game:GetService("RunService").PreSimulation:Connect(function()
                f += 1
                if f == 110 then
                    for _, rig in rigs do rig.Humanoid:Move(Vector3.new(-1, 0, 0.25)) end
                elseif f == 145 then
                    root.Transparency = 0.25
                    model.Head.CustomPhysicalProperties = PhysicalProperties.new(2, 0.3, 0)
                elseif f == 157 then
                    local block = part(workspace, "Block", Vector3.new(1, 4, 3), root.Position - Vector3.xAxis * 3, true)
                    block.Anchored = true
                elseif f == 185 then
                    floor.Position -= Vector3.yAxis * 5
                end
            end)
        "#));
    }
    for frame in 1..=195 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let a = runs[0].0.state.borrow();
        let b = runs[1].0.state.borrow();
        let (left, right) = (a.physics.as_ref().unwrap(), b.physics.as_ref().unwrap());
        assert_eq!(left.bodies.pos.len(), right.bodies.pos.len());
        for i in 0..left.bodies.pos.len() {
            use super::steady::BodyState;
            let actual = BodyState::read(&right.bodies, i);
            assert_eq!(BodyState::read(&left.bodies, i).bits(), actual.bits(), "frame {frame}, body {i}");
            assert_eq!(left.bodies.meta[i].support, right.bodies.meta[i].support, "support at {frame}");
            assert_eq!(left.sleep.sleeping(i), right.sleep.sleeping(i));
        }
        let left = a.humanoids.control.as_ref().unwrap().borrow();
        let right = b.humanoids.control.as_ref().unwrap().borrow();
        for (l, r) in left.rigs.iter().zip(&right.rigs) {
            assert_eq!((l.floor, l.floor_part, l.support_speed, l.feedback.ground), (r.floor, r.floor_part, r.support_speed, r.feedback.ground));
        }
        if frame == 105 {
            assert_eq!(left.walkers.frames, 0);
            assert!(right.walkers.frames > 80, "only {} independent frames", right.walkers.frames);
        }
    }
}

#[test]
fn walking_batch_leaves_riders_walking_straight_ahead_to_the_steady_advance() {
    // A lone rig settles, then walks the way it faces, so the ordinary step takes the steady advance after each frame's first tick
    // (every awake rig must be steady for it), which keeps its first tick's floor sample: the rig's recorded floor and feedback
    // must match it, not only the bodies.
    let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(1024, 1, 1024)
            local rigs = {{model}}
            local f = 0
            game:GetService("RunService").PreSimulation:Connect(function()
                f += 1
                if f == 35 then for _, rig in rigs do rig.Humanoid:Move(-Vector3.zAxis) end end
                -- the stationary floor starts to spin under the rig: its relative velocity reads the recorded floor offset
                if f == 90 then
                    floor.AssemblyAngularVelocity = Vector3.new(0, 0.3, 0)
                    local v = model.Humanoid:GetRelativeVelocityAtFloor()
                    workspace:SetAttribute("Relative", v.X)
                end
            end)
        "#));
    }
    for frame in 1..=600 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
        let [ordinary, walker] = states.each_ref().map(|s| &s.physics.as_ref().unwrap().bodies);
        for i in 0..ordinary.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(ordinary, i).bits(), BodyState::read(walker, i).bits(), "frame {frame}, body {i}");
        }
        let [a, c] = states.each_ref().map(|s| s.humanoids.control.as_ref().unwrap().borrow());
        for (l, r) in a.rigs.iter().zip(&c.rigs) {
            let seen = |r: &super::Rig| [r.floor_offset.x, r.floor_offset.y, r.floor_offset.z, r.relative.x, r.relative.y, r.relative.z,
                r.feedback.speed, r.feedback.spin, r.support_speed.unwrap_or(0.0)].map(f32::to_bits);
            assert_eq!(seen(l), seen(r), "frame {frame}");
        }
    }
    let relative = runs.each_ref().map(|(engine, _)| {
        let state = engine.state.borrow();
        format!("{:?}", state.dom.at(engine.world().workspace).attribute(b"Relative").expect("the script read the relative velocity"))
    });
    assert_eq!(relative[0], relative[1], "relative velocity at the floor");
}

#[test]
fn walking_batch_takes_whole_frames_of_rigs_that_spawned_turned() {
    // The first rig keeps the world's axes, every other one spawns at its own angle.
    let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(1024, 1, 1024)
            local rigs = {{model}}
            for i = 1, 10 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new((i % 4) * 14 + i * 0.125, 3.05, math.floor(i / 4) * 14) * CFrame.Angles(0, i * 0.61, 0))
                copy.Parent = workspace
                table.insert(rigs, copy)
            end
            for _, rig in rigs do rig.Humanoid:Move(Vector3.xAxis) end
            local f = 0
            game:GetService("RunService").PreSimulation:Connect(function()
                f += 1
                if f == 90 then for _, rig in rigs do rig.Humanoid:Move(Vector3.new(0.3, 0, 1)) end end
            end)
        "#));
    }
    for frame in 1..=160 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
        let [ordinary, walker] = states.each_ref().map(|s| &s.physics.as_ref().unwrap().bodies);
        for i in 0..ordinary.pos.len() {
            use super::steady::BodyState;
            let bits = BodyState::read(ordinary, i).bits();
            assert_eq!(bits, BodyState::read(walker, i).bits(), "frame {frame}, body {i}");
        }
        if frame == 160 {
            let frames = states.each_ref().map(|s| s.humanoids.control.as_ref().unwrap().borrow().walkers.frames);
            assert_eq!(frames[0], 0);
            assert!(frames[1] > 140, "{frames:?} whole frames");
        }
    }
}

#[test]
fn walking_batch_holds_each_walker_beside_a_ball_a_hinge_a_listener_and_a_jumper() {
    // Each of these (and a row of idle rigs) stops the whole-frame step for everyone. Walkers it does not reach keep their own frame path.
    let extras = [
        r#"part(workspace, "Ball", Vector3.one * 2, Vector3.new(0, 1, 60), true).Shape = Enum.PartType.Ball
           workspace.Ball.AssemblyLinearVelocity = Vector3.new(6, 0, 0)"#,
        r#"local post = part(workspace, "Post", Vector3.new(1, 10, 1), Vector3.new(0, 5, 60), false)
           local door = part(workspace, "Door", Vector3.new(4, 8, 0.4), Vector3.new(3, 5, 60), false)
           post.Anchored = true
           local a, b = Instance.new("Attachment", post), Instance.new("Attachment", door)
           a.Position, b.Position = Vector3.new(0.6, 0, 0), Vector3.new(-2.4, 0, 0)
           a.Axis, b.Axis = Vector3.yAxis, Vector3.yAxis
           local hinge = Instance.new("HingeConstraint")
           hinge.Attachment0, hinge.Attachment1, hinge.Parent = a, b, post
           door.AssemblyAngularVelocity = Vector3.new(0, 2, 0)"#,
        r#"local trigger = part(workspace, "Trigger", Vector3.one * 4, Vector3.new(0, 4, 60), false)
           trigger.Anchored, trigger.CanCollide = true, false
           trigger.Touched:Connect(function(hit) print("touch", hit.Name) end)"#,
        r#"game:GetService("RunService").PreSimulation:Connect(function()
               local n = (_G.n or 0) + 1 _G.n = n
               if n % 30 == 0 then rigs[1].Humanoid.Jump = true end
           end)"#,
        r#"for k = 1, 6 do
               local idle = model:Clone()
               idle:PivotTo(CFrame.new(k * 14, 3.05, 40))
               idle.Parent = workspace
               idle.Humanoid:Move(Vector3.zero)
           end"#,
    ];
    for (k, extra) in extras.into_iter().enumerate() {
        let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
        for (i, (engine, lua)) in runs.iter().enumerate() {
            engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
            run(lua, engine, &format!(r#"{RIG}
                floor.Size = Vector3.new(1024, 1, 1024)
                rigs = {{model}}
                for i = 1, 7 do
                    local copy = model:Clone()
                    copy:PivotTo(CFrame.new((i % 4) * 14, 3.05, math.floor(i / 4) * 14))
                    copy.Parent = workspace
                    table.insert(rigs, copy)
                end
                for _, rig in rigs do rig.Humanoid:Move(Vector3.xAxis) end
                {extra}
            "#));
        }
        for frame in 1..=120 {
            for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
            let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
            let [ordinary, each] = states.each_ref().map(|s| &s.physics.as_ref().unwrap().bodies);
            for i in 0..ordinary.pos.len() {
                use super::steady::BodyState;
                assert_eq!(BodyState::read(ordinary, i).bits(), BodyState::read(each, i).bits(), "scene {k}, frame {frame}, body {i}");
            }
        }
        let ticks = runs.each_ref().map(|(engine, _)| engine.state.borrow().humanoids.control.as_ref().unwrap().borrow().walkers.full_ticks);
        assert_eq!(ticks[0], 0);
        assert!(ticks[1] > 7 * 4 * 90, "scene {k}: only {} walker ticks on the frame path", ticks[1]);
    }
}

#[test]
fn walking_batch_lets_rigs_of_a_group_that_passes_through_itself_walk_close() {
    // 2.5 studs apart: near enough for the sensors, and one rig turns into the others. The second crowd collides with itself.
    for collide in [false, true] {
        let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
        for (i, (engine, lua)) in runs.iter().enumerate() {
            engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
            run(lua, engine, &format!(r#"{RIG}
                floor.Size = Vector3.new(1024, 1, 1024)
                local groups = game:GetService("PhysicsService")
                groups:RegisterCollisionGroup("Crowd")
                groups:CollisionGroupSetCollidable("Crowd", "Crowd", {collide})
                local rigs = {{model}}
                for i = 1, 8 do
                    local copy = model:Clone()
                    copy:PivotTo(CFrame.new((i % 3) * 2.5, 3.05, math.floor(i / 3) * 2.5))
                    copy.Parent = workspace
                    table.insert(rigs, copy)
                end
                for _, rig in rigs do
                    for _, p in rig:GetDescendants() do if p:IsA("BasePart") then p.CollisionGroup = "Crowd" end end
                    rig.Humanoid:Move(Vector3.xAxis)
                end
                local f = 0
                game:GetService("RunService").PreSimulation:Connect(function()
                    f += 1
                    if f == 50 then rigs[1].Humanoid:Move(Vector3.zAxis) end
                end)
            "#));
        }
        for frame in 1..=110 {
            for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
            let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
            let [ordinary, near] = states.each_ref().map(|s| &s.physics.as_ref().unwrap().bodies);
            for i in 0..ordinary.pos.len() {
                use super::steady::BodyState;
                assert_eq!(BodyState::read(ordinary, i).bits(), BodyState::read(near, i).bits(), "collide {collide}, frame {frame}, body {i}");
            }
        }
        let frames = runs.each_ref().map(|(engine, _)| engine.state.borrow().humanoids.control.as_ref().unwrap().borrow().walkers.frames);
        assert_eq!(frames[0], 0);
        assert!(if collide { frames[1] == 0 } else { frames[1] > 90 }, "collide {collide}: {} whole frames", frames[1]);
    }
}

#[test]
fn walking_batch_keeps_animated_rigs_on_the_frame_path() {
    // Every limb swings each frame (Motor6D.Transform), one rig is moved by script once, and one swing grows wide.
    let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(1024, 1, 1024)
            local rigs = {{model}}
            for i = 1, 9 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new((i % 4) * 14, 3.05, math.floor(i / 4) * 14) * CFrame.Angles(0, i, 0))
                copy.Parent = workspace
                table.insert(rigs, copy)
            end
            local motors = {{}}
            for _, rig in rigs do
                rig.Humanoid:Move(Vector3.xAxis)
                for _, m in rig:GetDescendants() do if m:IsA("Motor6D") and m.Name ~= "RootJoint" then table.insert(motors, m) end end
            end
            local f = 0
            game:GetService("RunService").PreSimulation:Connect(function()
                f += 1
                for k, m in motors do m.Transform = CFrame.Angles(0, 0, (if f > 80 and k == 1 then 1.4 else 0.5) * math.sin(f / 10 + k)) end
                if f == 40 then rigs[3]:PivotTo(rigs[3]:GetPivot() + Vector3.new(0, 0, 3)) end
            end)
        "#));
    }
    for frame in 1..=120 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
        let [ordinary, posed] = states.each_ref().map(|s| &s.physics.as_ref().unwrap().bodies);
        for i in 0..ordinary.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(ordinary, i).bits(), BodyState::read(posed, i).bits(), "frame {frame}, body {i}");
        }
    }
    let ticks = runs.each_ref().map(|(engine, _)| engine.state.borrow().humanoids.control.as_ref().unwrap().borrow().walkers.full_ticks);
    assert_eq!(ticks[0], 0);
    assert!(ticks[1] > 10 * 4 * 90, "only {} walker ticks on the frame path", ticks[1]);
}

#[test]
fn walking_batch_keeps_walkers_on_the_frame_path_while_others_fall_asleep_and_wake() {
    // Rigs stop long enough to fall asleep and start again, each at its own time, beside rigs that keep walking.
    let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(1024, 1, 1024)
            local rigs = {{model}}
            for i = 1, 9 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new((i % 4) * 14, 3.05, math.floor(i / 4) * 14))
                copy.Parent = workspace
                table.insert(rigs, copy)
            end
            for _, rig in rigs do rig.Humanoid:Move(Vector3.xAxis) end
            local f = 0
            game:GetService("RunService").PreSimulation:Connect(function()
                f += 1
                for k, rig in rigs do
                    if k % 2 == 0 then
                        local at = (f + k * 23) % 400
                        if at == 0 then rig.Humanoid:Move(Vector3.zero) elseif at == 300 then rig.Humanoid:Move(Vector3.xAxis) end
                    end
                end
            end)
        "#));
    }
    let (mut was, mut turns) = (Vec::new(), 0);
    for frame in 1..=700 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
        let scenes = states.each_ref().map(|s| s.physics.as_ref().unwrap());
        for i in 0..scenes[0].bodies.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(&scenes[0].bodies, i).bits(), BodyState::read(&scenes[1].bodies, i).bits(), "frame {frame}, body {i}");
            assert_eq!(scenes[0].sleep.sleeping(i), scenes[1].sleep.sleeping(i), "sleep, frame {frame}, body {i}");
        }
        let now: Vec<bool> = (0..scenes[1].bodies.pos.len()).map(|i| scenes[1].sleep.sleeping(i)).collect();
        turns += now.iter().zip(&was).filter(|(a, b)| a != b).count();
        was = now;
    }
    assert!(turns >= 8, "the stopped rigs fell asleep or woke only {turns} times");
    let ticks = runs.each_ref().map(|(engine, _)| engine.state.borrow().humanoids.control.as_ref().unwrap().borrow().walkers.full_ticks);
    assert_eq!(ticks[0], 0);
    assert!(ticks[1] > 5 * 4 * 500, "only {} walker ticks on the frame path", ticks[1]);
}

#[test]
fn walking_batch_walks_on_floors_turned_about_the_vertical() {
    // Two floors at different turns, and rigs that walk off the first onto the second.
    for turn in [37.0f32, 90.0] {
        let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
        for (i, (engine, lua)) in runs.iter().enumerate() {
            engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
            run(lua, engine, &format!(r#"{RIG}
                floor.Size = Vector3.new(200, 1, 200)
                floor.CFrame = CFrame.new(0, -0.5, 0) * CFrame.Angles(0, math.rad({turn}), 0)
                local second = floor:Clone()
                second.CFrame = CFrame.new(190, -0.5, 0) * CFrame.Angles(0, math.rad({turn} * 0.5), 0)
                second.Parent = workspace
                local rigs = {{model}}
                for i = 1, 7 do
                    local copy = model:Clone()
                    copy:PivotTo(CFrame.new((i % 3) * 8 - 8 + (if i >= 4 then 66 else 0), 3.05, math.floor(i / 3) * 8 - 8))
                    copy.Parent = workspace
                    table.insert(rigs, copy)
                end
                for _, rig in rigs do rig.Humanoid:Move(Vector3.new(1, 0, 0.1)) end
            "#));
        }
        for frame in 1..=240 {
            for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
            let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
            let [ordinary, turned] = states.each_ref().map(|s| &s.physics.as_ref().unwrap().bodies);
            for i in 0..ordinary.pos.len() {
                use super::steady::BodyState;
                assert_eq!(BodyState::read(ordinary, i).bits(), BodyState::read(turned, i).bits(), "turn {turn}, frame {frame}, body {i}");
            }
        }
        let ticks = runs.each_ref().map(|(engine, _)| engine.state.borrow().humanoids.control.as_ref().unwrap().borrow().walkers.full_ticks);
        assert_eq!(ticks[0], 0);
        assert!(ticks[1] > 8 * 4 * 100, "turn {turn}: only {} walker ticks on the frame path", ticks[1]);
    }
}

#[test]
fn walking_batch_keeps_walkers_on_the_frame_path_beside_parts_a_script_moves() {
    // A part spinning far away, a door that a script slides through the crowd, and a loose crate it teleports.
    let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(1024, 1, 1024)
            local rigs = {{model}}
            for i = 1, 11 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new((i % 4) * 14, 3.05, math.floor(i / 4) * 14))
                copy.Parent = workspace
                table.insert(rigs, copy)
            end
            for _, rig in rigs do rig.Humanoid:Move(Vector3.xAxis) end
            local fan = part(workspace, "Fan", Vector3.new(8, 1, 1), Vector3.new(0, 20, -80), true)
            local door = part(workspace, "Door", Vector3.new(1, 6, 4), Vector3.new(30, 3, -20), true)
            local crate = part(workspace, "Crate", Vector3.new(2, 2, 2), Vector3.new(-60, 1, -60), true)
            fan.Anchored, door.Anchored = true, true
            local f = 0
            game:GetService("RunService").PreSimulation:Connect(function()
                f += 1
                fan.CFrame = CFrame.new(0, 20, -80) * CFrame.Angles(0, f * 0.1, 0)
                door.CFrame = CFrame.new(30, 3, -20 + f * 0.5)
                if f % 40 == 0 then crate.CFrame = CFrame.new(-60, 1, -60 + f * 0.1) end
            end)
        "#));
    }
    for frame in 1..=150 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
        let [ordinary, placed] = states.each_ref().map(|s| &s.physics.as_ref().unwrap().bodies);
        for i in 0..ordinary.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(ordinary, i).bits(), BodyState::read(placed, i).bits(), "frame {frame}, body {i}");
        }
    }
    let ticks = runs.each_ref().map(|(engine, _)| engine.state.borrow().humanoids.control.as_ref().unwrap().borrow().walkers.full_ticks);
    assert_eq!(ticks[0], 0);
    assert!(ticks[1] > 9 * 4 * 120, "only {} walker ticks on the frame path", ticks[1]);
}

#[test]
fn walking_batch_lets_walkers_pass_within_each_others_sensor_reach() {
    // Rows 2.8 studs apart side by side: the sensors' reaches overlap, the bodies (2 studs wide once turned) stay clear of
    // them. With and without a rolling ball.
    for ball in [false, true] {
        let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
        for (i, (engine, lua)) in runs.iter().enumerate() {
            engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
            run(lua, engine, &format!(r#"{RIG}
                floor.Size = Vector3.new(1024, 1, 1024)
                local rigs = {{model}}
                for i = 1, 11 do
                    local copy = model:Clone()
                    copy:PivotTo(CFrame.new((i % 3) * 6, 3.05, math.floor(i / 3) * 2.8))
                    copy.Parent = workspace
                    table.insert(rigs, copy)
                end
                for _, rig in rigs do rig.Humanoid:Move(Vector3.xAxis) end
                if {ball} then
                    part(workspace, "Ball", Vector3.one * 2, Vector3.new(0, 1, 80), true).Shape = Enum.PartType.Ball
                    workspace.Ball.AssemblyLinearVelocity = Vector3.new(6, 0, 0)
                end
            "#));
        }
        for frame in 1..=120 {
            for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
            let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
            let [ordinary, reach] = states.each_ref().map(|s| &s.physics.as_ref().unwrap().bodies);
            for i in 0..ordinary.pos.len() {
                use super::steady::BodyState;
                assert_eq!(BodyState::read(ordinary, i).bits(), BodyState::read(reach, i).bits(), "ball {ball}, frame {frame}, body {i}");
            }
        }
        let ticks = runs.each_ref().map(|(engine, _)| engine.state.borrow().humanoids.control.as_ref().unwrap().borrow().walkers.full_ticks);
        assert_eq!(ticks[0], 0);
        assert!(ticks[1] > 10 * 4 * 100, "ball {ball}: only {} walker ticks on the frame path", ticks[1]);
    }
}

#[test]
fn walking_batch_crosses_tiled_floors_on_the_frame_path() {
    // 16-stud tiles, one a little lower and one turned about the vertical; walkers cross their seams at an angle.
    let runs = [0, 1].map(|_| walking_scene(RunContext::Server));
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(16, 1, 16)
            for x = -2, 8 do
                for z = -2, 4 do
                    if x ~= 0 or z ~= 0 then
                        local tile = floor:Clone()
                        tile.CFrame = CFrame.new(x * 16, if x == 3 and z == 1 then -0.6 else -0.5, z * 16)
                            * (if x == 5 and z == 0 then CFrame.Angles(0, math.rad(90), 0) else CFrame.identity)
                        tile.Parent = workspace
                    end
                end
            end
            local rigs = {{model}}
            for i = 1, 9 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new((i % 3) * 7, 3.05, math.floor(i / 3) * 7))
                copy.Parent = workspace
                table.insert(rigs, copy)
            end
            for _, rig in rigs do rig.Humanoid:Move(Vector3.new(1, 0, 0.3)) end
        "#));
    }
    for frame in 1..=240 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let states = runs.each_ref().map(|(engine, _)| engine.state.borrow());
        let [ordinary, tiles] = states.each_ref().map(|s| &s.physics.as_ref().unwrap().bodies);
        for i in 0..ordinary.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(ordinary, i).bits(), BodyState::read(tiles, i).bits(), "frame {frame}, body {i}");
        }
        let a = states[0].humanoids.control.as_ref().unwrap().borrow();
        let c = states[1].humanoids.control.as_ref().unwrap().borrow();
        for (l, r) in a.rigs.iter().zip(&c.rigs) { assert_eq!((l.floor_part, l.floor), (r.floor_part, r.floor), "frame {frame}"); }
    }
    let ticks = runs.each_ref().map(|(engine, _)| engine.state.borrow().humanoids.control.as_ref().unwrap().borrow().walkers.full_ticks);
    assert_eq!(ticks[0], 0);
    assert!(ticks[1] > 10 * 4 * 150, "only {} walker ticks on the frame path", ticks[1]);
}

#[test]
fn walking_batch_keeps_coarse_movers_separate_and_publishes_before_queries() {
    let runs = [walking_scene(RunContext::Server), walking_scene(RunContext::Server)];
    for (i, (engine, lua)) in runs.iter().enumerate() {
        {
            let state = engine.state.borrow();
            let walkers = &mut state.humanoids.control.as_ref().unwrap().borrow_mut().walkers;
            walkers.enabled = i != 0;
            // (a walker that qualifies on its own takes the whole frame beside this mover, not only its last three ticks)
            walkers.mixed.each = false;
        }
        run(lua, engine, &format!(r#"{RIG}
            local other = part(workspace, "Other", Vector3.one * 2, Vector3.new(0, 100, -90), true)
            local velocity = Instance.new("LinearVelocity")
            velocity.Attachment0 = Instance.new("Attachment", other)
            velocity.MaxForce, velocity.VectorVelocity, velocity.Parent = math.huge, Vector3.zAxis, other
            h:Move(Vector3.xAxis)
            local last, old = root.CFrame, root.CFrame
            game:GetService("RunService").PreSimulation:Connect(function()
                assert(root.CFrame == last)
                old = root.CFrame
            end)
            post:Connect(function()
                last = root.CFrame
                assert(last.X >= old.X)
                local seen = workspace:GetPartBoundsInBox(last, Vector3.one)
                assert(table.find(seen, torso))
            end)
        "#));
    }
    for tick in 1..=90 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let a = runs[0].0.state.borrow();
        let b = runs[1].0.state.borrow();
        let (left, right) = (a.physics.as_ref().unwrap(), b.physics.as_ref().unwrap());
        for i in 0..left.bodies.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(&left.bodies, i).bits(), BodyState::read(&right.bodies, i).bits(), "frame {tick}, body {i}");
        }
        if tick == 90 { assert!(b.humanoids.control.as_ref().unwrap().borrow().walkers.frames > 60); }
    }
}

#[test]
fn walking_batch_keeps_independent_rigs_beside_jumps_and_contacts() {
    let runs = [walking_scene(RunContext::Server), walking_scene(RunContext::Server)];
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(512, 1, 512)
            for i = 1, 4 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new(8, 3.05, i * 6))
                copy.Parent = workspace
                copy.Humanoid:Move(Vector3.xAxis)
            end
            local f = 0
            post:Connect(function()
                f += 1
                if f == 25 then h.Jump = true end
                if f == 85 then
                    part(workspace, "Crate", Vector3.one * 2, Vector3.new(-20, 1, 0), true)
                    part(workspace, "Load", Vector3.one * 2, Vector3.new(-20, 3, 0), true)
                end
            end)
        "#));
    }
    let mut direct = 0;
    for frame in 1..=104 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let a = runs[0].0.state.borrow();
        let b = runs[1].0.state.borrow();
        let (left, right) = (a.physics.as_ref().unwrap(), b.physics.as_ref().unwrap());
        for i in 0..left.bodies.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(&left.bodies, i).bits(), BodyState::read(&right.bodies, i).bits(), "frame {frame}, body {i}");
            assert_eq!(left.bodies.meta[i].support, right.bodies.meta[i].support, "support at {frame}");
            assert_eq!(left.sleep.sleeping(i), right.sleep.sleeping(i));
        }
        let controls = b.humanoids.control.as_ref().unwrap().borrow();
        if frame == 84 {
            assert!(controls.walkers.full_ticks >= 4 * 4 * 55, "{} full ticks", controls.walkers.full_ticks);
            direct = controls.walkers.direct_ticks;
        }
        if frame == 104 { assert!(controls.walkers.direct_ticks > direct, "no independent solves beside contacts"); }
    }
}

#[test]
fn walking_batch_keeps_floor_and_contact_results_beside_loose_parts() {
    let runs = [walking_scene(RunContext::Server), walking_scene(RunContext::Server)];
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(512, 1, 512)
            for i = 1, 7 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new(0, 3.05, i * 9))
                copy.Parent = workspace
                copy.Humanoid:Move(Vector3.xAxis)
            end
            h:Move(Vector3.xAxis)
            part(workspace, "Falling", Vector3.new(2, 2, 2), Vector3.new(6, 19, 0), true)
            part(workspace, "Tread", Vector3.new(7, 0.8, 5), Vector3.new(25, 0.4, 9), true)
            part(workspace, "Crate", Vector3.new(2, 3, 2), Vector3.new(25, 1.5, 18), true)
        "#));
    }
    let mut previous = 0;
    for frame in 1..=144 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let a = runs[0].0.state.borrow();
        let b = runs[1].0.state.borrow();
        let (left, right) = (a.physics.as_ref().unwrap(), b.physics.as_ref().unwrap());
        for i in 0..left.bodies.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(&left.bodies, i).bits(), BodyState::read(&right.bodies, i).bits(), "frame {frame}, body {i}");
            assert_eq!(left.bodies.meta[i].support, right.bodies.meta[i].support);
            assert_eq!(left.sleep.sleeping(i), right.sleep.sleeping(i));
        }
        let controls = b.humanoids.control.as_ref().unwrap().borrow();
        if frame == 40 { previous = controls.walkers.slices.count; }
        if frame == 75 { assert!(controls.walkers.slices.count >= previous + 5 * 3 * 30); }
    }
}

#[test]
fn walking_batch_delivers_both_rest_and_wake_before_selecting_riders() {
    let (engine, lua) = walking_scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        h:Move(Vector3.xAxis)
        part(workspace, "Loose", Vector3.one, Vector3.new(0, 240, 40), true)
    "#));
    for _ in 0..24 { crate::scheduler::step(&lua, &engine, None).unwrap(); }
    let handle = engine.state.borrow().humanoids.control.clone().unwrap();
    let before = handle.borrow().walkers.slices.count;
    {
        let mut state = engine.state.borrow_mut();
        let scene = state.physics.as_mut().unwrap();
        assert_eq!(scene.bodies.awake.len(), 2);
        // Preserve the order that the source sees if both changes arrive before
        // it consumes the list. Neither body has been removed from awake yet.
        for id in scene.bodies.awake.clone() {
            scene.sleep.sleep_assembly(&mut scene.bodies, id);
            assert!(scene.sleep.wake(&mut scene.bodies, id, &mut scene.events));
        }
        scene.sleep_changed = true;
    }
    crate::scheduler::step(&lua, &engine, None).unwrap();
    let controls = handle.borrow();
    assert_eq!(controls.activity.awake.len(), 1);
    assert!(controls.walkers.slices.count > before);
}


#[test]
fn walking_batch_keeps_an_open_lane_when_two_walkers_meet() {
    let runs = [walking_scene(RunContext::Server), walking_scene(RunContext::Server)];
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(512, 1, 512)
            for i = 0, 4 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new(6, 3.05, i * 6))
                copy.Parent = workspace
                if i == 0 then copy.Humanoid.WalkSpeed = 12 end
                copy.Humanoid:Move(Vector3.xAxis)
            end
            h:Move(Vector3.xAxis)
        "#));
    }
    let mut previous = 0;
    for frame in 1..=144 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let a = runs[0].0.state.borrow();
        let b = runs[1].0.state.borrow();
        let (left, right) = (a.physics.as_ref().unwrap(), b.physics.as_ref().unwrap());
        for i in 0..left.bodies.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(&left.bodies, i).bits(), BodyState::read(&right.bodies, i).bits(), "frame {frame}, body {i}");
            assert_eq!(left.bodies.meta[i].support, right.bodies.meta[i].support);
        }
        let controls = b.humanoids.control.as_ref().unwrap().borrow();
        if frame == 85 { previous = controls.walkers.slices.count; }
        if frame == 144 { assert!(controls.walkers.slices.count >= previous + 4 * 3 * 40, "only {} isolated ticks", controls.walkers.slices.count - previous); }
    }
}

#[test]
fn walking_batch_observes_script_writes_before_batching_later_ticks() {
    let runs = [walking_scene(RunContext::Server), walking_scene(RunContext::Server)];
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(512, 1, 512)
            local roots = {{ root }}
            for i = 1, 5 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new(0, 3.05, i * 6))
                copy.Parent = workspace
                copy.Humanoid:Move(Vector3.xAxis)
                table.insert(roots, copy.PrimaryPart)
            end
            h:Move(Vector3.xAxis)
            local f = 0
            post:Connect(function()
                f += 1
                for index, p in roots do
                    if index % 2 == 0 then p.CFrame += Vector3.new(0.001, 0, 0)
                    else p.Velocity = Vector3.new(16, 0, 0) end
                end
                if f == 64 then roots[2].CFrame = root.CFrame + Vector3.xAxis * 0.75 end
            end)
        "#));
    }
    for frame in 1..=90 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let a = runs[0].0.state.borrow();
        let b = runs[1].0.state.borrow();
        let (left, right) = (a.physics.as_ref().unwrap(), b.physics.as_ref().unwrap());
        for i in 0..left.bodies.pos.len() {
            use super::steady::BodyState;
            assert_eq!(BodyState::read(&left.bodies, i).bits(), BodyState::read(&right.bodies, i).bits(), "frame {frame}, body {i}");
            assert_eq!(left.bodies.meta[i].support, right.bodies.meta[i].support);
        }
        if frame == 60 {
            let controls = b.humanoids.control.as_ref().unwrap().borrow();
            assert!(controls.walkers.slices.count > 0);
        }
    }
}

#[test]
fn walking_batch_cannot_hide_a_free_body_behind_two_welded_rigs() {
    let (engine, lua) = walking_scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        local partner
        for i = 1, 4 do
            local copy = model:Clone()
            copy:PivotTo(CFrame.new(0, 3.05, i * 6))
            copy.Parent = workspace
            copy.Humanoid:Move(Vector3.xAxis)
            if i == 1 then partner = copy.PrimaryPart end
        end
        local weld = Instance.new("WeldConstraint")
        weld.Part0, weld.Part1, weld.Parent = root, partner, root
        part(workspace, "Loose", Vector3.one, Vector3.new(-10, 50, 0), true)
        h:Move(Vector3.xAxis)
    "#));
    for _ in 0..24 { crate::scheduler::step(&lua, &engine, None).unwrap(); }
    let state = engine.state.borrow();
    let controls = state.humanoids.control.as_ref().unwrap().borrow();
    assert_eq!(controls.rigs.len(), state.physics.as_ref().unwrap().bodies.awake.len());
    assert_eq!(controls.walkers.slices.count, 0);
}

#[test]
fn walking_batch_exposes_only_finished_frames_between_ticks() {
    let (engine, lua) = walking_scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        h:Move(Vector3.xAxis)
        part(workspace, "Crate", Vector3.one * 2, Vector3.new(-20, 1, 0), true)
    "#));
    for _ in 0..10 { crate::scheduler::step(&lua, &engine, None).unwrap(); }
    let cf = engine.reflection.name_id("CFrame").unwrap();
    let (root, before) = {
        let state = engine.state.borrow();
        let mut controls = state.humanoids.control.as_ref().unwrap().borrow_mut();
        let id = controls.rigs[0].drive.root;
        controls.walkers.reads = Some((id, cf, Vec::new()));
        (id, state.dom.part_frame(id, cf))
    };
    crate::scheduler::step(&lua, &engine, None).unwrap();
    let state = engine.state.borrow();
    let controls = state.humanoids.control.as_ref().unwrap().borrow();
    let samples = &controls.walkers.reads.as_ref().unwrap().2;
    assert!(samples.len() > 1);
    assert!(samples.iter().all(|&sample| sample == before));
    assert_ne!(state.dom.part_frame(root, cf), before);
}

#[test]
fn walking_batch_publishes_all_parts_on_every_client_frame() {
    use crate::world::frame;
    let runs = [walking_scene(RunContext::Client), walking_scene(RunContext::Client)];
    for (i, (engine, lua)) in runs.iter().enumerate() {
        engine.state.borrow().humanoids.control.as_ref().unwrap().borrow_mut().walkers.enabled = i != 0;
        run(lua, engine, &format!(r#"{RIG}
            floor.Size = Vector3.new(512, 1, 512)
            model:PivotTo(CFrame.new(0, 3.05, 0))
            for i = 1, 9 do
                local copy = model:Clone()
                copy:PivotTo(CFrame.new(i * 3, 3.05, i * 6))
                copy.Parent = workspace
                if i == 9 then copy.Humanoid.WalkSpeed = 12 end
                copy.Humanoid:Move(if i % 4 == 0 then -Vector3.xAxis else Vector3.xAxis)
            end
            h:Move(Vector3.xAxis)
            local f = 0
            game:GetService("RunService").PreSimulation:Connect(function()
                f += 1
                if f == 180 then
                    model.Head.Transparency = 0.3
                    root.AssemblyLinearVelocity = Vector3.new(7, 2, 0)
                elseif f == 185 then
                    model.Torso.Neck:Destroy()
                elseif f == 189 then
                    floor.Position -= Vector3.yAxis * 6
                end
            end)
        "#));
    }
    for tick in 1..=195 {
        for (engine, lua) in &runs { crate::scheduler::step(lua, engine, None).unwrap(); }
        let a = runs[0].0.state.borrow();
        let b = runs[1].0.state.borrow();
        let scene = b.physics.as_ref().unwrap();
        if tick == 156 { assert!(b.humanoids.control.as_ref().unwrap().borrow().walkers.frames > 120); }
        let name = |s| runs[0].0.reflection.name_id(s).unwrap();
        for &id in &scene.bodies.parts {
            let at = |state: &crate::State| frame::affine_of(state.dom.raw_get(id, name("CFrame"))).to_cols_array().map(f32::to_bits);
            assert_eq!(at(&a), at(&b), "CFrame at {tick}, part {id:?}");
            for key in ["Velocity", "RotVelocity", "AssemblyLinearVelocity", "AssemblyAngularVelocity"] {
                let v = |state: &crate::State| state.dom.raw_get(id, name(key)).and_then(frame::vector_of).map(|v| v.to_array().map(f32::to_bits));
                assert_eq!(v(&a), v(&b), "{key} at {tick}, part {id:?}");
            }
        }
    }
}

#[test]
fn humanoid_support_walking_jump_and_conveyor() {
    check(RunContext::Server, r#"
        assert(h.FloorMaterial == Enum.Material.Concrete and math.abs(root.Position.Y - 3) < 0.001, "standing")
        h.HipHeight = 1
        frames(30)
        assert(math.abs(root.Position.Y - 4) < 0.001, string.format("HipHeight %g gave root Y=%g, vy=%g, state=%s", h.HipHeight, root.Position.Y, root.AssemblyLinearVelocity.Y, h:GetState().Name))
        model["Right Leg"].Size = Vector3.new(1, 3, 1)
        frames(30)
        assert(math.abs(root.Position.Y - 5) < 0.001, "right leg changed clearance to " .. tostring(root.Position.Y))
        h:Move(Vector3.xAxis)
        frames(10)
        assert(math.abs(root.AssemblyLinearVelocity.X - 16) < 0.001, "walking")
        h:Move(Vector3.zero)
        frames(10)
        assert(math.abs(root.AssemblyLinearVelocity.X) < 0.001, "braking")
        floor.AssemblyLinearVelocity = Vector3.new(0, 0, 12)
        frames(12)
        assert(math.abs(root.AssemblyLinearVelocity.Z - 12) < 0.002, "conveyor")
        floor.AssemblyLinearVelocity = Vector3.zero
        frames(18)
        local states, peak, rest = {}, root.Position.Y, root.Position.Y
        h.StateChanged:Connect(function(_, new) table.insert(states, new.Name) end)
        h.Jump = true
        for _ = 1, 54 do frames(1) peak = math.max(peak, root.Position.Y) end
        assert(peak - rest > 7.1 and peak - rest < 7.5, tostring(peak-rest))
        assert(table.concat(states, ",") == "Jumping,Freefall,Landed,Running", table.concat(states, ","))
    "#);
}

#[test]
fn humanoid_ragdoll_and_death_expose_the_physical_collision_mask() {
    let case = r#"
        h.BreakJointsOnDeath = mode ~= "keep"
        h:SetStateEnabled(Enum.HumanoidStateType.GettingUp, false)
        local parts, changed = {}, {}
        for _, p in model:GetChildren() do
            if p:IsA("BasePart") then
                table.insert(parts, p)
                p:GetPropertyChangedSignal("CanCollide"):Connect(function() table.insert(changed, p) end)
            end
        end
        if mode == "request" then h:ChangeState(Enum.HumanoidStateType.Dead)
        elseif mode == "ragdoll" then h:ChangeState(Enum.HumanoidStateType.Ragdoll)
        else h.Health = 0 end
        assert(not root.CanCollide and not model["Left Leg"].CanCollide)
        frames(2)
        local broken = mode == "break" or mode == "request"
        assert(#changed == (if broken then 1 else 0) and changed[1] == (if broken then root else nil))
        for _, p in parts do assert(p.CanCollide == (p ~= root or broken), p.Name) end
        if mode == "keep" then
            local transitions = {}
            h.StateChanged:Connect(function(_, state)
                local material = if state == Enum.HumanoidStateType.Dead then Enum.Material.Air else Enum.Material.Concrete
                assert(h.FloorMaterial == material, state.Name .. " floor " .. h.FloorMaterial.Name)
                for _, p in parts do
                    local collide = p ~= root and (state == Enum.HumanoidStateType.Dead or p == torso or p == model.Head)
                    assert(p.CanCollide == collide, p.Name .. " in " .. state.Name)
                end
                table.insert(transitions, state.Name)
            end)
            h:ChangeState(Enum.HumanoidStateType.Running)
            frames(3)
            assert(table.concat(transitions, ",") == "Running,Dead", table.concat(transitions, ","))
        end
        for _, p in parts do p.CanCollide = false end
        assert(not model.Head.CanCollide)
        frames(2)
        for _, p in parts do assert(p.CanCollide == (broken and p.Name == "Head"), p.Name) end
        h:Destroy()
        for _, p in parts do p.CanCollide = false end
        frames(2)
        for _, p in parts do assert(not p.CanCollide, p.Name) end
    "#;
    for mode in ["break", "keep", "request", "ragdoll"] {
        check(RunContext::Server, &format!("local mode = '{mode}'\n{case}"));
    }
}

#[test]
fn humanoid_ragdoll_recovery_sets_the_named_limbs_before_getting_up() {
    check(RunContext::Server, r#"
        local arm, leg = model["Left Arm"], model["Right Leg"]
        local extra = part(model, "Prop", Vector3.one, Vector3.new(10,4,0), false)
        extra.Anchored = true
        h:SetStateEnabled(Enum.HumanoidStateType.GettingUp, false)
        torso.CanCollide, model.Head.CanCollide, arm.CanCollide = false, false, true
        frames(2)
        assert(not torso.CanCollide and not model.Head.CanCollide and arm.CanCollide)
        local entered, recovered = false, false
        h.StateChanged:Connect(function(_, new)
            if new == Enum.HumanoidStateType.Ragdoll then
                entered = torso.CanCollide and arm.CanCollide and leg.CanCollide and not model.Head.CanCollide
            elseif new == Enum.HumanoidStateType.GettingUp then
                recovered = torso.CanCollide and not arm.CanCollide and not leg.CanCollide and not model.Head.CanCollide
            end
        end)
        h:ChangeState(Enum.HumanoidStateType.Ragdoll)
        frames(2)
        assert(entered and not root.CanCollide and not extra.CanCollide)
        torso.CanCollide, leg.CanCollide = false, false
        h:ChangeState(Enum.HumanoidStateType.GettingUp)
        frames(2)
        assert(recovered and not root.CanCollide and not extra.CanCollide)
    "#);
}

#[test]
fn humanoid_seat_weld_and_release_follow_authority() {
    let case = r#"
        for _, name in {"Seat", "VehicleSeat"} do
            local seat = Instance.new(name)
            seat.Anchored, seat.Disabled = true, true
            seat.Size, seat.CFrame, seat.Parent = Vector3.new(3,1,3), CFrame.new(12,5,0), workspace
            seat:Sit(h)
            if game:GetService("RunService"):IsServer() then
                local weld = seat:FindFirstChild("SeatWeld")
                assert(weld and weld.ClassName == "Weld" and weld.Part0 == seat and weld.Part1 == root, "weld")
                assert(weld.C0.Y == 0.5 and weld.C1.Y == -1.5 and seat.Occupant == h and h.SeatPart == seat, "attachment")
                frames(3)
                assert(h:GetState() == Enum.HumanoidStateType.Seated and math.abs((seat.Position - root.Position).Magnitude - 2) < 0.01, "seated pose")
                h.Jump = true
                frames(1)
                assert(h.SeatPart == nil and seat.Occupant == nil and not seat:FindFirstChild("SeatWeld"), "release")
                frames(65)
            else
                assert(h.SeatPart == nil and seat.Occupant == nil and not seat:FindFirstChild("SeatWeld"), "client-local NPC")
            end
            seat:Destroy()
        end
    "#;
    check(RunContext::Server, case);
    check(RunContext::Client, case);
}

/// Which bodies stand with nothing of theirs that collides: tools/parity/probes/studio_humanoid_standing.luau, as Studio recorded it.
#[test]
fn humanoid_stands_by_its_floor_search_and_not_by_what_collides() {
    for context in [RunContext::Client, RunContext::Server] {
        let (engine, lua) = scene(context);
        run(&lua, &engine, r#"
            local V = Vector3.new
            local bodies = {}
            -- a root (and, for an R6, its legs) that don't collide, its centre `from` over a slab
            local function body(rig, rootY, hip, from, stands)
                local at = V(#bodies * 40, 0, 0)
                local slab = Instance.new("Part")
                slab.Anchored, slab.Size, slab.Position, slab.Parent = true, V(36, 2, 36), at - V(0, 1, 0), workspace
                local model = Instance.new("Model")
                local root = Instance.new("Part")
                root.Name, root.Size, root.Position, root.CanCollide, root.Parent = "HumanoidRootPart", V(2, rootY, 1), at + V(0, from, 0), false, model
                for _, side in if rig == "R6" then { "Left", "Right" } else {} do
                    local leg, joint = Instance.new("Part"), Instance.new("Motor6D")
                    leg.Name, leg.Size, leg.Position, leg.CanCollide, leg.Parent = side .. " Leg", V(1, 2, 1), root.Position - V(0, 2, 0), false, model
                    joint.Part0, joint.Part1, joint.C0, joint.Parent = root, leg, CFrame.new(0, -2, 0), root
                end
                local h = Instance.new("Humanoid")
                h.RigType, h.RequiresNeck, h.HipHeight = Enum.HumanoidRigType[rig], false, hip
                h.Parent, model.PrimaryPart, model.Parent = model, root, workspace
                table.insert(bodies, { name = `{rig}, root {rootY}, HipHeight {hip}, from {from}`, h = h, root = root, at = at, stands = stands })
            end
            body("R6", 2, 0, 5, 3)
            body("R15", 2, 2, 5, 3)
            body("R15", 2, 0.1, 5, 1.1)
            -- the floor of a standing body lies more than 0.8 of half its root under the root's centre
            body("R15", 2, -0.01, 0.99, 0.99)
            body("R15", 2, -0.1, 0.9, 0.9)
            body("R15", 2, -0.1, 1.1, 0.9)
            body("R15", 2, -0.19, 0.81, 0.81)
            body("R15", 4, -0.39, 1.61, 1.61)
            body("R15", 1, -0.09, 0.41, 0.41)
            body("R15", 2, -0.21, 0.79)
            body("R15", 4, -0.41, 1.59)
            body("R15", 1, -0.11, 0.39)
            body("R15", 2, 0, 5)
            body("R15", 2, -1, 5)
            local post = game:GetService("RunService").PostSimulation
            for _ = 1, 60 do post:Wait() end
            local function look(b, state)
                local y = b.root.Position.Y - b.at.Y
                if b.stands then
                    assert(math.abs(y - b.stands) < 0.001 and b.h:GetState() == Enum.HumanoidStateType.Running and b.h.FloorMaterial == Enum.Material.Plastic,
                        `{b.name} {state}: {y} {b.h:GetState().Name} {b.h.FloorMaterial.Name}`)
                else
                    assert(y < -10 and b.h.FloorMaterial == Enum.Material.Air, `{b.name} {state}: {y} {b.h.FloorMaterial.Name}`)
                end
            end
            for _, b in bodies do
                look(b, "at rest")
                if b.stands then b.h:Move(V(1, 0, 0)) end
            end
            for _ = 1, 45 do post:Wait() end
            for _, b in bodies do
                if not b.stands then continue end
                look(b, "walking")
                assert(b.root.Position.X - b.at.X > 8, `{b.name} walked {b.root.Position.X - b.at.X}`)
            end
        "#);
    }
}

/// The body of a game that moves a player's own R15 Humanoid over a root with no RootRigAttachment: its scale values give the
/// Humanoid a HipHeight of minus half the root, so nothing holds it up, whatever HipHeight it had. With automatic scaling off it
/// keeps its own (studio_humanoid_standing).
#[test]
fn humanoid_with_scale_values_falls_over_a_root_without_its_attachment() {
    check(RunContext::Server, r#"
        for _, scales in { true, false } do
            local model2 = Instance.new("Model")
            local root2 = part(model2, "HumanoidRootPart", Vector3.new(2, 2, 1), Vector3.new(if scales then 20 else 40, 5, 0), false)
            local h2 = Instance.new("Humanoid")
            h2.RigType, h2.RequiresNeck, h2.HipHeight, h2.AutomaticScalingEnabled = Enum.HumanoidRigType.R15, false, 2, scales
            local scale = Instance.new("NumberValue")
            scale.Name, scale.Value, scale.Parent = "BodyHeightScale", 1, h2
            h2.Parent, model2.PrimaryPart, model2.Parent = model2, root2, workspace
            frames(60)
            assert(h2.HipHeight == if scales then -1 else 2, tostring(h2.HipHeight))
            assert(if scales then root2.Position.Y < -10 else math.abs(root2.Position.Y - 3) < 0.001, tostring(root2.Position.Y))
        end
    "#);
}

#[test]
fn humanoid_live_r15_height_uses_the_root_attachment() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, &format!(r#"{RIG}
        h.RequiresNeck, h.RigType, h.HipHeight = false, Enum.HumanoidRigType.R15, 2
        h.AutomaticScalingEnabled = false
        torso.Name = "UpperTorso"
        local shin = model["Right Leg"]
        shin.Name = "RightLowerLeg"
        local pivot = Instance.new("Attachment")
        pivot.Name, pivot.Position, pivot.Parent = "RootRigAttachment", Vector3.new(0,-1.1,0), root
        local ankle = Instance.new("Attachment")
        ankle.Name, ankle.Position, ankle.Parent = "RightAnkleRigAttachment", Vector3.new(0,-0.5,0), shin
        local basis = Instance.new("Vector3Value")
        basis.Name, basis.Value, basis.Parent = "OriginalSize", Vector3.new(1,2.25,1), shin
        local scale = Instance.new("NumberValue")
        scale.Name, scale.Value, scale.Parent = "BodyHeightScale", 1, h
        frames(3)
        assert(root.Size.Y == 2 and h.HipHeight == 2 and not root:FindFirstChild("OriginalSize"), "scaling disabled")
        h.AutomaticScalingEnabled = true
        assert(root.OriginalSize.Value.Y == 2 and model.Head.OriginalSize.Value.Y == 1, "saved part sizes")
        assert(ankle.OriginalPosition.Value.Y == -0.5 and math.abs(pivot.OriginalPosition.Value.Y + 1.1) < 1e-6, "saved attachments")
        for _, k in {{0.75, 1.5, 1, 0.75}} do
            scale.Value = k
            assert(math.abs(root.Size.Y - 2*k) < 1e-6 and math.abs(shin.Size.Y - 2.25*k) < 1e-6, "immediate absolute body dimensions")
            assert(math.abs(ankle.Position.Y + 0.5*k) < 1e-6 and math.abs(pivot.Position.Y + 1.1) < 1e-6, "attachment dimensions")
            assert(math.abs(h.HipHeight + root.Size.Y/2 + pivot.Position.Y) < 1e-6, tostring(h.HipHeight))
        end
        pivot:Destroy()
        scale.Value = 1.5
        assert(h.HipHeight == -1.5 and root.Size.Y == 3, "bare root has zero effective clearance")
    "#));
}

#[test]
fn humanoid_description_height_follows_the_right_leg_on_the_write() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, r#"
        local players = game:GetService("Players")
        local rig = players:CreateHumanoidModelFromDescription(Instance.new("HumanoidDescription"), Enum.HumanoidRigType.R15)
        rig.Parent = workspace
        local h, root = rig.Humanoid, rig.HumanoidRootPart
        for _, k in {0.75, 1.5, 1} do
            h.BodyHeightScale.Value = k
            assert(math.abs(root.Size.Y - 2*k) < 1e-6, "root size")
            assert(math.abs(root.RootRigAttachment.Position.Y + k) < 1e-6, "root pivot")
            assert(math.abs(h.HipHeight - 2.19242311*k) < 1e-5, tostring(h.HipHeight))
        end
        h.BodyHeightScale:Destroy()
        local replacement = Instance.new("NumberValue")
        replacement.Name, replacement.Value = "BodyHeightScale", 0.75
        replacement.Parent = h
        assert(root.Size.Y == 1.5 and math.abs(h.HipHeight - 1.64431739) < 1e-5)
    "#);
}

#[test]
fn humanoid_live_r15_matches_both_leg_lengths_and_child_owned_motor_offsets() {
    let (engine, lua) = scene(RunContext::Server);
    run(&lua, &engine, r#"
        local function check(longSide, owns, movedHip, socketDelta, expectedHeight, pivotY, shifted)
            local both = owns == "Both"
            local m = Instance.new("Model")
            local function segment(name, height, parent, jointName, y0, y1, childOwns)
                local p = Instance.new("Part")
                p.Name, p.Size, p.Parent = name, Vector3.new(1, height, 1), m
                if parent then
                    local a, b = Instance.new("Attachment"), Instance.new("Attachment")
                    a.Name, b.Name = jointName .. "RigAttachment", jointName .. "RigAttachment"
                    a.Position, b.Position = Vector3.yAxis * y0, Vector3.yAxis * y1
                    a.Parent, b.Parent = parent, p
                    local j = Instance.new("Motor6D")
                    j.Name, j.Part0, j.Part1 = jointName, parent, p
                    j.C0, j.C1, j.Parent = a.CFrame, b.CFrame, if childOwns then p else parent
                end
                return p
            end
            local root = segment("HumanoidRootPart", 2)
            local lower = segment("LowerTorso", 0.6, root, "Root", -0.7, 0, true)
            local rootPivot, torsoPivot = root.RootRigAttachment, lower.RootRigAttachment
            if shifted then
                local offset = CFrame.new(0.11, 0.23, -0.17) * CFrame.Angles(0.19, -0.24, 0.31)
                rootPivot.CFrame, torsoPivot.CFrame = rootPivot.CFrame * offset, torsoPivot.CFrame * offset
                lower.Root.C0, lower.Root.C1 = rootPivot.CFrame, torsoPivot.CFrame
            end
            local authored, axis = rootPivot.Position, rootPivot.Axis
            for _, side in {"Left", "Right"} do
                local owned = both or side == owns
                local shinHeight = if side == longSide then 1.25 else 0.85
                local socket = -0.3 + (if movedHip == side then socketDelta else 0)
                local thigh = segment(side.."UpperLeg", 0.85, lower, side.."Hip", socket, 0.425, owned)
                local shin = segment(side.."LowerLeg", shinHeight, thigh, side.."Knee", -0.425, shinHeight/2, owned)
                segment(side.."Foot", 0.3, shin, side.."Ankle", -shinHeight/2, 0.15, owned)
            end
            local h = Instance.new("Humanoid")
            h.RigType, h.RequiresNeck, h.Parent = Enum.HumanoidRigType.R15, false, m
            local short = if longSide == "Left" then "Right" else "Left"
            local thigh, shin, foot = m[short.."UpperLeg"], m[short.."LowerLeg"], m[short.."Foot"]
            local aux = Instance.new("Attachment")
            aux.CFrame = CFrame.new(0.23,-0.11,0.31) * CFrame.Angles(0.2,-0.3,0.4)
            local auxAxis, at = aux.Axis, aux.Position
            aux.Parent = foot
            m.Parent = workspace
            local scale = Instance.new("NumberValue")
            scale.Name, scale.Value, scale.Parent = "BodyHeightScale", 1, h
            local hip = thigh[short.."HipRigAttachment"]
            local bound = both or short == owns
            local knee = (if bound then shin else thigh)[short.."Knee"]
            for _, k in {1, 0.75, 1.5, 1} do
                scale.Value = k
                local f = if both then 1.2*k else k
                local height = expectedHeight or (if both or owns == longSide then 2.4 else 2)
                assert(math.abs(h.HipHeight - height*k) < 1e-5)
                local y = ((pivotY or -0.7) + (if shifted then 0.23 else 0)) * k
                assert((rootPivot.Position - Vector3.new(authored.X, y, authored.Z)).Magnitude < 1e-5)
                assert(rootPivot.OriginalPosition.Value == authored and (rootPivot.Axis - axis).Magnitude < 1e-6)
                assert(lower.Root.C0 == rootPivot.CFrame and lower.Root.C1 == torsoPivot.CFrame)
                assert(math.abs(thigh.Size.Y - 0.85*f) < 1e-5 and thigh.Size == shin.Size)
                assert(math.abs(foot.Size.Y - 0.3*f) < 1e-5 and math.abs(hip.Position.Y - 0.425*f) < 1e-5)
                assert(math.abs(thigh.OriginalSize.Value.Y - 0.85) < 1e-6 and math.abs(hip.OriginalPosition.Value.Y - 0.425) < 1e-6)
                assert(aux.OriginalPosition.Value == at and (aux.Axis-auxAxis).Magnitude < 1e-6)
                assert((aux.Position-Vector3.new(at.X, at.Y*f, at.Z)).Magnitude < 1e-6)
                local jointY = if bound then 0.425*f else 0.425
                assert(math.abs(knee.C0.Y + jointY) < 1e-5 and math.abs(knee.C1.Y - jointY) < 1e-5)
            end
        end
        check("Right", "Both")
        check("Left", "Both")
        check("Right", "Right")
        check("Left", "Left")
        check("Right", "Left")
        check("Right", "Both", "Right", 0.6)
        check("Right", "Both", "Left", -0.3, 2.4, -0.4, true)
        check("Right", "Left", "Right", -0.3, 1.7, -0.4)
        check("Left", "Right", "Right", -0.3, 2, -0.4)
    "#);
}

#[test]
fn humanoid_speed_signals_use_the_current_floor_and_previous_report() {
    check(RunContext::Server, r#"
        local rs = game:GetService("RunService")
        local phase, reports, last = "setup", 0, 0
        rs.Stepped:Connect(function() phase = "Stepped" end)
        rs.Heartbeat:Connect(function() phase = "Heartbeat" end)
        h.Running:Connect(function(speed)
            local relative = root.AssemblyLinearVelocity - floor.AssemblyLinearVelocity
            local flat = Vector3.new(relative.X, 0, relative.Z).Magnitude
            local expected = if flat < 0.5 then 0 else flat
            assert(math.abs(speed - expected) < 0.00001 and phase == "Heartbeat", tostring(speed) .. " " .. phase)
            reports += 1
            last = speed
        end)
        h.AutoRotate = false
        h.WalkSpeed = 0.49
        h:Move(Vector3.xAxis)
        frames(15)
        assert(reports == 0)
        h.WalkSpeed = 0.5
        frames(15)
        assert(reports == 1 and last == 0.5, tostring(reports))
        h.WalkSpeed = 16
        frames(20)
        local cruise = reports
        assert(last > 15.5)
        h.WalkSpeed = 16.125
        frames(10)
        assert(reports == cruise, "small changes during cruise")
        floor.AssemblyLinearVelocity = Vector3.new(0,0,12)
        frames(12)
        h:Move(Vector3.zero)
        frames(25)
        assert(reports > cruise and last == 0)
    "#);
}

#[test]
fn humanoid_lowering_hip_height_pulls_toward_a_retained_floor_at_zero_gravity() {
    check(RunContext::Server, r#"
        h.HipHeight = 2
        frames(65)
        workspace.Gravity = 0
        h.HipHeight = 1
        frames(2)
        assert(root.AssemblyLinearVelocity.Y < -9 and root.Position.Y < 4.9, tostring(root.AssemblyLinearVelocity))
        frames(50)
        assert(math.abs(root.Position.Y - 4) < 0.003 and h.FloorMaterial == Enum.Material.Concrete, tostring(root.Position))
    "#);
}

/// Humanoid.Touched (Roblox's Humanoid reference; tools/parity/probes/studio_physics_humanoid_state_times.luau): a part outside the
/// character that lands on a limb fires it with (that part, the limb), a part of the character itself never does, a part added to
/// the character later is a limb too, and Disconnect stops it. No part gets a TouchInterest. On a server and on a client.
#[test]
fn humanoid_touched_names_the_outside_part_and_the_limb() {
    let case = r#"
        local seen, own = {}, 0
        local connection = h.Touched:Connect(function(other, limb)
            assert(other:IsA("BasePart") and limb:IsDescendantOf(model), "arguments")
            if other:IsDescendantOf(model) then own += 1 end
            table.insert(seen, other.Name .. ">" .. limb.Name)
        end)
        local function since(n) return table.concat(seen, ",", n + 1) end
        frames(2)
        assert(not model:FindFirstChildWhichIsA("TouchTransmitter", true), "a TouchInterest")
        -- (a loose part of the character's own lands on its head)
        local loose = part(model, "Loose", Vector3.one, model.Head.Position + Vector3.new(0, 4, 0), true)
        frames(60)
        assert(own == 0, "the character's own parts: " .. since(0))
        loose:Destroy()
        local before = #seen
        local dropped = part(workspace, "Dropped", Vector3.one, model.Head.Position + Vector3.new(0, 4, 0), true)
        frames(60)
        assert(table.find(seen, "Dropped>Head"), "on the head: " .. since(before))
        dropped:Destroy()
        -- (a part added to the character after the connection)
        local hat = part(model, "Hat", Vector3.new(2, 1, 2), Vector3.new(10, 0.5, 0), true)
        hat.Anchored = true
        before = #seen
        local ball = part(workspace, "Ball", Vector3.one, Vector3.new(10, 4, 0), true)
        frames(60)
        assert(table.find(seen, "Ball>Hat"), "on a part added later: " .. since(before))
        assert(own == 0, "the character's own parts: " .. since(0))
        ball:Destroy()
        connection:Disconnect()
        before = #seen
        part(workspace, "Late", Vector3.one, model.Head.Position + Vector3.new(0, 4, 0), true)
        part(workspace, "LateBall", Vector3.one, Vector3.new(10, 4, 0), true)
        frames(60)
        assert(#seen == before, "after Disconnect: " .. since(before))
        assert(not model:FindFirstChildWhichIsA("TouchTransmitter", true), "a TouchInterest")
    "#;
    for context in [RunContext::Server, RunContext::Client] {
        check(context, case);
    }
}

#[test]
fn a_character_walks_over_the_terrains_hills_and_reads_their_material() {
    for context in [RunContext::Server, RunContext::Client] {
        check(context, r#"
            local V, M = Vector3.new, Enum.Material
            local function height(x, z) return 4 * math.sin(x / 17) + 4 * math.cos(z / 13) - 4 end
            local materials, occupancies = {}, {}
            for x = 1, 32 do
                materials[x], occupancies[x] = {}, {}
                for y = 1, 8 do
                    materials[x][y], occupancies[x][y] = {}, {}
                    for z = 1, 32 do
                        -- the ground over a cell lies 2 studs above what the cell holds
                        local filled = math.clamp((height(x * 4 - 66, z * 4 - 66) + 26) / 4 - y + 1, 0, 1)
                        occupancies[x][y][z], materials[x][y][z] = filled, if filled > 0 then M.Sand else M.Air
                    end
                end
            end
            workspace.Terrain:WriteVoxels(Region3.new(V(-64, -28, -64), V(64, 4, 64)), 4, materials, occupancies)
            floor:Destroy()
            frames(90)
            for _, way in { Vector3.xAxis, Vector3.zAxis, -Vector3.xAxis } do
                h:Move(way)
                local from = root.Position
                for _ = 1, 120 do
                    frames(1)
                    local over = root.Position.Y - height(root.Position.X, root.Position.Z)
                    assert(math.abs(over - 3) < 1, "the root is " .. over .. " over the ground at " .. tostring(root.Position))
                end
                assert(((root.Position - from) * V(1, 0, 1)).Magnitude > 28, "walked " .. tostring(root.Position - from))
                assert(h.FloorMaterial == M.Sand and h:GetState() == Enum.HumanoidStateType.Running, h.FloorMaterial.Name .. " " .. h:GetState().Name)
            end
        "#);
    }
}

#[test]
fn a_character_stays_on_the_ground_when_a_part_is_joined_to_the_terrain() {
    for context in [RunContext::Server, RunContext::Client] {
        check(context, r#"
            local standing = root.Position.Y
            local joined = part(workspace, "Joined", Vector3.one * 2, Vector3.new(40, 60, 0), true)
            local a0, a1 = Instance.new("Attachment"), Instance.new("Attachment")
            a0.Position, a0.Parent, a1.Parent = joined.Position, workspace.Terrain, joined
            local joint = Instance.new("AnimationConstraint")
            joint.IsKinematic, joint.Attachment0, joint.Attachment1, joint.Parent = true, a0, a1, joined
            frames(60)
            assert(math.abs(root.Position.Y - standing) < 0.05, "joined: " .. root.Position.Y)
            assert(h.FloorMaterial == Enum.Material.Concrete, h.FloorMaterial.Name)
            h:Move(Vector3.xAxis)
            frames(30)
            assert(root.Position.X > 2 and math.abs(root.Position.Y - standing) < 0.05, "walking: " .. tostring(root.Position))
            joint:Destroy()
            frames(60)
            assert(math.abs(root.Position.Y - standing) < 0.05, "let go: " .. root.Position.Y)
        "#);
    }
}

/// AutoJumpEnabled's reference page: the local player's character on touch controls jumps over what it walks into, and only then. A
/// block 3.5 studs high is jumped; one no jump clears is not tried.
#[test]
fn a_player_on_touch_controls_jumps_over_what_it_walks_into() {
    let case = r#"
        if mine then game:GetService("Players").LocalPlayer.Character = model end
        h.AutoJumpEnabled = auto
        local block = part(workspace, "Block", Vector3.new(2, height, 12), Vector3.new(8, height / 2, 0), true)
        block.Anchored = true
        local jumped = 0
        h.StateChanged:Connect(function(_, new) if new == Enum.HumanoidStateType.Jumping then jumped += 1 end end)
        h:Move(Vector3.xAxis)
        frames(90)
        local past = root.Position.X - block.Position.X
        assert(jumped == wanted, `jumped {jumped} times, not {wanted}`)
        assert((past > 1) == (wanted > 0), `{past} studs past the block`)
    "#;
    for (device, mine, auto, height, wanted) in [
        ("Phone", true, true, 3.5, 1),
        ("Phone", true, false, 3.5, 0),
        ("Phone", false, true, 3.5, 0),
        ("Phone", true, true, 14.0, 0),
        ("Desktop", true, true, 3.5, 0),
    ] {
        let profile = crate::client_profile::ClientProfile::parse(if device == "Phone" { r#"{"device":{"preferredInput":"Touch"}}"# } else { "{}" }).unwrap();
        let engine = Engine::new(Options { physics: true, mode: "play".into(), run_context: RunContext::Client, profile, ..Options::default() }).unwrap();
        let lua = mlua::Lua::new();
        lua::start(&lua, &engine).unwrap();
        run(&lua, &engine, &format!("{RIG}\nlocal mine, auto, height, wanted = {mine}, {auto}, {height}, {wanted}\nframes(75)\n{case}"));
    }
}
