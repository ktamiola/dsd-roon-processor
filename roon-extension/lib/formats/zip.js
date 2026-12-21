"use strict";

// Minimal ZIP reader (central directory + stored/deflate entries) using
// zlib only; enough for Roon convolution filter ZIPs.

const zlib = require("zlib");

const EOCD_SIG = 0x06054b50;
const CEN_SIG = 0x02014b50;
const LOC_SIG = 0x04034b50;

// Everything in the inbox is untrusted (guest-writable SMB share), so an
// archive may not inflate beyond what its directory declares, and the
// declared sizes themselves are capped. A real correction ZIP holds a few
// impulse responses (tens of MB at most).
const MAX_ENTRIES = 512;
const MAX_ENTRY_BYTES = 512 * 1024 * 1024; // matches the importer's file cap
const MAX_TOTAL_BYTES = 1024 * 1024 * 1024;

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
    if (count > MAX_ENTRIES) throw new Error(`ZIP has ${count} entries (max ${MAX_ENTRIES})`);

    const entries = [];
    let totalBytes = 0;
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
        if (size > MAX_ENTRY_BYTES) throw new Error(`ZIP entry ${name} declares ${size} bytes (max ${MAX_ENTRY_BYTES})`);
        totalBytes += size;
        if (totalBytes > MAX_TOTAL_BYTES) throw new Error(`ZIP declares more than ${MAX_TOTAL_BYTES} bytes uncompressed`);
        entries.push({
            name,
            dir,
            size,
            read() {
                if (dir) return Buffer.alloc(0);
                if (localOff + 30 > buf.length || buf.readUInt32LE(localOff) !== LOC_SIG) {
                    throw new Error(`corrupt ZIP local header for ${name}`);
                }
                const nLen = buf.readUInt16LE(localOff + 26);
                const eLen = buf.readUInt16LE(localOff + 28);
                const start = localOff + 30 + nLen + eLen;
                if (start + compSize > buf.length) throw new Error(`truncated ZIP data for ${name}`);
                const raw = buf.subarray(start, start + compSize);
                let out;
                if (method === 0) {
                    out = Buffer.from(raw);
                } else if (method === 8) {
                    // maxOutputLength stops a ZIP bomb at the declared size;
                    // output that differs from the directory is also a lie.
                    try {
                        out = zlib.inflateRawSync(raw, { maxOutputLength: Math.max(1, size) });
                    } catch (err) {
                        throw new Error(`ZIP entry ${name} failed to inflate (${err.message})`);
                    }
                } else {
                    throw new Error(`unsupported ZIP compression method ${method} for ${name}`);
                }
                if (out.length !== size) {
                    throw new Error(`ZIP entry ${name} inflates to ${out.length} bytes, directory says ${size}`);
                }
                return out;
            },
        });
    }
    return entries;
}

module.exports = { listZip };
