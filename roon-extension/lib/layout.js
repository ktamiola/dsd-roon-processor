"use strict";

// Settings layout for the Roon UI. Pure function of the current state:
// engine status/options, edit values, stats summary and importer state.
// Roon re-requests the layout on every edit (dry-run save), so rows appear
// and disappear with the selections.

const { kHz, sourceLabel, isDsdSource, fmtDuration, fmtTime, sparkline, lanAddress, dacName, cpuModelShort } = require("./util");

const FILTER_TITLES = {
    "apodizing-mp": "apodizing-mp — min phase, no pre-ringing (recommended)",
    "apodizing-lp": "apodizing-lp — linear phase, apodizing",
    "sinc-long-lp": "sinc-long-lp — steep linear phase, max bandwidth",
    minphase: "minphase — steep min phase, maximal attack",
    short: "short — relaxed, NOS-ish",
};

const FILTER_NOTES = {
    "apodizing-mp": "Nulls the recording ADC's ringing; no pre-response. Best bet for early-digital classical/jazz.",
    "apodizing-lp": "Same band shaping, phase-exact imaging, small pre-ring at ~20.7 kHz.",
    "sinc-long-lp": "Measurement-purist: flat to 21.3 kHz, 2.6 ms pre-ringing.",
    minphase: "Steep but no apodizing; attack-first rendition of modern recordings.",
    short: "Short filter, early roll-off (-1.9 dB at 20 kHz).",
};

function dd(title, subtitle, setting, entries) {
    return { type: "dropdown", title, subtitle, values: entries, setting };
}

function label(title) {
    return { type: "label", title };
}

function group(title, items, collapsable) {
    const g = { type: "group", title, items };
    if (collapsable) g.collapsable = true;
    return g;
}

function dbEntries(from, to, notes = {}) {
    const out = [];
    for (let v = from; v >= to; v--) {
        out.push({ title: `${v} dB${notes[v] ? ` ${notes[v]}` : ""}`, value: String(v) });
    }
    return out;
}

function yesNo(setting, title, subtitle, yes, no) {
    return dd(title, subtitle, setting, [
        { title: no, value: "no" },
        { title: yes, value: "yes" },
    ]);
}

/** One CPU line: "AMD Ryzen 5 7600X3D · Zen 4 · AVX-512 kernels". Older
 *  engines without the `cpu` status object just report the kernel kind. */
function cpuLine(st) {
    const kind = st?.kernels?.avx512 ? "AVX-512 kernels" : "portable code";
    const c = st?.cpu;
    if (!c) return kind;
    return `${cpuModelShort(c.model)} · ${c.uarch} · ${kind}`;
}

/** The status/"now" headline. */
function nowLine(st, stats) {
    if (!st) return "Engine unreachable";
    const verdict = stats ? stats.verdict(st) : null;
    const stable = verdict && verdict.ok ? ` · ${verdict.line}` : "";
    if (st.state === "running") {
        const out =
            st.mode === "dsd128" ? "DSD128" :
            st.mode === "dsd64" ? "DSD64" :
            st.mode === "passthrough" ? `${kHz(st.out_rate)} bit-perfect` :
            `PCM ${kHz(st.out_rate)}`;
        const speed = st.processing_speed != null ? ` · ${st.processing_speed}x realtime` : "";
        return `Now playing: ${sourceLabel(st)} -> ${out}${speed}${stable}`;
    }
    const dac = st.keep_dac_open ? `${dacName(st)} kept locked` : `${dacName(st)} released when idle`;
    return `Idle · ${dac}${stable}`;
}

/** Entries for the room-correction profile dropdown, annotated when known. */
function profileEntries(profiles, reportFor) {
    const entries = [{ title: "None — correction off", value: "off" }];
    for (const p of profiles) {
        if (p === "off" || p === "bypass") continue;
        let title = p;
        const rep = reportFor ? reportFor(p) : null;
        if (rep && rep.rates) {
            const r = rep.rates["44100"] && rep.rates["44100"].ok ? rep.rates["44100"] : null;
            if (r) {
                const bits = [];
                if (r.fir_l || r.fir_r) bits.push("FIR");
                if (r.peq_l_bands || r.peq_r_bands) bits.push(`EQ ${Math.max(r.peq_l_bands, r.peq_r_bands)} bands`);
                if (bits.length) title = `${p} — ${bits.join(" + ")}, headroom ${r.headroom_db} dB`;
            }
        }
        entries.push({ title, value: p });
    }
    return entries;
}

/** Build the settings layout. Returns {values, layout, has_error}. */
function buildLayout(ctx) {
    const {
        values,
        status: st,
        options,
        stats,
        importerState,
        reportFor,
        engineError,
        saveError,
        version,
    } = ctx;

    const v = values;
    const layout = [];
    const mode = v.mode || st?.mode || "pcm";
    const isPcm = mode === "pcm";
    const isDsd = mode === "dsd64" || mode === "dsd128";
    const isPass = mode === "passthrough";
    const kernelsLocked = st?.kernels?.source === "env";

    layout.push(label(nowLine(st, stats)));
    layout.push(label(st ? `Engine ${st.version} · extension ${version}` : `Extension ${version}`));
    if (engineError) layout.push(label(`Engine error: ${engineError}`));
    if (saveError) layout.push(label(`Could not save: ${saveError}`));

    // ------------------------------------------------------------- output
    const out = [];
    const dac = dacName(st);
    out.push(
        dd("Output mode", `What the engine sends to ${dac}. Changes apply mid-track with a short fade.`, "mode", [
            { title: `PCM — upsample, ${dac} does the final conversion (recommended)`, value: "pcm" },
            { title: "DSD128 over DoP — the engine's own modulator", value: "dsd128" },
            { title: "DSD64 over DoP", value: "dsd64" },
            { title: "Passthrough — bit-perfect, for testing", value: "passthrough" },
        ])
    );
    if (isPcm) {
        out.push(
            dd("PCM output rate", "Family-matched: 44.1 kHz sources use the first figure, 48 kHz sources the second. Higher rates are never downsampled.", "pcm_rate", [
                { title: "352.8 / 384 kHz (default)", value: "x8" },
                { title: "176.4 / 192 kHz", value: "x4" },
            ])
        );
        out.push(
            dd(
                "PCM headroom",
                "Absorbs intersample peaks reconstructed by the upsampler.",
                "pcm_headroom_db",
                dbEntries(0, -12, { [-3]: "(recommended)", 0: "(none — may clip loud masters)" })
            )
        );
        out.push(
            dd("Dither word length", "Most DACs accept 24-bit; shorter depths are for comparison only.", "pcm_dither", [
                { title: "24-bit (default)", value: "24" },
                { title: "20-bit", value: "20" },
                { title: "16-bit", value: "16" },
            ])
        );
        out.push(
            dd("Dither noise shaping", "2nd-order shaped TPDF, or flat TPDF.", "pcm_shaping", [
                { title: "Noise-shaped (default)", value: "on" },
                { title: "Flat TPDF", value: "off" },
            ])
        );
    }
    if (isDsd) {
        out.push(
            dd(
                "DSD modulation level",
                "PCM full scale maps to this modulation depth.",
                "level_db",
                dbEntries(0, -20, { [-6]: "(standard)", 0: "(hot — overload risk)" })
            )
        );
    }
    out.push(
        dd(`Keep ${dac} locked when idle`, "Feeding silence avoids relock thumps between tracks.", "keep_dac_open", [
            { title: "Yes — feed silence between tracks (recommended)", value: "true" },
            { title: "No — release the DAC after 30 s idle", value: "false" },
        ])
    );
    layout.push(group("Output", out));

    // -------------------------------------------------- filter + modulator
    if (!isPass) {
        const filters = options?.filters || Object.keys(FILTER_TITLES);
        const chosen = v.filter || st?.filter;
        const measured = stats && st ? stats.speedAnyRate(mode, chosen, isDsd ? v.modulator || st?.modulator : null) : null;
        layout.push(
            dd(
                "Upsampling filter",
                (FILTER_NOTES[chosen] || "Stage-1 interpolation character.") + (measured ? ` Measured here: ~${measured}x realtime.` : ""),
                "filter",
                filters.map((f) => ({ title: FILTER_TITLES[f] || f, value: f }))
            )
        );
    }
    if (isDsd) {
        const mods = (options?.modulators || []).filter((m) => !m.offline_only);
        layout.push(
            dd(
                "Sigma-delta modulator",
                "SNR at DSD128 in-band; trellis searches bit decisions for a few dB more at higher CPU cost.",
                "modulator",
                mods.map((m) => {
                    const snr = m.snr_dsd128 ? `, ${Math.round(m.snr_dsd128)} dB` : "";
                    const speed = stats ? stats.speedAnyRate(mode, null, m.name) : null;
                    const sp = speed ? `, ~${speed}x here` : "";
                    return { title: `${m.name} — order ${m.order}${snr}${sp}`, value: m.name };
                })
            )
        );
    }

    // ------------------------------------------------------ room correction
    if (!isPass) {
        const rc = [];
        const profiles = options?.profiles || ["off"];
        rc.push(
            dd(
                "Profile",
                "Folders under /etc/dsd-engine/filters. Add new ones below.",
                "rc_profile",
                profileEntries(profiles, reportFor)
            )
        );
        const activeProfile = v.rc_profile && v.rc_profile !== "off" ? v.rc_profile : null;
        if (activeProfile) {
            rc.push(
                dd("Correction", "Bypass keeps the profile's headroom applied: both positions play equally loud for honest A/B.", "rc_bypass", [
                    { title: "Active", value: "active" },
                    { title: "Bypassed — level-matched A/B", value: "bypass" },
                ])
            );
            const rep = reportFor ? reportFor(activeProfile) : null;
            const r441 = rep?.rates?.["44100"]?.ok ? rep.rates["44100"] : null;
            const autoHr = st?.rc?.profile === activeProfile ? st.rc.auto_headroom_db : r441 ? r441.headroom_db : null;
            rc.push(
                dd(
                    "Headroom",
                    "Pre-gain that keeps correction boosts from clipping. Automatic uses the profile's peak boost.",
                    "rc_headroom",
                    [
                        { title: `Automatic${autoHr != null ? ` (${autoHr} dB)` : ""} — recommended`, value: "auto" },
                        { title: "Manual", value: "manual" },
                    ]
                )
            );
            if (v.rc_headroom === "manual") {
                rc.push({
                    type: "integer",
                    title: "Manual headroom (dB, negative)",
                    subtitle: "0 to -24. Less headroom than the profile's peak boost risks clipping/limiting.",
                    min: -24,
                    max: 0,
                    setting: "rc_headroom_db",
                });
                const manual = Number(v.rc_headroom_db);
                const peak = st?.rc?.profile === activeProfile ? st.rc.peak_gain_db : r441 ? r441.peak_gain_db : null;
                if (peak != null && Number.isFinite(manual) && peak + manual > 0.05) {
                    rc.push(label(`Warning: profile boosts up to +${peak} dB; at ${manual} dB headroom peaks may clip or hit the limiter.`));
                }
            }
            // Details: from the live session when this profile is playing,
            // else from the cached dsd-tool report.
            const live = st?.rc && st.rc.profile === activeProfile ? st.rc : null;
            if (live) {
                const fir = (side, tag) =>
                    live[side]
                        ? `${tag} ${live[side].taps.toLocaleString("en")} taps${live[side].resampled ? ` (resampled from ${kHz(live[side].file_rate)})` : ""}`
                        : `${tag} —`;
                rc.push(label(`Loaded at ${kHz(live.rate)}: ${fir("fir_l", "L")} · ${fir("fir_r", "R")}`));
                rc.push(label(`EQ bands: L ${live.peq_l_bands} · R ${live.peq_r_bands} — applied headroom ${live.applied_headroom_db} dB${live.bypass ? " · BYPASSED (A/B)" : ""}`));
            } else if (r441) {
                const fir = (side, tag) =>
                    r441[side] ? `${tag} ${r441[side].taps.toLocaleString("en")} taps (${r441[side].file})` : `${tag} —`;
                rc.push(label(`At 44.1 kHz: ${fir("fir_l", "L")} · ${fir("fir_r", "R")} · EQ L ${r441.peq_l_bands} / R ${r441.peq_r_bands}`));
            } else if (rep === null) {
                rc.push(label("Checking profile with the engine's loader…"));
            }
            if (rep?.rates) {
                const bad = Object.entries(rep.rates).filter(([, r]) => !r.ok);
                if (bad.length > 0) {
                    rc.push(label(`Problem: fails at ${bad.map(([rate]) => kHz(Number(rate))).join(", ")} — ${bad[0][1].error}`));
                }
            }
        }
        layout.push(group("Room correction", rc));
    }

    // ------------------------------------------------------------- import
    layout.push(importGroup(ctx));

    // --------------------------------------------------------- performance
    layout.push(performanceGroup(st, stats));

    // ----------------------------------------------------------- stability
    layout.push(stabilityGroup(st, stats, v));

    // ------------------------------------------------------------- manage
    layout.push(manageGroup(ctx));

    // ------------------------------------------------------------ advanced
    const adv = [];
    if (kernelsLocked) {
        adv.push(label(`DSP kernels: locked to "${st.kernels.mode}" by DSD_KERNELS in the systemd unit.`));
    } else {
        adv.push(
            dd("DSP kernels", "auto = fastest validated (SNR-gated); exact = byte-identical SIMD; scalar = original code.", "kernels", [
                { title: "auto — fastest validated kernels (default)", value: "auto" },
                { title: "exact — byte-identical SIMD only", value: "exact" },
                { title: "scalar — original code (rollback)", value: "scalar" },
            ])
        );
    }
    if (ctx.zones && ctx.zones.length > 0) {
        adv.push(
            dd("Now-playing zone", "The Roon zone the dashboard and status line follow.", "np_zone", [
                { title: "Automatic — zone name matches the DAC or Loopback", value: "" },
                ...ctx.zones.map((z) => ({ title: z.name, value: z.id })),
            ])
        );
    }
    adv.push(
        label(
            `${cpuLine(st)} · cores io ${st?.cores?.io ?? "?"}, workers ${(st?.cores?.workers || []).join("+")}, modulators ${(st?.cores?.sdm || []).join("+")}`
        )
    );
    layout.push(group("Advanced", adv, true));

    return {
        values: v,
        layout,
        has_error: Boolean(engineError || saveError),
    };
}

// ------------------------------------------------------------- sub-groups

function importGroup(ctx) {
    const { importerState, values: v } = ctx;
    const items = [];
    if (!importerState || !importerState.available) {
        items.push(label("Inbox unavailable. Run deploy/setup-share.sh on the server to create the SMB drop folder."));
        return group("Add or update a correction profile", items, true);
    }
    const ready = importerState.ready;
    const waiting = importerState.waiting;
    // The share lives on this machine: show its LAN address (tests pin it
    // via ctx.smbHost).
    const smbHost = ctx.smbHost || lanAddress() || "<server-ip>";
    if (waiting === 0) {
        items.push(label(`In Finder press Cmd+K and open  smb://${smbHost}/dsd-inbox  — then drop REW exports there:`));
        items.push(label("• impulse responses as WAV (one per channel and sample rate, or stereo)"));
        items.push(label("• the parametric EQ text export (shared, or one per channel)"));
        items.push(label("• or a Roon convolution ZIP (.cfg + WAVs). Folders and ZIPs become one profile."));
        items.push(label("Files appear here a few seconds after the copy finishes."));
        return group("Add or update a correction profile", items, true);
    }
    if (importerState.copying > 0 && ready.length === 0) {
        items.push(label("Receiving files… they appear here once the copy settles."));
        return group("Add or update a correction profile (receiving…)", items);
    }

    // Source picker when several drops wait.
    let selected = ready.find((s) => s.id === v.imp_source) || ready[0];
    const errored = importerState.sources.filter((s) => s.status === "error");
    if (ready.length > 1) {
        items.push(
            dd("Waiting imports", "Each folder, ZIP or set of loose files is imported separately.", "imp_source",
                ready.map((s) => ({ title: `${s.label} (${s.files.length} file(s))`, value: s.id })))
        );
    }
    if (!selected && errored.length > 0) selected = errored[0];
    if (!selected) {
        items.push(label("Receiving files…"));
        return group("Add or update a correction profile (receiving…)", items);
    }

    items.push(label(`Found in "${selected.label}":`));
    for (const f of selected.files.slice(0, 10)) {
        if (f.error) items.push(label(`✗ ${f.rel} — ${f.error}`));
        else items.push(label(`• ${f.rel} — ${f.desc}`));
    }
    if (selected.files.length > 10) items.push(label(`… and ${selected.files.length - 10} more`));
    for (const w of selected.warnings.slice(0, 4)) items.push(label(`Note: ${w}`));
    for (const e of selected.errors.slice(0, 4)) items.push(label(`Problem: ${e}`));

    if (selected.status === "ready") {
        for (const amb of selected.ambiguous) {
            items.push(
                dd(`Channel for ${amb.rel}`, "The file name has no L/R marker.", amb.key, [
                    { title: amb.def === "both" ? "Both channels (recommended for this drop)" : "Both channels", value: "both" },
                    { title: "Left", value: "L" },
                    { title: "Right", value: "R" },
                    { title: "Skip this file", value: "skip" },
                ])
            );
        }
        items.push({
            type: "string",
            title: "Profile name",
            subtitle: "Folder created under /etc/dsd-engine/filters. Reusing a name replaces that profile (old one goes to trash).",
            setting: "imp_name",
            max_length: 48,
        });
        if (selected.stageState === "done" && selected.staged?.summary) {
            const sum = selected.staged.summary;
            if (sum.error) {
                items.push(label(`Validation failed: ${sum.error}`));
            } else {
                for (const line of sum.lines) items.push(label(`✓ ${line}`));
                if (sum.failedRates.length > 0) {
                    const bad = sum.failedRates.map((r) => kHz(r)).join(", ");
                    const firstErr = sum.rates[String(sum.failedRates[0])]?.error || "";
                    items.push(label(`✗ Fails at ${bad}: ${firstErr}`));
                } else {
                    items.push(label("✓ Validated with the engine's own loader at every input rate."));
                }
            }
        } else if (selected.stageState === "staging") {
            items.push(label("Preparing and validating with dsd-tool…"));
        } else if (selected.stageState === "error") {
            items.push(label(`Preparation failed: ${selected.stageError}`));
        }
        const canImport = selected.stageState === "done" && (!selected.staged?.summary || selected.staged.summary.failedRates.length === 0);
        if (canImport) {
            items.push(
                dd("Import on Save", "The profile is written atomically; sources move to inbox/Imported.", "imp_action", [
                    { title: "Not yet", value: "no" },
                    { title: "Yes — import", value: "yes" },
                    { title: "Yes — import and switch to it", value: "yes_switch" },
                ])
            );
        }
    } else {
        items.push(label("Fix the files in the inbox (they can be edited/replaced in place) and this updates automatically."));
    }
    return group(`Add or update a correction profile (${waiting} waiting)`, items);
}

function performanceGroup(st, stats) {
    const items = [];
    if (!st) {
        items.push(label("Engine unreachable — no live data."));
        return group("Performance", items);
    }
    const running = st.state === "running";
    if (running) {
        const ss = st.stage_speed || {};
        const sp = st.stage_peak || {};
        const dsdIn = isDsdSource(st);
        const stages = [
            ["front_l", "correction+upsample L"],
            ["front_r", "correction+upsample R"],
            ["back_l", st.mode?.startsWith("dsd") ? "modulator L" : "output quantizer L"],
            ["back_r", st.mode?.startsWith("dsd") ? "modulator R" : "output quantizer R"],
            ...(dsdIn ? [["capture", "DSD decoder"]] : []),
        ];
        let bottleneck = null;
        for (const [key, name] of stages) {
            if (ss[key] != null && (bottleneck == null || ss[key] < bottleneck.v)) bottleneck = { v: ss[key], name };
        }
        items.push(
            label(
                `Processing speed: ${st.processing_speed}x realtime` +
                    (st.processing_speed_min != null ? ` (worst 0.5 s: ${st.processing_speed_min}x)` : "") +
                    (bottleneck ? ` — bottleneck: ${bottleneck.name}` : "")
            )
        );
        const f = (x) => (x == null ? "—" : `${x}x`);
        const decode = dsdIn ? ` · DSD decode ${f(ss.capture)}` : "";
        items.push(label(`Stages: front ${f(ss.front_l)} / ${f(ss.front_r)} · back ${f(ss.back_l)} / ${f(ss.back_r)} (worst ${f(sp.back_l)} / ${f(sp.back_r)})${decode}`));
        const via = dsdIn ? ` (decoded to ${kHz(st.fs_in)})` : "";
        items.push(label(`Signal: ${sourceLabel(st)}${via} -> ${st.mode?.startsWith("dsd") ? st.mode.toUpperCase() : kHz(st.out_rate) + " PCM"} · buffer ${Math.round(st.queued_ms || 0)} ms · clock trim ${st.rate_shift_ppm > 0 ? "+" : ""}${st.rate_shift_ppm} ppm`));
        if (dsdIn && st.source.check) {
            items.push(label(`DSD input: ${st.source.check}`));
        }
    } else {
        const ls = st.last_session;
        if (ls && ls.fs_in) {
            const when = ls.ended_at ? `, ${fmtDuration(Math.floor(Date.now() / 1000) - ls.ended_at)} ago` : "";
            items.push(label(`Idle. Last session: ${sourceLabel(ls)} -> ${ls.mode}${ls.duration_s != null ? `, ${fmtDuration(ls.duration_s)}` : ""}${when} (${ls.reason || "ended"})`));
        } else {
            items.push(label("Idle — play something through the Loopback zone to see live figures."));
        }
    }
    if (stats) {
        const speeds = stats.recentSpeeds(3600);
        const line = sparkline(speeds, 30);
        if (line.trim()) {
            const present = speeds.filter((x) => x != null);
            const min = present.length ? Math.min(...present) : null;
            items.push(label(`Speed, last hour: ${line}${min != null ? ` (min ${min}x)` : ""}`));
        }
        const { cpu, temp } = stats.latestCpu();
        if (cpu) {
            const engineCores = [st.cores?.io, ...(st.cores?.workers || []), ...(st.cores?.sdm || [])].filter((c) => c != null);
            const parts = engineCores.map((c) => `#${c} ${Math.round(cpu[c] ?? 0)}%`);
            items.push(label(`Engine cores: ${parts.join(" · ")}${temp != null ? ` · CPU ${temp} °C` : ""}`));
        }
    }
    items.push(label(`Kernels: ${st.kernels?.mode || "?"} (${st.kernels?.source === "env" ? "locked by unit file" : "runtime setting"}) · ${cpuLine(st)}`));
    return group(`Performance${running && st.processing_speed != null ? `: ${st.processing_speed}x` : ""}`, items);
}

function stabilityGroup(st, stats, v) {
    const items = [];
    if (!st) {
        items.push(label("Engine unreachable."));
        return group("Stability", items);
    }
    const verdict = stats ? stats.verdict(st) : null;
    if (verdict) {
        items.push(label(`Verdict: ${verdict.line}`));
        if (verdict.detail) items.push(label(`Last dropout: ${verdict.detail}`));
    }
    items.push(
        label(
            `Dropouts — DAC xruns ${st.out_xruns} · ring underruns ${st.ring_underruns} · capture overruns ${st.cap_overruns} · drops ${st.drops} · modulator resets ${st.sdm_resets}`
        )
    );
    items.push(label(`Signal — modulator overloads ${st.sdm_overloads} · limiter hits ${st.limited} · PCM clips ${st.pcm_clips ?? 0}`));
    if (stats) {
        items.push(label(`Dropout windows: last hour ${stats.recentDropoutWindows(3600)} · last 24 h ${stats.recentDropoutWindows(86400)}`));
        const evs = stats.recentEvents(5);
        for (const ev of evs) {
            const n = ev.count > 1 ? ` (x${ev.count})` : "";
            items.push(label(`${fmtTime(ev.last_t || ev.t)} · ${ev.msg}${n}`));
        }
    }
    items.push(label(`Engine up ${fmtDuration(st.uptime_s || 0)} · ${st.sessions} session(s) · counters since ${fmtTime(st.counters_since || st.started_at)}`));
    if (st.last_error) items.push(label(`Last error: ${st.last_error}`));
    items.push(yesNo("reset_counters", "Reset health counters", "Zeroes the dropout and signal counters on Save (starts a fresh stability record).", "Yes — reset on Save", "No"));
    return group("Stability", items);
}

function manageGroup(ctx) {
    const { values: v, options } = ctx;
    const items = [];
    const profiles = (options?.profiles || []).filter((p) => p !== "off" && p !== "bypass");
    if (profiles.length === 0) {
        items.push(label("No profiles yet."));
        return group("Manage profiles", items, true);
    }
    items.push(
        dd("Profile", "Pick a profile to rename or delete.", "mg_profile", [
            { title: "— choose —", value: "none" },
            ...profiles.map((p) => ({ title: p, value: p })),
        ])
    );
    if (v.mg_profile && v.mg_profile !== "none") {
        items.push(
            dd("Action", "Deleted profiles go to a trash folder on the server and can be restored by hand.", "mg_action", [
                { title: "Nothing", value: "none" },
                { title: "Rename", value: "rename" },
                { title: "Delete (move to trash)", value: "delete" },
            ])
        );
        if (v.mg_action === "rename") {
            items.push({
                type: "string",
                title: "New name",
                setting: "mg_name",
                max_length: 48,
            });
        }
        if (v.mg_action === "rename" || v.mg_action === "delete") {
            items.push(yesNo("mg_confirm", "Confirm", `The ${v.mg_action} happens when you press Save.`, `Yes — ${v.mg_action} on Save`, "No"));
        }
    }
    return group("Manage profiles", items, true);
}

module.exports = { buildLayout, FILTER_TITLES, FILTER_NOTES };
