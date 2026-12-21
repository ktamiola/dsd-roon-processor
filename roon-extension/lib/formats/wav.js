"use strict";

// Minimal RIFF/WAVE reader + mono writer for impulse responses.
// Reads int16/24/32, float32/64, plain and WAVE_FORMAT_EXTENSIBLE.

/** Parse the header. Returns {format:'int'|'float', bits, channels, rate,
 *  frames, dataOffset, dataBytes, blockAlign}. Throws on unsupported files. */
function parseWav(buf) {
    if (buf.length < 44 || buf.toString("ascii", 0, 4) !== "RIFF" || buf.toString("ascii", 8, 12) !== "WAVE") {
        throw new Error("not a WAV file");
    }
    let off = 12;
    let fmt = null;
    let data = null;
    while (off + 8 <= buf.length) {
        const id = buf.toString("ascii", off, off + 4);
        const size = buf.readUInt32LE(off + 4);
        const body = off + 8;
        if (id === "fmt ") {
            if (size < 16) throw new Error("bad fmt chunk");
            let audioFormat = buf.readUInt16LE(body);
            const channels = buf.readUInt16LE(body + 2);
            const rate = buf.readUInt32LE(body + 4);
            const blockAlign = buf.readUInt16LE(body + 12);
            const bits = buf.readUInt16LE(body + 14);
            if (audioFormat === 0xfffe) {
                // Extensible: the real format tag leads the SubFormat GUID.
                if (size < 40) throw new Error("bad extensible fmt chunk");
                audioFormat = buf.readUInt16LE(body + 24);
            }
            let format;
            if (audioFormat === 1) format = "int";
            else if (audioFormat === 3) format = "float";
            else throw new Error(`unsupported WAV codec ${audioFormat}`);
            if (format === "int" && ![16, 24, 32].includes(bits)) {
                throw new Error(`unsupported int WAV bit depth ${bits}`);
            }
            if (format === "float" && ![32, 64].includes(bits)) {
                throw new Error(`unsupported float WAV bit depth ${bits}`);
            }
            fmt = { format, bits, channels, rate, blockAlign };
        } else if (id === "data") {
            data = { offset: body, bytes: Math.min(size, buf.length - body) };
        }
        off = body + size + (size % 2); // chunks are word-aligned
    }
    if (!fmt) throw new Error("WAV missing fmt chunk");
    if (!data) throw new Error("WAV missing data chunk");
    if (fmt.channels < 1 || fmt.channels > 2) {
        throw new Error(`need mono or stereo, got ${fmt.channels} channels`);
    }
    // The header's sample rate sizes later buffers and duration checks, so
    // an untrusted value outside the engine's range is rejected here.
    if (!(fmt.rate >= 8000 && fmt.rate <= 768000)) {
        throw new Error(`unsupported WAV sample rate ${fmt.rate}`);
    }
    const bytesPer = fmt.bits / 8;
    const frames = Math.floor(data.bytes / (bytesPer * fmt.channels));
    return {
        format: fmt.format,
        bits: fmt.bits,
        channels: fmt.channels,
        rate: fmt.rate,
        blockAlign: fmt.blockAlign,
        frames,
        dataOffset: data.offset,
        dataBytes: frames * bytesPer * fmt.channels,
    };
}

/** Decode one channel to Float64Array (normalized to [-1, 1) for ints). */
function readChannel(buf, info, channel) {
    const { format, bits, channels, frames, dataOffset } = info;
    const out = new Float64Array(frames);
    const bytesPer = bits / 8;
    const stride = bytesPer * channels;
    let p = dataOffset + channel * bytesPer;
    if (format === "float" && bits === 32) {
        for (let i = 0; i < frames; i++, p += stride) out[i] = buf.readFloatLE(p);
    } else if (format === "float" && bits === 64) {
        for (let i = 0; i < frames; i++, p += stride) out[i] = buf.readDoubleLE(p);
    } else if (bits === 16) {
        for (let i = 0; i < frames; i++, p += stride) out[i] = buf.readInt16LE(p) / 32768;
    } else if (bits === 24) {
        for (let i = 0; i < frames; i++, p += stride) {
            const v = buf[p] | (buf[p + 1] << 8) | (buf[p + 2] << 16);
            out[i] = (v & 0x800000 ? v - 0x1000000 : v) / 8388608;
        }
    } else if (bits === 32) {
        for (let i = 0; i < frames; i++, p += stride) out[i] = buf.readInt32LE(p) / 2147483648;
    } else {
        throw new Error(`unsupported decode ${format}${bits}`);
    }
    return out;
}

/** Peak magnitude and its position for one decoded channel. */
function peakOf(samples) {
    let peak = 0;
    let at = 0;
    for (let i = 0; i < samples.length; i++) {
        const a = Math.abs(samples[i]);
        if (a > peak) {
            peak = a;
            at = i;
        }
    }
    return { peak, at };
}

/** Write a mono float32 WAV. */
function writeWavMonoF32(samples, rate) {
    const n = samples.length;
    const data = Buffer.allocUnsafe(n * 4);
    for (let i = 0; i < n; i++) data.writeFloatLE(samples[i], i * 4);
    const header = Buffer.alloc(44);
    header.write("RIFF", 0, "ascii");
    header.writeUInt32LE(36 + data.length, 4);
    header.write("WAVE", 8, "ascii");
    header.write("fmt ", 12, "ascii");
    header.writeUInt32LE(16, 16);
    header.writeUInt16LE(3, 20); // IEEE float
    header.writeUInt16LE(1, 22);
    header.writeUInt32LE(rate, 24);
    header.writeUInt32LE(rate * 4, 28);
    header.writeUInt16LE(4, 32);
    header.writeUInt16LE(32, 34);
    header.write("data", 36, "ascii");
    header.writeUInt32LE(data.length, 40);
    return Buffer.concat([header, data]);
}

/** Decode raw .dbl (float64) / .pcm (float32) impulse data. */
function readRaw(buf, kind) {
    const bytes = kind === "dbl" ? 8 : 4;
    const n = Math.floor(buf.length / bytes);
    const out = new Float64Array(n);
    for (let i = 0; i < n; i++) {
        out[i] = kind === "dbl" ? buf.readDoubleLE(i * 8) : buf.readFloatLE(i * 4);
    }
    return out;
}

module.exports = { parseWav, readChannel, peakOf, writeWavMonoF32, readRaw };
