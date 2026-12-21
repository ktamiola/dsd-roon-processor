"use strict";

// Room-correction importer. Watches the SMB inbox for REW exports (mono or
// stereo WAV impulse responses, parametric EQ text files), Roon convolution
// ZIPs (convolver .cfg + WAV/.dbl/.pcm) and folders of these; classifies and
// plans each drop, stages a canonical profile under the filters directory,
// validates it with `dsd-tool filters --all-rates` (the engine's own loader)
// and commits it on Save from the Roon settings page.

const fs = require("fs");
const path = require("path");
const { execFile } = require("child_process");
const { EventEmitter } = require("events");
const { parseWav, readChannel, writeWavMonoF32, readRaw } = require("./formats/wav");
const { parsePeqText } = require("./formats/peq");
const { listZip } = require("./formats/zip");
const { parseCfg, stereoPlan } = require("./formats/cfg");
const { sanitizeName, shortKey, kHz } = require("./util");

const MAX_FILE_BYTES = 512 * 1024 * 1024;
const STABLE_MS = 2000;
const IR_WARN_S = 3.0;
const IR_MAX_S = 10.0;
const AUDIO_REJECT = new Set([".flac", ".aiff", ".aif", ".m4a", ".mp3", ".ogg", ".dsf", ".dff"]);
const IGNORE_NAMES = new Set([".DS_Store", "Thumbs.db", "desktop.ini"]);

function listFilesRecursive(dir, base = dir, depth = 0) {
    if (depth > 3) return [];
    const out = [];
    for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
        if (e.name.startsWith("._") || e.name.startsWith(".") || IGNORE_NAMES.has(e.name)) continue;
        const p = path.join(dir, e.name);
        if (e.isDirectory()) out.push(...listFilesRecursive(p, base, depth + 1));
        else if (e.isFile()) out.push({ abs: p, rel: path.relative(base, p) });
    }
    return out;
}

/** Channel from a file stem: tokens L/LEFT/R/RIGHT (mirror of rew.rs). */
function channelFromStem(stem) {
    let l = false;
    let r = false;
    for (const tok of stem.toUpperCase().split(/[^A-Z0-9]+/)) {
        if (tok === "L" || tok === "LEFT") l = true;
        if (tok === "R" || tok === "RIGHT") r = true;
    }
    if (l && !r) return "L";
    if (r && !l) return "R";
    return null;
}

/** Longest common filename prefix, cleaned up. */
function commonPrefix(names) {
    if (names.length === 0) return "";
    let p = names[0];
    for (const n of names.slice(1)) {
        let i = 0;
        while (i < p.length && i < n.length && p[i].toLowerCase() === n[i].toLowerCase()) i++;
        p = p.slice(0, i);
    }
    return p.replace(/[\s_\-.]+$/, "");
}

class Importer extends EventEmitter {
    /**
     * @param {object} o
     * @param {string} o.inboxDir   SMB drop folder
     * @param {string} o.filtersDir /etc/dsd-engine/filters
     * @param {string} o.dsdTool    path to dsd-tool (validation)
     * @param {function} o.log
     */
    constructor({ inboxDir, filtersDir, dsdTool, log = () => {} }) {
        super();
        this.inboxDir = inboxDir;
        this.filtersDir = filtersDir;
        this.dsdTool = dsdTool;
        this.log = log;
        this.available = false;
        this.sources = new Map(); // id -> source
        this._seen = new Map(); // abs path -> {size, mtimeMs, since}
        this._stageQueue = Promise.resolve();
        this._profileReports = new Map(); // name -> {key, report|promise}
        this._timer = null;
        this._watchers = [];
        this._scanScheduled = false;
    }

    start() {
        try {
            fs.mkdirSync(path.join(this.inboxDir, "Imported"), { recursive: true });
            this.available = true;
        } catch (err) {
            this.log(`importer: inbox unavailable (${err.message})`);
            this.available = false;
            return this;
        }
        try {
            const w = fs.watch(this.inboxDir, { recursive: true }, () => this._scheduleScan());
            w.on("error", () => {});
            this._watchers.push(w);
        } catch {
            // inotify unavailable: interval rescan still covers it
        }
        this._timer = setInterval(() => this.scan(), 5000);
        this._timer.unref?.();
        this.scan();
        return this;
    }

    stop() {
        if (this._timer) clearInterval(this._timer);
        for (const w of this._watchers) w.close();
    }

    _scheduleScan() {
        if (this._scanScheduled) return;
        this._scanScheduled = true;
        setTimeout(() => {
            this._scanScheduled = false;
            this.scan();
        }, 500);
    }

    /** Rescan the inbox; classify stable sources. Emits "changed" on change. */
    scan() {
        if (!this.available) return;
        let entries;
        try {
            entries = fs.readdirSync(this.inboxDir, { withFileTypes: true });
        } catch (err) {
            this.log(`importer: scan failed (${err.message})`);
            return;
        }
        const groups = new Map(); // id -> {kind, label, files:[{abs,rel}]}
        const loose = [];
        for (const e of entries) {
            if (e.name.startsWith(".") || e.name.startsWith("._") || IGNORE_NAMES.has(e.name)) continue;
            if (e.name === "Imported") continue;
            const abs = path.join(this.inboxDir, e.name);
            if (e.isDirectory()) {
                let files = [];
                try {
                    files = listFilesRecursive(abs);
                } catch {
                    continue;
                }
                if (files.length > 0) {
                    groups.set(`dir:${e.name}`, { kind: "dir", label: e.name, root: abs, files });
                }
            } else if (e.isFile() && e.name.toLowerCase().endsWith(".zip")) {
                groups.set(`zip:${e.name}`, {
                    kind: "zip",
                    label: e.name,
                    root: abs,
                    files: [{ abs, rel: e.name }],
                });
            } else if (e.isFile()) {
                loose.push({ abs, rel: e.name });
            }
        }
        if (loose.length > 0) {
            groups.set("loose", { kind: "loose", label: "loose files", root: this.inboxDir, files: loose });
        }

        const now = Date.now();
        let changed = false;
        // Track stability.
        const liveIds = new Set(groups.keys());
        for (const id of [...this.sources.keys()]) {
            if (!liveIds.has(id)) {
                this.sources.delete(id);
                changed = true;
            }
        }
        for (const [id, g] of groups) {
            let fingerprint = [];
            let stable = true;
            for (const f of g.files) {
                let st;
                try {
                    st = fs.statSync(f.abs);
                } catch {
                    stable = false;
                    continue;
                }
                const prev = this._seen.get(f.abs);
                if (!prev || prev.size !== st.size || prev.mtimeMs !== st.mtimeMs) {
                    this._seen.set(f.abs, { size: st.size, mtimeMs: st.mtimeMs, since: now });
                    stable = false;
                } else if (now - prev.since < STABLE_MS) {
                    stable = false;
                }
                fingerprint.push(`${f.rel}:${st.size}:${st.mtimeMs}`);
            }
            fingerprint = fingerprint.sort().join("|");
            const existing = this.sources.get(id);
            if (!stable) {
                if (!existing || existing.status !== "copying") {
                    this.sources.set(id, { id, kind: g.kind, label: g.label, status: "copying", files: [], errors: [], warnings: [], ambiguous: [] });
                    changed = true;
                }
                continue;
            }
            if (existing && existing.fingerprint === fingerprint && existing.status !== "copying") {
                continue; // already classified
            }
            const src = this._classify(id, g, fingerprint);
            this.sources.set(id, src);
            changed = true;
        }
        if (changed) this.emit("changed");
    }

    /** Build a classified source object. */
    _classify(id, group, fingerprint) {
        const src = {
            id,
            kind: group.kind,
            label: group.label,
            root: group.root,
            rootFiles: group.files.map((f) => f.abs),
            fingerprint,
            status: "ready",
            files: [], // {rel, desc, error, warning}
            errors: [],
            warnings: [],
            notes: [],
            ambiguous: [], // {key, rel, def}
            slots: [], // {ch, rate, srcRel|zipName, zipEntry?, wavChannel, scale, delaySamples, raw?}
            peq: [], // {ch: 'L'|'R'|null, rel, text, bands}
            suggestedName: "profile",
            staged: null,
            stageState: "none",
            stageError: null,
        };
        try {
            // Load items: {rel, buf(), ext, size}
            const items = [];
            if (group.kind === "zip") {
                // Size check before the read, so an oversized drop is never
                // pulled into memory at all.
                if (fs.statSync(group.root).size > MAX_FILE_BYTES) throw new Error("ZIP too large");
                const zipBuf = fs.readFileSync(group.root);
                if (zipBuf.length > MAX_FILE_BYTES) throw new Error("ZIP too large");
                for (const e of listZip(zipBuf)) {
                    if (e.dir) continue;
                    const ext = path.extname(e.name).toLowerCase();
                    items.push({
                        rel: e.name,
                        ext,
                        size: e.size,
                        read: () => e.read(),
                    });
                }
                src.suggestedName = sanitizeName(path.basename(group.label, path.extname(group.label)));
            } else {
                for (const f of group.files) {
                    const ext = path.extname(f.rel).toLowerCase();
                    const size = fs.statSync(f.abs).size;
                    if (size > MAX_FILE_BYTES) {
                        src.files.push({ rel: f.rel, error: "file too large" });
                        continue;
                    }
                    if (ext === ".zip") {
                        // A zip inside a folder: unpack into items too.
                        try {
                            for (const e of listZip(fs.readFileSync(f.abs))) {
                                if (!e.dir) {
                                    items.push({
                                        rel: `${f.rel}/${e.name}`,
                                        ext: path.extname(e.name).toLowerCase(),
                                        size: e.size,
                                        read: () => e.read(),
                                    });
                                }
                            }
                        } catch (err) {
                            src.files.push({ rel: f.rel, error: `bad zip: ${err.message}` });
                        }
                        continue;
                    }
                    items.push({ rel: f.rel, ext, size, read: () => fs.readFileSync(f.abs) });
                }
                src.suggestedName =
                    group.kind === "dir" ? sanitizeName(group.label) : "profile";
            }

            const cfgs = items.filter((i) => i.ext === ".cfg");
            if (cfgs.length > 0) {
                this._planConvolver(src, items, cfgs);
            } else {
                this._planLoose(src, items);
            }

            // Name fallback: common prefix of IR files.
            if (src.suggestedName === "profile") {
                const stems = src.slots
                    .map((s) => path.basename(s.srcRel || "", path.extname(s.srcRel || "")))
                    .filter(Boolean);
                const pfx = sanitizeName(commonPrefix(stems));
                if (pfx && pfx.length >= 3 && pfx !== "profile") src.suggestedName = pfx;
            }

            // Cross-file conflicts: two files claiming the same channel+rate.
            const seen = new Map();
            for (const s of src.slots) {
                if (s.ch === "ambiguous") continue;
                for (const ch of s.ch === "both" ? ["L", "R"] : [s.ch]) {
                    const key = `${ch}@${s.rate}`;
                    if (seen.has(key)) {
                        src.errors.push(`both "${seen.get(key)}" and "${s.srcRel}" map to ${ch} at ${kHz(s.rate)}`);
                    } else {
                        seen.set(key, s.srcRel);
                    }
                }
            }
            if (src.slots.length === 0 && src.peq.length === 0 && src.errors.length === 0) {
                src.errors.push("no usable correction files found (WAV impulse responses or REW EQ .txt)");
            }
        } catch (err) {
            src.errors.push(err.message);
        }
        if (src.errors.length > 0) src.status = "error";
        return src;
    }

    _planConvolver(src, items, cfgs) {
        src.notes.push("Roon/convolver format (.cfg)");
        const byName = new Map();
        for (const it of items) {
            byName.set(path.basename(it.rel).toLowerCase(), it);
        }
        const byRate = new Map();
        const used = new Set(cfgs.map((c) => c.rel));
        for (const cfgItem of cfgs.sort((a, b) => a.rel.localeCompare(b.rel))) {
            let plan;
            try {
                plan = stereoPlan(parseCfg(cfgItem.read().toString("utf8")));
            } catch (err) {
                src.errors.push(`${cfgItem.rel}: ${err.message}`);
                continue;
            }
            if (byRate.has(plan.rate)) {
                src.warnings.push(`${cfgItem.rel}: duplicate cfg for ${kHz(plan.rate)}; using the first`);
                continue;
            }
            byRate.set(plan.rate, plan);
            for (const chName of ["L", "R"]) {
                const spec = plan[chName];
                const item = byName.get(spec.file.toLowerCase());
                if (!item) {
                    src.errors.push(`${cfgItem.rel}: referenced file "${spec.file}" not found`);
                    continue;
                }
                used.add(item.rel);
                const slot = {
                    ch: chName,
                    rate: plan.rate,
                    srcRel: item.rel,
                    item,
                    scale: spec.scale,
                    delayMs: spec.delayMs,
                };
                if (item.ext === ".wav") {
                    try {
                        const buf = item.read();
                        const info = parseWav(buf);
                        if (info.rate !== plan.rate) {
                            src.warnings.push(`${item.rel}: WAV header says ${kHz(info.rate)}, cfg says ${kHz(plan.rate)}; using the header`);
                            slot.rate = info.rate;
                        }
                        slot.wavChannel = Math.min(spec.fileCh, info.channels - 1);
                        slot.frames = info.frames;
                        this._checkIrLength(src, item.rel, info.frames, info.rate);
                    } catch (err) {
                        src.errors.push(`${item.rel}: ${err.message}`);
                        continue;
                    }
                } else if (item.ext === ".dbl" || item.ext === ".pcm") {
                    slot.raw = item.ext.slice(1);
                    slot.frames = Math.floor(item.size / (item.ext === ".dbl" ? 8 : 4));
                    this._checkIrLength(src, item.rel, slot.frames, plan.rate);
                } else {
                    src.errors.push(`${item.rel}: unsupported impulse format "${item.ext}" (use WAV, .dbl or .pcm)`);
                    continue;
                }
                src.slots.push(slot);
            }
        }
        for (const it of items) {
            if (!used.has(it.rel) && it.ext !== ".txt") {
                src.warnings.push(`${it.rel}: not referenced by any cfg; ignored`);
            }
        }
        // PEQ text files still apply.
        this._planTxt(src, items.filter((i) => i.ext === ".txt"));
        for (const s of src.slots) {
            src.files.push({ rel: s.srcRel, desc: `${s.ch} · ${kHz(s.rate)} · ${s.frames ?? "?"} taps` });
        }
    }

    _planLoose(src, items) {
        for (const it of items) {
            if (it.ext === ".wav") {
                let info;
                let buf;
                try {
                    buf = it.read();
                    info = parseWav(buf);
                } catch (err) {
                    src.files.push({ rel: it.rel, error: err.message });
                    src.errors.push(`${it.rel}: ${err.message}`);
                    continue;
                }
                const okLen = this._checkIrLength(src, it.rel, info.frames, info.rate);
                if (!okLen) {
                    src.files.push({ rel: it.rel, error: `impulse longer than ${IR_MAX_S} s; not a correction filter?` });
                    continue;
                }
                const fmt = `${info.format === "float" ? "float" : "int"}${info.bits}`;
                if (info.channels === 2) {
                    src.slots.push({ ch: "L", rate: info.rate, srcRel: it.rel, item: it, wavChannel: 0, scale: 1, delayMs: 0, frames: info.frames });
                    src.slots.push({ ch: "R", rate: info.rate, srcRel: it.rel, item: it, wavChannel: 1, scale: 1, delayMs: 0, frames: info.frames });
                    src.files.push({ rel: it.rel, desc: `stereo -> L+R · ${kHz(info.rate)} · ${info.frames} taps · ${fmt}` });
                } else {
                    const ch = channelFromStem(path.basename(it.rel, ".wav"));
                    if (ch) {
                        src.slots.push({ ch, rate: info.rate, srcRel: it.rel, item: it, wavChannel: 0, scale: 1, delayMs: 0, frames: info.frames });
                        src.files.push({ rel: it.rel, desc: `${ch} · ${kHz(info.rate)} · ${info.frames} taps · ${fmt}` });
                    } else {
                        const key = `imp_ch_${shortKey(it.rel)}`;
                        src.slots.push({ ch: "ambiguous", key, rate: info.rate, srcRel: it.rel, item: it, wavChannel: 0, scale: 1, delayMs: 0, frames: info.frames });
                        src.ambiguous.push({ key, rel: it.rel, rate: info.rate });
                        src.files.push({ rel: it.rel, desc: `mono (channel?) · ${kHz(info.rate)} · ${info.frames} taps · ${fmt}` });
                    }
                }
            } else if (it.ext === ".txt") {
                // handled below
            } else if (it.ext === ".dbl" || it.ext === ".pcm") {
                src.files.push({ rel: it.rel, error: "raw impulse needs a convolver .cfg for its sample rate; export WAV instead" });
                src.errors.push(`${it.rel}: raw ${it.ext} without a .cfg`);
            } else if (AUDIO_REJECT.has(it.ext)) {
                src.files.push({ rel: it.rel, error: "unsupported audio container; export as WAV (32-bit float) from REW" });
                src.errors.push(`${it.rel}: export as WAV`);
            } else {
                src.notes.push(`${it.rel}: ignored`);
            }
        }
        this._planTxt(src, items.filter((i) => i.ext === ".txt"));
        // Ambiguity defaults: a lone mono file for its rate (with no L/R
        // sibling) is most likely a both-channels correction.
        for (const amb of src.ambiguous) {
            const others = src.slots.filter((s) => s.rate === amb.rate && s.key !== amb.key);
            amb.def = others.length === 0 ? "both" : "skip";
        }
    }

    _planTxt(src, txts) {
        for (const it of txts.sort((a, b) => a.rel.localeCompare(b.rel))) {
            let parsed;
            try {
                parsed = parsePeqText(it.read().toString("utf8"));
            } catch (err) {
                src.files.push({ rel: it.rel, error: err.message });
                continue;
            }
            if (parsed.bands.length === 0) {
                if (parsed.looksLikeRew) {
                    src.warnings.push(`${it.rel}: REW export but every filter is OFF/unsupported`);
                } else {
                    src.notes.push(`${it.rel}: no EQ filters found; ignored`);
                }
                continue;
            }
            const ch = channelFromStem(path.basename(it.rel, ".txt"));
            if (src.peq.some((p) => p.ch === ch)) {
                src.warnings.push(`${it.rel}: extra ${ch ? ch + " " : ""}EQ file; using the first`);
                continue;
            }
            src.peq.push({ ch, rel: it.rel, item: it, bands: parsed.bands.length });
            src.files.push({
                rel: it.rel,
                desc: `parametric EQ · ${parsed.bands.length} bands${ch ? ` · ${ch} only` : " · both channels"}`,
            });
            if (parsed.skipped.length > 0) {
                src.warnings.push(`${it.rel}: ${parsed.skipped.length} line(s) skipped (unsupported filter types)`);
            }
        }
    }

    _checkIrLength(src, rel, frames, rate) {
        const dur = frames / Math.max(1, rate);
        if (dur > IR_MAX_S) {
            src.errors.push(`${rel}: impulse is ${dur.toFixed(1)} s long (max ${IR_MAX_S} s)`);
            return false;
        }
        if (dur > IR_WARN_S) {
            src.warnings.push(`${rel}: impulse is ${dur.toFixed(1)} s (${frames} taps): heavy but workable`);
        }
        return true;
    }

    /** Apply channel choices; null when ambiguity is unresolved. */
    resolveSlots(src, choices = {}) {
        const out = [];
        for (const s of src.slots) {
            if (s.ch !== "ambiguous") {
                out.push(s);
                continue;
            }
            const def = src.ambiguous.find((a) => a.key === s.key)?.def || "skip";
            const pick = choices[s.key] || def;
            if (pick === "skip") continue;
            if (pick === "both") {
                out.push({ ...s, ch: "L" });
                out.push({ ...s, ch: "R" });
            } else if (pick === "L" || pick === "R") {
                out.push({ ...s, ch: pick });
            }
        }
        return out;
    }

    /** Kick staging if needed (async, serialized). Safe to call often. */
    maybeStage(sourceId, choices = {}) {
        const src = this.sources.get(sourceId);
        if (!src || src.status !== "ready") return;
        const slots = this.resolveSlots(src, choices);
        const key = JSON.stringify({
            f: src.fingerprint,
            s: slots.map((s) => [s.ch, s.rate, s.srcRel, s.wavChannel, s.scale, s.delayMs]),
            p: src.peq.map((p) => [p.ch, p.rel]),
        });
        if (src.staged?.key === key || (src.stageState === "staging" && src._stagingKey === key)) return;
        if (slots.length === 0 && src.peq.length === 0) return;
        src.stageState = "staging";
        src._stagingKey = key;
        this._stageQueue = this._stageQueue
            .then(() => this._stage(src, slots, key))
            .catch((err) => {
                src.stageState = "error";
                src.stageError = err.message;
                this.log(`importer: staging failed: ${err.message}`);
                this.emit("changed");
            });
    }

    async _stage(src, slots, key) {
        if (src._stagingKey !== key) return; // superseded
        const dir = path.join(this.filtersDir, `.staging-${shortKey(src.id)}`);
        fs.rmSync(dir, { recursive: true, force: true });
        fs.mkdirSync(dir, { recursive: true });
        const name = "staged"; // canonical file prefix; final name applied on commit
        for (const s of slots) {
            const fname = `${name}_${s.ch}_${s.rate}.wav`;
            const target = path.join(dir, fname);
            const buf = s.item.read();
            if (!s.raw) {
                const info = parseWav(buf);
                const plain =
                    info.channels === 1 &&
                    s.scale === 1 &&
                    (s.delayMs || 0) === 0 &&
                    (info.format === "int" || (info.format === "float" && info.bits === 32));
                if (plain) {
                    fs.writeFileSync(target, buf); // engine reads it as-is
                    continue;
                }
                let samples = readChannel(buf, info, s.wavChannel || 0);
                samples = this._transform(samples, s, info.rate);
                fs.writeFileSync(target, writeWavMonoF32(samples, info.rate));
            } else {
                let samples = readRaw(buf, s.raw);
                samples = this._transform(samples, s, s.rate);
                fs.writeFileSync(target, writeWavMonoF32(samples, s.rate));
            }
        }
        for (const p of src.peq) {
            const fname = p.ch ? `peq_${p.ch}.txt` : "peq.txt";
            fs.writeFileSync(path.join(dir, fname), p.item.read());
        }
        fs.writeFileSync(
            path.join(dir, "profile.json"),
            JSON.stringify(
                {
                    imported_at: new Date().toISOString(),
                    source: src.label,
                    files: src.files.map((f) => f.rel),
                    tool: "roon-extension-dsd-engine",
                },
                null,
                2
            )
        );
        const report = await this._validate(dir);
        if (src._stagingKey !== key) return; // superseded while validating
        src.staged = { key, dir, report, summary: summarizeReport(report) };
        src.stageState = "done";
        src.stageError = null;
        this.emit("changed");
    }

    _transform(samples, slot, rate) {
        let out = samples;
        if (slot.scale !== 1) {
            out = Float64Array.from(out, (v) => v * slot.scale);
        }
        // cfg parsing caps delays at 1 s; the clamp here keeps the
        // allocation bounded even if a caller bypasses that path.
        const delaySamples = Math.min(rate, Math.round(((slot.delayMs || 0) / 1000) * rate));
        if (delaySamples > 0) {
            const shifted = new Float64Array(out.length + delaySamples);
            shifted.set(out, delaySamples);
            out = shifted;
        }
        return out;
    }

    _validate(dir) {
        return new Promise((resolve) => {
            if (!this.dsdTool || !fs.existsSync(this.dsdTool)) {
                resolve(null); // validation unavailable; commit still allowed
                return;
            }
            execFile(
                "nice",
                ["-n", "19", this.dsdTool, "filters", "--profile", dir, "--all-rates"],
                { timeout: 120000, maxBuffer: 4 * 1024 * 1024 },
                (err, stdout) => {
                    if (err && !stdout) {
                        resolve({ error: err.message });
                        return;
                    }
                    try {
                        resolve(JSON.parse(stdout));
                    } catch {
                        resolve({ error: "dsd-tool produced no report" });
                    }
                }
            );
        });
    }

    /** Commit a staged source as /etc/dsd-engine/filters/<name>. */
    async commit(sourceId, { name }) {
        const src = this.sources.get(sourceId);
        if (!src) throw new Error("import source disappeared");
        if (src.stageState !== "done" || !src.staged) throw new Error("profile is still being prepared");
        const summary = src.staged.summary;
        if (summary && summary.failedRates.length > 0) {
            throw new Error(`profile fails at ${summary.failedRates.map((r) => kHz(r)).join(", ")}`);
        }
        const clean = sanitizeName(name || src.suggestedName);
        const target = path.join(this.filtersDir, clean);
        let replaced = false;
        if (fs.existsSync(target)) {
            const trash = path.join(this.filtersDir, ".trash");
            fs.mkdirSync(trash, { recursive: true });
            fs.renameSync(target, path.join(trash, `${clean}-${Date.now()}`));
            replaced = true;
        }
        // Rename canonical files to the final profile name.
        for (const f of fs.readdirSync(src.staged.dir)) {
            if (f.startsWith("staged_")) {
                fs.renameSync(path.join(src.staged.dir, f), path.join(src.staged.dir, clean + f.slice("staged".length)));
            }
        }
        fs.renameSync(src.staged.dir, target);
        this._archive(src, clean);
        this.sources.delete(sourceId);
        this._profileReports.delete(clean);
        this.emit("changed");
        this.log(`importer: committed profile "${clean}"${replaced ? " (replaced)" : ""}`);
        return { name: clean, replaced };
    }

    _archive(src, name) {
        const stamp = new Date().toISOString().slice(0, 16).replace("T", " ").replace(":", "");
        const dest = path.join(this.inboxDir, "Imported", `${name} ${stamp}`);
        // rename() on a foreign-owned directory fails (needs write access on
        // the dir itself to update ".."); fall back to copy + delete.
        const move = (from, to) => {
            try {
                fs.renameSync(from, to);
            } catch {
                fs.cpSync(from, to, { recursive: true });
                fs.rmSync(from, { recursive: true, force: true });
            }
        };
        try {
            fs.mkdirSync(dest, { recursive: true });
            if (src.kind === "zip" || src.kind === "dir") {
                move(src.root, path.join(dest, path.basename(src.root)));
            } else {
                for (const abs of src.rootFiles || []) {
                    if (fs.existsSync(abs)) {
                        move(abs, path.join(dest, path.basename(abs)));
                    }
                }
            }
        } catch (err) {
            this.log(`importer: archive failed (${err.message}); sources left in the inbox`);
        }
    }

    /** Validation report for an existing profile (cached; async fill). */
    profileReport(name) {
        // Only a plain directory name inside the filters dir is a profile;
        // separators or ".." would point the validator anywhere else.
        if (!name || name === "off" || name.startsWith(".") || path.basename(name) !== name) return null;
        const dir = path.join(this.filtersDir, name);
        let mtime = 0;
        try {
            mtime = fs.statSync(dir).mtimeMs;
        } catch {
            return null;
        }
        const cached = this._profileReports.get(name);
        if (cached && cached.key === mtime) return cached.report; // may be null while pending
        this._profileReports.set(name, { key: mtime, report: null });
        this._validate(dir).then((report) => {
            const cur = this._profileReports.get(name);
            if (cur && cur.key === mtime) {
                cur.report = report;
                this.emit("changed");
            }
        });
        return null;
    }

    listProfiles() {
        try {
            return fs
                .readdirSync(this.filtersDir, { withFileTypes: true })
                .filter((e) => e.isDirectory() && !e.name.startsWith("."))
                .map((e) => e.name)
                .sort();
        } catch {
            return [];
        }
    }

    deleteProfile(name) {
        const clean = sanitizeName(name);
        const dir = path.join(this.filtersDir, clean);
        if (!fs.existsSync(dir)) throw new Error(`no profile "${clean}"`);
        const trash = path.join(this.filtersDir, ".trash");
        fs.mkdirSync(trash, { recursive: true });
        fs.renameSync(dir, path.join(trash, `${clean}-${Date.now()}`));
        this._profileReports.delete(clean);
        this.emit("changed");
    }

    renameProfile(from, to) {
        const src = path.join(this.filtersDir, sanitizeName(from));
        const clean = sanitizeName(to);
        const dst = path.join(this.filtersDir, clean);
        if (!fs.existsSync(src)) throw new Error(`no profile "${from}"`);
        if (fs.existsSync(dst)) throw new Error(`profile "${clean}" already exists`);
        // Profile WAVs embed the profile name prefix; rename them too.
        for (const f of fs.readdirSync(src)) {
            const m = f.match(/^(.*)(_[LR]_\d+\.wav)$/i);
            if (m && m[1] === sanitizeName(from)) {
                fs.renameSync(path.join(src, f), path.join(src, clean + m[2]));
            }
        }
        fs.renameSync(src, dst);
        this._profileReports.delete(sanitizeName(from));
        this.emit("changed");
        return clean;
    }

    /** View model for the settings layout. */
    getState() {
        const sources = [...this.sources.values()];
        return {
            available: this.available,
            inboxDir: this.inboxDir,
            sources,
            ready: sources.filter((s) => s.status === "ready"),
            copying: sources.filter((s) => s.status === "copying").length,
            waiting: sources.filter((s) => s.status !== "error").length,
        };
    }
}

/** Condense a dsd-tool --all-rates report for the settings page. */
function summarizeReport(report) {
    if (!report) return null;
    if (report.error) return { error: report.error, failedRates: [], lines: [] };
    const rates = report.rates || {};
    const failedRates = [];
    let sample = null;
    const resampledFrom = new Set();
    for (const [rate, r] of Object.entries(rates)) {
        if (!r.ok) {
            failedRates.push(Number(rate));
            continue;
        }
        if (!sample || Number(rate) === 44100) sample = { rate: Number(rate), r };
        for (const side of ["fir_l", "fir_r"]) {
            if (r[side] && r[side].resampled) resampledFrom.add(`${side.slice(-1).toUpperCase()}@${rate}`);
        }
    }
    const lines = [];
    if (sample) {
        const { r } = sample;
        const fir = (side, tag) =>
            r[side] ? `${tag} ${r[side].taps.toLocaleString("en")} taps` : null;
        const firLine = [fir("fir_l", "L"), fir("fir_r", "R")].filter(Boolean).join(", ");
        if (firLine) lines.push(`FIR at ${kHz(sample.rate)}: ${firLine}`);
        if (r.peq_l_bands || r.peq_r_bands) {
            lines.push(`Parametric EQ: ${r.peq_l_bands} band(s) L, ${r.peq_r_bands} R`);
        }
        lines.push(`Peak gain ${r.peak_gain_db > 0 ? "+" : ""}${r.peak_gain_db} dB -> automatic headroom ${r.headroom_db} dB`);
    }
    return { failedRates, lines, rates, error: null };
}

module.exports = { Importer, summarizeReport, channelFromStem, commonPrefix };
