#[allow(unused_imports)]
use r_engine::lua::stand_ins::StandInInScript as _;
#[allow(unused_imports)]
use r_engine::world::physics::terrain::GroundInWorld as _;
use crate::{Engine, Options};

fn play(source: &str) {
    play_with_stepping(source, false);
}

fn play_with_stepping(source: &str, fixed: bool) {
    play_ticks(source, fixed, 4);
}

fn play_ticks(source: &str, fixed: bool, ticks: u8) {
    let options = Options { physics: true, mode: "play".into(), run_context: crate::RunContext::Server, ..Options::default() };
    let engine = Engine::new(options).unwrap();
    let lua = mlua::Lua::new();
    crate::lua::start(&lua, &engine).unwrap();
    engine.state.borrow_mut().sched.frame_duration = f64::from(ticks) / 240.0;
    if fixed {
        let saved = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).join("tests/data/physics-fixed.rbxlx");
        crate::project::load_snapshot(&engine, &saved, engine.world().game).unwrap();
    }
    let setup = r#"
        workspace.Gravity = 0
        local step = game:GetService("RunService").PostSimulation
        local V, X, Y, Z = Vector3.new, Vector3.xAxis, Vector3.yAxis, Vector3.zAxis
        local function body(pos)
            local p = Instance.new("Part")
            p.Size, p.CanCollide, p.CustomPhysicalProperties = V(2,2,2), false, PhysicalProperties.new(1,0,0)
            p.Position, p.Parent = pos or V(0,128,0), workspace
            return p, Instance.new("Attachment", p)
        end
        local function near(actual, want, eps)
            assert((actual - want).Magnitude <= (eps or 1e-4), tostring(actual) .. " expected " .. tostring(want))
        end
    "#;
    crate::world::tests::run(&lua, &engine, &format!("{setup}\n{source}"));
}

#[test]
fn movers_velocity_limits_free_axes_and_reaction() {
    play(r#"
        local p,a = body()
        local q,b = body()
        local l = Instance.new("LinearVelocity")
        l.VectorVelocity, l.MaxForce, l.Attachment0, l.Parent = V(3,4,0), 16, a, p
        assert(l.Active)
        step:Wait()
        near(p.AssemblyLinearVelocity, V(1.2,1.6,0)/60)
        l.VelocityConstraintMode, l.ForceLimitMode = Enum.VelocityConstraintMode.Plane, Enum.ForceLimitMode.PerAxis
        l.MaxPlanarAxesForce, l.PrimaryTangentAxis, l.SecondaryTangentAxis = Vector2.new(16,8), X, Y
        l.PlaneVelocity, p.AssemblyLinearVelocity = Vector2.new(3,4), 2*Z
        step:Wait()
        near(p.AssemblyLinearVelocity, V(2/60,1/60,2))
        l.VelocityConstraintMode, l.LineDirection, l.LineVelocity = Enum.VelocityConstraintMode.Line, X, 4
        l.MaxAxesForce, p.AssemblyLinearVelocity = Vector3.zero, 2*Z
        step:Wait()
        near(p.AssemblyLinearVelocity, V(2/60,0,2))
        p.AssemblyLinearVelocity = Vector3.zero
        l.Attachment1, l.RelativeTo, l.ReactionForceEnabled = b, Enum.ActuatorRelativeTo.Attachment1, true
        l.ForceLimitsEnabled = false
        step:Wait()
        near(p.AssemblyLinearVelocity, X*2)
        near(q.AssemblyLinearVelocity, -X*2)
        l.Enabled = false
        assert(not l.Active)
        local av = Instance.new("AngularVelocity", p)
        av.Attachment0, av.AngularVelocity, av.MaxTorque = a, Y*4, 16
        step:Wait()
        near(p.AssemblyAngularVelocity, Y*0.05, 0.00006)
    "#);
}

#[test]
fn movers_angular_velocity_limits_each_reference_axis_after_a_turn() {
    play(r#"
        local p, first = body()
        local anchor, second = body(V(8,128,0))
        anchor.Anchored = true
        second.CFrame = CFrame.Angles(0,0,math.rad(-45))
        local c = Instance.new("AngularVelocity")
        c.RelativeTo, c.Attachment0, c.Attachment1 = Enum.ActuatorRelativeTo.Attachment1, first, second
        c.AngularVelocity, c.MaxTorque, c.Parent = 4*X, 16, p
        step:Wait()
        -- Studio 0.747 velocity-movers, angular.relative, nominal Adaptive frame 145.
        p.AssemblyAngularVelocity = V(2.82842684,-2.82842684,0)
        second.CFrame = CFrame.Angles(0,0,math.rad(-15))
        step:Wait()
        near(p.AssemblyAngularVelocity,V(2.88724709,-2.79065442,0),0.00015)
    "#);
}

#[test]
fn movers_offset_plane_and_vector_share_the_impulse_radius() {
    play(r#"
        local plane,a = body()
        local vector,b = body(V(10,128,0))
        for _,case in {{plane,a,"Plane"},{vector,b,"Vector"}} do
            local part,attachment,mode = table.unpack(case)
            attachment.Position = V(1,1,0)
            local drive = Instance.new("LinearVelocity",part)
            drive.Attachment0,drive.RelativeTo = attachment,Enum.ActuatorRelativeTo.World
            drive.VelocityConstraintMode,drive.MaxForce = Enum.VelocityConstraintMode[mode],16
            drive.PrimaryTangentAxis,drive.SecondaryTangentAxis = X,Y
            drive.PlaneVelocity,drive.VectorVelocity = Vector2.new(1,0),X
        end
        step:Wait()
        -- Studio 0.747 movers/offset-cube-limits, both four-tick server takes.
        for _,part in {plane,vector} do
            near(part.AssemblyLinearVelocity,V(0.033314243,0.001070111,0),0.00002)
            near(part.AssemblyAngularVelocity,-0.048343942*Z,0.000025)
            local impulse = part.AssemblyMass * part.AssemblyLinearVelocity.Magnitude
            assert(impulse <= 16/60 + 1e-6 and impulse >= 16/60 - 5e-5, tostring(impulse))
        end
        near(plane.AssemblyLinearVelocity,vector.AssemblyLinearVelocity,1e-7)
    "#);
}

#[test]
fn movers_forces_use_the_application_point_and_the_selected_frame() {
    play(r#"
        local p,a = body()
        local q,b = body(V(4,128,0))
        local l = Instance.new("LineForce", p)
        l.Attachment0, l.Attachment1, l.Magnitude, l.MaxForce, l.ReactionForceEnabled = a,b,16,4,true
        step:Wait()
        near(p.AssemblyLinearVelocity, X/30)
        near(q.AssemblyLinearVelocity, -X/30)
        p.Position, q.Position = V(0,128,0), V(4,128,0)
        p.AssemblyLinearVelocity,q.AssemblyLinearVelocity = Vector3.zero,Vector3.zero
        l.InverseSquareLaw,l.Magnitude = true,128
        step:Wait()
        near(p.AssemblyLinearVelocity, X/120)
        near(q.AssemblyLinearVelocity, -X/120)
        l:Destroy()
        local v = Instance.new("VectorForce", p)
        a.CFrame = CFrame.new(0,1,0) * CFrame.Angles(0,0,math.pi/2)
        v.Attachment0,v.RelativeTo,v.Force = a,Enum.ActuatorRelativeTo.World,16*X
        step:Wait()
        assert(p.AssemblyAngularVelocity.Z < -0.049)
        v.ApplyAtCenterOfMass,v.RelativeTo = true,Enum.ActuatorRelativeTo.Attachment0
        p.AssemblyAngularVelocity,p.AssemblyLinearVelocity = Vector3.zero,Vector3.zero
        step:Wait()
        near(p.AssemblyLinearVelocity, Y/30, 0.0001)
        near(p.AssemblyAngularVelocity,Vector3.zero)
        v:Destroy()
        b.CFrame = CFrame.Angles(0,0,math.pi/2)
        local torque = Instance.new("Torque",p)
        torque.Attachment0,torque.Attachment1 = a,b
        torque.RelativeTo,torque.Torque = Enum.ActuatorRelativeTo.Attachment1,16*X
        step:Wait()
        near(p.AssemblyAngularVelocity,Y*0.05,0.00006)
        near(q.AssemblyAngularVelocity,Vector3.zero)
    "#);
}

#[test]
fn movers_line_force_applies_the_reaction_at_attachment_one() {
    play(r#"
        local p,a = body()
        local q,b = body(V(4,128,0))
        a.Position,b.Position = Y,Y
        local drive = Instance.new("LineForce",p)
        drive.Attachment0,drive.Attachment1 = a,b
        drive.Magnitude,drive.ApplyAtCenterOfMass,drive.ReactionForceEnabled = 16,true,true
        step:Wait()
        local direction = (4*X+Y).Unit
        near(p.AssemblyLinearVelocity,direction/30)
        near(q.AssemblyLinearVelocity,-direction/30)
        near(p.AssemblyAngularVelocity,Vector3.zero)
        near(q.AssemblyAngularVelocity,Z*direction.X*0.05,0.00006)
        drive:Destroy()
        local aligned, first = body(V(0,142,0))
        local reference, second = body(V(4,142,0))
        first.Position,second.Position = Y,Y
        local align = Instance.new("AlignPosition",aligned)
        align.Attachment0,align.Attachment1 = first,second
        align.MaxForce,align.ApplyAtCenterOfMass,align.ReactionForceEnabled = 16,true,true
        step:Wait()
        near(aligned.AssemblyAngularVelocity,Vector3.zero)
        near(reference.AssemblyLinearVelocity,-aligned.AssemblyLinearVelocity)
        assert(reference.AssemblyAngularVelocity.Z > 0)
    "#);
}

#[test]
#[ignore = "open: three-update rigid alignment reads 2.999415159 vs Studio 3; see MOVERS.md"]
fn movers_mass_normalized_alignment_and_legacy_velocity_reads() {
    play(r#"
        local p,a = body()
        step:Wait()
        local align = Instance.new("AlignPosition", p)
        align.Attachment0,align.Mode = a,Enum.PositionAlignmentMode.OneAttachment
        align.Position,align.MaxForce,align.Responsiveness = p.Position+3*X,1e6,10
        local e,v,h = 3,0,1/240
        for i=1,4 do e,v = e-h*v,v+h*(25*e-10*v) end
        step:Wait()
        near(p.AssemblyLinearVelocity,X*v)
        near(p.Position,V(v/60,128,0))
        align.RigidityEnabled,align.MaxVelocity,align.MaxForce = true,0,0
        for _=1,3 do step:Wait() end
        near(p.Position,align.Position)
        near(p.AssemblyLinearVelocity,Vector3.zero,0.0003)
        align:Destroy()
        for _, name in {"BodyVelocity","BodyAngularVelocity"} do
            local mover = Instance.new(name,p)
            local angular = name == "BodyAngularVelocity"
            local goal = if angular then "AngularVelocity" else "Velocity"
            mover[if angular then "MaxTorque" else "MaxForce"] = Vector3.one*1e6
            p.AssemblyLinearVelocity,p.AssemblyAngularVelocity = Vector3.zero,Vector3.zero
            mover.P,mover[goal] = 0,Vector3.zero
            for _=1,8 do step:Wait() end
            mover[goal] = 4*X
            step:Wait()
            near(if angular then p.AssemblyAngularVelocity else p.AssemblyLinearVelocity,3.9999745*X,0.000004)
            if not angular then near(mover:GetLastForce(),Vector3.zero) end
            mover:Destroy()
        end
        local pos = Instance.new("BodyPosition",p)
        pos.Position = p.Position + Y
        near(pos:lastForce(),Vector3.zero)
    "#);
}

#[test]
fn movers_new_velocity_drive_uses_its_own_physical_start_history() {
    play(r#"
        local fresh, old, drives = {}, {}, {}
        local function line(p)
            local c = Instance.new("LinearVelocity")
            c.Attachment0 = p:FindFirstChildOfClass("Attachment")
            c.VelocityConstraintMode = Enum.VelocityConstraintMode.Line
            c.RelativeTo, c.LineDirection = Enum.ActuatorRelativeTo.World, X
            c.MaxForce, c.LineVelocity, c.Parent = 1e6, 0, p
            return c
        end
        for i,speed in {8,80,170} do
            fresh[i],old[i] = body(V(0,128,i*10)),body(V(0,128,50+i*10))
            for _,p in {fresh[i],old[i]} do
                p.Size,p.AssemblyLinearVelocity = Vector3.one,Y*speed
            end
            drives[i] = line(old[i])
        end
        for _=1,2 do step:Wait() end
        for _,c in drives do c.Enabled = false end
        for _=1,2 do step:Wait() end
        for i=1,3 do
            line(fresh[i]).LineVelocity = 1
            drives[i].LineVelocity,drives[i].Enabled = 1,true
        end
        step:Wait()
        -- Studio 0.747 movers/velocity-startup-cadence, PH5 of both server takes.
        for i,w in {{0.981753707,3.927015072,0.00004},{1.00499904,3.880801056,0.00004},{0.999995828,3.893129376,0.00000024}} do
            near(X*fresh[i].AssemblyLinearVelocity.X,X*w[1],w[3])
            near(X*(fresh[i].Position.X*240),X*w[2],0.00025)
            near(X*old[i].AssemblyLinearVelocity.X,X,0.00002)
        end
    "#);
}

#[test]
fn movers_line_velocity_starts_at_the_offset_attachment() {
    let engine = Engine::new(Options { physics: true, mode: "play".into(), run_context: crate::RunContext::Server, local_player: false, ..Options::default() }).unwrap();
    let lua = mlua::Lua::new();
    crate::lua::start(&lua, &engine).unwrap();
    super::super::set_test_clock(&engine, Some(3), None);
    crate::world::tests::run(&lua, &engine, r#"
        workspace.Gravity = 0
        for i,axis in {Vector3.xAxis, Vector3.yAxis} do
            local p = Instance.new("CornerWedgePart")
            p.Name, p.Size = "Wedge"..i, Vector3.new(0.5, 0.2, 1.5)
            p.CustomPhysicalProperties, p.CanCollide = PhysicalProperties.new(0.1, 0.125, 1, 0, 50), false
            p.CFrame, p.Parent = CFrame.new(0, 12, 8*i)*CFrame.Angles(0, math.rad(-45), math.rad(90)), workspace
            local a = Instance.new("Attachment", p)
            a.Position = Vector3.new(-0.5, 0, 0.5)
            local drive = Instance.new("LinearVelocity")
            drive.Attachment0, drive.RelativeTo = a, Enum.ActuatorRelativeTo.World
            drive.VelocityConstraintMode, drive.LineDirection = Enum.VelocityConstraintMode.Line, axis
            drive.LineVelocity, drive.MaxForce, drive.Parent = if i == 1 then -12 else 2, 2000, p
        end
    "#);
    crate::scheduler::step(&lua, &engine, Some(1.0 / 240.0)).unwrap();
    crate::world::tests::run(&lua, &engine, r#"
        for i,want in {Vector3.new(-0.00400517,0,0), Vector3.new(0,0.00192866,0)} do
            local p = workspace["Wedge"..i]
            local impulse = p.AssemblyMass*p.AssemblyLinearVelocity
            assert((impulse-want).Magnitude < 0.000002, tostring(impulse))
        end
    "#);
}

#[test]
fn movers_rotating_line_impulses_reflect_across_the_attachment_plane() {
    play(r#"
        local function drive(sign)
            local p,a = body(V(0,128,8*sign))
            p.AssemblyAngularVelocity = 24*Z
            a.Position = sign*Z
            local c = Instance.new("LinearVelocity")
            c.Attachment0,c.RelativeTo = a,Enum.ActuatorRelativeTo.Attachment0
            c.VelocityConstraintMode = Enum.VelocityConstraintMode.Line
            c.LineDirection,c.LineVelocity,c.MaxForce = X,3,1e6
            c.Parent = p
            return p
        end
        local plus,minus = drive(1),drive(-1)
        for _=1,5 do
            step:Wait()
            local v,w = plus.AssemblyLinearVelocity,plus.AssemblyAngularVelocity
            assert(v.Magnitude > 0.1 and w.Magnitude > 10)
            near(minus.AssemblyLinearVelocity,V(v.X,v.Y,-v.Z),1e-6)
            near(minus.AssemblyAngularVelocity,V(-w.X,-w.Y,w.Z),1e-6)
        end
    "#);
}

#[test]
fn movers_linear_velocity_uses_attachment_axes_and_point_velocity() {
    play(r#"
        local p,a = body()
        local q,b = body(V(5,128,0))
        q.Anchored = true
        a.CFrame = CFrame.new(0,1,0) * CFrame.Angles(0,0,math.pi/2)
        b.CFrame = CFrame.Angles(0,math.pi/2,0)
        local l = Instance.new("LinearVelocity",p)
        l.Attachment0,l.Attachment1,l.ForceLimitsEnabled = a,b,false
        l.VelocityConstraintMode,l.LineDirection,l.LineVelocity = Enum.VelocityConstraintMode.Line,Z,3
        step:Wait()
        assert(p.AssemblyAngularVelocity.X > 0.1 and p.AssemblyLinearVelocity.Z < 2.9)
        local point = p:GetVelocityAtPosition(a.WorldPosition)
        assert(math.abs(point.Z-3) < 0.03,tostring(point))
        p.CFrame,p.AssemblyLinearVelocity,p.AssemblyAngularVelocity = CFrame.new(0,128,0),Vector3.zero,Vector3.zero
        a.CFrame = CFrame.Angles(0,0,math.pi/2)
        l.RelativeTo = Enum.ActuatorRelativeTo.Attachment0
        step:Wait()
        near(p.AssemblyLinearVelocity,3*Y)
        p.AssemblyLinearVelocity = Vector3.zero
        l.VelocityConstraintMode,l.RelativeTo = Enum.VelocityConstraintMode.Plane,Enum.ActuatorRelativeTo.Attachment1
        l.PrimaryTangentAxis,l.SecondaryTangentAxis,l.PlaneVelocity = Z,X,Vector2.new(3,2)
        step:Wait()
        near(p.AssemblyLinearVelocity,V(0,2,-3))
    "#);
}

#[test]
fn movers_body_position_default_damping_stays_stable_after_reversal() {
    play(r#"
        local p = body()
        local c = Instance.new("BodyPosition",p)
        c.MaxForce,c.Position = Vector3.one*1e8,p.Position+3*X
        for _=1,45 do step:Wait() end
        assert(p.Position.X > 2.3 and p.Position.X < 2.7,tostring(p.Position))
        c.Position = V(-1,128,0)
        step:Wait()
        assert(p.AssemblyLinearVelocity.X < -5 and p.AssemblyLinearVelocity.X > -14,tostring(p.AssemblyLinearVelocity))
        for _=1,44 do step:Wait() end
        assert(p.Position.X < -0.3 and p.Position.X > -0.6,tostring(p.Position))
    "#);
}

#[test]
fn movers_align_position_caps_radial_and_transverse_forces_independently() {
    play(r#"
        local p, a = body()
        a.Position = Y
        step:Wait()
        -- Studio 0.747 alignment, pos.offset at frame 39 of the second Adaptive take.
        p.CFrame = CFrame.new(0.444162309,128.162796,0) * CFrame.fromAxisAngle(Z,-0.5973171)
        p.AssemblyLinearVelocity = V(1.3156594,0.763968587,0)
        p.AssemblyAngularVelocity = -1.5209018*Z
        local c = Instance.new("AlignPosition")
        c.Mode, c.Attachment0 = Enum.PositionAlignmentMode.OneAttachment, a
        c.Position, c.Responsiveness, c.MaxForce, c.MaxVelocity = V(3,129,0),10,16,100
        c.Parent = p
        step:Wait()
        near(p.AssemblyLinearVelocity,V(1.34881902,0.797474742,0),0.00003)
        near(p.AssemblyAngularVelocity,-1.53246176*Z,0.00006)
    "#);
}

#[test]
fn movers_alignment_samples_each_physical_interval_in_adaptive_and_fixed() {
    let source = r#"
        local p,a = body()
        if warmed then step:Wait() end
        local c = Instance.new("AlignPosition",p)
        c.Attachment0,c.Mode,c.Position = a,Enum.PositionAlignmentMode.OneAttachment,p.Position+3*X
        c.MaxForce,c.MaxVelocity,c.Responsiveness = 1e9,1e6,150
        local x,v = 0,0
        for _,ticks in intervals do
            local e = 3-x
            for _=1,ticks do
                e,v = e-v/240,v+(5625*e-150*v)/240
            end
            x += v*ticks/240
        end
        step:Wait()
        near(p.Position,V(x,128,0),0.0002)
        near(p.AssemblyLinearVelocity,v*X,0.001)
    "#;
    // The newborn crosses its size-dependent speed threshold at its second fine start. The next
    // eligible slot uses 120 Hz. Fixed continues to take four physical starts.
    for (fixed, warmed, intervals) in [(false, false, "{1,1,2}"), (false, true, "{2,2}"),
        (true, false, "{1,1,1,1}"), (true, true, "{1,1,1,1}")] {
        play_with_stepping(&format!("local intervals, warmed = {intervals}, {warmed}\n{source}"), fixed);
    }
}

#[test]
fn movers_rigid_alignment_caps_pose_correction_and_preserves_zero_speed() {
    let source = r#"
        local p,a = body()
        local q,b = body(V(10,128,0))
        local position = Instance.new("AlignPosition",p)
        position.Attachment0,position.Mode,position.Position = a,Enum.PositionAlignmentMode.OneAttachment,p.Position+3*X
        position.RigidityEnabled,position.MaxForce,position.MaxVelocity = true,0,0
        local rotation = Instance.new("AlignOrientation",q)
        rotation.Attachment0,rotation.Mode = b,Enum.OrientationAlignmentMode.OneAttachment
        rotation.CFrame = CFrame.Angles(math.pi/6,0,0)
        rotation.RigidityEnabled,rotation.MaxTorque,rotation.MaxAngularVelocity = true,0,0
        step:Wait()
        near(p.Position,V(1.19870222,128,0),0.00012)
        near(q.CFrame.UpVector,CFrame.Angles(0.20913473,0,0).UpVector,0.0005)
        near(p.AssemblyLinearVelocity,Vector3.zero)
        near(q.AssemblyAngularVelocity,Vector3.zero)
        for _=1,3 do step:Wait() end
        near(p.Position,position.Position)
        near(q.CFrame.UpVector,rotation.CFrame.UpVector)
        near(p.AssemblyLinearVelocity,Vector3.zero)
        near(q.AssemblyAngularVelocity,Vector3.zero)
    "#;
    for fixed in [false, true] { play_with_stepping(source, fixed); }
}

#[test]
fn a_rigid_alignment_does_not_fall_asleep_before_its_goal() {
    play(r#"
        local p, a = body()
        local c = Instance.new("AlignPosition")
        c.Mode, c.Attachment0, c.RigidityEnabled = Enum.PositionAlignmentMode.OneAttachment, a, true
        c.Position = p.Position + 60*X
        c.Parent = p
        for _ = 1, 120 do step:Wait() end
        near(p.Position, c.Position, 0.01)
    "#);
}

#[test]
fn movers_rigid_position_uses_the_midpoint_and_the_body_inertia() {
    // Both Studio 0.747 rigid-position-size takes recorded four fine starts here.
    play_with_stepping(r#"
        local function align(z, size, dir, pair)
            local p,a = body(V(0,128,z))
            p.Size = size
            local start = p.Position
            local drive = Instance.new("AlignPosition")
            drive.Attachment0,drive.ApplyAtCenterOfMass,drive.RigidityEnabled = a,true,true
            if pair then
                local anchor,b = body(start+24*dir)
                anchor.Anchored,drive.Attachment1 = true,b
            else
                drive.Mode,drive.Position = Enum.PositionAlignmentMode.OneAttachment,start+24*dir
            end
            drive.Parent = p
            local torque = Instance.new("Torque",p)
            torque.Attachment0,torque.RelativeTo = a,Enum.ActuatorRelativeTo.World
            torque.Torque = X*(p.AssemblyMass*(size.Y^2+size.Z^2)*2)
            return p
        end
        local long = align(0,V(4,1,1),X,false)
        local across = align(8,V(1,4,1),X,true)
        local turn = align(16,V(1,4,1),Y,false)
        step:Wait()
        assert(math.abs(long.Position.X-1.19490552) < 0.00001)
        assert(math.abs(across.Position.X-1.180511) < 0.00001)
        assert(math.abs(turn.Position.Y-129.194906) < 0.00006)
        near(long.AssemblyAngularVelocity,X*0.39987183,0.00001)
        near(turn.AssemblyAngularVelocity,X*0.00412410,0.00001)
        near(turn.AssemblyLinearVelocity,-Z*0.04763359,0.000012)
    "#, true);
}

#[test]
fn movers_rigid_goal_edit_caps_travel_at_the_physical_step_duration() {
    let source = r#"
        local arms = {}
        for i, gap in {3, 24} do
            local p, a = body(V(0,128,8*i))
            p.Size = Vector3.one
            local torque = Instance.new("Torque", p)
            torque.Attachment0, torque.RelativeTo = a, Enum.ActuatorRelativeTo.World
            torque.Torque = X*(p.AssemblyMass/2)
            local drive = Instance.new("AlignPosition")
            drive.Attachment0, drive.ApplyAtCenterOfMass, drive.RigidityEnabled = a, true, true
            local anchor
            if i == 1 then
                drive.Mode, drive.Position = Enum.PositionAlignmentMode.OneAttachment, p.Position
            else
                local fixed, reference = body(p.Position)
                fixed.Anchored, drive.Attachment1, anchor = true, reference, fixed
            end
            drive.Parent = p
            arms[i] = {part = p, drive = drive, anchor = anchor, gap = gap}
        end
        for _=1,24 do step:Wait() end
        for _,arm in arms do
            arm.before = arm.part.CFrame
            arm.spin = arm.part.AssemblyAngularVelocity.X
            local goal = arm.part.Position + X*arm.gap
            if arm.anchor then arm.anchor.Position = goal else arm.drive.Position = goal end
        end
        -- Studio 0.751, aligned start. One tick publishes the coarse result.
        -- With four ticks, the correction promotes both arms after that first
        -- start. The coarse kick survives, followed by three fine kicks.
        local ticks = math.round(step:Wait()*240)
        assert(ticks == expectedTicks)
        local distances = if ticks == 1 then {1.19826245, 1.16527486} else {1.19840503, 1.16644704}
        for i, distance in distances do
            local arm = arms[i]
            local spin = arm.spin*(0.95^(1/60)) + 3/60
            local angle = if ticks == 1 then spin/60 else spin/240
            for _=2,ticks do
                spin = spin*(0.95^(1/240)) + 3/240
                angle += spin/240
            end
            near(arm.part.Position - arm.before.Position, X*distance, 0.00001)
            near(arm.part.AssemblyLinearVelocity, Vector3.zero)
            near(arm.part.AssemblyAngularVelocity, X*spin, 0.00001)
            near(arm.before:ToObjectSpace(arm.part.CFrame).UpVector, CFrame.Angles(angle,0,0).UpVector, 0.00001)
        end
    "#;
    for ticks in [1, 4] {
        play_ticks(&format!("local expectedTicks = {ticks}\n{source}"), false, ticks);
    }
}

#[test]
fn movers_wake_a_sleeping_member_and_follow_it_across_assembly_changes() {
    play(r#"
        local p,a = body()
        local q,b = body(V(4,128,0))
        local weld = Instance.new("WeldConstraint",p)
        weld.Part0,weld.Part1 = p,q
        for _=1,60 do step:Wait() end
        local l = Instance.new("LinearVelocity",q)
        l.VectorVelocity,l.ForceLimitsEnabled,l.Attachment0 = X*4,false,b
        step:Wait()
        near(p.AssemblyLinearVelocity,4*X)
        near(q.AssemblyLinearVelocity,4*X)
        local function follows(target, former)
            step:Wait()
            assert(target.AssemblyLinearVelocity.Y > 1)
            near(former.AssemblyLinearVelocity,Vector3.zero)
            for _=1,2 do step:Wait() end
            near(target.AssemblyLinearVelocity,Y*2)
            near(former.AssemblyLinearVelocity,Vector3.zero)
        end
        weld:Destroy()
        p.AssemblyLinearVelocity,q.AssemblyLinearVelocity = Vector3.zero,Vector3.zero
        l.VectorVelocity = Y*2
        follows(q,p)
        b.Parent = p
        q.AssemblyLinearVelocity = Vector3.zero
        follows(p,q)
        l.Enabled = false
        p.AssemblyLinearVelocity = Vector3.zero
        for _=1,60 do step:Wait() end
        l.Enabled = true
        step:Wait()
        near(p.AssemblyLinearVelocity,Y*2)
    "#);
}

#[test]
fn movers_look_at_couples_point_translation_to_the_angular_servo() {
    play(r#"
        local p, a = body()
        step:Wait()
        -- Studio 0.747 control-edge-cases, look.typeLast, second take, frames 2 to 3.
        p.CFrame = CFrame.new(-0.00154193735,128.001831,0.000957765558,
            0.0000609617622,-0.00330965081,0.00643722864,0.999973796)
        p.AssemblyLinearVelocity = V(-0.0563924983,0.0673081055,0.0346004963)
        p.AssemblyAngularVelocity = V(0.00283470284,-0.240132660,0.471769601)
        local c = Instance.new("AlignOrientation")
        c.Mode, c.Attachment0 = Enum.OrientationAlignmentMode.OneAttachment, a
        c.AlignType, c.LookAtPosition = Enum.AlignType.PrimaryAxisLookAt, V(3,130,1)
        c.Responsiveness, c.Parent = 10, p
        step:Wait()
        near(p.AssemblyLinearVelocity,V(-0.0744091719,0.0890279263,0.0452887267),0.00003)
        near(p.AssemblyAngularVelocity,V(0.00231908774,-0.315048307,0.623156309),0.00003)
    "#);
}

#[test]
fn movers_primary_parallel_resists_signed_twist_using_the_previous_impulse() {
    play(r#"
        local function arm(height, sign, limit)
            local p, a = body(V(0,height,0))
            p.CFrame *= CFrame.Angles(0,0,0.25)
            local c = Instance.new("AlignOrientation",p)
            c.Mode,c.AlignType = Enum.OrientationAlignmentMode.OneAttachment,Enum.AlignType.PrimaryAxisParallel
            c.Attachment0,c.CFrame = a,CFrame.identity
            c.Responsiveness,c.MaxTorque,c.MaxAngularVelocity = 10,limit,100
            p.AssemblyAngularVelocity = V(2*sign,1,-0.4)
            return p
        end
        local drives = {arm(100,1,1e5),arm(108,-1,1e5),arm(116,1,16)}
        local function speeds()
            return {drives[1].AssemblyAngularVelocity,drives[2].AssemblyAngularVelocity,drives[3].AssemblyAngularVelocity}
        end
        step:Wait()
        step:Wait()
        local before = speeds()
        step:Wait()
        local previous = speeds()
        step:Wait()
        local current = speeds()
        local decay = 0.95^(1/60)
        for i = 1,3 do
            local delta = previous[i] - before[i]*decay
            local transverse = V(0,delta.Y,delta.Z).Magnitude
            local loss = math.sign(previous[i].X)*(previous[i].X*decay-current[i].X)
            assert(transverse > 0.01 and math.abs(loss - 0.02*transverse) < 0.00005)
        end
        -- At frame three the two measured tangent components gave a combined 18.39 torque units.
        local limited = previous[3] - before[3]*decay
        assert(V(0,limited.Y,limited.Z).Magnitude * (16/3)*60 > 16.1)
    "#);
}

#[test]
fn movers_primary_parallel_suppresses_transverse_spin_about_the_goal() {
    play(r#"
        local p, a = body()
        a.CFrame = CFrame.new(0,1,0) * CFrame.Angles(0,0,math.rad(30))
        step:Wait()
        -- Studio 0.747 alignment, PrimaryAxisParallel, Adaptive A reactivation at frame 179.
        p.CFrame = CFrame.new(0,115.18837,0,0.0247813658,0.0516933762,-0.0913629638,0.994166218)
        p.AssemblyAngularVelocity = V(0.14931567,1.00879312,-0.859977126)
        local c = Instance.new("AlignOrientation")
        c.Mode, c.Attachment0 = Enum.OrientationAlignmentMode.OneAttachment, a
        c.AlignType = Enum.AlignType.PrimaryAxisParallel
        c.CFrame, c.Responsiveness, c.Parent = CFrame.Angles(math.rad(30),0,math.rad(20)),10,p
        step:Wait()
        near(p.AssemblyAngularVelocity,V(0.0970888436,0.59839195,0.133660555),0.0007)
    "#);
}

#[test]
fn movers_perpendicular_axis_uses_the_measured_velocity_feedback() {
    play(r#"
        local p, a = body()
        step:Wait()
        -- Studio 0.747 alignment, PrimaryAxisPerpendicular, second take, frames 11 to 12.
        p.CFrame = CFrame.new(0,128,0,0,0.0799287102,-0.138440563,0.987140117)
        p.AssemblyAngularVelocity = V(0,1.11779833,-1.93608284)
        local c = Instance.new("AlignOrientation")
        c.Mode, c.Attachment0 = Enum.OrientationAlignmentMode.OneAttachment, a
        c.AlignType, c.CFrame = Enum.AlignType.PrimaryAxisPerpendicular, CFrame.Angles(math.rad(30),0,math.rad(20))
        c.Responsiveness, c.Parent = 10, p
        step:Wait()
        near(p.AssemblyAngularVelocity,V(0,1.11621952,-1.93334770),0.00004)
    "#);
}

#[test]
fn movers_compound_alignment_tracks_the_shortest_world_rotation() {
    play(r#"
        local p,a = body()
        p.CFrame = p.CFrame * CFrame.Angles(0,0.3,0)
        step:Wait()
        local c = Instance.new("AlignOrientation",p)
        c.Mode,c.Attachment0 = Enum.OrientationAlignmentMode.OneAttachment,a
        c.CFrame,c.Responsiveness,c.MaxTorque = CFrame.Angles(math.pi/6,0,math.pi/9),10,1e6
        local axis,e = (c.CFrame*p.CFrame.Rotation:Inverse()):ToAxisAngle()
        local w,h = 0,1/240
        for i=1,4 do e,w = e+h*w,w+h*(25*e-10*w) end
        step:Wait()
        near(p.AssemblyAngularVelocity,axis*w,0.0001)
    "#);
}

/// Studio 0.751 (studio_physics_align_axes): writing the second axis stores the cross of
/// the old and new secondary axes in Z. An Attachment has its own, orthogonal frame rule.
#[test]
fn movers_orientation_stores_the_two_written_directions() {
    play(r#"
        local c = Instance.new("AlignOrientation")
        local position = V(1, 2, 3)
        c.CFrame = CFrame.new(position)
        c.PrimaryAxis = V(1, 2, 1)
        near(c.PrimaryAxis, V(1, 2, 1).Unit)
        near(c.SecondaryAxis, V(-2, 1, 0).Unit)
        local before = c.SecondaryAxis
        c.SecondaryAxis = Y
        near(c.CFrame.ZVector, before:Cross(c.SecondaryAxis))
        near(c.CFrame.Position, position)
        c.CFrame = CFrame.identity
        c.SecondaryAxis = 2 * Y
        near(c.CFrame.ZVector, Vector3.zero)
        c.SecondaryAxis = X + Z * 0.0001
        near(c.SecondaryAxis, Y)
        c.SecondaryAxis = X + Z * 0.0002
        near(c.SecondaryAxis, Z)
        near(c.CFrame.ZVector, X)
        local attachment = Instance.new("Attachment")
        attachment.SecondaryAxis = Z
        near(attachment.CFrame.ZVector, -Y)
    "#);
}

/// A shallow rotation about Y starts about X below the measured 0.001 sine threshold.
/// Keep the roots moving to distinguish the small-angle brake from sleep.
#[test]
fn movers_orientation_resolves_tiny_turns_and_uses_both_goal_axes() {
    play(r#"
        local function drive(goal, byAxes)
            local p, a = body()
            p.AssemblyLinearVelocity = X * 2
            local c = Instance.new("AlignOrientation")
            c.Mode, c.Attachment0 = Enum.OrientationAlignmentMode.OneAttachment, a
            c.MaxTorque, c.Responsiveness = 1e6, 50
            if byAxes then
                c.PrimaryAxis, c.SecondaryAxis = goal.XVector, goal.YVector
            else
                c.CFrame = goal
            end
            c.Parent = p
            return p
        end
        local small = drive(CFrame.Angles(0, math.rad(0.008), 0))
        local nearY = drive(CFrame.Angles(0, math.rad(0.04), 0))
        local turns = drive(CFrame.Angles(0, math.rad(0.08), 0))
        local goal = CFrame.Angles(0.4, 0.8, -0.3)
        local direct, axes = drive(goal), drive(goal, true)
        step:Wait()
        near(small.AssemblyAngularVelocity, Vector3.zero, 1e-5)
        assert(nearY.AssemblyAngularVelocity.X > 0.001 and math.abs(nearY.AssemblyAngularVelocity.Y) < 0.0001)
        assert(turns.AssemblyAngularVelocity.Y > 0.001)
        near(direct.AssemblyAngularVelocity, axes.AssemblyAngularVelocity)
        for _ = 1, 60 do step:Wait() end
        near(axes.CFrame.XVector, goal.XVector, 0.002)
        near(axes.CFrame.YVector, goal.YVector, 0.002)
    "#);
}

#[test]
fn movers_orientation_aliases_and_assembly_membership() {
    play(r#"
        local p,a = body()
        local q,b = body()
        local c = Instance.new("AlignOrientation",p)
        c.Attachment0,c.Attachment1 = a,b
        assert(c.Active)
        c.PrimaryAxisOnly = true
        assert(c.AlignType == Enum.AlignType.Parallel and c.PrimaryAxisOnly)
        c.AlignType = Enum.AlignType.Parallel
        assert(not c.PrimaryAxisOnly)
        c.Mode,c.RigidityEnabled = Enum.OrientationAlignmentMode.OneAttachment,true
        local pose = CFrame.new(-2,129,4) * CFrame.Angles(math.pi/6,0,0)
        c.CFrame = pose
        near(c.LookAtPosition,pose.Position)
        c.LookAtPosition = V(3,130,1)
        near(c.CFrame.Position,c.LookAtPosition)
        near(c.CFrame.UpVector,pose.UpVector)
        for _=1,3 do step:Wait() end
        near(p.CFrame.UpVector,c.CFrame.UpVector)
        c.Mode = Enum.OrientationAlignmentMode.TwoAttachment
        local weld = Instance.new("WeldConstraint",p)
        weld.Part0,weld.Part1 = p,q
        assert(not c.Active)
        weld:Destroy()
        assert(c.Active)
        local other = Instance.new("WorldModel",workspace)
        q.Parent = other
        assert(not c.Active)
        q.Parent = workspace
        assert(c.Active)
        local ok = pcall(function() c:GetDebugAppliedTorque(0) end)
        assert(not ok)
    "#);
}

#[test]
fn movers_body_gyro_caps_acceleration_and_tracks_compound_rotation() {
    play_with_stepping(r#"
        -- The compound trace resumes an existing gyro at native frame 186.
        local cube = body()
        local g = Instance.new("BodyGyro",cube)
        g.P,g.D = 0,0
        step:Wait()

        local block = {}
        for i,axis in {X,Y,Z} do
            local p = body(V(12*i,128,0))
            p.Size = V(2,4,6)
            local g = Instance.new("BodyGyro",p)
            g.P,g.D,g.MaxTorque = 10000,16,V(16,8,4)
            g.CFrame = CFrame.fromAxisAngle(axis,math.pi/6)
            block[i] = p
        end
        local spin = body(V(48,128,0))
        spin.Size = V(2,4,6)
        local av = Instance.new("BodyAngularVelocity",spin)
        av.AngularVelocity,av.MaxTorque = V(4,4,4),V(16,8,4)

        -- Fixed B legacy-movers, gyro.elastic immediately before its frame-186 sample.
        cube.CFrame = CFrame.new(0,128,0,
            0.957699761,-0.201563961,0.205385337,
            -0.030767094,0.637904373,0.769500745,
            -0.286119823,-0.743269790,0.604719328)
        cube.AssemblyAngularVelocity = V(2.81625175,-0.510774255,0.260447711)
        g.P,g.D,g.MaxTorque = 64,0,V(100000,100000,100000)
        g.CFrame = CFrame.Angles(-math.pi/12,0,0)
        step:Wait()

        near(block[1].AssemblyAngularVelocity,0.266581237*X)
        near(block[2].AssemblyAngularVelocity,0.133290589*Y)
        near(block[3].AssemblyAngularVelocity,0.0666452944*Z)
        near(spin.AssemblyAngularVelocity,V(0.0012816434,0.0008330574,0.0008330729),1e-5)
        near(cube.AssemblyAngularVelocity,V(3.44697881,-0.759590745,0.272412777),0.00025)
    "#, true);
}

#[test]
fn movers_legacy_position_gyro_and_local_thrust() {
    play(r#"
        local p = body()
        local heavy = body()
        heavy.CustomPhysicalProperties = PhysicalProperties.new(2,0,0)
        local pos = Instance.new("BodyPosition",p)
        pos.P,pos.D,pos.MaxForce,pos.Position = 64,16,Vector3.one*1e6,p.Position+3*X
        local other = pos:Clone()
        other.Parent = heavy
        step:Wait()
        near(p.AssemblyLinearVelocity,heavy.AssemblyLinearVelocity)
        assert(p.AssemblyLinearVelocity.X > 2.8)
        near(pos:GetLastForce(),Vector3.zero)
        pos.Parent = nil
        other:Destroy()
        p.AssemblyLinearVelocity = Vector3.zero
        local gyro = Instance.new("BodyGyro",p)
        gyro.P,gyro.D,gyro.MaxTorque,gyro.CFrame = 10000,16,16*X,CFrame.Angles(math.pi/6,0,0)
        step:Wait()
        -- Studio 0.747 capped BodyGyro applies 16 rad/s² to both densities.
        near(p.AssemblyAngularVelocity,X*(16/60),0.00011)
        gyro:Destroy()
        p.CFrame,p.AssemblyAngularVelocity = CFrame.new(0,128,0)*CFrame.Angles(0,0,math.pi/2),Vector3.zero
        local force = Instance.new("BodyForce",p)
        force.Force = X*16
        local thrust = Instance.new("BodyThrust",p)
        thrust.Location,thrust.Force = Y,X*16
        step:Wait()
        near(p.AssemblyLinearVelocity,(X+Y)/30,0.0001)
        assert(p.AssemblyAngularVelocity.Z < -0.049)
        thrust.Parent,force.Parent = nil,nil
        local stored = p.AssemblyLinearVelocity
        step:Wait()
        near(p.AssemblyLinearVelocity,stored)
    "#);
}

#[test]
fn movers_gyro_samples_its_first_command_at_the_body_rate() {
    let request = glam::Vec3::X * (3000.0 * (384.0_f32 / 500.0).powi(2) * 1.0_f32.to_radians().sin() / 240.0);
    let cap = glam::Vec3::splat(f32::INFINITY);
    for (hz, expected) in [(240.0, 0.1130319), (120.0, 0.1203609), (60.0, 0.08640779)] {
        let increment = super::startup::initial_gyro_increment(request, cap, 1.0 / hz, true);
        assert!((increment.x - expected).abs() < 0.000002);
    }
    play(r#"
        local p = body()
        p.AssemblyLinearVelocity = Y*8
        for _=1,4 do step:Wait() end
        p.AssemblyAngularVelocity = Vector3.zero
        local gyro = Instance.new("BodyGyro")
        gyro.CFrame,gyro.P,gyro.D = p.CFrame*CFrame.Angles(math.rad(1),0,0),3000,500
        gyro.MaxTorque,gyro.Parent = X*1000000,p
        step:Wait()
        near(p.AssemblyAngularVelocity,X*0.08640779,0.000002)
        gyro.MaxTorque = X*2000000
        step:Wait()
        near(p.AssemblyAngularVelocity,X*0.066195,0.00015)
    "#);
}

#[test]
fn movers_body_gyro_high_damping_matches_measured_coarse_steps() {
    play(r#"
        -- Studio 0.747 legacy-angular-gains, native pitch and spin at frames 43 and 44.
        local samples = {
            {500, -0.045174241, 0.302082479, 0.408279896},
            {700, -0.038554489, 0.129558921, 0.198238075},
            {1250, -0.018196686, 0.021507122, 0.049690701},
        }
        local parts = {}
        for i,sample in samples do
            local p = body(V(8*i,128,0))
            p.CFrame = CFrame.new(p.Position)*CFrame.Angles(sample[2],0,0)
            local gyro = Instance.new("BodyGyro")
            gyro.P,gyro.D,gyro.CFrame = 3000,sample[1],p.CFrame
            gyro.Parent = p
            parts[i] = p
        end
        step:Wait()
        step:Wait()
        for i,sample in samples do
            local p = parts[i]
            p.AssemblyAngularVelocity = X*sample[3]
            p.BodyGyro.CFrame = CFrame.Angles(math.rad(2),0,0)
        end
        step:Wait()
        for i,sample in samples do near(parts[i].AssemblyAngularVelocity,X*sample[4],0.000015) end
    "#);
}

#[test]
fn movers_rocket_fires_aborts_and_rearms_after_target_change() {
    play(r#"
        local p = body()
        local r = Instance.new("RocketPropulsion",p)
        r.TargetOffset,r.TargetRadius,r.MaxThrust = p.Position - 10*Z,12,16
        local reached = 0
        r.ReachedTarget:Connect(function() reached += 1 end)
        step:Wait()
        near(p.AssemblyLinearVelocity,Vector3.zero)
        r:Fire()
        step:Wait()
        step:Wait()
        assert(reached == 1 and p.AssemblyLinearVelocity.Z < -0.03)
        r.TargetOffset = p.Position - 9*Z
        step:Wait()
        step:Wait()
        assert(reached == 2,tostring(reached))
        r:Abort()
        local v = p.AssemblyLinearVelocity
        step:Wait()
        near(p.AssemblyLinearVelocity,v)
        assert(reached == 2)
        r:Fire()
        step:Wait()
        step:Wait()
        assert(reached == 2)

        p.AssemblyLinearVelocity = Vector3.zero
        workspace.Gravity = 24
        r.TargetOffset,r.TargetRadius = p.Position - 10*Z,1
        r:Fire()
        step:Wait()
        near(p.AssemblyLinearVelocity,V(0,-22/60,0))
        workspace.Gravity = 0
        p.CFrame,p.AssemblyLinearVelocity,p.AssemblyAngularVelocity = CFrame.new(p.Position),Vector3.zero,Vector3.zero
        r.MaxThrust,r.MaxSpeed = 4000,30
        r.TurnP,r.TurnD,r.MaxTorque = 64,16,Vector3.one*4
        r.TargetOffset = p.Position + V(10,0,-10)
        local origin = p.Position
        step:Wait()
        near(p.AssemblyLinearVelocity,V(5.892557,0,-5.892557))
        near(p.Position-origin,V(0.09820929,0,-0.09820929))
        near(p.AssemblyAngularVelocity,V(0,-0.03969723,0))
    "#);
}

#[test]
fn movers_rocket_reached_target_uses_the_listeners_connected_at_heartbeat() {
    play(r#"
        local run = game:GetService("RunService")
        local p = body()
        local rocket = Instance.new("RocketPropulsion",p)
        rocket.TargetOffset,rocket.TargetRadius = p.Position - 100*Z,1
        rocket.MaxSpeed,rocket.MaxThrust,rocket.CartoonFactor = 10,16,1
        p.AssemblyLinearVelocity = -2*Z
        local phase,seen,start = "setup",{},p.Position.Z
        local function listen(label)
            return rocket.ReachedTarget:Connect(function()
                assert(phase == "heartbeat" and p.Position.Z < start)
                seen[label] = (seen[label] or 0) + 1
            end)
        end
        listen("before")
        local removePost,removeBeat = listen("throughPre"),listen("throughPost")
        rocket:Fire()
        run.PreSimulation:Once(function()
            phase,start = "pre",p.Position.Z
            listen("fromPre")
            rocket.TargetRadius = 200
            run.PostSimulation:Once(function()
                phase = "post"
                listen("fromPost")
                removePost:Disconnect()
            end)
            run.Heartbeat:Once(function()
                phase = "heartbeat"
                listen("fromHeartbeat")
                removeBeat:Disconnect()
            end)
        end)
        step:Wait()
        step:Wait()
        assert(seen.before == 1 and seen.fromPre == 1 and seen.fromPost == 1 and seen.fromHeartbeat == 1)
        assert(seen.throughPre == nil and seen.throughPost == nil)
    "#);
}

#[test]
fn movers_rocket_steering_leaves_forward_roll_free() {
    play(r#"
        local function launch(x, spin, damping)
            local p = body(V(x,128,0))
            p.AssemblyAngularVelocity = spin
            local r = Instance.new("RocketPropulsion",p)
            r.TargetOffset,r.TargetRadius = p.Position - 100*Z,1
            r.MaxThrust,r.CartoonFactor,r.TurnP,r.TurnD = 16,1,0,damping
            r:Fire()
            return p
        end
        local roll = launch(0,3*Z,128)
        local control = launch(10,3*Z,0)
        local transverse = launch(20,3*Y,128)
        for i = 1,4 do
            step:Wait()
            near(roll.AssemblyAngularVelocity,control.AssemblyAngularVelocity)
        end
        assert(roll.AssemblyAngularVelocity.Z > 2.98)
        assert(transverse.AssemblyAngularVelocity.Y < 2)
        local torque = Instance.new("Torque", roll)
        torque.Attachment0 = roll:FindFirstChildOfClass("Attachment")
        torque.RelativeTo,torque.Torque = Enum.ActuatorRelativeTo.World,16*Z
        for i = 1,4 do step:Wait() end
        local gained = roll.AssemblyAngularVelocity.Z - control.AssemblyAngularVelocity.Z
        assert(gained > 0.19 and gained < 0.21, tostring(gained))
    "#);
}

#[test]
fn movers_rocket_zero_speed_and_coincident_target() {
    play(r#"
        local driven = body()
        local coincident = body(V(10,128,0))
        step:Wait()
        local moving = Instance.new("RocketPropulsion",driven)
        moving.MaxThrust,moving.MaxSpeed,moving.TargetOffset = 16,0,driven.Position+100*X
        local singular = Instance.new("RocketPropulsion",coincident)
        singular.MaxThrust,singular.CartoonFactor,singular.TargetOffset = 16,1,coincident.Position
        local reached = 0
        singular.ReachedTarget:Connect(function() reached += 1 end)
        moving:Fire()
        singular:Fire()
        step:Wait()
        near(driven.AssemblyLinearVelocity,X/30)
        local spin = coincident.AssemblyAngularVelocity
        assert(spin.X ~= spin.X and reached == 0)
        step:Wait()
        near(driven.AssemblyLinearVelocity,X*0.0666296333,0.000002)
        assert(reached == 0 and moving.MaxSpeed == 0)
        moving.MaxSpeed = 0.25
        local before = driven.AssemblyLinearVelocity.X
        step:Wait()
        near(driven.AssemblyLinearVelocity,X*(before+(1-before^2)/30),0.000002)
        assert(moving.MaxSpeed == 0.25)
    "#);
}

#[test]
fn movers_rocket_terminal_thrust_preserves_position_at_invalid_writeback() {
    let engine = Engine::new(Options { physics: true, mode: "play".into(), run_context: crate::RunContext::Server, local_player: false, ..Options::default() }).unwrap();
    let lua = mlua::Lua::new();
    crate::lua::start(&lua, &engine).unwrap();
    super::super::set_test_clock(&engine, Some(0), None);
    crate::world::tests::run(&lua, &engine, r#"
        workspace.Gravity = 0
        local function launch(name, factor)
            local p = Instance.new("Part")
            p.Name, p.Size, p.CanCollide = name, Vector3.new(2,2,2), false
            p.CustomPhysicalProperties = PhysicalProperties.new(1,0,0)
            p.Position, p.Parent = Vector3.new(0,128,0), workspace
            local c = Instance.new("RocketPropulsion",p)
            c.TargetOffset,c.TargetRadius = p.Position - 100*Vector3.zAxis,1
            c.MaxSpeed,c.MaxThrust,c.CartoonFactor = 30,4000,factor
            p.AssemblyLinearVelocity = -30*Vector3.zAxis
            c:Fire()
        end
        launch("Singular",0)
        launch("Finite",0.001)
    "#);
    // The original Adaptive B recording reads finite XYZ when the invalid start
    // is the final numeric slice before publication. A later slice can retire it.
    crate::scheduler::step(&lua, &engine, Some(1.0 / 240.0)).unwrap();
    crate::world::tests::run(&lua, &engine, r#"
        local singular,finite = workspace.Singular,workspace.Finite
        local travel = -finite.Position.Z
        assert(travel > 0)
        assert((singular.Position - Vector3.new(0,128,-travel)).Magnitude < 0.0001)
        local matrix = {singular.CFrame:GetComponents()}
        for i=4,12 do assert(matrix[i] ~= matrix[i]) end
        for _,v in {singular.AssemblyLinearVelocity,singular.AssemblyAngularVelocity} do
            assert(v.X ~= v.X and v.Y ~= v.Y and v.Z ~= v.Z)
        end
        assert((finite.AssemblyLinearVelocity + 30*Vector3.zAxis).Magnitude < 0.0001)
        assert(finite.AssemblyAngularVelocity.Magnitude < 0.0001)
    "#);
}

