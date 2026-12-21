"use strict";

// Convolver-style .cfg parser (the format Roon convolution ZIPs use).
//
//   44100 2 2 0          rate, in channels, out channels, speaker mask (hex)
//   0 0                  input delays (ms)
//   0 0                  output delays (ms)
//   L44.wav              per-path: filter file
//   0                      channel within that file
//   0.0                    input channel.weight (weight 0 = unity)
//   0.0                    output channel.weight
//   R44.wav ...
//
// We accept exactly the stereo room-correction shape (2 in, 2 out, straight
// L->L / R->R paths); cross-feed and crossover matrices are rejected with a
// reason, because the engine is a per-channel chain.

const MAX_DELAY_MS = 1000;

/** token "ch" or "ch.weight" -> {ch, weight} (weight 0 means unity). */
function parseChanWeight(tok) {
    const dot = tok.indexOf(".");
    const chStr = dot < 0 ? tok : tok.slice(0, dot);
    const wStr = dot < 0 ? "" : tok.slice(dot + 1);
    const ch = parseInt(chStr, 10);
    if (!Number.isInteger(ch) || ch < 0) throw new Error(`bad channel token "${tok}"`);
    let weight = wStr === "" ? 0 : parseFloat(wStr);
    if (!Number.isFinite(weight)) throw new Error(`bad weight in "${tok}"`);
    if (weight === 0) weight = 1.0; // convolver: 0 = no scaling
    return { ch, weight };
}

/** Parse one cfg text. Returns
 *  { rate, nIn, nOut, paths:[{file,fileCh,in:{ch,weight},out:{ch,weight}}],
 *    delaysInMs:[], delaysOutMs:[] }. */
function parseCfg(text) {
    const lines = text
        .split(/\r?\n/)
        .map((l) => l.trim())
        .filter((l) => l.length > 0 && !l.startsWith("#") && !l.startsWith("//"));
    if (lines.length === 0) throw new Error("empty cfg");
    const head = lines[0].split(/\s+/);
    if (head.length < 3) throw new Error(`bad cfg header "${lines[0]}"`);
    const rate = parseInt(head[0], 10);
    const nIn = parseInt(head[1], 10);
    const nOut = parseInt(head[2], 10);
    if (!(rate >= 8000 && rate <= 768000)) throw new Error(`bad cfg sample rate ${head[0]}`);
    if (!Number.isInteger(nIn) || !Number.isInteger(nOut)) throw new Error("bad cfg channel counts");

    // Delay values: nIn + nOut numbers across one or more lines. A delay
    // later becomes `delay * rate` samples of allocation, so untrusted
    // values are held to 0..MAX_DELAY_MS.
    const delays = [];
    let i = 1;
    while (i < lines.length && delays.length < nIn + nOut) {
        const toks = lines[i].split(/\s+/);
        // A filter file line is not numeric: stop (all-zero delays omitted).
        if (toks.some((t) => !/^-?\d+(\.\d+)?$/.test(t))) break;
        for (const t of toks) {
            const d = parseFloat(t);
            if (!(d >= 0 && d <= MAX_DELAY_MS)) {
                throw new Error(`cfg delay ${t} ms out of range (0..${MAX_DELAY_MS})`);
            }
            delays.push(d);
        }
        i++;
    }
    const delaysInMs = delays.slice(0, nIn);
    const delaysOutMs = delays.slice(nIn, nIn + nOut);

    // Paths: groups of 4 lines.
    const paths = [];
    for (; i < lines.length; i += 4) {
        if (lines.length - i < 4) {
            throw new Error(`truncated path block near "${lines[i]}"`);
        }
        const file = lines[i];
        const fileCh = parseInt(lines[i + 1], 10);
        if (!Number.isInteger(fileCh) || fileCh < 0) throw new Error(`bad filter channel "${lines[i + 1]}"`);
        const inSpecs = lines[i + 2].split(/\s+/).map(parseChanWeight);
        const outSpecs = lines[i + 3].split(/\s+/).map(parseChanWeight);
        paths.push({ file, fileCh, inSpecs, outSpecs });
    }
    if (paths.length === 0) throw new Error("cfg has no filter paths");
    return { rate, nIn, nOut, paths, delaysInMs, delaysOutMs };
}

/** Validate a parsed cfg as plain stereo room correction.
 *  Returns {rate, L:{file,fileCh,scale,delayMs}, R:{...}} or throws. */
function stereoPlan(cfg) {
    if (cfg.nIn !== 2 || cfg.nOut !== 2) {
        throw new Error(`cfg is ${cfg.nIn}-in/${cfg.nOut}-out; only plain stereo (2/2) is supported`);
    }
    const chans = {};
    for (const p of cfg.paths) {
        if (p.inSpecs.length !== 1 || p.outSpecs.length !== 1) {
            throw new Error("cfg mixes several channels in one path (matrix/crossover); not supported");
        }
        const cin = p.inSpecs[0];
        const cout = p.outSpecs[0];
        if (cin.ch !== cout.ch) {
            throw new Error(`cfg routes input ${cin.ch} to output ${cout.ch} (cross-feed); not supported`);
        }
        if (cin.ch > 1) throw new Error(`cfg uses channel ${cin.ch}; only stereo is supported`);
        if (chans[cin.ch]) throw new Error(`cfg has two paths for channel ${cin.ch}`);
        const delayMs = (cfg.delaysInMs[cin.ch] || 0) + (cfg.delaysOutMs[cout.ch] || 0);
        chans[cin.ch] = {
            file: p.file.replace(/\\/g, "/").split("/").pop(), // relative basename
            fileCh: p.fileCh,
            scale: cin.weight * cout.weight,
            delayMs,
        };
    }
    if (!chans[0] || !chans[1]) throw new Error("cfg does not cover both stereo channels");
    return { rate: cfg.rate, L: chans[0], R: chans[1] };
}

module.exports = { parseCfg, stereoPlan, parseChanWeight };
