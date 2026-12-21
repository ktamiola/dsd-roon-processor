"use strict";

const test = require("node:test");
const assert = require("node:assert");
const { buildLayout } = require("../lib/layout");
const { sanitizeName, sparkline, fmtDuration } = require("../lib/util");

const OPTIONS = {
    modes: ["dsd64", "dsd128", "pcm", "passthrough"],
    filters: ["sinc-long-lp", "apodizing-lp", "apodizing-mp", "minphase", "short"],
    modulators: [
        { name: "crfb7", order: 7, snr_dsd128: 176.6, offline_only: false },
        { name: "trellis9-off", order: 9, snr_dsd128: 190, offline_only: true },
    ],
    profiles: ["off", "living-room"],
};

function status(over = {}) {
    return {
        version: "0.3.0",
        state: "running",
        fs_in: 44100,
        out_rate: 352800,
        mode: "pcm",
        filter: "apodizing-mp",
        modulator: "crfb7",
        rc_profile: "off",
        rc_bypass: false,
        rc_headroom_mode: "auto",
        rc_headroom_db: -6,
        level_db: -6,
        pcm_headroom_db: -3,
        pcm_dither_bits: 24,
        pcm_noise_shaping: true,
        pcm_rate: "x8",
        kernels_setting: "auto",
        kernels: { mode: "auto", source: "settings", avx512: true },
        keep_dac_open: true,
        headroom_db: 0,
        rc: null,
        processing_speed: 295.9,
        processing_speed_min: 210.4,
        stage_speed: { front_l: 331, front_r: 291, back_l: 329, back_r: 325 },
        stage_peak: { front_l: 300, front_r: 280, back_l: 240, back_r: 210.4 },
        rate_shift_ppm: 0,
        queued_ms: 34,
        out_xruns: 0,
        cap_overruns: 0,
        ring_underruns: 0,
        drops: 0,
        sdm_overloads: 0,
        sdm_resets: 0,
        limited: 0,
        pcm_clips: 0,
        sessions: 3,
        session: null,
        last_session: null,
        started_at: Math.floor(Date.now() / 1000) - 3600,
        uptime_s: 3600,
        counters_since: Math.floor(Date.now() / 1000) - 3600,
        last_error: null,
        event_seq: 5,
        cores: { io: 1, workers: [2, 3], sdm: [4, 5] },
        notes: [],
        ...over,
    };
}

function flatten(layout) {
    const out = [];
    const walk = (items) => {
        for (const it of items) {
            out.push(it);
            if (it.items) walk(it.items);
        }
    };
    walk(layout);
    return out;
}

const settingsOf = (l) => flatten(l.layout).filter((i) => i.setting).map((i) => i.setting);
const labelsOf = (l) => flatten(l.layout).filter((i) => i.type === "label").map((i) => i.title);

function ctx(values, stOver = {}, extra = {}) {
    return {
        values,
        status: status(stOver),
        options: OPTIONS,
        stats: null,
        importerState: { available: true, sources: [], ready: [], copying: 0, waiting: 0 },
        reportFor: () => null,
        engineError: null,
        saveError: null,
        version: "1.1.0",
        ...extra,
    };
}

test("layout: PCM mode shows PCM rows, hides DSD rows", () => {
    const l = buildLayout(ctx({ mode: "pcm", rc_profile: "off", rc_headroom: "auto" }));
    const s = settingsOf(l);
    assert.ok(s.includes("pcm_rate"));
    assert.ok(s.includes("pcm_dither"));
    assert.ok(s.includes("pcm_shaping"));
    assert.ok(s.includes("pcm_headroom_db"));
    assert.ok(!s.includes("level_db"), "no DSD level in PCM mode");
    assert.ok(!s.includes("modulator"));
    assert.ok(s.includes("filter"));
    assert.ok(!l.has_error);
});

test("layout: DSD mode shows modulator + level, hides PCM rows", () => {
    const l = buildLayout(ctx({ mode: "dsd128", rc_profile: "off", rc_headroom: "auto" }));
    const s = settingsOf(l);
    assert.ok(s.includes("level_db"));
    assert.ok(s.includes("modulator"));
    assert.ok(!s.includes("pcm_rate"));
    assert.ok(!s.includes("pcm_dither"));
});

test("layout: passthrough hides filter and room correction", () => {
    const l = buildLayout(ctx({ mode: "passthrough" }));
    const s = settingsOf(l);
    assert.ok(!s.includes("filter"));
    assert.ok(!s.includes("rc_profile"));
});

test("layout: offline-only modulators are not offered", () => {
    const l = buildLayout(ctx({ mode: "dsd128" }));
    const dd = flatten(l.layout).find((i) => i.setting === "modulator");
    assert.ok(dd.values.every((v) => v.value !== "trellis9-off"));
});

test("layout: rc rows appear once a profile is selected", () => {
    const none = buildLayout(ctx({ mode: "pcm", rc_profile: "off" }));
    assert.ok(!settingsOf(none).includes("rc_bypass"));
    const sel = buildLayout(ctx({ mode: "pcm", rc_profile: "living-room", rc_headroom: "auto" }));
    const s = settingsOf(sel);
    assert.ok(s.includes("rc_bypass"));
    assert.ok(s.includes("rc_headroom"));
    assert.ok(!s.includes("rc_headroom_db"), "manual field only in manual mode");
    const man = buildLayout(ctx({ mode: "pcm", rc_profile: "living-room", rc_headroom: "manual", rc_headroom_db: -2 }));
    assert.ok(settingsOf(man).includes("rc_headroom_db"));
});

test("layout: manual headroom clip warning", () => {
    const stOver = {
        rc_profile: "living-room",
        rc: {
            profile: "living-room",
            bypass: false,
            rate: 44100,
            applied_headroom_db: -2,
            auto_headroom_db: -7.2,
            peak_gain_db: 6.2,
            clip_risk: true,
            peq_l_bands: 3,
            peq_r_bands: 3,
            fir_l: null,
            fir_r: null,
        },
    };
    const l = buildLayout(ctx({ mode: "pcm", rc_profile: "living-room", rc_headroom: "manual", rc_headroom_db: -2 }, stOver));
    assert.ok(labelsOf(l).some((t) => /peaks may clip/.test(t)), labelsOf(l).join("\n"));
});

test("layout: performance + stability present, engine down handled", () => {
    const l = buildLayout(ctx({ mode: "pcm" }));
    const labels = labelsOf(l);
    assert.ok(labels.some((t) => /Processing speed: 295.9x realtime/.test(t)));
    assert.ok(labels.some((t) => /worst 0.5 s: 210.4x/.test(t)));
    assert.ok(labels.some((t) => /Dropouts — DAC xruns 0/.test(t)));
    const down = buildLayout({ ...ctx({ mode: "pcm" }), status: null, engineError: "connect ENOENT" });
    assert.ok(down.has_error);
    assert.ok(labelsOf(down).some((t) => /Engine error/.test(t)));
});

test("layout: DSD sources show their rate, decode stage and packing check", () => {
    const source = {
        kind: "native",
        label: "DSD256",
        format: "DSD_U32_LE",
        frame_rate: 352800,
        dsd_rate: 11289600,
        pcm_rate: 88200,
        check: "DSD_U32_LE in ALSA order (other packings 45 dB noisier)",
        check_ok: true,
    };
    const st = {
        fs_in: 88200,
        source,
        processing_speed: 48.2,
        stage_speed: { front_l: 331, front_r: 291, back_l: 329, back_r: 325, capture: 48.2 },
    };
    const labels = labelsOf(buildLayout(ctx({ mode: "pcm" }, st)));
    assert.ok(labels.some((t) => t.startsWith("Now playing: DSD256 -> PCM 352.8 kHz · 48.2x realtime")), labels.join("\n"));
    assert.ok(labels.some((t) => /bottleneck: DSD decoder/.test(t)));
    assert.ok(labels.some((t) => /DSD decode 48.2x/.test(t)));
    assert.ok(labels.some((t) => /^Signal: DSD256 \(decoded to 88.2 kHz\) -> 352.8 kHz PCM/.test(t)));
    assert.ok(labels.some((t) => t === `DSD input: ${source.check}`));
    // PCM sources look exactly as before.
    const pcm = labelsOf(buildLayout(ctx({ mode: "pcm" }, { source: { kind: "pcm", label: "44.1 kHz" } })));
    assert.ok(pcm.some((t) => t.startsWith("Now playing: 44.1 kHz -> PCM 352.8 kHz")));
    assert.ok(!pcm.some((t) => /DSD decode|DSD input/.test(t)));
    // Idle: the last session names its source; older engines without one
    // still show their rate.
    const idle = labelsOf(
        buildLayout(ctx({ mode: "pcm" }, { state: "idle", last_session: { fs_in: 88200, source, mode: "pcm", duration_s: 300, reason: "stream ended" } }))
    );
    assert.ok(idle.some((t) => /^Idle\. Last session: DSD256 -> pcm, 5 m/.test(t)), idle.join("\n"));
    const old = labelsOf(buildLayout(ctx({ mode: "pcm" }, { state: "idle", last_session: { fs_in: 96000, mode: "pcm" } })));
    assert.ok(old.some((t) => /^Idle\. Last session: 96 kHz -> pcm/.test(t)));
});

test("layout: the engine's exact build heads the page", () => {
    const l = buildLayout(ctx({ mode: "pcm" }, { version: "0.3.3+2e8482d-dirty" }));
    assert.equal(l.layout[1].title, "Engine 0.3.3+2e8482d-dirty · extension 1.1.0");
    const down = buildLayout({ ...ctx({ mode: "pcm" }), status: null, engineError: "connect ENOENT" });
    assert.equal(down.layout[1].title, "Extension 1.1.0");
});

test("layout: kernels locked by env shows label instead of dropdown", () => {
    const l = buildLayout(ctx({ mode: "pcm" }, { kernels: { mode: "exact", source: "env", avx512: true } }));
    assert.ok(!settingsOf(l).includes("kernels"));
    assert.ok(labelsOf(l).some((t) => /locked to "exact"/.test(t)));
    const free = buildLayout(ctx({ mode: "pcm" }));
    assert.ok(settingsOf(free).includes("kernels"));
});

test("layout: import group renders sources and choices", () => {
    const importerState = {
        available: true,
        copying: 0,
        waiting: 1,
        sources: [],
        ready: [
            {
                id: "dir:drop",
                label: "drop",
                status: "ready",
                files: [{ rel: "a_L_48000.wav", desc: "L · 48 kHz · 256 taps · float32" }, { rel: "mono.wav", desc: "mono (channel?)" }],
                warnings: ["something minor"],
                errors: [],
                ambiguous: [{ key: "imp_ch_x1", rel: "mono.wav", def: "both" }],
                suggestedName: "drop",
                stageState: "done",
                staged: { summary: { failedRates: [], lines: ["FIR at 44.1 kHz: L 256 taps"], rates: {} } },
            },
        ],
    };
    const l = buildLayout(ctx({ mode: "pcm", imp_source: "dir:drop" }, {}, { importerState }));
    const s = settingsOf(l);
    assert.ok(s.includes("imp_name"));
    assert.ok(s.includes("imp_ch_x1"));
    assert.ok(s.includes("imp_action"));
    assert.ok(labelsOf(l).some((t) => /Validated with the engine's own loader/.test(t)));
});

test("layout: manage group needs confirmation flow", () => {
    const none = buildLayout(ctx({ mode: "pcm", mg_profile: "none" }));
    assert.ok(!settingsOf(none).includes("mg_action"));
    const pick = buildLayout(ctx({ mode: "pcm", mg_profile: "living-room", mg_action: "rename" }));
    const s = settingsOf(pick);
    assert.ok(s.includes("mg_action"));
    assert.ok(s.includes("mg_name"));
    assert.ok(s.includes("mg_confirm"));
});

test("util: sanitizeName, sparkline, fmtDuration", () => {
    assert.equal(sanitizeName("  ../etc/passwd  "), "etc passwd");
    assert.equal(sanitizeName("Living Room #1!"), "Living Room 1");
    assert.equal(sanitizeName(""), "profile");
    assert.equal(sparkline([]), "");
    assert.equal(sparkline([1, 2, 3, 4], 4).length, 4);
    assert.equal(fmtDuration(90061), "1 d 1 h");
    assert.equal(fmtDuration(125), "2 m 05 s");
});

test("util: cpuModelShort trims brand noise", () => {
    const { cpuModelShort } = require("../lib/util");
    assert.equal(cpuModelShort("AMD Ryzen 5 7600X3D 6-Core Processor"), "AMD Ryzen 5 7600X3D");
    assert.equal(cpuModelShort("Intel(R) Core(TM) i7-12700K CPU @ 3.60GHz"), "Intel Core i7-12700K");
    assert.equal(cpuModelShort("AMD Ryzen 7 5700G with Radeon Graphics"), "AMD Ryzen 7 5700G");
    assert.equal(cpuModelShort(""), "");
});

test("layout: DAC name from the engine status, generic fallback", () => {
    const named = buildLayout(ctx({ mode: "pcm" }, { dac: { name: "Meitner MA3", device: "hw:CARD=Decoder,DEV=0" } }));
    const titles = flatten(named.layout).map((i) => i.title || "");
    assert.ok(titles.some((t) => t === "Keep Meitner MA3 locked when idle"), titles.join("\n"));
    const modeRow = flatten(named.layout).find((i) => i.setting === "mode");
    assert.ok(/Meitner MA3/.test(modeRow.subtitle));
    assert.ok(modeRow.values[0].title.includes("Meitner MA3"));
    // Idle headline names the DAC too.
    const idle = buildLayout(ctx({ mode: "pcm" }, { state: "idle", dac: { name: "Meitner MA3" } }));
    assert.ok(labelsOf(idle).some((t) => /Meitner MA3 kept locked/.test(t)));
    // Older engine without the dac object: generic wording, no MA3 anywhere.
    const generic = buildLayout(ctx({ mode: "pcm" }));
    const all = JSON.stringify(generic.layout);
    assert.ok(!/MA-?3|Meitner/i.test(all), "no hardcoded DAC names");
    assert.ok(flatten(generic.layout).some((i) => i.title === "Keep the DAC locked when idle"));
});

test("layout: SMB line uses the server address", () => {
    const l = buildLayout({ ...ctx({ mode: "pcm" }), smbHost: "10.1.2.3" });
    assert.ok(labelsOf(l).some((t) => t.includes("smb://10.1.2.3/dsd-inbox")), labelsOf(l).join("\n"));
});

test("layout: one CPU line replaces the AVX-512 flags", () => {
    const cpu = { vendor: "AMD", uarch: "Zen 4", model: "AMD Ryzen 5 7600X3D 6-Core Processor", tier: "v4" };
    const l = buildLayout(ctx({ mode: "pcm" }, { cpu }));
    const labels = labelsOf(l);
    assert.ok(labels.some((t) => t.includes("AMD Ryzen 5 7600X3D · Zen 4 · AVX-512 kernels")), labels.join("\n"));
    assert.ok(!labels.some((t) => /AVX-512 (yes|no|on|off)/.test(t)), "old flag line gone");
    // Portable tier reads as portable code.
    const v3 = buildLayout(ctx({ mode: "pcm" }, {
        cpu: { vendor: "Intel", uarch: "Intel hybrid (P+E)", model: "12th Gen Intel(R) Core(TM) i7-12700K", tier: "v3" },
        kernels: { mode: "auto", source: "settings", avx512: false },
    }));
    assert.ok(labelsOf(v3).some((t) => t.includes("Intel hybrid (P+E) · portable code")));
});

test("layout: now-playing zone picker appears with known zones", () => {
    const zones = [{ id: "z1", name: "Meitner" }, { id: "z2", name: "Kitchen" }];
    const l = buildLayout({ ...ctx({ mode: "pcm", np_zone: "" }), zones });
    const row = flatten(l.layout).find((i) => i.setting === "np_zone");
    assert.ok(row, "np_zone dropdown present");
    assert.equal(row.values.length, 3); // automatic + 2 zones
    assert.equal(row.values[0].value, "");
    // No zones known (engine-only context, tests): no picker.
    const none = buildLayout(ctx({ mode: "pcm" }));
    assert.ok(!settingsOf(none).includes("np_zone"));
});
