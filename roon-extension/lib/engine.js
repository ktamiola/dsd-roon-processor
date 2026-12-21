"use strict";

// Engine client: one persistent `subscribe` stream (status every 2 s) shared
// by the status line, settings page, stats sampler and dashboard, plus
// one-shot requests for set/list/events/reset_counters.

const net = require("net");
const { EventEmitter } = require("events");

class EngineClient extends EventEmitter {
    constructor(socketPath, log = () => {}) {
        super();
        this.socketPath = socketPath;
        this.log = log;
        this.status = null; // latest status object (null while unreachable)
        this.lastStatusAt = 0;
        this.lastError = null;
        this._sub = null;
        this._backoff = 250;
        this._stopped = false;
    }

    start() {
        this._connect();
        return this;
    }

    stop() {
        this._stopped = true;
        if (this._sub) this._sub.destroy();
    }

    _connect() {
        if (this._stopped) return;
        const sock = net.createConnection(this.socketPath);
        this._sub = sock;
        let buf = "";
        let failed = false;
        const down = (err) => {
            if (failed) return;
            failed = true;
            sock.removeAllListeners();
            sock.destroy();
            if (this._sub === sock) this._sub = null;
            if (this.status !== null) {
                this.status = null;
                this.lastError = err ? String(err.message || err) : "connection lost";
                this.emit("down", this.lastError);
            }
            if (!this._stopped) {
                this._backoff = Math.min(this._backoff * 2, 5000);
                setTimeout(() => this._connect(), this._backoff);
            }
        };
        sock.on("connect", () => {
            this._backoff = 250;
            sock.write(JSON.stringify({ cmd: "subscribe" }) + "\n");
        });
        sock.on("data", (chunk) => {
            buf += chunk.toString();
            let nl;
            while ((nl = buf.indexOf("\n")) >= 0) {
                const line = buf.slice(0, nl);
                buf = buf.slice(nl + 1);
                try {
                    const msg = JSON.parse(line);
                    if (msg.status) {
                        const first = this.status === null;
                        this.status = msg.status;
                        this.lastStatusAt = Date.now();
                        this.lastError = null;
                        if (first) this.emit("up");
                        this.emit("status", msg.status);
                    }
                } catch {
                    // ignore malformed line
                }
            }
        });
        sock.on("error", down);
        sock.on("close", down);
    }

    /** One-shot request: connect, send one line, read one line. */
    request(payload, timeoutMs = 5000) {
        return new Promise((resolve, reject) => {
            const sock = net.createConnection(this.socketPath);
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

    async getStatus() {
        // Fresh enough from the subscribe stream? (pushed every 2 s)
        if (this.status && Date.now() - this.lastStatusAt < 4000) return this.status;
        const r = await this.request({ cmd: "status" });
        this.status = r.status;
        this.lastStatusAt = Date.now();
        return r.status;
    }

    async getOptions() {
        return (await this.request({ cmd: "list" })).options;
    }

    /** Apply several settings with a single pipeline rebuild. */
    async set(values) {
        const r = await this.request({ cmd: "set", values });
        if (!r.ok) throw new Error(r.error || "set failed");
        return r.changed || [];
    }

    async events(since) {
        const r = await this.request({ cmd: "events", since: since || 0 });
        if (!r.ok) throw new Error(r.error || "events failed");
        return r;
    }

    async resetCounters() {
        const r = await this.request({ cmd: "reset_counters" });
        if (!r.ok) throw new Error(r.error || "reset failed");
    }
}

module.exports = { EngineClient };
