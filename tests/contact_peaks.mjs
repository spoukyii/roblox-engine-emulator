import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { runBatch } from "../tools/parity/run.mjs";
import { rEngineRun, scenariosDirect } from "../tools/physics/scenario.mjs";
import { parseTrace } from "../tools/physics/trace.mjs";

// Keep the first Studio take used for each historical position score. Each row
// gives the first frame at which that position was observed, including PH0.
const fixtures = JSON.parse(fs.readFileSync(new URL("./data/contact-peaks.json", import.meta.url), "utf8"));
// Pin the reviewed replay separately so the original recordings and
// their error ceilings remain intact even when the solver improves.
const reviewedPeaks = {
	"games/domino-spiral": "0.6291709",
	"machines/surface-motion-sorter": "0.2295708",
};
const scenes = scenariosDirect(Object.keys(fixtures));
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "r-engine-contact-peaks-"));
const runs = scenes.map(scene => rEngineRun(scene, scratch, ["--physics", "on"]));
const clockFile = path.join(scratch, "server-times.json");

// The original server takes did not record their creation residue. Check both
// residues compatible with the stopped take and the one that matches the
// passing take's PH1 position and PH2 velocity on its own callback schedule.
function checkWallPassage() {
	const [wall] = scenariosDirect(["measure-contact/thin-wall"]);
	assert.equal(wall.hash, "59b1c9379f76e694574f32cd0ab47b93f8e5bc4a26321945df5e72495229686e");
	const takes = [
		{ ticks: "444444444435444444354444", residues: [1, 3], firstX: -0.125, finalX: -0.550000012, speed: 0 },
		{ ticks: "363444444444444444444445", residues: [2], firstX: -0.625, finalX: 46.5323105, speed: 120 },
	];
	const run = rEngineRun(wall, scratch, ["--physics", "on", "--frame-times", clockFile]);
	runs.push(run);
	for (const { ticks, residues, firstX, finalX, speed } of takes) {
		assert.equal(ticks.length, wall.frames);
		const times = [1 / 60]; // The setup callback precedes the first observed interval.
		for (const count of ticks) times.push(times.at(-1) + Math.fround(Number(count) * Math.fround(1 / 240)));
		fs.writeFileSync(clockFile, JSON.stringify(times));
		for (const residue of residues) {
			process.env.R_ENGINE_PHYSICS_WORLD_PHASE = String(residue);
			const [result] = runBatch(process.argv[2], [run]);
			assert.deepEqual(result.errors, []);
			const { rows } = parseTrace(result.chunks ?? result.lines, wall.frames).items.get("t2_3_1_1");
			assert.deepEqual([rows.get(1)[0], rows.get(1)[7]], [firstX, 120]);
			assert.ok(Math.abs(rows.get(2)[7] - speed) < 0.000001, "wall impact at PH2, residue " + residue);
			const end = rows.get(wall.frames);
			assert.ok(Math.abs(end[7] - speed) < 0.000001);
			// The traversing cube finishes 0.0075912 stud ahead in the reviewed release.
			const limit = speed === 0 ? 0.000001 : 0.0076;
			assert.ok(Math.abs(end[0] - finalX) <= limit, "wall endpoint at residue " + residue + ": " + end[0]);
			console.log("thin-wall residue", residue, "PH24 X", end[0], "Studio", finalX);
		}
	}
}

try {
	fs.mkdirSync(path.join(scratch, "empty"));
	process.env.R_ENGINE_PHYSICS_WORLD_PHASE = "0";
	delete process.env.R_ENGINE_PHYSICS_BIRTH_TICKS;
	const results = runBatch(process.argv[2], runs);
	assert.equal(results.length, Object.keys(fixtures).length);
	const observed = {};
	for (const [i, scene] of scenes.entries()) {
		const fixture = fixtures[scene.name];
		assert.equal(scene.hash, fixture.scenarioHash);
		assert.equal(scene.frames, fixture.frames);
		assert.deepEqual(results[i].errors, []);
		const actual = parseTrace(results[i].chunks ?? results[i].lines, scene.frames);
		let peak = { distance: -1 };
		for (const [label, positions] of Object.entries(fixture.positions)) {
			const rows = actual.items.get(label)?.rows;
			assert.ok(rows, scene.name + " missing " + label);
			assert.equal(positions[0][0], 0);
			let index = 0;
			for (let frame = 0; frame <= scene.frames; frame++) {
				if (positions[index + 1]?.[0] === frame) index++;
				const [, x, y, z] = positions[index];
				const state = rows.get(frame);
				assert.ok(state, scene.name + " missing " + label + " at PH" + frame);
				const distance = Math.hypot(state[0] - x, state[1] - y, state[2] - z);
				assert.ok(Number.isFinite(distance), scene.name + " invalid position at PH" + frame);
				if (distance > peak.distance) peak = { distance, label, frame };
			}
			assert.equal(index + 1, positions.length);
		}
		const reading = scene.name + " peak " + peak.distance + " studs on " + peak.label + " at PH" + peak.frame;
		console.log(reading);
		assert.ok(peak.distance <= fixture.peakPosition, reading + " exceeds historical peak " + fixture.peakPosition);
		observed[scene.name] = peak.distance.toFixed(7);
	}
	assert.deepEqual(observed, reviewedPeaks, "Review changes to the historical peak position errors");
	checkWallPassage();
} finally {
	for (const run of runs) fs.rmSync(run.harness, { force: true });
	fs.rmSync(clockFile, { force: true });
	fs.rmdirSync(path.join(scratch, "empty"));
	fs.rmdirSync(scratch);
}
