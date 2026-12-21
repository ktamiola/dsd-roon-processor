"use strict";

// REW parametric EQ text export parser (mirror of the engine's rew.rs).
// Lines look like:
//   Filter  1: ON  PK       Fc   52.5 Hz  Gain  -3.20 dB  Q  4.303

const KINDS = {
    PK: "peaking",
    Modal: "peaking",
    PEQ: "peaking",
    LS: "low-shelf",
    LSQ: "low-shelf",
    LS6: "low-shelf",
    LS12: "low-shelf",
    HS: "high-shelf",
    HSQ: "high-shelf",
    HS6: "high-shelf",
    HS12: "high-shelf",
};

/** Parse REW PEQ text -> {bands:[{kind,fc,gainDb,q}], skipped:[], looksLikeRew}. */
function parsePeqText(text) {
    const bands = [];
    const skipped = [];
    let sawFilterLine = false;
    for (const line of text.split(/\r?\n/)) {
        const lt = line.trim();
        if (!lt.startsWith("Filter") || !lt.includes(":")) continue;
        sawFilterLine = true;
        const toks = lt.split(/\s+/);
        const onIdx = toks.indexOf("ON");
        if (onIdx < 0) continue; // OFF or malformed
        const kindTok = toks[onIdx + 1] || "";
        if (kindTok === "None") continue;
        const kind = KINDS[kindTok];
        if (!kind) {
            skipped.push(`unsupported filter type ${kindTok}: ${lt}`);
            continue;
        }
        const grab = (key) => {
            const i = toks.findIndex((t) => t.toLowerCase() === key.toLowerCase());
            if (i < 0 || i + 1 >= toks.length) return null;
            const v = parseFloat(toks[i + 1].replace(/,$/, ""));
            return Number.isFinite(v) ? v : null;
        };
        const fc = grab("Fc");
        const gainDb = grab("Gain");
        const q = grab("Q");
        if (fc != null && gainDb != null) {
            bands.push({ kind, fc, gainDb, q: q == null ? 0.707 : q });
        } else {
            skipped.push(`could not parse: ${lt}`);
        }
    }
    return { bands, skipped, looksLikeRew: sawFilterLine };
}

module.exports = { parsePeqText };
