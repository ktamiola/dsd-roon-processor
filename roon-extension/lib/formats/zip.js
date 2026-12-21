"use strict";

// Minimal ZIP reader (central directory + stored/deflate entries) using
// zlib only; enough for Roon convolution filter ZIPs.

const zlib = require("zlib");

const EOCD_SIG = 0x06054b50;
const CEN_SIG = 0x02014b50;
const LOC_SIG = 0x04034b50;

/** List entries: [{name, dir, size, read(): Buffer}]. Skips __MACOSX and
 *  AppleDouble/dot files. Throws on zip64 or unsupported compression when
 *  read() is called. */
function listZip(buf) {
    // EOCD: scan backwards over the (<= 64 KB) comment.
    let eocd = -1;
    const minOff = Math.max(0, buf.length - 65557);
    for (let i = buf.length - 22; i >= minOff; i--) {
        if (buf.readUInt32LE(i) === EOCD_SIG) {
            eocd = i;
            break;
        }
    }
    if (eocd < 0) throw new Error("not a ZIP file (no end-of-central-directory)");
    const count = buf.readUInt16LE(eocd + 10);
    const cdOff = buf.readUInt32LE(eocd + 16);
    if (cdOff === 0xffffffff || count === 0xffff) throw new Error("zip64 archives are not supported");

    const entries = [];
    let p = cdOff;
    for (let i = 0; i < count; i++) {
        if (p + 46 > buf.length || buf.readUInt32LE(p) !== CEN_SIG) {
            throw new Error("corrupt ZIP central directory");
        }
        const method = buf.readUInt16LE(p + 10);
        const compSize = buf.readUInt32LE(p + 20);
        const size = buf.readUInt32LE(p + 24);
        const nameLen = buf.readUInt16LE(p + 28);
        const extraLen = buf.readUInt16LE(p + 30);
        const commentLen = buf.readUInt16LE(p + 32);
        const localOff = buf.readUInt32LE(p + 42);
        const name = buf.toString("utf8", p + 46, p + 46 + nameLen);
        p += 46 + nameLen + extraLen + commentLen;
        if (size === 0xffffffff || localOff === 0xffffffff) throw new Error("zip64 entries are not supported");
        const dir = name.endsWith("/");
        const base = name.split("/").pop();
        if (name.startsWith("__MACOSX/") || base.startsWith("._") || base === ".DS_Store") continue;
        entries.push({
            name,
            dir,
            size,
            read() {
                if (dir) return Buffer.alloc(0);
                if (buf.readUInt32LE(localOff) !== LOC_SIG) throw new Error(`corrupt ZIP local header for ${name}`);
                const nLen = buf.readUInt16LE(localOff + 26);
                const eLen = buf.readUInt16LE(localOff + 28);
                const start = localOff + 30 + nLen + eLen;
                const raw = buf.subarray(start, start + compSize);
                if (method === 0) return Buffer.from(raw);
                if (method === 8) return zlib.inflateRawSync(raw);
                throw new Error(`unsupported ZIP compression method ${method} for ${name}`);
            },
        });
    }
    return entries;
}

module.exports = { listZip };
