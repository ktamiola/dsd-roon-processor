"use strict";

// Test fixture builders: WAVs in several formats and a minimal ZIP writer.

const zlib = require("node:zlib");

function wavHeader(totalDataBytes, { rate, channels, bits, format }) {
    const header = Buffer.alloc(44);
    header.write("RIFF", 0, "ascii");
    header.writeUInt32LE(36 + totalDataBytes, 4);
    header.write("WAVE", 8, "ascii");
    header.write("fmt ", 12, "ascii");
    header.writeUInt32LE(16, 16);
    header.writeUInt16LE(format === "float" ? 3 : 1, 20);
    header.writeUInt16LE(channels, 22);
    header.writeUInt32LE(rate, 24);
    header.writeUInt32LE((rate * channels * bits) / 8, 28);
    header.writeUInt16LE((channels * bits) / 8, 32);
    header.writeUInt16LE(bits, 34);
    header.write("data", 36, "ascii");
    header.writeUInt32LE(totalDataBytes, 40);
    return header;
}

function wavInt16Stereo(l, r, rate) {
    const n = Math.min(l.length, r.length);
    const data = Buffer.alloc(n * 4);
    for (let i = 0; i < n; i++) {
        data.writeInt16LE(Math.max(-32768, Math.min(32767, Math.round(l[i] * 32768))), i * 4);
        data.writeInt16LE(Math.max(-32768, Math.min(32767, Math.round(r[i] * 32768))), i * 4 + 2);
    }
    return Buffer.concat([wavHeader(data.length, { rate, channels: 2, bits: 16, format: "int" }), data]);
}

function wavF32Mono(samples, rate) {
    const data = Buffer.alloc(samples.length * 4);
    samples.forEach((s, i) => data.writeFloatLE(s, i * 4));
    return Buffer.concat([wavHeader(data.length, { rate, channels: 1, bits: 32, format: "float" }), data]);
}

function wavF32Stereo(l, r, rate) {
    const n = Math.min(l.length, r.length);
    const data = Buffer.alloc(n * 8);
    for (let i = 0; i < n; i++) {
        data.writeFloatLE(l[i], i * 8);
        data.writeFloatLE(r[i], i * 8 + 4);
    }
    return Buffer.concat([wavHeader(data.length, { rate, channels: 2, bits: 32, format: "float" }), data]);
}

function wavF64Mono(samples, rate) {
    const data = Buffer.alloc(samples.length * 8);
    samples.forEach((s, i) => data.writeDoubleLE(s, i * 8));
    return Buffer.concat([wavHeader(data.length, { rate, channels: 1, bits: 64, format: "float" }), data]);
}

/** Minimal ZIP writer (stored or deflate-raw), enough for lib/formats/zip. */
function buildZip(entries) {
    const parts = [];
    const central = [];
    let offset = 0;
    for (const e of entries) {
        const data = e.data;
        const raw = e.deflate ? zlib.deflateRawSync(data) : data;
        const method = e.deflate ? 8 : 0;
        const crc = zlib.crc32(data);
        const name = Buffer.from(e.name, "utf8");
        const local = Buffer.alloc(30);
        local.writeUInt32LE(0x04034b50, 0);
        local.writeUInt16LE(20, 4);
        local.writeUInt16LE(0, 6);
        local.writeUInt16LE(method, 8);
        local.writeUInt32LE(0, 10); // time/date
        local.writeUInt32LE(crc, 14);
        local.writeUInt32LE(raw.length, 18);
        local.writeUInt32LE(data.length, 22);
        local.writeUInt16LE(name.length, 26);
        local.writeUInt16LE(0, 28);
        parts.push(local, name, raw);

        const cen = Buffer.alloc(46);
        cen.writeUInt32LE(0x02014b50, 0);
        cen.writeUInt16LE(20, 4);
        cen.writeUInt16LE(20, 6);
        cen.writeUInt16LE(0, 8);
        cen.writeUInt16LE(method, 10);
        cen.writeUInt32LE(0, 12);
        cen.writeUInt32LE(crc, 16);
        cen.writeUInt32LE(raw.length, 20);
        cen.writeUInt32LE(data.length, 24);
        cen.writeUInt16LE(name.length, 28);
        cen.writeUInt16LE(0, 30); // extra
        cen.writeUInt16LE(0, 32); // comment
        cen.writeUInt16LE(0, 34); // disk
        cen.writeUInt16LE(0, 36); // int attrs
        cen.writeUInt32LE(0, 38); // ext attrs
        cen.writeUInt32LE(offset, 42);
        central.push(Buffer.concat([cen, name]));
        offset += local.length + name.length + raw.length;
    }
    const cd = Buffer.concat(central);
    const eocd = Buffer.alloc(22);
    eocd.writeUInt32LE(0x06054b50, 0);
    eocd.writeUInt16LE(0, 4);
    eocd.writeUInt16LE(0, 6);
    eocd.writeUInt16LE(entries.length, 8);
    eocd.writeUInt16LE(entries.length, 10);
    eocd.writeUInt32LE(cd.length, 12);
    eocd.writeUInt32LE(offset, 16);
    eocd.writeUInt16LE(0, 20);
    return Buffer.concat([...parts, cd, eocd]);
}

/** A tiny but realistic minimum-phase-ish IR: unit spike with a short tail. */
function testIr(taps = 256) {
    const ir = new Float64Array(taps);
    ir[0] = 0.9;
    for (let i = 1; i < taps; i++) ir[i] = 0.5 * Math.exp(-i / 12) * Math.cos(i / 3);
    return ir;
}

module.exports = { wavInt16Stereo, wavF32Mono, wavF32Stereo, wavF64Mono, buildZip, testIr };
