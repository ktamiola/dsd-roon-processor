"use strict";

// Small shared helpers (no dependencies).

const fs = require("fs");
const path = require("path");

/** 44100 -> "44.1 kHz", null -> "——". */
function kHz(hz) {
    if (!hz) return "——";
    const k = hz / 1000;
    return (k % 1 ? k.toFixed(1) : k.toFixed(0)) + " kHz";
}

/** What the loopback carries, from a status or session object: "44.1 kHz",
 *  "DSD256", "DSD64 (DoP)". Older engines report only fs_in. */
function sourceLabel(s) {
    return s?.source?.label || kHz(s?.fs_in);
}

/** True when the session's source is DSD (native or DoP). */
function isDsdSource(s) {
    return Boolean(s?.source && s.source.kind !== "pcm");
}

/** Seconds -> "3 d 4 h", "2 h 05 m", "4 m", "12 s". */
function fmtDuration(s) {
    s = Math.max(0, Math.round(s));
    const d = Math.floor(s / 86400);
    const h = Math.floor((s % 86400) / 3600);
    const m = Math.floor((s % 3600) / 60);
    if (d > 0) return `${d} d ${h} h`;
    if (h > 0) return `${h} h ${String(m).padStart(2, "0")} m`;
    if (m > 0) return `${m} m ${String(s % 60).padStart(2, "0")} s`;
    return `${s} s`;
}

/** Epoch seconds -> "12:33" or "Dec 20 12:33" when not today. */
function fmtTime(epochS) {
    const d = new Date(epochS * 1000);
    const now = new Date();
    const hm = `${String(d.getHours()).padStart(2, "0")}:${String(d.getMinutes()).padStart(2, "0")}`;
    if (d.toDateString() === now.toDateString()) return hm;
    const mon = d.toLocaleString("en", { month: "short" });
    return `${mon} ${d.getDate()} ${hm}`;
}

/** Profile/file name -> safe directory name: never empty, never hidden
 *  (leading dot) and never a path component like "." or "..". */
function sanitizeName(s) {
    let clean = String(s || "")
        .replace(/[^\w .\-]+/g, " ")
        .replace(/\s+/g, " ")
        .trim()
        .slice(0, 48)
        .replace(/^[.\-\s]+/, "")
        .trim();
    if (!clean || /^\.+$/.test(clean)) return "profile";
    return clean;
}

/** Unicode sparkline over numeric values (null gaps -> space). */
function sparkline(values, width = 30) {
    const bars = "▁▂▃▄▅▆▇█";
    if (!values || values.length === 0) return "";
    // Resample to `width` buckets (max per bucket).
    const buckets = [];
    const per = values.length / width;
    for (let b = 0; b < width && b * per < values.length; b++) {
        let best = null;
        for (let i = Math.floor(b * per); i < Math.min(values.length, Math.ceil((b + 1) * per)); i++) {
            const v = values[i];
            if (v != null && (best == null || v > best)) best = v;
        }
        buckets.push(best);
    }
    const present = buckets.filter((v) => v != null);
    if (present.length === 0) return "";
    const max = Math.max(...present);
    const min = Math.min(...present, 0);
    const span = max - min || 1;
    return buckets
        .map((v) => (v == null ? " " : bars[Math.min(7, Math.max(0, Math.round(((v - min) / span) * 7)))]))
        .join("");
}

/** Atomic-ish file write (tmp + rename). */
function atomicWrite(file, data) {
    const tmp = `${file}.tmp-${process.pid}`;
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(tmp, data);
    fs.renameSync(tmp, file);
}

/** Short stable key for a string (for dynamic setting names). */
function shortKey(s) {
    let h = 0x811c9dc5;
    for (let i = 0; i < s.length; i++) {
        h ^= s.charCodeAt(i);
        h = Math.imul(h, 0x01000193) >>> 0;
    }
    return h.toString(36);
}

/** Median of an array of numbers. */
function median(arr) {
    if (!arr || arr.length === 0) return null;
    const s = [...arr].sort((a, b) => a - b);
    const mid = Math.floor(s.length / 2);
    return s.length % 2 ? s[mid] : (s[mid - 1] + s[mid]) / 2;
}

/** The server's LAN IPv4: the first private-range address, else the first
 *  external one (for the smb:// instructions shown to the user). */
function lanAddress() {
    const os = require("os");
    let first = null;
    for (const addrs of Object.values(os.networkInterfaces() || {})) {
        for (const a of addrs || []) {
            if (a.family !== "IPv4" || a.internal) continue;
            if (!first) first = a.address;
            if (/^(10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.)/.test(a.address)) return a.address;
        }
    }
    return first;
}

/** Display name of the playback DAC from the engine status; older engines
 *  (no `dac` object) fall back to a generic name. */
function dacName(st) {
    return st?.dac?.name || "the DAC";
}

/** CPU brand string -> one-line display ("AMD Ryzen 5 7600X3D"). */
function cpuModelShort(model) {
    return String(model || "")
        .replace(/\(R\)|\(TM\)/gi, "")
        .replace(/\s*\d+-Core Processor$/i, "")
        .replace(/\s+with Radeon Graphics$/i, "")
        .replace(/\s*CPU\s*@\s*[\d.]+\s*GHz$/i, "")
        .replace(/\s+/g, " ")
        .trim();
}

module.exports = {
    kHz, sourceLabel, isDsdSource, fmtDuration, fmtTime, sanitizeName, sparkline,
    atomicWrite, shortKey, median, lanAddress, dacName, cpuModelShort,
};
