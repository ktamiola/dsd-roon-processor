"use strict";

// Roon extension: settings page and status line for the DSD Roon processor
// engine (dsd-engine). Talks newline-delimited JSON to the engine's Unix
// socket; every setting change is validated and applied by the engine with a
// short fade while the pipeline rebuilds.
//
// Pairing token and the extension's own config live in config.json in the
// working directory. Modeled on the Mark Levinson extension that runs on the
// same machine (which keeps providing the volume control).

const fs = require("fs");
const http = require("http");
const net = require("net");
const path = require("path");
const RoonApi = require("node-roon-api");
const RoonApiSettings = require("node-roon-api-settings");
const RoonApiStatus = require("node-roon-api-status");
const RoonApiTransport = require("node-roon-api-transport");
let RoonApiImage = null;
try {
    RoonApiImage = require("node-roon-api-image");
} catch {
    // Album art disabled; the dashboard falls back to a machined placeholder.
}
const { version } = require("./package.json");

const SOCKET = process.env.DSD_ENGINE_SOCKET || "/run/dsd-engine/control.sock";
const STATUS_INTERVAL_MS = 4000;
const DASHBOARD_PORT = Number(process.env.DASHBOARD_PORT || 8088);
// Zones feeding the engine (the MA3's screen cannot show titles over USB,
// so the dashboard is the place to look).
const ZONE_MATCH = /meitner|loopback|ma-?3/i;

const log = (message) => console.log(message);

// --------------------------------------------------------- engine client

/** One-shot request to the engine: connect, send one line, read one line. */
function engineRequest(payload, timeoutMs = 3000) {
    return new Promise((resolve, reject) => {
        const sock = net.createConnection(SOCKET);
        const timer = setTimeout(() => {
            sock.destroy();
            reject(new Error("engine timeout"));
        }, timeoutMs);
        let buf = "";
        sock.on("connect", () => sock.write(JSON.stringify(payload) + "\n"));
        sock.on("data", (chunk) => {
            buf += chunk.toString();
            const nl = buf.indexOf("\n");
            if (nl >= 0) {
                clearTimeout(timer);
                sock.end();
                try {
                    resolve(JSON.parse(buf.slice(0, nl)));
                } catch (err) {
                    reject(err);
                }
            }
        });
        sock.on("error", (err) => {
            clearTimeout(timer);
            reject(err);
        });
    });
}

const getStatus = async () => (await engineRequest({ cmd: "status" })).status;
const getOptions = async () => (await engineRequest({ cmd: "list" })).options;

async function applySetting(key, value) {
    const reply = await engineRequest({ cmd: "set", key, value });
    if (!reply.ok) throw new Error(reply.error || `could not set ${key}`);
}

// --------------------------------------------------------------- settings

function settingsLayout(options, values, error, perf) {
    const dropdown = (title, subtitle, setting, entries) => ({
        type: "dropdown",
        title,
        subtitle,
        values: entries,
        setting,
    });
    const layout = {
        values,
        layout: [
            dropdown(
                "Output",
                "DSD via DoP on the MA3, high-rate PCM, or bit-perfect passthrough for testing.",
                "mode",
                options.modes.map((m) => ({ title: m.toUpperCase(), value: m }))
            ),
            dropdown(
                "Upsampling filter",
                "Stage-1 interpolation character.",
                "filter",
                options.filters.map((f) => ({ title: f, value: f }))
            ),
            dropdown(
                "Sigma-delta modulator",
                "crfb7 is the default; trellis searches bit decisions for a few dB more.",
                "modulator",
                options.modulators
                    .filter((m) => !m.offline_only)
                    .map((m) => ({
                        title: `${m.name} (order ${m.order}${m.snr_dsd128 ? `, ${Math.round(m.snr_dsd128)} dB` : ""})`,
                        value: m.name,
                    }))
            ),
            dropdown(
                "Room correction",
                "Profiles are folders under /etc/dsd-engine/filters (REW exports). Use bypass while measuring.",
                "rc_profile",
                options.profiles.map((p) => ({ title: p, value: p }))
            ),
            {
                type: "integer",
                title: "DSD modulation level (dB)",
                subtitle: "DSD modes only: PCM full scale maps to this modulation level. -6 dB is the standard choice.",
                min: -20,
                max: 0,
                setting: "level_db",
            },
            {
                type: "integer",
                title: "PCM headroom (dB)",
                subtitle: "PCM mode only: absorbs intersample peaks reconstructed by the upsampler. -3 dB recommended.",
                min: -12,
                max: 0,
                setting: "pcm_headroom_db",
            },
            dropdown(
                "Keep DAC locked when idle",
                "Feeds DSD silence so the MA3 never loses lock between tracks.",
                "keep_dac_open",
                [
                    { title: "Yes", value: "true" },
                    { title: "No", value: "false" },
                ]
            ),
        ],
        has_error: Boolean(error),
    };
    if (perf) {
        const s = perf;
        const speed = s.processing_speed != null ? `${s.processing_speed}x realtime` : "idle";
        const ss = s.stage_speed || {};
        const fmt = (v) => (v != null ? `${v.toFixed ? v.toFixed(1) : v}x` : "-");
        layout.layout.push({
            type: "group",
            title: `Performance: ${speed}`,
            items: [
                { type: "label", title: `Processing speed: ${speed}` },
                {
                    type: "label",
                    title: `Stages (L/R): correction+upsampling ${fmt(ss.front_l)}/${fmt(ss.front_r)}, ` +
                        `${s.mode && s.mode.startsWith("dsd") ? "modulator" : "output quantizer"} ${fmt(ss.back_l)}/${fmt(ss.back_r)}`,
                },
                {
                    type: "label",
                    title: `Signal: ${s.state === "running" ? `${s.fs_in} Hz -> ${s.out_rate} ${s.mode.startsWith("dsd") ? "bit/s DSD" : "Hz PCM"}` : "idle"}` +
                        `, queued ${Math.round(s.queued_ms || 0)} ms, clock trim ${s.rate_shift_ppm} ppm`,
                },
                {
                    type: "label",
                    title: `Health: ${s.out_xruns} xruns, ${s.ring_underruns} underruns, ` +
                        `${s.sdm_overloads} overloads, ${s.limited} limited, RC headroom ${s.headroom_db} dB`,
                },
            ],
        });
    }
    if (error) {
        layout.layout.unshift({ type: "label", title: `Engine error: ${error}` });
    }
    return layout;
}

function valuesFromStatus(st) {
    return {
        mode: st.mode,
        filter: st.filter,
        modulator: st.modulator,
        rc_profile: st.rc_profile,
        level_db: Math.round(st.level_db),
        pcm_headroom_db: Math.round(st.pcm_headroom_db ?? -3),
        keep_dac_open: String(Boolean(st.keep_dac_open)),
    };
}

// -------------------------------------------------------------------- Roon

// --------------------------------------------------- now playing (dashboard)

let nowPlaying = null; // { zone, state, title, artist, album, length, seek, image_key }
let pairedCore = null;

function updateZone(z) {
    const matches =
        ZONE_MATCH.test(z.display_name || "") ||
        (z.outputs || []).some((o) => ZONE_MATCH.test(o.display_name || ""));
    if (!matches) return;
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
                log(
                    "zones: " +
                        (msg.zones || [])
                            .map((z) => `"${z.display_name}"=${z.state}[${(z.outputs || []).map((o) => o.display_name).join("+")}]`)
                            .join(", ")
                );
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

const statusService = new RoonApiStatus(roon);

const settingsService = new RoonApiSettings(roon, {
    get_settings: async (cb) => {
        try {
            const [options, st] = await Promise.all([getOptions(), getStatus()]);
            cb(settingsLayout(options, valuesFromStatus(st), null, st));
        } catch (err) {
            cb(settingsLayout({ modes: [], filters: [], modulators: [], profiles: [] }, {}, err.message));
        }
    },
    save_settings: async (req, isDryRun, settings) => {
        const values = settings.values;
        try {
            const [options, st] = await Promise.all([getOptions(), getStatus()]);
            if (!isDryRun) {
                const current = valuesFromStatus(st);
                const changes = [
                    ["mode", values.mode],
                    ["filter", values.filter],
                    ["modulator", values.modulator],
                    ["rc_profile", values.rc_profile],
                    ["level_db", Number(values.level_db)],
                    ["pcm_headroom_db", Number(values.pcm_headroom_db)],
                    ["keep_dac_open", String(values.keep_dac_open) === "true"],
                ];
                for (const [key, value] of changes) {
                    const before = current[key];
                    const after =
                        key === "keep_dac_open" ? String(value) :
                        key === "level_db" || key === "pcm_headroom_db" ? Math.round(value) : value;
                    if (String(before) !== String(after)) {
                        await applySetting(key, value);
                        log(`set ${key} = ${value}`);
                    }
                }
            }
            const layout = settingsLayout(options, { ...values }, null, st);
            req.send_complete(isDryRun ? "Success" : "Success", { settings: layout });
            if (!isDryRun) pushStatus();
        } catch (err) {
            log(`save failed: ${err.message}`);
            const layout = settingsLayout(
                { modes: [], filters: [], modulators: [], profiles: [] },
                values,
                err.message
            );
            req.send_complete("NotValid", { settings: layout });
        }
    },
});

roon.init_services({
    required_services: RoonApiImage ? [RoonApiTransport, RoonApiImage] : [RoonApiTransport],
    provided_services: [settingsService, statusService],
});

// ------------------------------------------------------- dashboard server

const DASHBOARD_FILE = path.join(__dirname, "dashboard.html");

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

const dashboard = http.createServer(async (req, res) => {
    const url = req.url.split("?")[0];
    if (url === "/data.json") {
        let engine = null;
        try {
            engine = await getStatus();
        } catch (err) {
            engine = null;
        }
        res.writeHead(200, {
            "content-type": "application/json",
            "cache-control": "no-store",
            "access-control-allow-origin": "*",
        });
        res.end(JSON.stringify({ now_playing: nowPlaying, engine }));
    } else if (url.startsWith("/art/")) {
        const key = decodeURIComponent(url.slice(5));
        if (!/^[\w:-]{1,128}$/.test(key)) {
            res.writeHead(400);
            return res.end("bad key");
        }
        try {
            const art = await fetchArt(key);
            res.writeHead(200, {
                "content-type": art.type,
                "cache-control": "public, max-age=86400, immutable",
            });
            res.end(art.body);
        } catch (err) {
            res.writeHead(404, { "cache-control": "no-store" });
            res.end("no art");
        }
    } else if (url === "/" || url === "/index.html") {
        fs.readFile(DASHBOARD_FILE, (err, body) => {
            if (err) {
                res.writeHead(500, { "content-type": "text/plain" });
                res.end("dashboard.html missing");
                return;
            }
            res.writeHead(200, {
                "content-type": "text/html; charset=utf-8",
                "cache-control": "no-store",
            });
            res.end(body);
        });
    } else {
        res.writeHead(404);
        res.end("not found");
    }
});
dashboard.on("error", (err) => log(`dashboard server error: ${err.message}`));
dashboard.listen(DASHBOARD_PORT, "0.0.0.0", () =>
    log(`now-playing dashboard on http://0.0.0.0:${DASHBOARD_PORT}/`)
);

// --------------------- live waveform bridge (engine -> /ws) ----------------
// One refcounted Unix-socket subscription to the engine's `levels` stream,
// fanned out to every connected dashboard WebSocket.

const { WebSocketServer } = require("ws");
const wss = new WebSocketServer({ server: dashboard, path: "/ws" });

let levelsSock = null;
let levelsRetry = null;
let levelsBackoff = 250;

function dropLevels() {
    if (levelsSock) {
        levelsSock.removeAllListeners();
        levelsSock.destroy();
        levelsSock = null;
    }
}

function ensureLevels() {
    if (levelsSock || wss.clients.size === 0) return;
    const sock = net.createConnection(SOCKET);
    levelsSock = sock;
    let buf = "";
    let failed = false;
    const retry = () => {
        if (failed) return;
        failed = true;
        dropLevels();
        if (wss.clients.size > 0 && !levelsRetry) {
            levelsBackoff = Math.min(levelsBackoff * 2, 5000);
            levelsRetry = setTimeout(() => {
                levelsRetry = null;
                ensureLevels();
            }, levelsBackoff);
        }
    };
    sock.on("connect", () => {
        levelsBackoff = 250;
        sock.write(JSON.stringify({ cmd: "levels" }) + "\n");
    });
    sock.on("data", (chunk) => {
        buf += chunk.toString();
        let nl;
        while ((nl = buf.indexOf("\n")) >= 0) {
            const line = buf.slice(0, nl);
            buf = buf.slice(nl + 1);
            for (const client of wss.clients) {
                if (client.readyState === 1) client.send(line);
            }
        }
    });
    sock.on("error", retry);
    sock.on("close", retry);
}

wss.on("connection", (client) => {
    ensureLevels();
    client.on("close", () => {
        if (wss.clients.size === 0) {
            if (levelsRetry) {
                clearTimeout(levelsRetry);
                levelsRetry = null;
            }
            dropLevels();
        }
    });
});

// --------------------------------------------------------------- status

function describe(st) {
    if (!st) return "engine unreachable";
    const rc = st.rc_profile === "off" ? "RC off" : `RC ${st.rc_profile}`;
    const xruns = st.out_xruns + st.ring_underruns;
    if (st.state !== "running") {
        return `idle | ${st.mode} | ${st.filter} | ${st.modulator} | ${rc} | ${xruns} xruns`;
    }
    const inRate = st.fs_in >= 1000 ? `${(st.fs_in / 1000).toFixed(1).replace(/\.0$/, "")} kHz` : "";
    const out =
        st.mode === "dsd128" ? "DSD128" :
        st.mode === "dsd64" ? "DSD64" :
        `PCM ${(st.out_rate / 1000).toFixed(1).replace(/\.0$/, "")} kHz`;
    const mod = st.mode.startsWith("dsd") ? ` | ${st.modulator}` : "";
    const speed = st.processing_speed != null ? ` | ${st.processing_speed}x` : "";
    return `${inRate} -> ${out} | ${st.filter}${mod} | ${rc}${speed} | ${xruns} xruns`;
}

let lastLine = "";
async function pushStatus() {
    let line;
    let warn = false;
    try {
        const st = await getStatus();
        line = describe(st);
        warn = st.sdm_resets > 0 || st.out_xruns > 50;
    } catch (err) {
        line = `engine unreachable (${err.message})`;
        warn = true;
    }
    if (line !== lastLine) {
        statusService.set_status(line, warn);
        lastLine = line;
    }
}

setInterval(pushStatus, STATUS_INTERVAL_MS);
pushStatus();

roon.start_discovery();
log(`roon-extension-dsd-engine ${version} started (socket ${SOCKET})`);
