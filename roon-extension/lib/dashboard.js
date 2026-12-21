"use strict";

// Now-playing dashboard server (http://server:8088) + live waveform bridge
// (engine levels stream -> WebSocket /ws) + a small LAN API:
//   GET  /data.json          now-playing + engine status (dashboard poll)
//   GET  /api/layout.json    the current Roon settings layout (diagnostics)
//   POST /api/save           {values} -> same path as Save in Roon settings

const fs = require("fs");
const http = require("http");
const net = require("net");
const path = require("path");
const { WebSocketServer } = require("ws");

function startDashboard({ port, socketPath, engine, getNowPlaying, fetchArt, getLayout, applySave, log }) {
    const DASHBOARD_FILE = path.join(__dirname, "..", "dashboard.html");

    const server = http.createServer(async (req, res) => {
        const url = req.url.split("?")[0];
        if (url === "/data.json") {
            let engineStatus = null;
            try {
                engineStatus = await engine.getStatus();
            } catch {
                engineStatus = null;
            }
            res.writeHead(200, {
                "content-type": "application/json",
                "cache-control": "no-store",
                "access-control-allow-origin": "*",
            });
            res.end(JSON.stringify({ now_playing: getNowPlaying(), engine: engineStatus }));
        } else if (url === "/api/layout.json") {
            let body;
            try {
                body = JSON.stringify(await getLayout(), null, 1);
            } catch (err) {
                res.writeHead(500, { "content-type": "text/plain" });
                return res.end(String(err.message));
            }
            res.writeHead(200, { "content-type": "application/json", "cache-control": "no-store" });
            res.end(body);
        } else if (url === "/api/save" && req.method === "POST") {
            let data = "";
            req.on("data", (c) => {
                data += c;
                if (data.length > 1 << 20) req.destroy();
            });
            req.on("end", async () => {
                try {
                    const { values } = JSON.parse(data);
                    const result = await applySave(values || {});
                    res.writeHead(200, { "content-type": "application/json" });
                    res.end(JSON.stringify({ ok: true, ...result }));
                } catch (err) {
                    res.writeHead(400, { "content-type": "application/json" });
                    res.end(JSON.stringify({ ok: false, error: err.message }));
                }
            });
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
            } catch {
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
    server.on("error", (err) => log(`dashboard server error: ${err.message}`));
    server.listen(port, "0.0.0.0", () => log(`now-playing dashboard on http://0.0.0.0:${port}/`));

    // ---------------- live waveform bridge (engine -> /ws) ----------------
    // One refcounted Unix-socket subscription to the engine's `levels`
    // stream, fanned out to every connected dashboard WebSocket.
    const wss = new WebSocketServer({ server, path: "/ws" });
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
        const sock = net.createConnection(socketPath);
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

    return server;
}

module.exports = { startDashboard };
