"use strict";

// Performance/stability bookkeeping: samples the engine status stream
// (every 2 s), per-core CPU from /proc/stat and the k10temp CPU sensor;
// keeps 1 h of fine history and 7 d of minute history (persisted), mirrors
// the engine event log and remembers measured speeds per configuration.

const fs = require("fs");
const path = require("path");
const { atomicWrite, median, fmtDuration } = require("./util");

const FINE_CAP = 1800; // 1 h at 2 s
const MINUTE_CAP = 7 * 24 * 60; // 7 d at 1 min
const EVENTS_CAP = 500;
const SPEED_SAMPLES_CAP = 32;

const DROPOUT_KEYS = ["out_xruns", "cap_overruns", "ring_underruns", "drops", "sdm_resets"];
const SIGNAL_KEYS = ["sdm_overloads", "limited", "pcm_clips"];

class Stats {
    constructor({ engine, dir, log = () => {} }) {
        this.engine = engine;
        this.dir = dir;
        this.log = log;
        this.file = path.join(dir, "history.json");
        this.fine = []; // {t, state, speed, speedMin, busy:[4], queued, shift, cpu:{core:pct}, temp}
        this.minutes = []; // {t, speed(min of minute), worstCpu, temp, dropouts}
        this.events = []; // engine events, mirrored
        this.speedByConfig = {}; // key -> [recent speeds]
        this.lastEventSeq = 0;
        this.lastDropoutAt = null; // epoch s
        this.lastDropoutEvent = null;
        this._lastCpu = null;
        this._tempPath = undefined;
        this._minuteBucket = null;
        this._lastPersist = 0;
        this._speedSampleCounter = 0;
        this._load();
    }

    start() {
        this.engine.on("status", (st) => this._sample(st));
        this._eventTimer = setInterval(() => this._syncEvents().catch(() => {}), 10000);
        this._eventTimer.unref?.();
        this._syncEvents().catch(() => {});
        return this;
    }

    stop() {
        if (this._eventTimer) clearInterval(this._eventTimer);
        this._persist();
    }

    _load() {
        try {
            const d = JSON.parse(fs.readFileSync(this.file, "utf8"));
            this.minutes = d.minutes || [];
            this.events = d.events || [];
            this.speedByConfig = d.speedByConfig || {};
            this.lastEventSeq = d.lastEventSeq || 0;
            this.lastDropoutAt = d.lastDropoutAt || null;
            this.lastDropoutEvent = d.lastDropoutEvent || null;
        } catch {
            // first run
        }
    }

    _persist() {
        try {
            atomicWrite(
                this.file,
                JSON.stringify({
                    minutes: this.minutes.slice(-MINUTE_CAP),
                    events: this.events.slice(-EVENTS_CAP),
                    speedByConfig: this.speedByConfig,
                    lastEventSeq: this.lastEventSeq,
                    lastDropoutAt: this.lastDropoutAt,
                    lastDropoutEvent: this.lastDropoutEvent,
                })
            );
        } catch (err) {
            this.log(`stats: persist failed (${err.message})`);
        }
    }

    _readCpu() {
        let text;
        try {
            text = fs.readFileSync("/proc/stat", "utf8");
        } catch {
            return null;
        }
        const rows = {};
        for (const line of text.split("\n")) {
            const m = line.match(/^cpu(\d+)\s+(.+)$/);
            if (!m) continue;
            const vals = m[2].split(/\s+/).map(Number);
            const idle = vals[3] + (vals[4] || 0);
            rows[m[1]] = { total: vals.reduce((a, b) => a + b, 0), idle };
        }
        const prev = this._lastCpu;
        this._lastCpu = rows;
        if (!prev) return null;
        const pct = {};
        for (const c of Object.keys(rows)) {
            if (!prev[c]) continue;
            const dt = rows[c].total - prev[c].total;
            const di = rows[c].idle - prev[c].idle;
            pct[c] = dt > 0 ? Math.max(0, Math.min(100, (100 * (dt - di)) / dt)) : 0;
        }
        return pct;
    }

    _readTemp() {
        if (this._tempPath === undefined) {
            this._tempPath = null;
            // CPU sensor by vendor: k10temp (AMD), coretemp (Intel package),
            // cpu_thermal (ARM boards, e.g. Raspberry Pi).
            const PREFERRED = ["k10temp", "coretemp", "cpu_thermal"];
            try {
                let best = null; // [rank, path]
                for (const h of fs.readdirSync("/sys/class/hwmon")) {
                    const base = `/sys/class/hwmon/${h}`;
                    try {
                        const name = fs.readFileSync(`${base}/name`, "utf8").trim();
                        const rank = PREFERRED.indexOf(name);
                        if (rank < 0 || !fs.existsSync(`${base}/temp1_input`)) continue;
                        if (!best || rank < best[0]) best = [rank, `${base}/temp1_input`];
                    } catch {}
                }
                if (best) this._tempPath = best[1];
            } catch {}
        }
        if (!this._tempPath) return null;
        try {
            return Math.round(parseInt(fs.readFileSync(this._tempPath, "utf8"), 10) / 100) / 10;
        } catch {
            return null;
        }
    }

    _sample(st) {
        const t = Math.floor(Date.now() / 1000);
        const cpu = this._readCpu();
        const temp = this._readTemp();
        const running = st.state === "running";
        const s = {
            t,
            state: st.state,
            speed: running ? st.processing_speed : null,
            speedMin: running ? st.processing_speed_min : null,
            queued: st.queued_ms,
            shift: st.rate_shift_ppm,
            cpu,
            temp,
            dropouts: DROPOUT_KEYS.reduce((a, k) => a + (st[k] || 0), 0),
        };
        this.fine.push(s);
        if (this.fine.length > FINE_CAP) this.fine.splice(0, this.fine.length - FINE_CAP);

        // Speed memory per configuration (1-in-5 subsampling).
        if (running && st.processing_speed != null && ++this._speedSampleCounter % 5 === 0) {
            const key = [
                st.mode,
                // DSD sources decode to 88.2 kHz but cost more than 88.2k PCM.
                st.source && st.source.kind !== "pcm" ? st.source.label : st.fs_in,
                st.filter,
                st.mode?.startsWith("dsd") ? st.modulator : "-",
                st.rc_profile && st.rc_profile !== "off" && !st.rc_bypass ? st.rc_profile : "off",
            ].join("|");
            const arr = (this.speedByConfig[key] = this.speedByConfig[key] || []);
            arr.push(st.processing_speed);
            if (arr.length > SPEED_SAMPLES_CAP) arr.splice(0, arr.length - SPEED_SAMPLES_CAP);
        }

        // Minute rollup.
        const minute = Math.floor(t / 60);
        if (!this._minuteBucket || this._minuteBucket.minute !== minute) {
            if (this._minuteBucket) this._flushMinute();
            this._minuteBucket = { minute, speeds: [], cpus: [], temps: [], dropouts: s.dropouts };
        }
        if (s.speed != null) this._minuteBucket.speeds.push(s.speed);
        if (cpu) this._minuteBucket.cpus.push(Math.max(...Object.values(cpu)));
        if (temp != null) this._minuteBucket.temps.push(temp);
        this._minuteBucket.dropoutsEnd = s.dropouts;

        if (t - this._lastPersist > 300) {
            this._lastPersist = t;
            this._persist();
        }
    }

    _flushMinute() {
        const b = this._minuteBucket;
        this.minutes.push({
            t: b.minute * 60,
            speed: b.speeds.length ? Math.min(...b.speeds) : null,
            cpu: b.cpus.length ? Math.max(...b.cpus) : null,
            temp: b.temps.length ? Math.max(...b.temps) : null,
            dropouts: Math.max(0, (b.dropoutsEnd || 0) - b.dropouts),
        });
        if (this.minutes.length > MINUTE_CAP) this.minutes.splice(0, this.minutes.length - MINUTE_CAP);
    }

    async _syncEvents() {
        if (!this.engine.status) return;
        const r = await this.engine.events(this.lastEventSeq);
        let dirty = false;
        for (const ev of r.events || []) {
            this.events.push(ev);
            this.lastEventSeq = Math.max(this.lastEventSeq, ev.seq);
            dirty = true;
            if (ev.kind === "dropout") {
                this.lastDropoutAt = ev.last_t || ev.t;
                this.lastDropoutEvent = ev;
            }
        }
        // Coalesced events update in place: re-fetch the tail periodically by
        // resetting nothing; the engine amends counts on its own entries, so
        // we refresh our copy of the final 10.
        if (dirty) {
            if (this.events.length > EVENTS_CAP) this.events.splice(0, this.events.length - EVENTS_CAP);
            this.emitChanged?.();
        }
    }

    /** Median measured speed for a configuration key ("mode|fs|filter|mod|rc"). */
    speedFor(mode, fsIn, filter, modulator, rcProfile) {
        const key = [mode, fsIn, filter, modulator || "-", rcProfile || "off"].join("|");
        const m = median(this.speedByConfig[key]);
        return m == null ? null : Math.round(m * 10) / 10;
    }

    /** Best known speed for (mode, filter, modulator) across input rates. */
    speedAnyRate(mode, filter, modulator) {
        let best = null;
        for (const [key, arr] of Object.entries(this.speedByConfig)) {
            const [m, , f, mod] = key.split("|");
            if (m !== mode) continue;
            if (filter && f !== filter) continue;
            if (modulator && mod !== modulator) continue;
            const v = median(arr);
            if (v != null && (best == null || v < best)) best = v; // conservative: slowest median
        }
        return best == null ? null : Math.round(best * 10) / 10;
    }

    /** Stability verdict from the live status + event history. */
    verdict(st) {
        if (!st) {
            return { ok: false, line: "engine unreachable", detail: null };
        }
        const dropouts = DROPOUT_KEYS.reduce((a, k) => a + (st[k] || 0), 0);
        const now = Math.floor(Date.now() / 1000);
        if (dropouts === 0) {
            const since = Math.max(st.counters_since || 0, st.started_at || 0);
            const span = since > 0 ? now - since : null;
            return {
                ok: true,
                line: span != null ? `stable — no dropouts for ${fmtDuration(span)}` : "stable — no dropouts",
                detail: null,
            };
        }
        let detail = null;
        if (this.lastDropoutEvent) {
            detail = this.lastDropoutEvent.msg;
        }
        const ago = this.lastDropoutAt ? `, last ${fmtDuration(now - this.lastDropoutAt)} ago` : "";
        return {
            ok: false,
            line: `${dropouts} dropout event(s) since counter reset${ago}`,
            detail,
        };
    }

    /** Signal-quality counters (not dropouts). */
    signalCounters(st) {
        if (!st) return [];
        const names = { sdm_overloads: "modulator overloads", limited: "limiter hits", pcm_clips: "PCM clips" };
        return SIGNAL_KEYS.map((k) => ({ key: k, name: names[k], value: st[k] || 0 }));
    }

    /** Values (or nulls) for the last `seconds`, for sparklines. */
    recentSpeeds(seconds = 3600) {
        const cutoff = Date.now() / 1000 - seconds;
        return this.fine.filter((s) => s.t >= cutoff).map((s) => s.speed);
    }

    recentDropoutWindows(seconds) {
        const cutoff = Date.now() / 1000 - seconds;
        let n = 0;
        for (const m of this.minutes) {
            if (m.t >= cutoff) n += m.dropouts;
        }
        // Include the open minute bucket.
        if (this._minuteBucket) {
            n += Math.max(0, (this._minuteBucket.dropoutsEnd || 0) - this._minuteBucket.dropouts);
        }
        return n;
    }

    latestCpu() {
        for (let i = this.fine.length - 1; i >= 0; i--) {
            if (this.fine[i].cpu) return { cpu: this.fine[i].cpu, temp: this.fine[i].temp };
        }
        return { cpu: null, temp: this._readTemp() };
    }

    recentEvents(n = 5) {
        return this.events.slice(-n);
    }
}

module.exports = { Stats, DROPOUT_KEYS, SIGNAL_KEYS };
