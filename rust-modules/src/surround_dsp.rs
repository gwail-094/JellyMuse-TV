//! The Spatialization and Clear dialogue effects, run inside the television's converter. Pure and
//! std-only.
//!
//! Channels are planar f32 in AC-3 5.1 order: FL FR FC LFE SL SR.

fn db(v: f32) -> f32 {
    10f32.powf(v / 20.0)
}

struct Delay {
    buf: Vec<f32>,
    at: usize,
}

impl Delay {
    fn new(rate: i32, ms: f32) -> Self {
        Self { buf: vec![0.0; ((rate as f32 * ms / 1000.0) as usize).max(1)], at: 0 }
    }
    fn push(&mut self, x: f32) -> f32 {
        let y = self.buf[self.at];
        self.buf[self.at] = x;
        self.at = (self.at + 1) % self.buf.len();
        y
    }
}

/// Second-order peaking equaliser: lifts a band around `hz` by `gain_db`.
struct Peak {
    b: [f32; 3],
    a: [f32; 2],
    z: [f32; 2],
}

impl Peak {
    fn new(rate: i32, hz: f32, q: f32, gain_db: f32) -> Self {
        let w = 2.0 * std::f32::consts::PI * hz / rate as f32;
        let (s, c) = w.sin_cos();
        let (alpha, amp) = (s / (2.0 * q), 10f32.powf(gain_db / 40.0));
        let a0 = 1.0 + alpha / amp;
        Self {
            b: [(1.0 + alpha * amp) / a0, -2.0 * c / a0, (1.0 - alpha * amp) / a0],
            a: [-2.0 * c / a0, (1.0 - alpha / amp) / a0],
            z: [0.0; 2],
        }
    }
    fn push(&mut self, x: f32) -> f32 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// Leaves everything below -1 dBFS alone and rounds off what would otherwise clip.
fn limit(x: f32) -> f32 {
    const KNEE: f32 = 0.89;
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh()).copysign(x)
    }
}

pub struct Surround {
    spatial: bool,
    dialogue: bool,
    rate: i32,
    amb: [Delay; 2],
    bleed: [Delay; 2],
    presence: Peak,
}

impl Surround {
    pub fn new(spatial: bool, rate: i32, dialogue: bool) -> Self {
        Self {
            spatial,
            dialogue,
            rate,
            amb: [Delay::new(rate, 15.0), Delay::new(rate, 21.0)],
            bleed: [Delay::new(rate, 12.0), Delay::new(rate, 12.0)],
            presence: Peak::new(rate, 2500.0, 0.7, 4.0),
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.spatial, self.rate, self.dialogue);
    }

    /// Process 5.1 in place. Anything that is not six channels passes untouched.
    pub fn process(&mut self, ch: &mut [Vec<f32>]) {
        if !(self.spatial || self.dialogue) || ch.len() != 6 {
            return;
        }
        // Keeps the result about as loud as the untouched track.
        let trim = if self.spatial { db(-0.36) } else { db(-0.5) };
        for i in 0..ch[0].len() {
            let mut s = [ch[0][i], ch[1][i], ch[2][i], ch[3][i], ch[4][i], ch[5][i]];
            // What differs between the front pair is mostly room and effects: send some of it,
            // delayed and in opposite polarity, to the rears, with a little of each front behind it.
            if self.spatial {
                let side = (s[0] - s[1]) * 0.5;
                let (l, r) = (self.amb[0].push(side), self.amb[1].push(side));
                let (fl, fr) = (self.bleed[0].push(s[0]), self.bleed[1].push(s[1]));
                s[4] = s[4] * db(1.5) + 0.35 * l + 0.125 * fl;
                s[5] = s[5] * db(1.5) - 0.35 * r + 0.125 * fr;
            }
            // The centre up, mostly where speech is understood, and everything else slightly down.
            if self.dialogue {
                for (n, v) in s.iter_mut().enumerate() {
                    *v = if n == 2 { self.presence.push(*v) * db(2.5) } else { *v * db(-2.0) };
                }
            }
            for (n, v) in s.iter().enumerate() {
                ch[n][i] = limit(v * trim);
            }
        }
    }
}
