"use strict";

const test = require("node:test");
const assert = require("node:assert");
const zlib = require("node:zlib");
const { parseWav, readChannel, peakOf, writeWavMonoF32, readRaw } = require("../lib/formats/wav");
const { parsePeqText } = require("../lib/formats/peq");
const { listZip } = require("../lib/formats/zip");
const { parseCfg, stereoPlan } = require("../lib/formats/cfg");
const { buildZip, wavInt16Stereo, wavF64Mono } = require("./helpers");

// ------------------------------------------------------------------- WAV

test("wav: f32 mono roundtrip", () => {
    const samples = Float64Array.from([1, -0.5, 0.25, 0, 0.125]);
    const buf = writeWavMonoF32(samples, 48000);
    const info = parseWav(buf);
    assert.equal(info.format, "float");
    assert.equal(info.bits, 32);
    assert.equal(info.channels, 1);
    assert.equal(info.rate, 48000);
    assert.equal(info.frames, 5);
    const back = readChannel(buf, info, 0);
    for (let i = 0; i < samples.length; i++) {
        assert.ok(Math.abs(back[i] - samples[i]) < 1e-7, `sample ${i}`);
    }
    const pk = peakOf(back);
    assert.equal(pk.at, 0);
});

test("wav: int16 stereo split", () => {
    const l = [0.5, -0.5, 0.25];
    const r = [-0.25, 0.125, 1 - 1 / 32768];
    const buf = wavInt16Stereo(l, r, 44100);
    const info = parseWav(buf);
    assert.equal(info.channels, 2);
    assert.equal(info.frames, 3);
    const dl = readChannel(buf, info, 0);
    const dr = readChannel(buf, info, 1);
    for (let i = 0; i < 3; i++) {
        assert.ok(Math.abs(dl[i] - l[i]) < 1e-3, `L ${i}: ${dl[i]}`);
        assert.ok(Math.abs(dr[i] - r[i]) < 1e-3, `R ${i}: ${dr[i]}`);
    }
});

test("wav: float64 reads", () => {
    const buf = wavF64Mono([0.1, -0.9, 0.999], 96000);
    const info = parseWav(buf);
    assert.equal(info.bits, 64);
    assert.equal(info.format, "float");
    const d = readChannel(buf, info, 0);
    assert.ok(Math.abs(d[1] + 0.9) < 1e-12);
});

test("wav: rejects non-wav", () => {
    assert.throws(() => parseWav(Buffer.from("definitely not a wav file at all......")), /not a WAV/);
});

test("wav: raw dbl/pcm decode", () => {
    const dbl = Buffer.alloc(16);
    dbl.writeDoubleLE(0.5, 0);
    dbl.writeDoubleLE(-0.25, 8);
    const d = readRaw(dbl, "dbl");
    assert.deepEqual([...d], [0.5, -0.25]);
    const pcm = Buffer.alloc(8);
    pcm.writeFloatLE(0.75, 0);
    pcm.writeFloatLE(-1, 4);
    const p = readRaw(pcm, "pcm");
    assert.ok(Math.abs(p[0] - 0.75) < 1e-7);
});

// ------------------------------------------------------------------- PEQ

test("peq: parses REW generic export", () => {
    const text = `Filter Settings file

Room EQ V5.31.3
Equaliser: Generic
Filter  1: ON  PK       Fc    52.5 Hz  Gain  -3.20 dB  Q  4.303
Filter  2: ON  LS       Fc    90.0 Hz  Gain   2.00 dB  Q  0.707
Filter  3: ON  HS       Fc  9000.0 Hz  Gain  -1.50 dB  Q  0.707
Filter  4: OFF PK       Fc   100.0 Hz  Gain  -1.00 dB  Q  1.000
Filter  5: ON  None
`;
    const { bands, skipped, looksLikeRew } = parsePeqText(text);
    assert.equal(bands.length, 3);
    assert.equal(bands[0].kind, "peaking");
    assert.ok(Math.abs(bands[0].fc - 52.5) < 1e-9);
    assert.equal(bands[1].kind, "low-shelf");
    assert.equal(skipped.length, 0);
    assert.ok(looksLikeRew);
});

test("peq: flags unsupported types", () => {
    const { bands, skipped } = parsePeqText("Filter  1: ON  AP  Fc 100 Hz  Gain 0 dB  Q 1\n");
    assert.equal(bands.length, 0);
    assert.equal(skipped.length, 1);
});

// ------------------------------------------------------------------- ZIP

test("zip: stored and deflated entries", () => {
    const a = Buffer.from("hello room correction");
    const b = Buffer.from("x".repeat(4096));
    const zip = buildZip([
        { name: "a.txt", data: a },
        { name: "sub/b.bin", data: b, deflate: true },
        { name: "__MACOSX/._a.txt", data: Buffer.from("junk") },
        { name: ".DS_Store", data: Buffer.from("junk") },
    ]);
    const entries = listZip(zip);
    assert.deepEqual(entries.map((e) => e.name).sort(), ["a.txt", "sub/b.bin"]);
    assert.ok(entries.find((e) => e.name === "a.txt").read().equals(a));
    assert.ok(entries.find((e) => e.name === "sub/b.bin").read().equals(b));
});

test("zip: rejects garbage", () => {
    assert.throws(() => listZip(Buffer.from("not a zip")), /not a ZIP/);
});

// ------------------------------------------------------------------- CFG

test("cfg: mono-per-channel example", () => {
    const text = `44100 2 2 0
0 0
0 0
LeftIR.wav
0
0.0
0.0
RightIR.wav
0
1.0
1.0
`;
    const plan = stereoPlan(parseCfg(text));
    assert.equal(plan.rate, 44100);
    assert.equal(plan.L.file, "LeftIR.wav");
    assert.equal(plan.L.fileCh, 0);
    assert.equal(plan.L.scale, 1);
    assert.equal(plan.R.file, "RightIR.wav");
    assert.equal(plan.R.delayMs, 0);
});

test("cfg: stereo impulse file example with windows paths", () => {
    const text = `48000 2 2 0
0 0
0 0
C:\\Impulses\\StereoIR.wav
0
0.0
0.0
C:\\Impulses\\StereoIR.wav
1
1.0
1.0
`;
    const plan = stereoPlan(parseCfg(text));
    assert.equal(plan.L.file, "StereoIR.wav");
    assert.equal(plan.L.fileCh, 0);
    assert.equal(plan.R.fileCh, 1);
});

test("cfg: delays fold into the plan", () => {
    const text = `44100 2 2 0
1 0
0 2
L.wav
0
0.0
0.0
R.wav
0
1.0
1.0
`;
    const plan = stereoPlan(parseCfg(text));
    assert.equal(plan.L.delayMs, 1);
    assert.equal(plan.R.delayMs, 2);
});

test("cfg: cross-feed matrix rejected", () => {
    const text = `44100 2 2 0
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
HR.wav
0
1.0
0.0
HR.wav
1
1.0
1.0
`;
    assert.throws(() => stereoPlan(parseCfg(text)), /cross-feed|matrix/);
});

test("cfg: multichannel rejected", () => {
    const text = `44100 2 6 3F
0 0
0 0 0 0 0 0
LOW.wav
0
0.0
0.0
`;
    assert.throws(() => stereoPlan(parseCfg(text)), /only plain stereo/);
});

// ----------------------------------------------- hostile input (security)

test("zip: inflating past the declared size is rejected (zip bomb)", () => {
    // 8 MB of zeros deflates to a few KB; the directory then claims 64 bytes.
    const zip = buildZip([{ name: "bomb.bin", data: Buffer.alloc(8 * 1024 * 1024), deflate: true }]);
    const cdOff = zip.readUInt32LE(zip.length - 22 + 16);
    zip.writeUInt32LE(64, cdOff + 24); // lie about the uncompressed size
    const [e] = listZip(zip);
    assert.equal(e.size, 64);
    assert.throws(() => e.read(), /failed to inflate|inflates to/);
});

test("zip: declared size larger than the real data is rejected", () => {
    const zip = buildZip([{ name: "small.bin", data: Buffer.from("x".repeat(4096)), deflate: true }]);
    const cdOff = zip.readUInt32LE(zip.length - 22 + 16);
    zip.writeUInt32LE(8192, cdOff + 24);
    const [e] = listZip(zip);
    assert.throws(() => e.read(), /inflates to 4096 bytes, directory says 8192/);
});

test("zip: entry count cap", () => {
    const entries = [];
    for (let i = 0; i < 513; i++) entries.push({ name: `e${i}.bin`, data: Buffer.from("x") });
    assert.throws(() => listZip(buildZip(entries)), /entries/);
});

test("zip: total declared bytes cap", () => {
    const names = ["a.bin", "b.bin", "c.bin"];
    const zip = buildZip(names.map((name) => ({ name, data: Buffer.from("x") })));
    const cdOff = zip.readUInt32LE(zip.length - 22 + 16);
    let p = cdOff;
    for (const name of names) {
        zip.writeUInt32LE(400 * 1024 * 1024, p + 24); // 400 MB declared each
        p += 46 + name.length;
    }
    assert.throws(() => listZip(zip), /more than/);
});

test("wav: hostile sample rates rejected", () => {
    const { wavF32Mono } = require("./helpers");
    assert.throws(() => parseWav(wavF32Mono([0.5], 0)), /sample rate/);
    assert.throws(() => parseWav(wavF32Mono([0.5], 4000000)), /sample rate/);
    assert.equal(parseWav(wavF32Mono([0.5], 768000)).rate, 768000); // bound itself is fine
});

test("cfg: out-of-range delays rejected", () => {
    const mk = (d) => `44100 2 2 0\n${d} 0\n0 0\nL.wav\n0\n0.0\n0.0\nR.wav\n0\n1.0\n1.0\n`;
    assert.throws(() => parseCfg(mk("60000")), /out of range/);
    assert.throws(() => parseCfg(mk("-5")), /out of range/);
    assert.equal(stereoPlan(parseCfg(mk("1000"))).L.delayMs, 1000); // the cap itself is fine
});

test("cfg: weights apply as scale", () => {
    // Convolver token syntax: "<channel>.<weight>" split at the FIRST dot,
    // so "0.0.5" is channel 0 at weight 0.5 and "1.2" is channel 1 at 2.
    const text = `44100 2 2 0
0 0
0 0
L.wav
0
0.0.5
0.0
R.wav
0
1.2
1.0
`;
    const plan = stereoPlan(parseCfg(text));
    assert.equal(plan.L.scale, 0.5);
    assert.equal(plan.R.scale, 2);
});
