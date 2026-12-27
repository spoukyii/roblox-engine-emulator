//! Short runs from Studio 0.751. The step lists are callback widths in
//! 240 Hz ticks. Splitting a callback can change an observed pose.

use super::*;

struct Scene {
    engine: std::rc::Rc<Engine>,
    vm: mlua::Lua,
}

impl Scene {
    fn start(phase: u8, source: &str) -> Self {
        let engine = Engine::new(Options { physics: true, mode: "play".into(), run_context: RunContext::Server, ..Options::default() }).unwrap();
        let vm = mlua::Lua::new();
        lua::start(&vm, &engine).unwrap();
        set_test_clock(&engine, Some(phase), None);
        run(&vm, &engine, source);
        Self { engine, vm }
    }

    fn step(&self, ticks: u8) {
        crate::scheduler::step(&self.vm, &self.engine, Some(f64::from(ticks) / 240.0)).unwrap();
    }

    fn run(&self, source: &str) { run(&self.vm, &self.engine, source); }
}

#[test]
fn a_moving_kinematic_chain_rounds_each_world_frame_at_the_current_height() {
    let scene = Scene::start(0, r#"
        workspace.Gravity = 0
        local function block(name, y)
            local p = Instance.new("Part")
            p.Name, p.Position, p.CanCollide = name, Vector3.new(10, y, 0), false
            p.Massless, p.Parent = name ~= "Root", workspace
            return p
        end
        local function link(a, b, dy)
            local at0, at1 = Instance.new("Attachment"), Instance.new("Attachment")
            at0.CFrame, at0.Parent, at1.Parent = CFrame.new(0, -dy, 0), a, b
            local c = Instance.new("AnimationConstraint")
            c.Attachment0, c.Attachment1, c.IsKinematic, c.Parent = at0, at1, true, b
        end
        local root, a, b = block("Root", 32.5), block("Knee", 32.5), block("Foot", 32.5)
        link(root, a, 1.0500011444)
        link(a, b, 1.995)
        root:SetNetworkOwner(nil)
        root.AssemblyLinearVelocity = Vector3.new(0, 12, 0)
    "#);
    for _ in 0..26 {
        scene.step(4);
        scene.run(r#"
            local knee = workspace.Root.CFrame * CFrame.new(0, -1.0500011444, 0)
            assert(workspace.Knee.Position.Y == knee.Y)
            assert(workspace.Foot.Position.Y == (knee * CFrame.new(0, -1.995, 0)).Y)
        "#);
    }
    scene.run("assert(workspace.Foot.Position.Y > 32)");
}

#[test]
fn an_interrupted_impact_samples_the_cell_at_the_end_of_travel() {
    let scene = Scene::start(0, r#"
        workspace.Gravity = 0
        for i, dx in {0, .2} do
            for label, x in {A = -8, B = 2 + dx, C = 3} do
                local p = Instance.new("Part")
                p.Shape, p.Size, p.Material = Enum.PartType.Ball, Vector3.one * 2, Enum.Material.Rubber
                p.Position = Vector3.new(x, 50, 32*i + (if label == "C" then 5 else 2))
                p.Name, p.Parent = label .. i, workspace
            end
        end
    "#);
    for _ in 0..33 { scene.step(4); }
    scene.run(r#"
        for i, dx in {0, .2} do
            local a = workspace["A" .. i]
            a.CFrame = CFrame.new(.41666746 + dx, 50, 32*i + 2)
            a.AssemblyLinearVelocity = 28 * Vector3.xAxis
            workspace["B" .. i].AssemblyLinearVelocity = Vector3.zero
            workspace["C" .. i].AssemblyLinearVelocity = Vector3.xAxis
        end
    "#);
    scene.step(5);
    scene.run(r#"
        assert(math.abs(workspace.A1.Position.X - .33221048) < 1e-5)
        assert(math.abs(workspace.B1.Position.X - 2.4405179) < 1e-5)
        assert(math.abs(workspace.A1.AssemblyLinearVelocity.X - .72730064) < 1e-5)
        assert(math.abs(workspace.B1.AssemblyLinearVelocity.X - 27.272699) < 1e-5)
    "#);
    scene.step(3);
    for _ in 0..13 { scene.step(4); }
    scene.step(3);
    scene.run(r#"
        for i = 1, 2 do
            for _, key in {"A", "B", "C"} do
                local p = workspace[key .. i]
                p:SetAttribute("Start", p.Position.X)
            end
        end
    "#);
    scene.step(3);
    // B1 still shares a cell with A1 and C1. Moving the same collision
    // just .2 studs puts B2 beyond the padded cell boundary.
    scene.run(r#"
        for i, expected in {{2,4,1}, {5,4,4}} do
            for j, key in {"A", "B", "C"} do
                local p = workspace[key .. i]
                local ticks = (p.Position.X - p:GetAttribute("Start")) * 240 / p.AssemblyLinearVelocity.X
                assert(math.abs(ticks - expected[j]) < .001, p.Name .. " traveled " .. ticks)
            end
        end
    "#);
}

fn tip_first_domino(phase: u8, starts: [u8; 14]) -> Scene {
    let scene = Scene::start(phase, r#"
        local slab = Instance.new("Part")
        slab.Anchored, slab.Position, slab.Size = true, Vector3.new(0,-.5,0), Vector3.new(120,1,80)
        slab.Parent = workspace
        for i = 1, 6 do
            local p = Instance.new("Part")
            p.Size, p.Position = Vector3.new(.5,4,1.8), Vector3.new(-16 + i*1.7,2,0)
            p.Name, p.Parent = "Tile" .. i, workspace
        end
    "#);
    for ticks in starts { scene.step(ticks); }
    scene.run(r#"
        local p = workspace.Tile1
        p:ApplyImpulseAtPosition(p.CFrame.RightVector * p.AssemblyMass * 9, p.Position + Vector3.new(0,1.7,0))
    "#);
    scene
}

#[test]
fn the_first_domino_transfers_its_impulse_on_an_offset_clock() {
    // Second take of games/domino-fork. Replay the recorded callback
    // widths and compare the leading tile's motion at PH29.
    let scene = tip_first_domino(1, [7, 5, 3, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4]);
    for ticks in [4, 4, 4, 4, 4, 4, 5, 4, 3, 3, 5, 4, 3, 4, 5] { scene.step(ticks); }
    scene.run(r#"
        local p = workspace.Tile1
        local v = p.AssemblyLinearVelocity
        assert(math.abs(v.X - 1.729276) < .003 and math.abs(v.Y + 1.058496) < .003, tostring(v))
        assert(math.abs(p.AssemblyAngularVelocity.Z + .728232) < .003, tostring(p.AssemblyAngularVelocity))
    "#);
}

#[test]
fn the_first_domino_recontacts_the_chain_between_coarse_starts() {
    let scene = tip_first_domino(0, [4; 14]);
    for _ in 15..=26 { scene.step(4); }
    scene.step(5);
    scene.run(r#"
        local p = workspace.Tile1
        assert(math.abs(p.Position.X + 12.98745) < .0001, tostring(p.Position))
        assert(math.abs(p.AssemblyLinearVelocity.Y + 2.873686) < .001, tostring(p.AssemblyLinearVelocity))
    "#);
    scene.step(3);
    scene.step(4);
    scene.run(r#"
        local p = workspace.Tile1
        assert(math.abs(p.AssemblyLinearVelocity.X - 1.746348) < .002, tostring(p.AssemblyLinearVelocity))
        assert(math.abs(p.AssemblyAngularVelocity.Z + 1.122516) < .002, tostring(p.AssemblyAngularVelocity))
    "#);
}

#[test]
fn a_translated_support_retains_its_axis_until_separation_changes() {
    let scene = Scene::start(0, r#"
        workspace.Gravity = 0
        for i, depth in {.006, .024} do
            for j = 1, 2 do
                local base = CFrame.new(0, 8, i*64+j*24)
                local deck, p = Instance.new("Part"), Instance.new("Part")
                deck.Anchored, deck.Size = true, Vector3.new(12,2,12)
                deck.CFrame, deck.Name = base*CFrame.new(-4,-1,0), "Deck" .. i .. j
                p.Size, p.Name = Vector3.one*2, "Load" .. i .. j
                p.CFrame = base*CFrame.new(.35,math.cos(.008)+math.sin(.008)-depth,0)*CFrame.Angles(0,0,-.008)
                for _, part in {deck,p} do
                    part.CustomPhysicalProperties = PhysicalProperties.new(1,0,0)
                    part.Parent = workspace
                end
            end
        end
    "#);
    scene.step(4);
    scene.run(r#"
        for i = 1, 2 do
            for j, displacement in {.01995,.02005} do
                local deck, p = workspace["Deck"..i..j], workspace["Load"..i..j]
                p.AssemblyLinearVelocity, p.AssemblyAngularVelocity = -12*Vector3.yAxis, Vector3.zero
                deck.CFrame += Vector3.new(-2,displacement,0)
            end
        end
    "#);
    scene.step(1);
    scene.run(r#"
        for i = 1, 2 do
            for j, slope in {0, math.tan(.008)} do
                local p = workspace["Load"..i..j]
                local impulse = p.AssemblyLinearVelocity + 12*Vector3.yAxis
                assert(impulse.Y > 1 and math.abs(impulse.X/impulse.Y - slope) < 1e-5, p.Name .. tostring(impulse))
            end
        end
    "#);
}

#[test]
fn a_falling_support_reuses_only_the_last_shared_cell() {
    let scene = Scene::start(0, r#"
        for i = 1, 2 do
            local f, p = Instance.new("Part"), Instance.new("Part")
            f.Position, f.Size, f.Anchored = Vector3.new(0,19,i*42), Vector3.new(32,2,32), true
            p.Position, p.Size = Vector3.new(0,21,i*42), Vector3.one * 2
            f.Name, p.Name = "Floor"..i, "Load"..i
            f.Parent, p.Parent = workspace, workspace
        end
    "#);
    for _ in 0..201 { scene.step(1); }
    scene.run(r#"
        for i, drop in {4.29,4.31} do
            local f = workspace["Floor"..i]
            assert(workspace["Load"..i].AssemblyLinearVelocity == Vector3.zero)
            f.CFrame -= drop*Vector3.yAxis
        end
    "#);
    scene.step(1);
    scene.run(r#"
        local supported, free = workspace.Load1.AssemblyLinearVelocity.Y, workspace.Load2.AssemblyLinearVelocity.Y
        assert(math.abs(supported + .000817) < 1e-5 and math.abs(free + .8175) < 1e-5, supported .. " " .. free)
    "#);
}
