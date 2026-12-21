"use strict";

// Local copy of RoonLabs' RoonApiSettings (Apache-2.0, ~40 lines) extended
// with open-page tracking: `start`/`end` subscription callbacks tell us when
// a Roon remote opens or closes our settings dialog, so live updates are
// pushed only while someone is actually looking.

function SettingsService(roon, opts) {
    const svc = roon.register_service("com.roonlabs.settings:1", {
        subscriptions: [
            {
                subscribe_name: "subscribe_settings",
                unsubscribe_name: "unsubscribe_settings",
                start: (req) => {
                    opts.get_settings((s) => {
                        req.send_continue("Subscribed", { settings: s });
                    });
                    // The subscription is registered right after start()
                    // returns; recount then.
                    setImmediate(() => opts.pages_changed?.(this.open_pages()));
                },
                end: () => {
                    setImmediate(() => opts.pages_changed?.(this.open_pages()));
                },
            },
        ],
        methods: {
            get_settings: (req) => {
                opts.get_settings((s) => {
                    req.send_complete("Success", { settings: s });
                });
            },
            save_settings: (req) => {
                opts.save_settings(req, req.body.is_dry_run, req.body.settings);
            },
            button_pressed: (req) => {
                // Buttons are not rendered by current Roon remotes; ack anyway.
                req.send_complete("Success");
            },
        },
    });

    this.services = [svc];
    this._svc = svc;

    this.update_settings = (settings) => {
        svc.send_continue_all("subscribe_settings", "Changed", { settings });
    };

    /** Number of currently subscribed (open) settings pages. */
    this.open_pages = () => {
        let n = 0;
        const t = svc._subtypes && svc._subtypes.subscribe_settings;
        if (t) for (const moo of Object.keys(t)) n += Object.keys(t[moo]).length;
        return n;
    };
}

module.exports = SettingsService;
