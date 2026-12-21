"use strict";

// End-to-end importer tests on temp dirs, with the real dsd-tool when the
// workspace binary exists (validation is skipped gracefully otherwise).

const test = require("node:test");
const assert = require("node:assert");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { Importer } = require("../lib/importer");
const { wavF32Mono, wavF32Stereo, buildZip, testIr } = require("./helpers");
const { parseWav } = require("../lib/formats/wav");

const DSD_TOOL = [
    path.join(__dirname, "..", "..", "target", "release", "dsd-tool"),
    process.env.DSD_TOOL || "",
].find((p) => p && fs.existsSync(p));

const PEQ_TEXT = `Filter Settings file
Room EQ V5.31.3
Equaliser: Generic
Filter  1: ON  PK       Fc    52.5 Hz  Gain  -3.20 dB  Q  4.303
Filter  2: ON  LS       Fc    90.0 Hz  Gain   2.00 dB  Q  0.707
`;

function mkImporter() {
    const base = fs.mkdtempSync(path.join(os.tmpdir(), "dsd-imp-"));
    const inboxDir = path.join(base, "inbox");
    const filtersDir = path.join(base, "filters");
    fs.mkdirSync(inboxDir, { recursive: true });
    fs.mkdirSync(filtersDir, { recursive: true });
    const imp = new Importer({ inboxDir, filtersDir, dsdTool: DSD_TOOL, log: () => {} });
    imp.available = true;
    fs.mkdirSync(path.join(inboxDir, "Imported"), { recursive: true });
    return { imp, inboxDir, filtersDir, base };
}

/** Two scans with backdated stability so files classify immediately. */
function settle(imp) {
    imp.scan();
    for (const v of imp._seen.values()) v.since -= 10000;
    imp.scan();
}

async function stageAndWait(imp, srcId, choices = {}) {
    imp.maybeStage(srcId, choices);
    await imp._stageQueue;
}

test("importer: REW mono WAVs + shared PEQ become a profile", async () => {
    const { imp, inboxDir, filtersDir } = mkImporter();
    const dir = path.join(inboxDir, "Living Room");
    fs.mkdirSync(dir);
    const ir = [...testIr(256)];
    fs.writeFileSync(path.join(dir, "living L 48000.wav"), wavF32Mono(ir, 48000));
    fs.writeFileSync(path.join(dir, "living R 48000.wav"), wavF32Mono(ir, 48000));
    fs.writeFileSync(path.join(dir, "room eq.txt"), PEQ_TEXT);
    settle(imp);

    const state = imp.getState();
    assert.equal(state.ready.length, 1);
    const src = state.ready[0];
    assert.equal(src.status, "ready");
    assert.equal(src.suggestedName, "Living Room");
    assert.equal(src.ambiguous.length, 0);
    assert.equal(src.slots.length, 2);
    assert.equal(src.peq.length, 1);

    await stageAndWait(imp, src.id);
    assert.equal(src.stageState, "done");
    if (DSD_TOOL) {
        assert.ok(src.staged.summary, "has validation summary");
        assert.equal(src.staged.summary.failedRates.length, 0, JSON.stringify(src.staged.summary));
    }

    const { name, replaced } = await imp.commit(src.id, { name: "Living Room" });
    assert.equal(name, "Living Room");
    assert.equal(replaced, false);
    const files = fs.readdirSync(path.join(filtersDir, "Living Room")).sort();
    assert.deepEqual(files, ["Living Room_L_48000.wav", "Living Room_R_48000.wav", "peq.txt", "profile.json"]);
    // Sources archived.
    assert.ok(!fs.existsSync(path.join(inboxDir, "Living Room")));
    const imported = fs.readdirSync(path.join(inboxDir, "Imported"));
    assert.equal(imported.length, 1);
});

test("importer: stereo WAV splits; byte-copy for plain mono", async () => {
    const { imp, inboxDir, filtersDir } = mkImporter();
    const ir = [...testIr(128)];
    fs.writeFileSync(path.join(inboxDir, "stereo-correction 44100.wav"), wavF32Stereo(ir, ir.map((x) => -x), 44100));
    settle(imp);
    const src = imp.getState().ready[0];
    assert.equal(src.slots.length, 2);
    assert.deepEqual(src.slots.map((s) => s.ch).sort(), ["L", "R"]);
    await stageAndWait(imp, src.id);
    assert.equal(src.stageState, "done");
    const { name } = await imp.commit(src.id, { name: "split" });
    const l = parseWav(fs.readFileSync(path.join(filtersDir, name, "split_L_44100.wav")));
    assert.equal(l.channels, 1);
    assert.equal(l.frames, 128);
});

test("importer: ambiguous mono needs a choice; 'both' duplicates", async () => {
    const { imp, inboxDir, filtersDir } = mkImporter();
    fs.writeFileSync(path.join(inboxDir, "correction.wav"), wavF32Mono([...testIr(64)], 96000));
    settle(imp);
    const src = imp.getState().ready[0];
    assert.equal(src.ambiguous.length, 1);
    assert.equal(src.ambiguous[0].def, "both", "lone mono defaults to both channels");
    const key = src.ambiguous[0].key;
    await stageAndWait(imp, src.id, { [key]: "both" });
    assert.equal(src.stageState, "done");
    const { name } = await imp.commit(src.id, { name: "mono both" });
    const files = fs.readdirSync(path.join(filtersDir, name)).sort();
    assert.ok(files.includes("mono both_L_96000.wav"));
    assert.ok(files.includes("mono both_R_96000.wav"));
});

test("importer: Roon convolution ZIP with cfg (weights + delays)", async () => {
    const { imp, inboxDir, filtersDir } = mkImporter();
    const ir = [...testIr(64)];
    const cfg = `44100 2 2 0
0 0
0 0
L44.wav
0
0.0
0.0
R44.wav
0
1.0
1.0
`;
    const zip = buildZip([
        { name: "filter/L44.wav", data: wavF32Mono(ir, 44100) },
        { name: "filter/R44.wav", data: wavF32Mono(ir, 44100), deflate: true },
        { name: "filter/room.cfg", data: Buffer.from(cfg) },
    ]);
    fs.writeFileSync(path.join(inboxDir, "My Correction.zip"), zip);
    settle(imp);
    const src = imp.getState().ready[0];
    assert.equal(src.status, "ready", JSON.stringify(src.errors));
    assert.equal(src.slots.length, 2);
    assert.equal(src.suggestedName, "My Correction");
    await stageAndWait(imp, src.id);
    assert.equal(src.stageState, "done", src.stageError || "");
    const { name } = await imp.commit(src.id, {});
    assert.equal(name, "My Correction");
    assert.ok(fs.existsSync(path.join(filtersDir, name, "My Correction_L_44100.wav")));
    // The zip moved to Imported.
    assert.ok(!fs.existsSync(path.join(inboxDir, "My Correction.zip")));
});

test("importer: cross-feed cfg is rejected with a reason", () => {
    const { imp, inboxDir } = mkImporter();
    const cfg = `44100 2 2 0
0 0
0 0
HL.wav
0
0.0
0.0
HL.wav
1
0.0
1.0
`;
    const dir = path.join(inboxDir, "crossfeed");
    fs.mkdirSync(dir);
    fs.writeFileSync(path.join(dir, "setup.cfg"), cfg);
    fs.writeFileSync(path.join(dir, "HL.wav"), wavF32Stereo([...testIr(32)], [...testIr(32)], 44100));
    settle(imp);
    const src = [...imp.sources.values()][0];
    assert.equal(src.status, "error");
    assert.ok(src.errors.some((e) => /cross-feed/.test(e)), JSON.stringify(src.errors));
});

test("importer: flac rejected, conflicting channels flagged", () => {
    const { imp, inboxDir } = mkImporter();
    const dir = path.join(inboxDir, "bad");
    fs.mkdirSync(dir);
    fs.writeFileSync(path.join(dir, "ir.flac"), Buffer.from("fLaC...."));
    fs.writeFileSync(path.join(dir, "a_L_48000.wav"), wavF32Mono([...testIr(32)], 48000));
    fs.writeFileSync(path.join(dir, "b_left_48000.wav"), wavF32Mono([...testIr(32)], 48000));
    settle(imp);
    const src = [...imp.sources.values()][0];
    assert.equal(src.status, "error");
    assert.ok(src.errors.some((e) => /export as WAV/.test(e)));
    assert.ok(src.errors.some((e) => /both .* map to L/.test(e)), JSON.stringify(src.errors));
});

test("importer: too-long impulse rejected", () => {
    const { imp, inboxDir } = mkImporter();
    // 12 s at 8 kHz = 96000 taps (small file, long duration).
    fs.writeFileSync(path.join(inboxDir, "weird_L_8000.wav"), wavF32Mono(new Array(96000).fill(0), 8000));
    settle(imp);
    const src = [...imp.sources.values()][0];
    assert.ok(src.errors.some((e) => /impulse is 12\.0 s/.test(e)), JSON.stringify(src.errors));
});

test("importer: rename and delete profiles", async () => {
    const { imp, inboxDir, filtersDir } = mkImporter();
    fs.writeFileSync(path.join(inboxDir, "x_L_48000.wav"), wavF32Mono([...testIr(32)], 48000));
    fs.writeFileSync(path.join(inboxDir, "x_R_48000.wav"), wavF32Mono([...testIr(32)], 48000));
    settle(imp);
    const src = imp.getState().ready[0];
    await stageAndWait(imp, src.id);
    await imp.commit(src.id, { name: "first" });
    assert.deepEqual(imp.listProfiles(), ["first"]);

    const renamed = imp.renameProfile("first", "second");
    assert.equal(renamed, "second");
    const files = fs.readdirSync(path.join(filtersDir, "second")).sort();
    assert.ok(files.includes("second_L_48000.wav"), JSON.stringify(files));

    imp.deleteProfile("second");
    assert.deepEqual(imp.listProfiles(), []);
    const trash = fs.readdirSync(path.join(filtersDir, ".trash"));
    assert.equal(trash.length, 1);
    assert.ok(trash[0].startsWith("second-"));
});

test("importer: profileReport only takes plain profile names", () => {
    const { imp, filtersDir } = mkImporter();
    fs.mkdirSync(path.join(filtersDir, "ok"));
    // Paths, traversal and dot-directories must never reach the validator.
    assert.equal(imp.profileReport("/etc"), null);
    assert.equal(imp.profileReport("ok/../.."), null);
    assert.equal(imp.profileReport("../inbox"), null);
    assert.equal(imp.profileReport(".trash"), null);
    assert.equal(imp.profileReport("off"), null);
});

test("importer: a lying ZIP entry surfaces as an error, not an allocation", () => {
    const { imp, inboxDir } = mkImporter();
    // An honest-size zip whose single entry lies about its inflated size.
    const zip = buildZip([{ name: "bomb.wav", data: Buffer.alloc(4 * 1024 * 1024), deflate: true }]);
    const cdOff = zip.readUInt32LE(zip.length - 22 + 16);
    zip.writeUInt32LE(64, cdOff + 24);
    fs.writeFileSync(path.join(inboxDir, "bomb.zip"), zip);
    settle(imp);
    const src = [...imp.sources.values()][0];
    assert.equal(src.status, "error");
    assert.ok(src.errors.some((e) => /inflate/.test(e)), JSON.stringify(src.errors));
});

test("importer: replacing an existing profile trashes the old one", async () => {
    const { imp, inboxDir, filtersDir } = mkImporter();
    fs.mkdirSync(path.join(filtersDir, "room"));
    fs.writeFileSync(path.join(filtersDir, "room", "peq.txt"), PEQ_TEXT);
    fs.writeFileSync(path.join(inboxDir, "new_L_44100.wav"), wavF32Mono([...testIr(64)], 44100));
    fs.writeFileSync(path.join(inboxDir, "new_R_44100.wav"), wavF32Mono([...testIr(64)], 44100));
    settle(imp);
    const src = imp.getState().ready[0];
    await stageAndWait(imp, src.id);
    const { replaced } = await imp.commit(src.id, { name: "room" });
    assert.equal(replaced, true);
    assert.ok(fs.readdirSync(path.join(filtersDir, ".trash")).some((t) => t.startsWith("room-")));
    assert.ok(fs.existsSync(path.join(filtersDir, "room", "room_L_44100.wav")));
});
