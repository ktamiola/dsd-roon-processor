//! Loopback clock trim. Roon plays into snd-aloop on the system clock while
//! the MA3 consumes at its own crystal rate, so the engine nudges the cable's
//! "PCM Rate Shift 100000" control to keep the audio queued for the DAC level.
//! Roon syncs its playback to that cable clock, so the trim has to move the
//! way a crystal drifts: slowly, one 10 ppm step at a time, starting each
//! stream from the offset learned for the DAC's clock family.

use std::time::{Duration, Instant};

/// snd-aloop's nominal rate shift; one unit is 10 ppm.
pub const NOMINAL: i64 = 100_000;

/// Queue drift per unit of trim (1e-5 s/s).
const MS_PER_S_PER_UNIT: f64 = 0.01;

/// The trim moves one unit once the wanted value is this far from it, so an
/// offset between two steps alternates them a few times an hour (the queue
/// swinging a few ms) rather than chattering.
const STEP_AT: f64 = 1.5;

pub struct ClockTrim {
    kp: f64,
    ki: f64,
    /// Trim range, units.
    limit: i64,
    update: Duration,
    /// Rate offset learned per DAC clock family (44.1 kHz, 48 kHz), units.
    learned: [f64; 2],
    run: Option<Run>,
}

struct Run {
    family: usize,
    /// Rate offset estimate, units.
    integ: f64,
    /// Trim on the cable, units from nominal.
    applied: i64,
    /// Queue level held for this stream, ms: its first average.
    target_ms: Option<f64>,
    sum_ms: f64,
    count: u32,
    since: Option<Instant>,
}

fn family(dac_rate: u32) -> usize {
    usize::from(dac_rate % 44_100 != 0)
}

impl ClockTrim {
    /// A critically damped PI on the queue level averaged over `update`,
    /// settling in about `time_constant_s`, trimming at most `max_ppm`.
    pub fn new(time_constant_s: f64, max_ppm: f64, update: Duration) -> Self {
        let w = 1.0 / time_constant_s.max(1.0);
        Self {
            kp: 2.0 * w / MS_PER_S_PER_UNIT,
            ki: w * w / MS_PER_S_PER_UNIT,
            limit: ((max_ppm / 10.0).round() as i64).max(1),
            update,
            learned: [0.0; 2],
            run: None,
        }
    }

    /// A stream to a DAC running at `dac_rate` begins; returns the rate shift
    /// to set.
    pub fn start(&mut self, dac_rate: u32) -> i64 {
        let family = family(dac_rate);
        let integ = self.learned[family];
        let applied = integ.round() as i64;
        self.run = Some(Run {
            family,
            integ,
            applied,
            target_ms: None,
            sum_ms: 0.0,
            count: 0,
            since: None,
        });
        NOMINAL + applied
    }

    /// Feed the queued audio (ring + DAC buffer, ms); returns the new rate
    /// shift when the trim moves.
    pub fn sample(&mut self, queued_ms: f64, now: Instant) -> Option<i64> {
        let r = self.run.as_mut()?;
        let since = *r.since.get_or_insert(now);
        r.sum_ms += queued_ms;
        r.count += 1;
        let elapsed = now.duration_since(since);
        if elapsed < self.update {
            return None;
        }
        let mean = r.sum_ms / r.count as f64;
        r.sum_ms = 0.0;
        r.count = 0;
        r.since = Some(now);
        let Some(target) = r.target_ms else {
            r.target_ms = Some(mean);
            return None;
        };
        let err = mean - target;
        let limit = self.limit as f64;
        r.integ = (r.integ + self.ki * err * elapsed.as_secs_f64()).clamp(-limit, limit);
        let want = self.kp * err + r.integ;
        let applied = r.applied as f64;
        let step = if want >= applied + STEP_AT && r.applied < self.limit {
            1
        } else if want <= applied - STEP_AT && r.applied > -self.limit {
            -1
        } else {
            return None;
        };
        r.applied += step;
        Some(NOMINAL + r.applied)
    }

    /// The queue jumped (a dropout or a DAC reopen): hold the new level
    /// rather than trimming the difference away.
    pub fn rebase(&mut self) {
        if let Some(r) = self.run.as_mut() {
            r.target_ms = None;
            r.sum_ms = 0.0;
            r.count = 0;
            r.since = None;
        }
    }

    /// The stream ended; keeps its rate estimate and returns the rate shift
    /// to set.
    pub fn stop(&mut self) -> i64 {
        if let Some(r) = self.run.take() {
            self.learned[r.family] = r.integ;
        }
        NOMINAL
    }

    /// Rate offset learned for the clock family of `dac_rate`, ppm.
    pub fn learned_ppm(&self, dac_rate: u32) -> f64 {
        self.learned[family(dac_rate)] * 10.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAC_RATE: u32 = 352_800;
    /// One output-thread iteration: a 2048-frame DAC period.
    const TICK_S: f64 = 2048.0 / 352_800.0;

    /// The cable runs `need` units faster than the DAC at nominal shift; the
    /// engine measures the queue once per DAC period, with the sawtooth of
    /// 10 ms capture bursts on top.
    struct Plant {
        t0: Instant,
        t: f64,
        queue_ms: f64,
        need: f64,
        shift: i64,
        changes: Vec<(f64, i64)>,
        lo_ms: f64,
        hi_ms: f64,
    }

    impl Plant {
        fn new(queue_ms: f64, need: f64) -> Self {
            Self {
                t0: Instant::now(),
                t: 0.0,
                queue_ms,
                need,
                shift: NOMINAL,
                changes: Vec::new(),
                lo_ms: f64::MAX,
                hi_ms: f64::MIN,
            }
        }

        fn begin(&mut self, trim: &mut ClockTrim) {
            self.shift = trim.start(DAC_RATE);
        }

        fn run(&mut self, trim: &mut ClockTrim, secs: f64) {
            let end = self.t + secs;
            while self.t < end {
                let applied = (self.shift - NOMINAL) as f64;
                self.queue_ms += (self.need - applied) * MS_PER_S_PER_UNIT * TICK_S;
                self.lo_ms = self.lo_ms.min(self.queue_ms);
                self.hi_ms = self.hi_ms.max(self.queue_ms);
                let saw = 10.0 * ((self.t / 0.010).fract() - 0.5);
                let now = self.t0 + Duration::from_secs_f64(self.t);
                if let Some(s) = trim.sample(self.queue_ms + saw, now) {
                    self.changes.push((self.t, s));
                    self.shift = s;
                }
                self.t += TICK_S;
            }
        }

        fn changes_after(&self, t: f64) -> Vec<(f64, i64)> {
            self.changes.iter().copied().filter(|c| c.0 >= t).collect()
        }
    }

    fn trim() -> ClockTrim {
        ClockTrim::new(300.0, 300.0, Duration::from_secs(2))
    }

    #[test]
    fn learns_a_crystal_offset_in_single_rare_steps() {
        // The MA3 here runs 18 ppm slow against the system clock.
        let mut trim = trim();
        let mut plant = Plant::new(100.0, 1.8);
        plant.begin(&mut trim);
        assert_eq!(plant.shift, NOMINAL);
        plant.run(&mut trim, 3.0 * 3600.0);

        let mut prev = (f64::NEG_INFINITY, NOMINAL);
        for &(t, s) in &plant.changes {
            assert_eq!((s - prev.1).abs(), 1, "step at {t:.0} s");
            assert!(t - prev.0 >= 2.0, "two steps within an update at {t:.0} s");
            prev = (t, s);
        }
        assert!(
            plant.lo_ms > 96.0 && plant.hi_ms < 104.0,
            "queue {:.1}..{:.1} ms",
            plant.lo_ms,
            plant.hi_ms
        );
        let settled = plant.changes_after(1800.0);
        assert!(
            settled
                .iter()
                .all(|c| c.1 == NOMINAL + 1 || c.1 == NOMINAL + 2),
            "{settled:?}"
        );
        assert!(
            settled.len() <= 15,
            "{} steps in the last 2.5 h",
            settled.len()
        );
        trim.stop();
        assert!(
            (trim.learned_ppm(DAC_RATE) - 18.0).abs() < 3.0,
            "{}",
            trim.learned_ppm(DAC_RATE)
        );
    }

    #[test]
    fn a_new_stream_starts_from_the_learned_offset_of_its_family() {
        let mut trim = trim();
        let mut plant = Plant::new(100.0, 1.8);
        plant.begin(&mut trim);
        plant.run(&mut trim, 3600.0);
        assert_eq!(trim.stop(), NOMINAL);
        assert_eq!(trim.start(176_400), NOMINAL + 2);
        trim.stop();
        assert_eq!(
            trim.start(384_000),
            NOMINAL,
            "48 kHz family not learned yet"
        );
    }

    #[test]
    fn holds_the_fill_a_stream_starts_with() {
        // After a DAC rate change the stream starts ~80 ms above the usual
        // level; the trim keeps that level instead of draining it.
        let mut trim = trim();
        let mut warm = Plant::new(100.0, 1.8);
        warm.begin(&mut trim);
        warm.run(&mut trim, 3600.0);
        trim.stop();

        let mut plant = Plant::new(171.0, 1.8);
        plant.begin(&mut trim);
        plant.run(&mut trim, 1200.0);
        assert!(
            plant
                .changes
                .iter()
                .all(|c| (c.1 - (NOMINAL + 2)).abs() <= 1),
            "{:?}",
            plant.changes
        );
        assert!(
            plant.lo_ms > 167.0 && plant.hi_ms < 175.0,
            "queue {:.1}..{:.1} ms",
            plant.lo_ms,
            plant.hi_ms
        );
    }

    #[test]
    fn rebase_absorbs_a_dropout_instead_of_swinging_the_clock() {
        let mut trim = trim();
        let mut plant = Plant::new(100.0, 1.8);
        plant.begin(&mut trim);
        plant.run(&mut trim, 3600.0);
        let before = plant.shift;
        plant.queue_ms += 20.0;
        trim.rebase();
        let from = plant.t;
        plant.run(&mut trim, 1200.0);
        assert!(plant
            .changes_after(from)
            .iter()
            .all(|c| (c.1 - before).abs() <= 1));
    }

    #[test]
    fn the_trim_stays_within_its_range() {
        let mut trim = ClockTrim::new(300.0, 100.0, Duration::from_secs(2));
        let mut plant = Plant::new(100.0, 40.0);
        plant.begin(&mut trim);
        plant.run(&mut trim, 1800.0);
        assert_eq!(plant.shift, NOMINAL + 10);
        assert!(plant.changes.iter().all(|c| c.1 <= NOMINAL + 10));
    }
}
