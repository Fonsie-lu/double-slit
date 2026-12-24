//! FX-lite (SPEC 3.6): distortion -> chorus -> delay -> reverb, fixed order,
//! bypass per module. Runs at the host sample rate, after the voice mix.

use super::common::{clamp01, db_to_gain, fast_pow, fast_sin01, lerp, soft_clip};
use super::params::{time_div_beats, LfoSync, ParamId, NUM_PARAMS};

/// Simple fractional-delay line.
#[derive(Clone, Debug, Default)]
pub struct DelayLine {
    buffer: Vec<f32>,
    write_pos: usize,
}

impl DelayLine {
    /// Allocates; call from `prepare`, never from the audio thread.
    pub fn prepare(&mut self, max_samples: usize) {
        self.buffer.clear();
        self.buffer.resize(max_samples.max(4), 0.0);
        self.write_pos = 0;
    }

    pub fn reset(&mut self) {
        self.buffer.fill(0.0);
        self.write_pos = 0;
    }

    // The reverb alone runs a dozen of these per sample, so the wrap is a
    // compare and a subtract rather than an integer division: the write pointer
    // only ever advances by one, and `pos` below is bounded by 2 * size.
    #[inline(always)]
    pub fn write(&mut self, x: f32) {
        if self.buffer.is_empty() {
            return;
        }
        self.buffer[self.write_pos] = x;
        self.write_pos += 1;
        if self.write_pos >= self.buffer.len() {
            self.write_pos = 0;
        }
    }

    #[inline(always)]
    pub fn read(&self, delay_samples: f32) -> f32 {
        let size = self.buffer.len();
        if size < 4 {
            return 0.0;
        }
        let d = delay_samples.clamp(1.0, size as f32 - 2.0);
        let whole = d as usize;
        self.tap(whole, d - whole as f32)
    }

    /// Reads `whole + frac` samples back. The two parts stay separate because
    /// a position in a line of several seconds leaves an `f32` only a few
    /// bits of fraction. `whole` must be from 1 to the length minus 2.
    #[inline(always)]
    fn tap(&self, whole: usize, frac: f32) -> f32 {
        let size = self.buffer.len();
        let mut newer = self.write_pos + size - whole;
        if newer >= size {
            newer -= size;
        }
        let older = if newer == 0 { size - 1 } else { newer - 1 };
        lerp(self.buffer[newer], self.buffer[older], frac)
    }
}

/// Freeverb-style comb with damping.
#[derive(Clone, Debug)]
pub struct DampedComb {
    line: DelayLine,
    length: usize,
    store: f32,
}

impl Default for DampedComb {
    fn default() -> Self {
        Self { line: DelayLine::default(), length: 1, store: 0.0 }
    }
}

impl DampedComb {
    pub fn prepare(&mut self, samples: usize) {
        self.length = samples.max(1);
        self.line.prepare(self.length + 4);
    }

    pub fn reset(&mut self) {
        self.line.reset();
        self.store = 0.0;
    }

    #[inline(always)]
    pub fn process(&mut self, x: f32, feedback: f32, damp: f32) -> f32 {
        let out = self.line.tap(self.length, 0.0);
        self.store = out * (1.0 - damp) + self.store * damp;
        self.line.write(x + self.store * feedback);
        out
    }
}

#[derive(Clone, Debug)]
pub struct Allpass {
    line: DelayLine,
    length: usize,
}

impl Default for Allpass {
    fn default() -> Self {
        Self { line: DelayLine::default(), length: 1 }
    }
}

impl Allpass {
    pub fn prepare(&mut self, samples: usize) {
        self.length = samples.max(1);
        self.line.prepare(self.length + 4);
    }

    pub fn reset(&mut self) {
        self.line.reset();
    }

    #[inline(always)]
    pub fn process(&mut self, x: f32, gain: f32) -> f32 {
        let delayed = self.line.tap(self.length, 0.0);
        let out = -x + delayed;
        self.line.write(x + delayed * gain);
        out
    }
}

/// Mutually prime comb / allpass lengths (Freeverb heritage), scaled by sample rate.
const COMB_BASE: [usize; 4] = [1557, 1617, 1491, 1422];
const ALLPASS_BASE: [usize; 2] = [556, 441];
/// A synced 1/1 fits down to 40 bpm; anything longer is halved until it does.
const MAX_DELAY_SECONDS: f32 = 6.0;
const MAX_CHORUS_MS: f32 = 30.0;
/// Time constants of the parameter smoothing. Delay times get longer: the read
/// position moves like a tape head, and 5 ms would squeal.
const SMOOTH_SECONDS: f32 = 0.005;
const TIME_SMOOTH_SECONDS: f32 = 0.06;
/// Rate at which the tone and damping coefficients are quoted.
const TONE_RATE: f32 = 48_000.0;

/// One-pole step for a time constant.
fn smoothing_step(sample_rate: f32, seconds: f32) -> f32 {
    1.0 - (-1.0 / (sample_rate * seconds)).exp()
}

/// A value that follows its target sample by sample. Parameters arrive once
/// per 32-sample chunk; stepping there is audible as zipper noise.
#[derive(Clone, Copy, Debug, Default)]
struct Smoothed {
    now: f32,
    target: f32,
}

impl Smoothed {
    #[inline(always)]
    fn next(&mut self, step: f32) -> f32 {
        self.now += step * (self.target - self.now);
        self.now
    }

    fn snap(&mut self) {
        self.now = self.target;
    }
}

/// Power switch and mix of one module. Switching fades the mix, so it does
/// not click, and the module keeps running until it has faded out.
#[derive(Clone, Copy, Debug, Default)]
struct Power {
    on: bool,
    running: bool,
    mix: Smoothed,
}

impl Power {
    /// Returns true when the module starts from a standstill: it then has to
    /// drop what its delay lines still hold from the last time.
    fn set(&mut self, on: bool, mix: f32) -> bool {
        let starts = on && !self.running;
        self.on = on;
        self.running |= on;
        self.mix.target = if on { mix } else { 0.0 };
        starts
    }

    /// Jumps to the end of the fade.
    fn snap(&mut self) {
        self.mix.snap();
        self.running = self.on;
    }

    /// Called after each block: stops a module that has faded out.
    fn settle(&mut self) {
        if !self.on && self.mix.now < 1.0e-4 {
            self.snap();
        }
    }
}

/// Keeps the output below full scale. A chord easily adds up to more, and the
/// converter would clip every cycle of it. Quieter signals pass unchanged.
///
/// It works without look-ahead, and so without latency: the gain drops at once
/// with the first peak that is too high, holds for longer than the lowest note
/// needs from one peak to the next, and then recovers slowly.
#[derive(Clone, Debug)]
pub struct Limiter {
    gain: f32,
    hold: u32,
    hold_samples: u32,
    release_step: f32,
}

impl Default for Limiter {
    fn default() -> Self {
        Self { gain: 1.0, hold: 0, hold_samples: 1, release_step: 0.0 }
    }
}

impl Limiter {
    /// About -0.2 dBFS.
    pub const CEILING: f32 = 0.98;
    const HOLD_SECONDS: f32 = 0.04;
    const RELEASE_SECONDS: f32 = 0.2;

    pub fn prepare(&mut self, sample_rate: f64) {
        self.hold_samples = (sample_rate as f32 * Self::HOLD_SECONDS) as u32;
        self.release_step = smoothing_step(sample_rate as f32, Self::RELEASE_SECONDS);
        self.reset();
    }

    pub fn reset(&mut self) {
        self.gain = 1.0;
        self.hold = 0;
    }

    /// Both channels get the same gain, so the stereo image stays put.
    #[inline(always)]
    pub fn process(&mut self, left: &mut f32, right: &mut f32) {
        let peak = left.abs().max(right.abs());
        if self.gain >= 1.0 && peak <= Self::CEILING {
            return;
        }
        let needed = if peak > Self::CEILING { Self::CEILING / peak } else { 1.0 };
        if needed <= self.gain {
            self.gain = needed;
            self.hold = self.hold_samples;
        } else if self.hold > 0 {
            self.hold -= 1;
        } else {
            self.gain += self.release_step * (1.0 - self.gain);
            if self.gain > 0.9999 {
                self.gain = 1.0;
            }
            self.gain = self.gain.min(needed);
        }
        *left *= self.gain;
        *right *= self.gain;
    }
}

#[derive(Clone, Debug, Default)]
pub struct FxChain {
    sr: f32,
    smooth_step: f32,
    time_step: f64,
    /// False until the first parameters arrive: those apply at once.
    primed: bool,

    // Distortion
    dist: Power,
    dist_gain: Smoothed,
    dist_makeup: Smoothed,
    dist_lp_coeff: Smoothed,
    dist_lp: [f32; 2],

    // Chorus
    chorus: Power,
    chorus_inc: f32,
    chorus_depth: Smoothed,
    chorus_phase: f32,
    chorus_lines: [DelayLine; 2],

    // Delay
    delay: Power,
    ping_pong: bool,
    /// Read position in samples and where it is heading.
    delay_pos: f64,
    delay_target: f64,
    /// Samples written since the delay was last started. Reading further back
    /// gives silence, which spares the audio thread from clearing megabytes.
    delay_filled: usize,
    delay_feedback: Smoothed,
    delay_lp_coeff: Smoothed,
    delay_lp: [f32; 2],
    delay_lines: [DelayLine; 2],

    // Reverb
    rev: Power,
    rev_size: f32,
    rev_feedback: Smoothed,
    rev_damp: Smoothed,
    rev_pre_delay: Smoothed,
    combs: [[DampedComb; 4]; 2],
    allpasses: [[Allpass; 2]; 2],
    pre_delays: [DelayLine; 2],
}

impl FxChain {
    /// Allocates every delay line for `sample_rate`. Not for the audio thread.
    pub fn prepare(&mut self, sample_rate: f64) {
        self.sr = sample_rate as f32;
        let sr = self.sr;
        self.smooth_step = smoothing_step(sr, SMOOTH_SECONDS);
        self.time_step = smoothing_step(sr, TIME_SMOOTH_SECONDS) as f64;
        let scale = sr / 44_100.0;

        for ch in 0..2 {
            self.chorus_lines[ch].prepare((sr * MAX_CHORUS_MS * 0.001) as usize + 8);
            self.delay_lines[ch].prepare((sr * MAX_DELAY_SECONDS) as usize + 8);
            self.pre_delays[ch].prepare((sr * 0.25) as usize + 8);
            for (i, comb) in self.combs[ch].iter_mut().enumerate() {
                comb.prepare(((COMB_BASE[i] + ch * 23) as f32 * scale) as usize);
            }
            for (i, ap) in self.allpasses[ch].iter_mut().enumerate() {
                ap.prepare(((ALLPASS_BASE[i] + ch * 17) as f32 * scale) as usize);
            }
        }
        self.reset();
    }

    pub fn reset(&mut self) {
        self.primed = false;
        self.dist_lp = [0.0; 2];
        self.clear_chorus();
        self.clear_delay();
        for line in &mut self.delay_lines {
            line.reset();
        }
        self.clear_reverb();
    }

    fn clear_chorus(&mut self) {
        self.chorus_phase = 0.0;
        for line in &mut self.chorus_lines {
            line.reset();
        }
    }

    fn clear_delay(&mut self) {
        self.delay_filled = 0;
        self.delay_lp = [0.0; 2];
    }

    fn clear_reverb(&mut self) {
        for line in &mut self.pre_delays {
            line.reset();
        }
        for comb in self.combs.iter_mut().flatten() {
            comb.reset();
        }
        for allpass in self.allpasses.iter_mut().flatten() {
            allpass.reset();
        }
    }

    /// A one-pole's memory per sample at [`TONE_RATE`], converted so the
    /// filter keeps its frequency at the actual rate.
    fn pole_at_rate(&self, pole: f32) -> f32 {
        if self.sr == TONE_RATE {
            pole
        } else {
            fast_pow(pole, TONE_RATE / self.sr)
        }
    }

    /// Parameter values in natural units. `mod_by_param` carries the matrix
    /// offsets for the FX macros, indexed by [`ParamId`] like `params`.
    pub fn set_params(&mut self, params: &[f32; NUM_PARAMS], mod_by_param: Option<&[f32; NUM_PARAMS]>, tempo_bpm: f32) {
        let value = |id: ParamId| {
            let d = id.desc();
            let v = params[id.index()] + mod_by_param.map_or(0.0, |m| m[id.index()]);
            v.clamp(d.min, d.max)
        };
        let on = |id: ParamId| params[id.index()] > 0.5;

        if self.dist.set(on(ParamId::FxDistOn), value(ParamId::FxDistMix)) {
            self.dist_lp = [0.0; 2];
        }
        let drive = value(ParamId::FxDistDrive);
        self.dist_gain.target = db_to_gain(drive * 30.0);
        self.dist_makeup.target = 1.0 / (1.0 + drive * 1.5);
        // Tone: 0 = dark, 1 = bright, implemented as a one-pole tilt.
        let tone = clamp01(0.03 + 0.9 * value(ParamId::FxDistTone));
        self.dist_lp_coeff.target = 1.0 - self.pole_at_rate(1.0 - tone);

        if self.chorus.set(on(ParamId::FxChorusOn), value(ParamId::FxChorusMix)) {
            self.clear_chorus();
        }
        self.chorus_inc = value(ParamId::FxChorusRate) / self.sr;
        self.chorus_depth.target = value(ParamId::FxChorusDepth);

        let delay_starts = self.delay.set(on(ParamId::FxDelayOn), value(ParamId::FxDelayMix));
        self.ping_pong = on(ParamId::FxDelayPingPong);
        self.delay_feedback.target = value(ParamId::FxDelayFeedback);
        let tone = clamp01(0.05 + 0.9 * value(ParamId::FxDelayTone));
        self.delay_lp_coeff.target = 1.0 - self.pole_at_rate(1.0 - tone);
        let mut delay_ms = value(ParamId::FxDelayTimeMs);
        if params[ParamId::FxDelaySyncMode.index()].round() as i32 == LfoSync::Tempo as i32 {
            let beats = time_div_beats(params[ParamId::FxDelaySyncDiv.index()].round().max(0.0) as usize);
            delay_ms = 60_000.0 / tempo_bpm.max(10.0) * beats;
            // Half of a synced time is still on the grid.
            while delay_ms > MAX_DELAY_SECONDS * 1000.0 {
                delay_ms *= 0.5;
            }
            // Matrix modulation of delay time still applies, in ms.
            if let Some(m) = mod_by_param {
                delay_ms += m[ParamId::FxDelayTimeMs.index()];
            }
        }
        self.delay_target = (delay_ms as f64 * 0.001 * self.sr as f64).clamp(2.0, (MAX_DELAY_SECONDS * self.sr) as f64);
        if delay_starts {
            self.clear_delay();
            self.delay_pos = self.delay_target;
        }

        if self.rev.set(on(ParamId::FxRevOn), value(ParamId::FxRevMix)) {
            self.clear_reverb();
        }
        self.rev_size = value(ParamId::FxRevSize);
        self.rev_feedback.target = 0.7 + 0.28 * self.rev_size;
        self.rev_damp.target = self.pole_at_rate(clamp01(value(ParamId::FxRevDamp)) * 0.4);
        self.rev_pre_delay.target = (value(ParamId::FxRevPreDelay) * 0.001 * self.sr).clamp(1.0, 0.24 * self.sr);

        if !self.primed {
            self.primed = true;
            for power in [&mut self.dist, &mut self.chorus, &mut self.delay, &mut self.rev] {
                power.snap();
            }
            for v in [
                &mut self.dist_gain,
                &mut self.dist_makeup,
                &mut self.dist_lp_coeff,
                &mut self.chorus_depth,
                &mut self.delay_feedback,
                &mut self.delay_lp_coeff,
                &mut self.rev_feedback,
                &mut self.rev_damp,
                &mut self.rev_pre_delay,
            ] {
                v.snap();
            }
            self.delay_pos = self.delay_target;
        }
    }

    /// Processes the stereo buffers in place. Allocation-free.
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        if self.dist.running {
            self.process_distortion(left, right);
            self.dist.settle();
        }
        if self.chorus.running {
            self.process_chorus(left, right);
            self.chorus.settle();
        }
        if self.delay.running {
            self.process_delay(left, right);
            self.delay.settle();
        }
        if self.rev.running {
            self.process_reverb(left, right);
            self.rev.settle();
        }
    }

    fn process_distortion(&mut self, left: &mut [f32], right: &mut [f32]) {
        let step = self.smooth_step;
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            let gain = self.dist_gain.next(step);
            let makeup = self.dist_makeup.next(step);
            let coeff = self.dist_lp_coeff.next(step);
            let mix = self.dist.mix.next(step);
            self.dist_lp[0] += coeff * (soft_clip(*l * gain) * makeup - self.dist_lp[0]);
            self.dist_lp[1] += coeff * (soft_clip(*r * gain) * makeup - self.dist_lp[1]);
            *l = lerp(*l, self.dist_lp[0], mix);
            *r = lerp(*r, self.dist_lp[1], mix);
        }
    }

    fn process_chorus(&mut self, left: &mut [f32], right: &mut [f32]) {
        const BASE_MS: f32 = 12.0;
        const DEPTH_MS: f32 = 8.0;
        let step = self.smooth_step;
        let samples_per_ms = 0.001 * self.sr;
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            self.chorus_phase += self.chorus_inc;
            if self.chorus_phase >= 1.0 {
                self.chorus_phase -= 1.0;
            }
            let depth_ms = self.chorus_depth.next(step) * DEPTH_MS;
            let mix = self.chorus.mix.next(step);
            let d1 = (BASE_MS + depth_ms * fast_sin01(self.chorus_phase)) * samples_per_ms;
            let d2 = (BASE_MS + depth_ms * fast_sin01(self.chorus_phase + 0.25)) * samples_per_ms;
            let wet_l = self.chorus_lines[0].read(d1);
            let wet_r = self.chorus_lines[1].read(d2);
            self.chorus_lines[0].write(*l);
            self.chorus_lines[1].write(*r);
            *l = lerp(*l, 0.5 * (*l + wet_l), mix);
            *r = lerp(*r, 0.5 * (*r + wet_r), mix);
        }
    }

    fn process_delay(&mut self, left: &mut [f32], right: &mut [f32]) {
        let step = self.smooth_step;
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            let distance = self.delay_target - self.delay_pos;
            if distance.abs() < 1.0e-3 {
                self.delay_pos = self.delay_target;
            } else {
                self.delay_pos += self.time_step * distance;
            }
            let whole = self.delay_pos as usize;
            let (wet_l, wet_r) = if whole <= self.delay_filled {
                // The first sample written has no older neighbour to blend with.
                let frac = if whole == self.delay_filled { 0.0 } else { (self.delay_pos - whole as f64) as f32 };
                (self.delay_lines[0].tap(whole, frac), self.delay_lines[1].tap(whole, frac))
            } else {
                (0.0, 0.0)
            };

            let coeff = self.delay_lp_coeff.next(step);
            let feedback = self.delay_feedback.next(step);
            let mix = self.delay.mix.next(step);
            self.delay_lp[0] += coeff * (wet_l - self.delay_lp[0]);
            self.delay_lp[1] += coeff * (wet_r - self.delay_lp[1]);
            let (back_l, back_r) =
                if self.ping_pong { (self.delay_lp[1], self.delay_lp[0]) } else { (self.delay_lp[0], self.delay_lp[1]) };
            self.delay_lines[0].write(*l + back_l * feedback);
            self.delay_lines[1].write(*r + back_r * feedback);
            self.delay_filled += 1;
            *l = lerp(*l, wet_l, mix);
            *r = lerp(*r, wet_r, mix);
        }
        // Only ever compared with a delay time: no need to count on for hours.
        self.delay_filled = self.delay_filled.min(self.delay_lines[0].buffer.len());
    }

    fn process_reverb(&mut self, left: &mut [f32], right: &mut [f32]) {
        let step = self.smooth_step;
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            let feedback = self.rev_feedback.next(step);
            let damp = self.rev_damp.next(step);
            let pre_delay = self.rev_pre_delay.next(step);
            let mix = self.rev.mix.next(step);
            for (ch, x) in [l, r].into_iter().enumerate() {
                self.pre_delays[ch].write(*x);
                let input = self.pre_delays[ch].read(pre_delay) * 0.4;
                let mut wet = 0.0;
                for comb in &mut self.combs[ch] {
                    wet += comb.process(input, feedback, damp);
                }
                for allpass in &mut self.allpasses[ch] {
                    wet = allpass.process(wet, 0.5);
                }
                *x = lerp(*x, wet * 0.3, mix);
            }
        }
    }

    /// Reported to the host as the plugin tail.
    pub fn tail_seconds(&self) -> f32 {
        let mut tail: f32 = 0.0;
        if self.delay.on {
            let feedback = self.delay_feedback.target;
            let repeats = if feedback >= 0.99 { 40.0 } else { (4.0 / (1.0 - feedback).max(0.01)).min(40.0) };
            tail = tail.max(self.delay_target as f32 / self.sr * repeats);
        }
        if self.rev.on {
            tail = tail.max(1.0 + self.rev_size * 6.0);
        }
        tail
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::common::Rng;
    use crate::dsp::params::defaults;

    fn chain(params: &[f32; NUM_PARAMS]) -> FxChain {
        let mut fx = FxChain::default();
        fx.prepare(48_000.0);
        fx.set_params(params, None, 120.0);
        fx
    }

    #[test]
    fn all_modules_bypassed_pass_audio_unchanged() {
        let params = defaults();
        let mut fx = chain(&params);
        let mut rng = Rng::new(3);
        let input: Vec<f32> = (0..512).map(|_| rng.next_bipolar()).collect();
        let (mut l, mut r) = (input.clone(), input.clone());
        fx.process(&mut l, &mut r);
        assert_eq!(l, input);
        assert_eq!(r, input);
        assert_eq!(fx.tail_seconds(), 0.0);
    }

    #[test]
    fn tail_reflects_fx_settings() {
        let mut params = defaults();
        let dry = chain(&params).tail_seconds();
        params[ParamId::FxRevOn.index()] = 1.0;
        params[ParamId::FxRevSize.index()] = 1.0;
        let reverb = chain(&params).tail_seconds();
        assert!(reverb > dry);
        params[ParamId::FxDelayOn.index()] = 1.0;
        params[ParamId::FxDelayFeedback.index()] = 0.95;
        assert!(chain(&params).tail_seconds() >= reverb);
    }

    #[test]
    fn tempo_synced_delay_repeats_after_one_division() {
        let mut params = defaults();
        params[ParamId::FxDelayOn.index()] = 1.0;
        params[ParamId::FxDelaySyncMode.index()] = 1.0;
        // 1/4 at 120 bpm = 500 ms = 24000 samples.
        params[ParamId::FxDelaySyncDiv.index()] = 2.0;
        params[ParamId::FxDelayMix.index()] = 1.0;
        params[ParamId::FxDelayFeedback.index()] = 0.0;
        let mut fx = chain(&params);
        let mut l = vec![0.0; 30_000];
        let mut r = vec![0.0; 30_000];
        l[0] = 1.0;
        r[0] = 1.0;
        fx.process(&mut l, &mut r);
        let peak = l.iter().enumerate().max_by(|a, b| a.1.abs().total_cmp(&b.1.abs())).unwrap().0;
        assert!((peak as i32 - 24_000).abs() <= 1, "echo at {peak}");
    }

    #[test]
    fn every_module_stays_finite_and_bounded() {
        let mut params = defaults();
        for id in [ParamId::FxDistOn, ParamId::FxChorusOn, ParamId::FxDelayOn, ParamId::FxRevOn, ParamId::FxDelayPingPong] {
            params[id.index()] = 1.0;
        }
        params[ParamId::FxDelayFeedback.index()] = 0.95;
        params[ParamId::FxRevSize.index()] = 1.0;
        params[ParamId::FxDistDrive.index()] = 1.0;
        let mut fx = chain(&params);
        let mut rng = Rng::new(11);
        let mut peak = 0.0_f32;
        for _ in 0..40 {
            let mut l: Vec<f32> = (0..1200).map(|_| rng.next_bipolar()).collect();
            let mut r = l.clone();
            fx.process(&mut l, &mut r);
            for v in l.iter().chain(r.iter()) {
                assert!(v.is_finite());
                peak = peak.max(v.abs());
            }
        }
        assert!(peak < 20.0, "peak {peak}");
    }

    #[test]
    fn matrix_offsets_apply_and_clamp() {
        let mut params = defaults();
        params[ParamId::FxDistOn.index()] = 1.0;
        params[ParamId::FxDistMix.index()] = 0.0;
        let mut offsets = [0.0; NUM_PARAMS];
        // +5 would leave the 0..1 range; it clamps to fully wet.
        offsets[ParamId::FxDistMix.index()] = 5.0;
        let mut fx = FxChain::default();
        fx.prepare(48_000.0);
        fx.set_params(&params, Some(&offsets), 120.0);
        let (mut l, mut r) = (vec![0.5; 64], vec![0.5; 64]);
        fx.process(&mut l, &mut r);
        assert!((l[63] - 0.5).abs() > 1.0e-3, "distortion stayed dry");
    }

    fn with(set: &[(ParamId, f32)]) -> [f32; NUM_PARAMS] {
        let mut params = defaults();
        for &(id, v) in set {
            params[id.index()] = v;
        }
        params
    }

    fn peak(x: &[f32]) -> f32 {
        x.iter().fold(0.0, |m, v| m.max(v.abs()))
    }

    /// Switching a module back on must not replay what its delay lines held
    /// when it was switched off.
    #[test]
    fn a_module_switched_back_on_starts_silent() {
        for on in [ParamId::FxChorusOn, ParamId::FxDelayOn, ParamId::FxRevOn] {
            let enabled = with(&[(on, 1.0), (ParamId::FxDelayTimeMs, 300.0), (ParamId::FxDelaySyncMode, 0.0)]);
            let mut fx = chain(&enabled);
            let (mut l, mut r) = (vec![0.5; 9600], vec![0.5; 9600]);
            fx.process(&mut l, &mut r);
            fx.set_params(&defaults(), None, 120.0);
            let (mut l, mut r) = (vec![0.0; 9600], vec![0.0; 9600]);
            fx.process(&mut l, &mut r);
            fx.set_params(&enabled, None, 120.0);
            let (mut l, mut r) = (vec![0.0; 48_000], vec![0.0; 48_000]);
            fx.process(&mut l, &mut r);
            assert!(peak(&l) < 1.0e-4, "{on:?} replayed {}", peak(&l));
        }
    }

    /// Moving the delay time glides the read position. Jumping there cut
    /// the echo mid-wave, a click for every step of a modulated time.
    #[test]
    fn changing_the_delay_time_does_not_click() {
        let at = |ms: f32| {
            with(&[
                (ParamId::FxDelayOn, 1.0), (ParamId::FxDelaySyncMode, 0.0), (ParamId::FxDelayTimeMs, ms),
                (ParamId::FxDelayMix, 1.0), (ParamId::FxDelayFeedback, 0.0),
            ])
        };
        let mut fx = chain(&at(200.0));
        let mut jump = 0.0_f32;
        let mut last = 0.0;
        for block in 0..400 {
            fx.set_params(&at(if block < 200 { 200.0 } else { 203.1 }), None, 120.0);
            let mut l: Vec<f32> = (0..128).map(|i| (std::f32::consts::TAU * 110.0 * (block * 128 + i) as f32 / 48_000.0).sin()).collect();
            let mut r = l.clone();
            fx.process(&mut l, &mut r);
            for v in l {
                if block > 150 {
                    jump = jump.max((v - last).abs());
                }
                last = v;
            }
        }
        // A 110 Hz sine moves by 0.0144 per sample.
        assert!(jump < 0.03, "{jump}");
    }

    /// Long synced times stay on the grid at slow tempos; a delay line of
    /// 2.1 s cut a whole note short below 114 bpm.
    #[test]
    fn a_whole_note_delay_keeps_time_at_slow_tempos() {
        let params = with(&[
            (ParamId::FxDelayOn, 1.0), (ParamId::FxDelaySyncMode, 1.0), (ParamId::FxDelaySyncDiv, 0.0),
            (ParamId::FxDelayMix, 1.0), (ParamId::FxDelayFeedback, 0.0),
        ]);
        let mut fx = FxChain::default();
        fx.prepare(48_000.0);
        // 1/1 at 80 bpm = 3 s.
        fx.set_params(&params, None, 80.0);
        let (mut l, mut r) = (vec![0.0; 150_000], vec![0.0; 150_000]);
        l[0] = 1.0;
        fx.process(&mut l, &mut r);
        let echo = l.iter().enumerate().max_by(|a, b| a.1.abs().total_cmp(&b.1.abs())).unwrap().0;
        assert!((echo as i32 - 144_000).abs() <= 1, "echo at {echo}");
    }

    /// The tone controls are filters in Hz, not per sample: the same setting
    /// passes the same amount of a 4 kHz tone at any host rate.
    #[test]
    fn tone_does_not_depend_on_the_sample_rate() {
        let level = |sr: f64| {
            let params = with(&[(ParamId::FxDistOn, 1.0), (ParamId::FxDistDrive, 0.0), (ParamId::FxDistTone, 0.1)]);
            let mut fx = FxChain::default();
            fx.prepare(sr);
            fx.set_params(&params, None, 120.0);
            let mut l: Vec<f32> = (0..9600).map(|i| 0.1 * (std::f64::consts::TAU * 4000.0 * i as f64 / sr).sin() as f32).collect();
            let mut r = l.clone();
            fx.process(&mut l, &mut r);
            peak(&l[4800..])
        };
        let (a, b) = (level(48_000.0), level(192_000.0));
        assert!((b / a - 1.0).abs() < 0.15, "48 kHz {a}, 192 kHz {b}");
    }

    /// Runs a sine of the given level through a limiter.
    fn limited(level: f32, seconds: f32) -> (Vec<f32>, Vec<f32>) {
        let mut limiter = Limiter::default();
        limiter.prepare(48_000.0);
        let input: Vec<f32> =
            (0..(48_000.0 * seconds) as usize).map(|i| level * (std::f32::consts::TAU * 110.0 * i as f32 / 48_000.0).sin()).collect();
        let output = input.iter().map(|&x| {
            let (mut l, mut r) = (x, 0.5 * x);
            limiter.process(&mut l, &mut r);
            assert_eq!(r, 0.5 * l);
            l
        });
        let output = output.collect();
        (input, output)
    }

    #[test]
    fn the_limiter_leaves_quiet_signals_alone() {
        let (input, output) = limited(Limiter::CEILING, 0.2);
        assert_eq!(input, output);
    }

    /// Loud signals are turned down, not clipped: after the first cycle the
    /// output is the input times a constant.
    #[test]
    fn the_limiter_turns_loud_signals_down_without_clipping() {
        let (input, output) = limited(3.0, 0.5);
        assert!(peak(&output) <= Limiter::CEILING + 1.0e-6);
        let gain = Limiter::CEILING / 3.0;
        for (i, (x, y)) in input.iter().zip(&output).enumerate().skip(500) {
            assert!((x * gain - y).abs() < 0.01, "sample {i}: {y} instead of {}", x * gain);
        }
    }
}
