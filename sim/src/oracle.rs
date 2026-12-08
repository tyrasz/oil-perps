//! The OIL price: a geometric random walk (about 40% annualised volatility)
//! with rare 2-5% jumps, frozen while the CME session is closed and gapping at
//! the reopen (by the scenario's ranges). Occasionally the feed goes quiet (stale) or publishes a wide
//! confidence interval, as Pyth does.
//!
//! Between two ticks Pythnet publishes every second (docs/lp-pool.md D57):
//! each tick's `SecondPath` continues the tick's price as a walk at the same
//! volatility, from an RNG seeded by (seed, tick) alone, so a seed's
//! per-second updates never depend on what the agents do. A tick in an
//! outage publishes nothing for its whole length, and the first update after
//! it carries the last publish before it as `prev_publish_time`. Now and then
//! a few seconds of a tick publish a confidence over the market's limit. An
//! order fills at `first_update_at_or_after(t*)`, the update whose
//! `(prev_publish_time, publish_time]` holds t*.

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const YEAR_SECS: f64 = 365.0 * 86_400.0;

/// One Pythnet update for the OIL feed: 6-decimal price and confidence, its
/// publish time and the publish time of the update before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PythUpdate {
    pub price: u64,
    pub conf: u64,
    pub publish_time: i64,
    pub prev_publish_time: i64,
}

/// One tick's Pythnet seconds `[start, start + len)`: `Some((price, conf))`
/// for each second published, `None` while the feed is out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecondPath {
    pub start: i64,
    /// The last publish time before `start`: the first update's `prev`
    pub before: i64,
    pub seconds: Vec<Option<(u64, u64)>>,
}

impl SecondPath {
    /// The last second this path published, if any.
    fn last_published(&self) -> Option<i64> {
        self.seconds.iter().rposition(|s| s.is_some()).map(|i| self.start + i as i64)
    }

    fn end(&self) -> i64 {
        self.start + self.seconds.len() as i64
    }
}

/// Chance per in-session tick of a few seconds of wide confidence after the
/// tick's own update, over the 1% limit: an order whose t* falls there is not
/// filled (OracleConfidenceTooWide, no fee).
const WIDE_SECONDS_PER_TICK: f64 = 0.012;

pub struct OracleConfig {
    pub annual_vol: f64,
    /// Expected jumps per day of trading
    pub jumps_per_day: f64,
    /// Chance per tick that the feed stops publishing, for 1-3 ticks
    pub outage_per_tick: f64,
    /// Chance per tick of a confidence interval over the market's 1% limit
    pub wide_conf_per_tick: f64,
    /// Weekend reopen gap size range, either sign
    pub weekend_gap: (f64, f64),
    /// Daily-break reopen gap size range, either sign; None: a 0.25% sd move
    pub daily_gap: Option<(f64, f64)>,
}

impl Default for OracleConfig {
    fn default() -> Self {
        OracleConfig { annual_vol: 0.40, jumps_per_day: 0.5, outage_per_tick: 0.002, wide_conf_per_tick: 0.002, weekend_gap: (0.01, 0.06), daily_gap: None }
    }
}

/// One tick's publication.
#[derive(Debug, Clone, Copy)]
pub struct Publication {
    /// 6-decimal price
    pub price: u64,
    /// 6-decimal confidence
    pub conf: u64,
    /// False during an outage: the feed keeps its old timestamp
    pub published: bool,
}

pub struct Oracle {
    cfg: OracleConfig,
    price: f64,
    was_open: bool,
    closed_secs: i64,
    outage_ticks: u32,
    /// (time, signed move %)
    pub jumps: Vec<(i64, f64)>,
    pub gaps: Vec<(i64, f64)>,
    pub outages: u32,
    pub wide_conf: u32,
    /// The next reopen's gap, set by the adversarial scenario (overrides the drawn one)
    pub forced_gap: Option<f64>,
    /// Moves the adversarial scenario made inside a session: (time, signed move %)
    pub shocks: Vec<(i64, f64)>,
    /// The per-second paths of the last two ticks (or unwind warps), oldest first
    pub paths: Vec<SecondPath>,
    /// Seeds the per-second paths with the run's seed
    seed: u64,
    /// Ticks with a few seconds of wide confidence
    pub wide_seconds: u32,
}

impl Oracle {
    pub fn new(cfg: OracleConfig, start_price: f64, seed: u64) -> Oracle {
        Oracle {
            cfg, price: start_price, was_open: true, closed_secs: 0, outage_ticks: 0, jumps: Vec::new(), gaps: Vec::new(), outages: 0,
            wide_conf: 0, forced_gap: None, shocks: Vec::new(), paths: Vec::new(), seed, wide_seconds: 0,
        }
    }

    /// The RNG of tick `tick`'s seconds (and of a regeneration at `salt`),
    /// from the run's seed alone.
    fn path_rng(&self, tick: u64, salt: i64) -> StdRng {
        let mut x = self.seed ^ 0x7079_7468_6e65_7400 ^ tick.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (salt as u64).rotate_left(29);
        // splitmix64 finaliser
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        StdRng::seed_from_u64(x ^ (x >> 31))
    }

    /// The last publish time before `t` that the paths know of.
    fn before_of(&self, start: i64) -> i64 {
        match self.paths.last() {
            // Continuous with the previous path: its last update, else what came before it
            Some(p) if p.end() == start => p.last_published().unwrap_or(p.before),
            _ => start - 1,
        }
    }

    /// A test's own Pythnet path: `seconds` from `start` (price and
    /// confidence, or nothing), the last publish before it at `before`.
    #[cfg(test)]
    pub fn script(&mut self, start: i64, before: i64, seconds: Vec<Option<(u64, u64)>>) {
        self.push_path(SecondPath { start, before, seconds });
    }

    fn push_path(&mut self, path: SecondPath) {
        self.paths.push(path);
        if self.paths.len() > 2 {
            self.paths.remove(0);
        }
    }

    /// Tick `tick`'s per-second path over `[now, now + dt)` after its
    /// publication `p`: the tick's update at `now`, then a walk from it (flat
    /// while the session is closed), nothing at all during an outage.
    pub fn build_path(&mut self, tick: u64, now: i64, dt: i64, p: &Publication, open: bool) {
        let before = self.before_of(now);
        let mut rng = self.path_rng(tick, 0);
        let mut seconds = Vec::with_capacity(dt.max(1) as usize);
        let sigma = self.cfg.annual_vol / YEAR_SECS.sqrt();
        // Draws are made whatever the tick is, so the stream does not depend on it
        let wide = rng.gen_bool(WIDE_SECONDS_PER_TICK);
        let wide_from = rng.gen_range(1..10);
        let wide_len = rng.gen_range(5..20);
        let wide = wide && open && p.published;
        if wide {
            self.wide_seconds += 1;
        }
        let mut x = p.price as f64;
        for s in 0..dt.max(1) {
            let z = normal(&mut rng);
            if !p.published {
                seconds.push(None);
                continue;
            }
            if s > 0 && open {
                x *= (sigma * z - 0.5 * sigma * sigma).exp();
            }
            let price = if s == 0 { p.price } else { to_units(x / 1e6).max(1) };
            let conf = if s == 0 {
                p.conf
            } else if wide && (wide_from..wide_from + wide_len).contains(&s) {
                price / 50
            } else {
                price / 5_000
            };
            seconds.push(Some((price, conf)));
        }
        self.push_path(SecondPath { start: now, before, seconds });
    }

    /// An unwind warp to `now`: the last price, published every second for
    /// `dt` (no price moves, no outage).
    pub fn flat_path(&mut self, now: i64, dt: i64, price: u64) {
        let seconds = vec![Some((price, price / 5_000)); dt.max(1) as usize];
        self.push_path(SecondPath { start: now, before: now - 1, seconds });
    }

    /// The update Pythnet published at second `t`, if any.
    pub fn update_at(&self, t: i64) -> Option<PythUpdate> {
        let (pi, path) = self.paths.iter().enumerate().find(|(_, p)| (p.start..p.end()).contains(&t))?;
        let (price, conf) = path.seconds[(t - path.start) as usize]?;
        // The previous published second, in this path or the one before
        let i = (t - path.start) as usize;
        let prev = match path.seconds[..i].iter().rposition(|s| s.is_some()) {
            Some(j) => path.start + j as i64,
            None => match pi.checked_sub(1).map(|k| &self.paths[k]) {
                Some(q) if q.end() == path.start => q.last_published().unwrap_or(path.before),
                _ => path.before,
            },
        };
        Some(PythUpdate { price, conf, publish_time: t, prev_publish_time: prev })
    }

    /// The first update published at or after `t` and at or before `until`,
    /// within the paths kept: the one an order with target time `t` fills at
    /// when `until` is its publish deadline.
    pub fn first_update_at_or_after(&self, t: i64, until: i64) -> Option<PythUpdate> {
        let end = self.paths.last().map_or(t, |p| p.end());
        (t..end.min(until + 1)).find_map(|s| self.update_at(s))
    }

    /// The latest update at or before `t`: what a pusher holding a heartbeat
    /// would have pushed by then.
    pub fn latest_at_or_before(&self, t: i64) -> Option<PythUpdate> {
        let start = self.paths.first().map_or(t, |p| p.start);
        (start..=t).rev().find_map(|s| self.update_at(s))
    }

    /// Advance by `dt` seconds to `now`, `open` being the session state at `now`.
    pub fn step(&mut self, rng: &mut StdRng, now: i64, dt: i64, open: bool) -> Publication {
        // A jump or gap this tick: no outage or confidence spike on top
        let mut moved = false;
        if !open {
            // Pyth publishes the last traded price while CME is shut
            self.closed_secs += dt;
            self.was_open = false;
        } else {
            if !self.was_open {
                // Reopen: a weekend closure gaps by the weekend range, a daily break by its own
                let weekend = self.closed_secs > 6 * 3_600;
                let range = if weekend { Some(self.cfg.weekend_gap) } else { self.cfg.daily_gap };
                let drawn = match range {
                    Some((lo, hi)) => {
                        let g = rng.gen_range(lo..hi);
                        if rng.gen_bool(0.5) { g } else { -g }
                    }
                    None => normal(rng) * 0.0025,
                };
                // The draw is made either way, so the path after it does not depend on the override
                let gap = self.forced_gap.take().unwrap_or(drawn);
                self.price *= 1.0 + gap;
                moved = true;
                self.gaps.push((now, gap * 100.0));
                self.closed_secs = 0;
                self.was_open = true;
            } else {
                let years = dt as f64 / YEAR_SECS;
                let sigma = self.cfg.annual_vol;
                self.price *= ((-0.5 * sigma * sigma) * years + sigma * years.sqrt() * normal(rng)).exp();
                let p_jump = self.cfg.jumps_per_day * dt as f64 / 86_400.0;
                if rng.gen_bool(p_jump.min(1.0)) {
                    let j = rng.gen_range(0.02..0.05);
                    let j = if rng.gen_bool(0.5) { j } else { -j };
                    self.price *= 1.0 + j;
                    moved = true;
                    self.jumps.push((now, j * 100.0));
                }
            }
        }
        let price = to_units(self.price);
        // Normal confidence: 2 bps of the price
        let mut conf = price / 5_000;
        let mut published = true;
        if self.outage_ticks > 0 {
            self.outage_ticks -= 1;
            published = false;
        } else if !moved && rng.gen_bool(self.cfg.outage_per_tick) {
            self.outage_ticks = rng.gen_range(0..3);
            self.outages += 1;
            published = false;
        } else if !moved && rng.gen_bool(self.cfg.wide_conf_per_tick) {
            conf = price / 50; // 2%: over the 1% limit
            self.wide_conf += 1;
        }
        Publication { price, conf, published }
    }
}

impl Oracle {
    /// Move the price to `price` (6 dp) now, inside a session: the
    /// adversarial scenario's flash move. The caller publishes it.
    pub fn shock_to(&mut self, now: i64, price: u64) {
        let before = self.price;
        self.price = price as f64 / 1e6;
        self.shocks.push((now, (self.price / before - 1.0) * 100.0));
        // The tick's seconds from the shock on continue from the shocked price
        let mut rng = self.path_rng(u64::MAX, now);
        let sigma = self.cfg.annual_vol / YEAR_SECS.sqrt();
        if let Some(path) = self.paths.last_mut() {
            if (path.start..path.end()).contains(&now) {
                let mut x = price as f64;
                for i in (now - path.start) as usize..path.seconds.len() {
                    if i > (now - path.start) as usize {
                        x *= (sigma * normal(&mut rng) - 0.5 * sigma * sigma).exp();
                    }
                    let p = if i == (now - path.start) as usize { price } else { to_units(x / 1e6).max(1) };
                    path.seconds[i] = Some((p, p / 5_000));
                }
            }
        }
    }
}

pub fn to_units(dollars: f64) -> u64 {
    (dollars * 1e6).round() as u64
}

/// Standard normal (Box-Muller).
pub fn normal(rng: &mut StdRng) -> f64 {
    let u1: f64 = rng.gen_range(f64::EPSILON..1.0);
    let u2: f64 = rng.gen();
    (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Step `n` ticks of 300 s from a Wednesday noon on the CME schedule.
    fn run(seed: u64, n: u64, query: bool) -> (Vec<Publication>, Vec<SecondPath>, Vec<Option<PythUpdate>>) {
        let mut o = Oracle::new(OracleConfig { outage_per_tick: 0.05, ..OracleConfig::default() }, 75.0, seed);
        let mut rng = StdRng::seed_from_u64(seed ^ 0x6f72_6163_6c65);
        let (mut pubs, mut paths, mut got) = (Vec::new(), Vec::new(), Vec::new());
        let t0 = crate::support::WEDNESDAY;
        for tick in 1..=n {
            let now = t0 + tick as i64 * 300;
            let open = crate::schedule::is_open(now);
            let p = o.step(&mut rng, now, 300, open);
            o.build_path(tick, now, 300, &p, open);
            if query {
                // An agent committing an order and the keeper looking up its update
                for t in [now + 3, now + 7, now + 40] {
                    got.push(o.first_update_at_or_after(t, t + 30));
                }
            }
            pubs.push(p);
            paths.push(o.paths.last().unwrap().clone());
        }
        (pubs, paths, got)
    }

    /// The same seed gives the same tick prices and per-second updates
    /// whether or not orders look them up; in session every update's prev is
    /// the second before, and the first one after an outage carries the last
    /// publish before it.
    #[test]
    fn pythnet_path_is_agent_independent() {
        let (pa, sa, _) = run(7, 600, false);
        let (pb, sb, got) = run(7, 600, true);
        assert_eq!(pa.iter().map(|p| (p.price, p.conf, p.published)).collect::<Vec<_>>(), pb.iter().map(|p| (p.price, p.conf, p.published)).collect::<Vec<_>>());
        assert_eq!(sa, sb);
        assert!(got.iter().any(|u| u.is_some()) && got.iter().any(|u| u.is_none()));
        // Rebuild the lookups from the recorded paths alone
        let mut o = Oracle::new(OracleConfig::default(), 75.0, 7);
        let (mut outages, mut prevs) = (0, 0);
        for (i, path) in sb.iter().enumerate() {
            o.push_path(path.clone());
            if path.seconds.iter().all(|s| s.is_none()) {
                outages += 1;
                continue;
            }
            let first = o.update_at(path.start).unwrap();
            let last_before = if i == 0 { path.start - 1 } else { sb[..i].iter().rev().find_map(|p| p.last_published()).unwrap_or(path.before) };
            assert_eq!(first.prev_publish_time, last_before, "tick {}", i);
            if last_before < path.start - 1 {
                prevs += 1;
            }
            for t in path.start + 1..path.start + 300 {
                let u = o.update_at(t).unwrap();
                assert_eq!((u.publish_time, u.prev_publish_time), (t, t - 1));
            }
            // t* inside an outage-free tick: the update at t*, prev t* − 1
            let u = o.first_update_at_or_after(path.start + 3, path.start + 33).unwrap();
            assert_eq!((u.publish_time, u.prev_publish_time), (path.start + 3, path.start + 2));
            assert!(crate::model::order_window_ok(u.prev_publish_time, u.publish_time, path.start + 3, 30));
        }
        assert!(outages > 0 && prevs > 0, "outages {}, gaps carried in prev {}", outages, prevs);
        // Another seed differs
        assert_ne!(run(8, 50, false).1, run(7, 50, false).1);
    }

    /// A shock rewrites the seconds after it from the shocked price only.
    #[test]
    fn a_shock_continues_from_the_shocked_price() {
        let mut o = Oracle::new(OracleConfig::default(), 75.0, 1);
        let p = Publication { price: 75_000_000, conf: 15_000, published: true };
        o.build_path(1, 1_000, 300, &p, true);
        let before = o.update_at(1_009).unwrap();
        o.shock_to(1_010, 60_000_000);
        assert_eq!(o.update_at(1_009).unwrap(), before);
        let u = o.update_at(1_010).unwrap();
        assert_eq!((u.price, u.prev_publish_time), (60_000_000, 1_009));
        assert!((o.update_at(1_013).unwrap().price as i64 - 60_000_000).abs() < 60_000);
    }
}
