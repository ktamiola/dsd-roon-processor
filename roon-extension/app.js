"use strict";

// Roon extension for the DSD engine: structured settings (output, filter,
// modulator, room correction with guided SMB import, live performance and
// stability sections), status line and the now-playing dashboard.
//
// Talks newline-delimited JSON to the engine's Unix socket. Pairing token
// and the extension's own config live in config.json in the working
// directory.

const fs = require("fs");
const path = require("path");
const RoonApi = require("node-roon-api");
const RoonApiStatus = require("node-roon-api-status");
const RoonApiTransport = require("node-roon-api-transport");
let RoonApiImage = null;
try {
    RoonApiImage = require("node-roon-api-image");
} catch {
    // Album art disabled; the dashboard falls back to a machined placeholder.
}
const { version } = require("./package.json");
const { EngineClient } = require("./lib/engine");
const SettingsService = require("./lib/settings-service");
const { buildLayout } = require("./lib/layout");
const { Importer } = require("./lib/importer");
const { Stats } = require("./lib/stats");
const { startDashboard } = require("./lib/dashboard");
const { kHz, sourceLabel, fmtDuration, sanitizeName } = require("./lib/util");

const SOCKET = process.env.DSD_ENGINE_SOCKET || "/run/dsd-engine/control.sock";
const DASHBOARD_PORT = Number(process.env.DASHBOARD_PORT || 8088);
const INBOX_DIR = process.env.DSD_INBOX || "/srv/dsd-engine/inbox";
const FILTERS_DIR = process.env.DSD_FILTERS || "/etc/dsd-engine/filters";
const DSD_TOOL = process.env.DSD_TOOL || "/opt/dsd-engine/bin/dsd-tool";
const STATE_DIR = process.env.EXT_STATE_DIR || "/var/lib/dsd-engine/extension";
// Automatic now-playing zone matching (used until a zone is pinned in the
// settings): the loopback zone or a zone named after this install's DAC.
const ZONE_MATCH = /meitner|loopback|ma-?3/i;

const log = (message) => console.log(message);

// ------------------------------------------------------------- components

const engine = new EngineClient(SOCKET, log).start();
const importer = new Importer({ inboxDir: INBOX_DIR, filtersDir: FILTERS_DIR, dsdTool: DSD_TOOL, log }).start();
const stats = new Stats({ engine, dir: STATE_DIR, log }).start();

// Engine options (list) cache.
let optionsCache = null;
let optionsAt = 0;
async function refreshOptions() {
    if (optionsCache && Date.now() - optionsAt < 5000) return optionsCache;
    try {
        optionsCache = await engine.getOptions();
        optionsAt = Date.now();
    } catch {
        // keep the stale copy (or null)
    }
    return optionsCache;
}

// --------------------------------------------------- now playing (dashboard)

let nowPlaying = null; // { zone, state, title, artist, album, length, seek, image_key }
let pairedCore = null;
// Every zone the Core reports (for the "Now-playing zone" picker).
const zones = new Map(); // zone_id -> display_name
// Pinned zone (np_zone setting, persisted in config.json); null = automatic
// matching by name (ZONE_MATCH).
let npZoneId = null;

function recordZone(z) {
    if (z?.zone_id && z.display_name) zones.set(z.zone_id, z.display_name);
}

function zoneMatches(z) {
    if (npZoneId) return z.zone_id === npZoneId;
    const names = [z.display_name || "", ...(z.outputs || []).map((o) => o.display_name || "")];
    if (names.some((n) => ZONE_MATCH.test(n))) return true;
    // Also match the configured DAC's name (zone and DAC names usually share
    // a word on any-DAC installs).
    const dac = (engine.status?.dac?.name || "").toLowerCase();
    if (dac.length >= 3) {
        for (const n of names) {
            const ln = n.toLowerCase();
            if (ln.length >= 3 && (ln.includes(dac) || dac.includes(ln))) return true;
        }
    }
    return false;
}

function updateZone(z) {
    recordZone(z);
    if (!zoneMatches(z)) return;
    // Several zone objects can match (grouped zones, secondary loopback
    // entries): never let an inactive one clobber an actively playing one.
    if (nowPlaying && nowPlaying.zone_id !== z.zone_id) {
        const candActive = z.state === "playing" || z.state === "paused";
        const curActive = nowPlaying.state === "playing" || nowPlaying.state === "paused";
        if (curActive && !candActive) return;
    }
    const np = z.now_playing;
    nowPlaying = {
        zone: z.display_name,
        zone_id: z.zone_id,
        state: z.state,
        title: np?.three_line?.line1 || null,
        artist: np?.three_line?.line2 || null,
        album: np?.three_line?.line3 || null,
        length: np?.length ?? null,
        seek: z.seek_position ?? null,
        image_key: (RoonApiImage && np?.image_key) || null,
        updated: Date.now(),
    };
}

// ------------------------------------------------------------ Roon pairing

const roon = new RoonApi({
    extension_id: "local.dsd.engine",
    display_name: "DSD Engine",
    display_version: version,
    publisher: "Kamil",
    email: "roon-extension-dsd-engine@localhost",
    log_level: "none",
    core_paired: (core) => {
        log(`paired with Roon Core "${core.display_name}"`);
        pairedCore = core;
        core.services.RoonApiTransport.subscribe_zones((response, msg) => {
            if (response === "Subscribed") {
                zones.clear();
                (msg.zones || []).forEach(updateZone);
            } else if (response === "Changed") {
                (msg.zones_added || []).forEach(updateZone);
                (msg.zones_changed || []).forEach(updateZone);
                for (const s of msg.zones_seek_changed || []) {
                    if (nowPlaying && s.zone_id === nowPlaying.zone_id) {
                        nowPlaying.seek = s.seek_position;
                    }
                }
                for (const zid of msg.zones_removed || []) {
                    zones.delete(zid);
                    if (nowPlaying && zid === nowPlaying.zone_id) {
                        nowPlaying = null;
                    }
                }
            }
        });
    },
    core_unpaired: () => {
        log("unpaired from Roon Core");
        pairedCore = null;
        nowPlaying = null;
    },
});
npZoneId = roon.load_config("np_zone") || null;

const statusService = new RoonApiStatus(roon);

// ------------------------------------------------------- settings values

const ONE_SHOT_DEFAULTS = {
    reset_counters: "no",
    imp_action: "no",
    mg_profile: "none",
    mg_action: "none",
    mg_name: "",
    mg_confirm: "no",
};

const ENGINE_VALUE_KEYS = [
    "mode", "pcm_rate", "pcm_headroom_db", "pcm_dither", "pcm_shaping",
    "level_db", "keep_dac_open", "filter", "modulator",
    "rc_profile", "rc_bypass", "rc_headroom", "rc_headroom_db", "kernels",
];

/** Settings values as currently persisted in the engine. */
function engineValues(st) {
    if (!st) return {};
    return {
        mode: st.mode,
        pcm_rate: st.pcm_rate || "x8",
        pcm_headroom_db: String(Math.round(st.pcm_headroom_db ?? -3)),
        pcm_dither: String(st.pcm_dither_bits ?? 24),
        pcm_shaping: (st.pcm_noise_shaping ?? true) ? "on" : "off",
        level_db: String(Math.round(st.level_db ?? -6)),
        keep_dac_open: String(Boolean(st.keep_dac_open)),
        filter: st.filter,
        modulator: st.modulator,
        rc_profile: st.rc_profile || "off",
        rc_bypass: st.rc_bypass ? "bypass" : "active",
        rc_headroom: st.rc_headroom_mode || "auto",
        rc_headroom_db: Math.round(st.rc_headroom_db ?? -6),
        kernels: st.kernels_setting || "auto",
    };
}

/** Fresh full values dict (persisted + one-shot defaults + import defaults). */
function currentValues() {
    const vals = { ...ONE_SHOT_DEFAULTS, ...engineValues(engine.status) };
    vals.np_zone = npZoneId || "";
    const imp = importer.getState();
    const first = imp.ready[0];
    if (first) {
        vals.imp_source = first.id;
        vals.imp_name = first.suggestedName;
        for (const amb of first.ambiguous) vals[amb.key] = amb.def;
    }
    return vals;
}

/** Channel choices (imp_ch_*) from a values dict. */
function channelChoices(values) {
    const out = {};
    for (const [k, v] of Object.entries(values || {})) {
        if (k.startsWith("imp_ch_")) out[k] = v;
    }
    return out;
}

function ctxFor(values, saveError) {
    return {
        values,
        status: engine.status,
        options: optionsCache,
        stats,
        importerState: importer.getState(),
        reportFor: (name) => importer.profileReport(name),
        engineError: engine.status ? null : engine.lastError || "engine unreachable",
        saveError,
        version,
        zones: [...zones.entries()]
            .map(([id, name]) => ({ id, name }))
            .sort((a, b) => a.name.localeCompare(b.name)),
    };
}

// ----------------------------------------------------------- save handling

/** Apply a Save from the settings page (also used by POST /api/save). */
async function applySave(values) {
    const results = [];
    const st = engine.status;
    let needsReload = false;

    // 0. Now-playing zone (extension-local, persisted in config.json).
    if (values.np_zone !== undefined && String(values.np_zone || "") !== String(npZoneId || "")) {
        npZoneId = values.np_zone || null;
        roon.save_config("np_zone", npZoneId);
        nowPlaying = null; // re-resolved by the next zone push
        results.push(npZoneId ? `now-playing zone pinned to "${zones.get(npZoneId) || npZoneId}"` : "now-playing zone set to automatic");
    }

    // 1. Manage profiles (rename/delete with confirmation).
    if (
        values.mg_action && values.mg_action !== "none" &&
        values.mg_confirm === "yes" &&
        values.mg_profile && values.mg_profile !== "none"
    ) {
        if (values.mg_action === "delete") {
            importer.deleteProfile(values.mg_profile);
            results.push(`deleted profile "${values.mg_profile}"`);
            if (values.rc_profile === values.mg_profile) values.rc_profile = "off";
        } else if (values.mg_action === "rename") {
            if (!values.mg_name || !sanitizeName(values.mg_name)) throw new Error("rename needs a new name");
            const to = importer.renameProfile(values.mg_profile, values.mg_name);
            results.push(`renamed "${values.mg_profile}" to "${to}"`);
            if (values.rc_profile === values.mg_profile) values.rc_profile = to;
        }
        optionsAt = 0; // profile list changed
    }

    // 2. Import a staged profile.
    if (values.imp_action === "yes" || values.imp_action === "yes_switch") {
        const state = importer.getState();
        const src = state.ready.find((s) => s.id === values.imp_source) || state.ready[0];
        if (!src) throw new Error("nothing to import (inbox empty)");
        importer.maybeStage(src.id, channelChoices(values));
        if (src.stageState === "staging") {
            throw new Error("the profile is still being validated — Save again in a few seconds");
        }
        if (src.stageState !== "done") {
            throw new Error(src.stageError || "profile failed to validate");
        }
        const { name, replaced } = await importer.commit(src.id, { name: values.imp_name });
        results.push(`imported profile "${name}"${replaced ? " (replaced)" : ""}`);
        optionsAt = 0;
        if (values.imp_action === "yes_switch") {
            values.rc_profile = name;
        } else if (replaced && st?.rc_profile === name) {
            needsReload = true; // same name, new files: rebuild the session
        }
    }

    // 3. Engine settings (single request, single rebuild).
    if (st) {
        const desired = {
            mode: values.mode,
            filter: values.filter,
            modulator: values.modulator,
            rc_profile: values.rc_profile,
            rc_bypass: values.rc_bypass === "bypass",
            rc_headroom_mode: values.rc_headroom,
            rc_headroom_db: Number(values.rc_headroom_db),
            level_db: Number(values.level_db),
            pcm_headroom_db: Number(values.pcm_headroom_db),
            pcm_dither_bits: Number(values.pcm_dither),
            pcm_noise_shaping: values.pcm_shaping === "on",
            pcm_rate: values.pcm_rate,
            keep_dac_open: values.keep_dac_open === "true",
        };
        if (st.kernels?.source !== "env" && values.kernels) desired.kernels = values.kernels;
        const current = {
            mode: st.mode,
            filter: st.filter,
            modulator: st.modulator,
            rc_profile: st.rc_profile,
            rc_bypass: Boolean(st.rc_bypass),
            rc_headroom_mode: st.rc_headroom_mode || "auto",
            rc_headroom_db: Math.round(st.rc_headroom_db ?? -6),
            level_db: Math.round(st.level_db),
            pcm_headroom_db: Math.round(st.pcm_headroom_db ?? -3),
            pcm_dither_bits: st.pcm_dither_bits ?? 24,
            pcm_noise_shaping: st.pcm_noise_shaping ?? true,
            pcm_rate: st.pcm_rate || "x8",
            keep_dac_open: Boolean(st.keep_dac_open),
            kernels: st.kernels_setting || "auto",
        };
        const changes = {};
        for (const [k, val] of Object.entries(desired)) {
            if (val == null || (typeof val === "number" && !Number.isFinite(val))) continue;
            if (String(current[k]) !== String(val)) changes[k] = val;
        }
        if (Object.keys(changes).length > 0) {
            await engine.set(changes);
            results.push(`set ${Object.keys(changes).join(", ")}`);
            needsReload = false; // the set already rebuilt the session
        }
        if (needsReload) {
            await engine.request({ cmd: "reload" });
            results.push("session reloaded");
        }
        // 4. Counter reset.
        if (values.reset_counters === "yes") {
            await engine.resetCounters();
            results.push("health counters reset");
        }
    } else if (ENGINE_VALUE_KEYS.some((k) => values[k] != null)) {
        results.push("engine unreachable: DSP settings unchanged");
    }

    if (results.length > 0) log(`save: ${results.join("; ")}`);
    return { results };
}

// --------------------------------------------------------------- settings

let dirty = false;
let lastDryValues = null;
let lastEditAt = 0;
let openPages = 0;
let lastPushed = "";

const settingsService = new SettingsService(roon, {
    get_settings: (cb) => {
        (async () => {
            await refreshOptions();
            const vals = currentValues();
            dirty = false;
            lastDryValues = null;
            // Pre-validate the first waiting import with default choices.
            const first = importer.getState().ready[0];
            if (first) importer.maybeStage(first.id, channelChoices(vals));
            cb(buildLayout(ctxFor(vals)));
        })().catch((err) => {
            cb(buildLayout(ctxFor(currentValues(), err.message)));
        });
    },
    save_settings: (req, isDryRun, settings) => {
        (async () => {
            await refreshOptions();
            const values = { ...currentValues(), ...settings.values };
            if (isDryRun) {
                lastDryValues = values;
                lastEditAt = Date.now();
                const persisted = engineValues(engine.status);
                dirty = ENGINE_VALUE_KEYS.some(
                    (k) => persisted[k] != null && String(values[k]) !== String(persisted[k])
                ) || values.imp_action !== "no" || values.mg_action !== "none" || values.reset_counters !== "no"
                    || String(values.np_zone ?? "") !== String(npZoneId ?? "");
                const src = importer.getState().ready.find((s) => s.id === values.imp_source) || importer.getState().ready[0];
                if (src) importer.maybeStage(src.id, channelChoices(values));
                req.send_complete("Success", { settings: buildLayout(ctxFor(values)) });
                return;
            }
            try {
                await applySave(values);
                dirty = false;
                lastDryValues = null;
                // Reflect the user's values immediately; engine truth follows
                // on the next status push.
                for (const k of Object.keys(ONE_SHOT_DEFAULTS)) values[k] = ONE_SHOT_DEFAULTS[k];
                req.send_complete("Success", { settings: buildLayout(ctxFor(values)) });
                pushStatusLine();
            } catch (err) {
                log(`save failed: ${err.message}`);
                req.send_complete("NotValid", { settings: buildLayout(ctxFor(settings.values, err.message)) });
            }
        })().catch((err) => {
            log(`save crashed: ${err.message}`);
            try {
                req.send_complete("NotValid", { settings: buildLayout(ctxFor(settings.values, err.message)) });
            } catch {}
        });
    },
    pages_changed: (n) => {
        openPages = n;
        if (n === 0) {
            dirty = false;
            lastDryValues = null;
        }
    },
});

// Live refresh of an open settings page (merged with unsaved edits so they
// are never lost; throttled while the user is actively editing).
setInterval(async () => {
    if (openPages === 0) return;
    if (Date.now() - lastEditAt < 5000) return;
    await refreshOptions();
    const values = dirty && lastDryValues ? { ...currentValues(), ...lastDryValues } : currentValues();
    const layout = buildLayout(ctxFor(values));
    const fingerprint = JSON.stringify(layout);
    if (fingerprint !== lastPushed) {
        lastPushed = fingerprint;
        try {
            settingsService.update_settings(layout);
        } catch (err) {
            log(`live settings push failed: ${err.message}`);
        }
    }
}, 3000);

roon.init_services({
    required_services: RoonApiImage ? [RoonApiTransport, RoonApiImage] : [RoonApiTransport],
    provided_services: [settingsService, statusService],
});

// --------------------------------------------------------------- status

function describe(st) {
    if (!st) return `engine unreachable${engine.lastError ? ` (${engine.lastError})` : ""}`;
    const rc =
        st.rc_profile === "off" ? "RC off" :
        st.rc_bypass ? `RC ${st.rc_profile} (bypass)` : `RC ${st.rc_profile}`;
    const verdict = stats.verdict(st);
    const health = verdict.ok
        ? `stable ${fmtDuration(Math.floor(Date.now() / 1000) - Math.max(st.counters_since || 0, st.started_at || 0))}`
        : "dropouts!";
    if (st.state !== "running") {
        return `idle | ${st.mode} | ${st.filter} | ${rc} | ${health}`;
    }
    const out =
        st.mode === "dsd128" ? "DSD128" :
        st.mode === "dsd64" ? "DSD64" :
        `PCM ${kHz(st.out_rate)}`;
    const mod = st.mode.startsWith("dsd") ? ` | ${st.modulator}` : "";
    const speed = st.processing_speed != null ? ` | ${st.processing_speed}x` : "";
    return `${sourceLabel(st)} -> ${out} | ${st.filter}${mod} | ${rc}${speed} | ${health}`;
}

let lastLine = "";
function pushStatusLine() {
    const st = engine.status;
    let line = describe(st);
    let warn = !st || Boolean(st.last_error) || !stats.verdict(st).ok;
    const imp = importer.getState();
    if (imp.waiting > 0) {
        line += ` | ${imp.waiting} import${imp.waiting > 1 ? "s" : ""} waiting`;
    }
    if (st?.last_error) line += ` | error: ${st.last_error}`;
    if (line !== lastLine) {
        statusService.set_status(line, warn);
        lastLine = line;
    }
}

engine.on("status", pushStatusLine);
engine.on("down", pushStatusLine);
importer.on("changed", () => {
    pushStatusLine();
    // New files / staging results: refresh an open settings page promptly.
    lastPushed = "";
    // Pre-validate fresh drops with default choices so the preview is ready
    // by the time the settings page is opened.
    for (const src of importer.getState().ready) {
        importer.maybeStage(src.id, lastDryValues ? channelChoices(lastDryValues) : {});
    }
});
stats.emitChanged = () => {
    lastPushed = "";
};

// ------------------------------------------------------- dashboard server

// Small in-memory album-art cache: image_key -> { type, body }.
const artCache = new Map();
const ART_CACHE_MAX = 20;

function fetchArt(key) {
    return new Promise((resolve, reject) => {
        if (artCache.has(key)) return resolve(artCache.get(key));
        if (!pairedCore || !RoonApiImage || !pairedCore.services.RoonApiImage) {
            return reject(new Error("image service unavailable"));
        }
        pairedCore.services.RoonApiImage.get_image(
            key,
            { scale: "fit", width: 1024, height: 1024, format: "image/jpeg" },
            (err, type, body) => {
                if (err) return reject(new Error(String(err)));
                const entry = { type: type || "image/jpeg", body };
                artCache.set(key, entry);
                while (artCache.size > ART_CACHE_MAX) {
                    artCache.delete(artCache.keys().next().value);
                }
                resolve(entry);
            }
        );
    });
}

startDashboard({
    port: DASHBOARD_PORT,
    socketPath: SOCKET,
    engine,
    getNowPlaying: () => nowPlaying,
    fetchArt,
    getLayout: async () => {
        await refreshOptions();
        return buildLayout(ctxFor(currentValues()));
    },
    applySave: async (values) => {
        const merged = { ...currentValues(), ...values };
        return applySave(merged);
    },
    log,
});

// ------------------------------------------------- registration with Roon

// Roon's extension list shows display_version, read only when the extension
// registers (on every connection to the Core): register once the engine's
// exact build is known, and again whenever it changes.
let engineVersion = null;
let discovering = false;

function displayVersion() {
    return engineVersion ? `${version} · engine ${engineVersion}` : version;
}

function startDiscovery() {
    if (discovering) return;
    discovering = true;
    roon.extension_reginfo.display_version = displayVersion();
    roon.start_discovery();
}

engine.on("status", (st) => {
    if (!st.version || st.version === engineVersion) return;
    engineVersion = st.version;
    if (!discovering) return startDiscovery();
    roon.extension_reginfo.display_version = displayVersion();
    log(`engine is now ${engineVersion}: registering with Roon again`);
    roon.disconnect_all();
    // Discovery reconnects on its next scan instead of within a minute.
    roon.scan_count = -1;
});
setTimeout(startDiscovery, 5000);

log(`roon-extension-dsd-engine ${version} started (socket ${SOCKET}, inbox ${INBOX_DIR})`);
