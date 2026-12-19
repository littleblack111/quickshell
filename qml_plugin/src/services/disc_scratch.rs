use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    f64::consts::PI,
    io::Cursor,
    mem,
    rc::Rc,
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use pipewire as pw;
use pw::{
    context::ContextRc,
    core::CoreRc,
    main_loop::MainLoopRc,
    node::{Node, NodeListener},
    properties::properties,
    spa::{
        self,
        param::{
            ParamType,
            audio::{AudioFormat, AudioInfoRaw},
        },
        pod::{
            Object, Pod, Property, Value, deserialize::PodDeserializer, serialize::PodSerializer,
        },
        utils::{Direction, SpaTypes},
    },
    stream::{StreamFlags, StreamListener, StreamRc},
    types::ObjectType,
};

const SAMPLE_RATE: usize = 48_000;
const CHANNELS: usize = 2;
const FRAME_BYTES: usize = CHANNELS * mem::size_of::<f32>();
const RING_FRAMES: usize = SAMPLE_RATE * 2;
const MIN_VALID_FRAMES: usize = SAMPLE_RATE / 10; // 100ms
const SILENCE_CHECK_FRAMES: usize = SAMPLE_RATE / 4; // 250ms
const WRAP_XFADE_FRAMES: usize = 512;
const WATCHDOG_TIMEOUT_MS: u64 = 1_500;
const INITIAL_PROPS_SEQ: i32 = 1;

const SCRATCH_PLAYBACK_NODE: &str = "quickshell-disc-scratch";
const SCRATCH_CAPTURE_NODE: &str = "quickshell-disc-scratch-capture";
const SCRATCH_APP_NAME: &str = "Quickshell Disc Scratch";

#[cfg(test)]
mod test_diag {
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

    pub static CAPTURED_FRAMES: AtomicU64 = AtomicU64::new(0);
    pub static SCRATCH_TRIGGERED: AtomicBool = AtomicBool::new(false);
    pub static RENDERED_FRAMES: AtomicU64 = AtomicU64::new(0);
    pub static RENDERED_PEAK_BITS: AtomicU32 = AtomicU32::new(0);
    pub static SCRATCH_FINISHED: AtomicBool = AtomicBool::new(false);
    pub static LAST_MUTE_RESTORED: AtomicBool = AtomicBool::new(false);

    pub fn reset() {
        CAPTURED_FRAMES.store(
            0,
            Ordering::SeqCst,
        );
        SCRATCH_TRIGGERED.store(
            false,
            Ordering::SeqCst,
        );
        RENDERED_FRAMES.store(
            0,
            Ordering::SeqCst,
        );
        RENDERED_PEAK_BITS.store(
            0,
            Ordering::SeqCst,
        );
        SCRATCH_FINISHED.store(
            false,
            Ordering::SeqCst,
        );
        LAST_MUTE_RESTORED.store(
            false,
            Ordering::SeqCst,
        );
    }

    pub fn record_peak(peak: f32) {
        let mut cur = RENDERED_PEAK_BITS.load(Ordering::Relaxed);
        while f32::from_bits(cur) < peak {
            match RENDERED_PEAK_BITS.compare_exchange_weak(
                cur,
                peak.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
    }
}

static PW_INIT: Once = Once::new();

#[derive(Debug)]
enum Command {
    SetTarget {
        desktop_entry: String,
        identity: String,
    },
    Scratch {
        direction: f32,
        intensity: f32,
    },
    Shutdown,
}

#[derive(Debug)]
enum WatchdogCmd {
    Arm(u64),
    Disarm,
    Quit,
}

#[derive(Debug)]
enum InternalEvent {
    SetPlayerDuck(f32),
    ScratchFinished,
    WatchdogExpired(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DspPhase {
    Idle,
    Scratching,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VelocityStage {
    BackwardSpinIn {
        frames_left: usize,
        total: usize,
    },
    ForwardGrab {
        frames_left: usize,
        total: usize,
    },
    ForwardWhip {
        frames_left: usize,
        total: usize,
    },
    Slew {
        frames_left: usize,
        total: usize,
    },
    Glide,
    Spinout,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RenderEvents {
    pub player_gain: Option<f32>,
    pub finished: bool,
}

pub struct ScratchDsp {
    ring: Vec<f32>,
    write_pos: usize,
    valid_frames: usize,
    scratch_buf: Vec<f32>,
    buf_len: usize,
    phase: DspPhase,
    stage: VelocityStage,
    cursor: f64,
    velocity: f64,
    stage_start_vel: f64,
    target_vel: f64,
    whip_target_vel: f64,
    end_vel: f64,
    elapsed_frames: usize,
    total_frames: usize,
    fade_in_frames: usize,
    fade_out_frames: usize,
    spinout_frames: usize,
    whip_frames: usize,
    reenter_frames_left: usize,
    reenter_total: usize,
    reenter_start_scratch: f32,
    reenter_start_player: f32,
    cur_scratch_gain: f32,
    cur_player_gain: f32,
    last_sent_player_gain: f32,
    lp_l: f32,
    lp_r: f32,
}

impl ScratchDsp {
    pub fn new() -> Self {
        let cap = RING_FRAMES * CHANNELS;
        Self {
            ring: vec![0.0; cap],
            write_pos: 0,
            valid_frames: 0,
            scratch_buf: vec![0.0; cap],
            buf_len: 0,
            phase: DspPhase::Idle,
            stage: VelocityStage::Glide,
            cursor: 0.0,
            velocity: 1.0,
            stage_start_vel: 1.0,
            target_vel: 1.0,
            whip_target_vel: 1.0,
            end_vel: 1.0,
            elapsed_frames: 0,
            total_frames: 0,
            fade_in_frames: 2_400,
            fade_out_frames: 3_840,
            spinout_frames: 5_760,
            whip_frames: 1_920,
            reenter_frames_left: 0,
            reenter_total: 0,
            reenter_start_scratch: 0.0,
            reenter_start_player: 1.0,
            cur_scratch_gain: 0.0,
            cur_player_gain: 1.0,
            last_sent_player_gain: 1.0,
            lp_l: 0.0,
            lp_r: 0.0,
        }
    }

    pub fn is_idle(&self) -> bool {
        self.phase == DspPhase::Idle
    }

    pub fn is_releasing(&self) -> bool {
        self.phase == DspPhase::Scratching
            && self.total_frames.saturating_sub(self.elapsed_frames) <= self.fade_out_frames
    }

    pub fn reset_idle(&mut self) {
        self.phase = DspPhase::Idle;
        self.elapsed_frames = 0;
        self.total_frames = 0;
        self.reenter_frames_left = 0;
        self.cur_scratch_gain = 0.0;
        self.cur_player_gain = 1.0;
        self.last_sent_player_gain = 1.0;
    }

    pub fn clear_ring(&mut self) {
        self.write_pos = 0;
        self.valid_frames = 0;
    }

    pub fn push_stereo_bytes(&mut self, bytes: &[u8]) {
        for frame in bytes.chunks_exact(FRAME_BYTES) {
            let l = f32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]);
            let r = f32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
            let idx = self.write_pos * CHANNELS;
            self.ring[idx] = if l.is_finite() {
                l
            } else {
                0.0
            };
            self.ring[idx + 1] = if r.is_finite() {
                r
            } else {
                0.0
            };
            self.write_pos = (self.write_pos + 1) % RING_FRAMES;
            if self.valid_frames < RING_FRAMES {
                self.valid_frames += 1;
            }
        }
    }

    #[cfg(test)]
    pub fn push_stereo_frames(
        &mut self,
        frames: &[(
            f32,
            f32,
        )],
    ) {
        for &(l, r) in frames {
            let idx = self.write_pos * CHANNELS;
            self.ring[idx] = l;
            self.ring[idx + 1] = r;
            self.write_pos = (self.write_pos + 1) % RING_FRAMES;
            if self.valid_frames < RING_FRAMES {
                self.valid_frames += 1;
            }
        }
    }

    fn recent_peak(&self) -> f32 {
        let check = self.valid_frames.min(SILENCE_CHECK_FRAMES);
        let mut peak = 0.0_f32;
        for i in 0..check {
            let frame_idx = (self.write_pos + RING_FRAMES - 1 - i) % RING_FRAMES;
            let idx = frame_idx * CHANNELS;
            peak = peak.max(self.ring[idx].abs()).max(self.ring[idx + 1].abs());
        }
        peak
    }

    fn linearize_ring(&mut self) {
        let len = self.valid_frames;
        let start = (self.write_pos + RING_FRAMES - len) % RING_FRAMES;
        let first = (RING_FRAMES - start).min(len);
        let first_elems = first * CHANNELS;
        self.scratch_buf[..first_elems]
            .copy_from_slice(&self.ring[start * CHANNELS..(start + first) * CHANNELS]);
        let rem = len - first;
        if rem > 0 {
            let rem_elems = rem * CHANNELS;
            self.scratch_buf[first_elems..first_elems + rem_elems]
                .copy_from_slice(&self.ring[..rem_elems]);
        }
        self.buf_len = len;
    }

    fn effective_loop_len(&self) -> usize {
        if self.buf_len > WRAP_XFADE_FRAMES * 2 {
            self.buf_len - WRAP_XFADE_FRAMES
        } else {
            self.buf_len
        }
    }

    pub fn trigger_scratch(&mut self, direction: f32, intensity: f32) -> bool {
        let dir = if direction < 0.0 {
            -1.0_f64
        } else {
            1.0_f64
        };
        let speed = if intensity.is_finite() {
            (intensity as f64).clamp(
                0.25, 3.0,
            )
        } else {
            1.0
        };
        let pace = speed.clamp(
            0.35, 2.6,
        );

        let fade_in = (2_400.0 / pace.powf(0.45)).round().clamp(
            1_200.0, 2_880.0,
        ) as usize;
        let fade_out = (2_880.0 + 480.0 * pace).round().clamp(
            2_880.0, 4_080.0,
        ) as usize;
        let spinout = (4_320.0 + 720.0 * pace).round().clamp(
            4_320.0, 6_240.0,
        ) as usize;
        let whip = (2_200.0 / pace.powf(0.65)).round().clamp(
            960.0, 3_360.0,
        ) as usize;

        match self.phase {
            DspPhase::Idle => {
                if self.valid_frames < MIN_VALID_FRAMES || self.recent_peak() <= 1e-4 {
                    return false;
                }
                self.linearize_ring();
                self.lp_l = 0.0;
                self.lp_r = 0.0;

                let loop_len = self.effective_loop_len();
                self.cursor = (loop_len.saturating_sub(2)) as f64;
                self.velocity = 1.0;
                self.stage_start_vel = 1.0;
                self.fade_in_frames = fade_in;
                self.fade_out_frames = fade_out;
                self.spinout_frames = spinout;
                self.whip_frames = whip;
                if dir < 0.0 {
                    self.target_vel = -(1.2 + 2.2 * speed).clamp(
                        1.6, 7.8,
                    );
                    self.whip_target_vel = self.target_vel;
                    self.end_vel = 0.0;
                    let spin_in = (3_200.0 / pace.powf(0.65)).round().clamp(
                        1_440.0, 4_800.0,
                    ) as usize;
                    self.stage = VelocityStage::BackwardSpinIn {
                        frames_left: spin_in,
                        total: spin_in,
                    };
                    self.total_frames = (14_400.0 + 3_360.0 * pace).round().clamp(
                        15_360.0, 23_040.0,
                    ) as usize;
                } else {
                    self.target_vel = -(0.4 + 0.9 * speed).clamp(
                        0.6, 2.8,
                    );
                    self.whip_target_vel = (1.8 + 2.0 * speed).clamp(
                        2.2, 7.6,
                    );
                    self.end_vel = 1.0;
                    let grab = (2_800.0 / pace.powf(0.65)).round().clamp(
                        1_200.0, 4_080.0,
                    ) as usize;
                    self.stage = VelocityStage::ForwardGrab {
                        frames_left: grab,
                        total: grab,
                    };
                    self.total_frames = (14_000.0 + 3_200.0 * pace).round().clamp(
                        14_880.0, 22_080.0,
                    ) as usize;
                }
                self.elapsed_frames = 0;
                self.reenter_frames_left = 0;
                self.cur_scratch_gain = 0.0;
                self.cur_player_gain = 1.0;
                self.last_sent_player_gain = 1.0;
                self.phase = DspPhase::Scratching;
                true
            }
            DspPhase::Scratching => {
                self.fade_out_frames = fade_out;
                self.spinout_frames = spinout;
                self.whip_frames = whip;
                self.total_frames = self.elapsed_frames
                    + (13_440.0 + 2_400.0 * pace).round().clamp(
                        14_400.0, 19_680.0,
                    ) as usize;
                let desired = if dir < 0.0 {
                    -(1.2 + 2.2 * speed).clamp(
                        1.6, 7.8,
                    )
                } else {
                    (1.8 + 2.0 * speed).clamp(
                        2.2, 7.6,
                    )
                };
                if dir * self.whip_target_vel > 0.0 {
                    self.target_vel = (desired * 0.75 + (self.whip_target_vel + 0.35 * dir) * 0.25)
                        .clamp(
                            -8.0, 8.0,
                        );
                } else {
                    self.target_vel = desired;
                }
                self.whip_target_vel = self.target_vel;
                self.end_vel = if dir < 0.0 {
                    0.0
                } else {
                    1.0
                };
                let slew = (1_600.0 / pace.powf(0.5)).round().clamp(
                    720.0, 2_400.0,
                ) as usize;
                self.stage_start_vel = self.velocity;
                self.stage = VelocityStage::Slew {
                    frames_left: slew,
                    total: slew,
                };
                if self.cur_scratch_gain < 0.999 || self.cur_player_gain > 0.001 {
                    self.reenter_frames_left = slew;
                    self.reenter_total = slew;
                    self.reenter_start_scratch = self.cur_scratch_gain;
                    self.reenter_start_player = self.cur_player_gain;
                }
                true
            }
        }
    }

    #[inline]
    fn sample_catmull_rom(
        &self,
        pos: f64,
    ) -> (
        f32,
        f32,
    ) {
        let len = self.buf_len;
        let idx_f = pos.floor();
        let t = (pos - idx_f) as f32;
        let i1 = (idx_f as isize).clamp(
            0,
            len as isize - 1,
        ) as usize;
        let i0 = i1.saturating_sub(1);
        let i2 = (i1 + 1).min(len - 1);
        let i3 = (i1 + 2).min(len - 1);

        let t2 = t * t;
        let t3 = t2 * t;

        #[inline]
        fn interp(p0: f32, p1: f32, p2: f32, p3: f32, t: f32, t2: f32, t3: f32) -> f32 {
            0.5 * ((2.0 * p1)
                + (-p0 + p2) * t
                + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
                + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
        }

        let l = interp(
            self.scratch_buf[i0 * CHANNELS],
            self.scratch_buf[i1 * CHANNELS],
            self.scratch_buf[i2 * CHANNELS],
            self.scratch_buf[i3 * CHANNELS],
            t,
            t2,
            t3,
        );
        let r = interp(
            self.scratch_buf[i0 * CHANNELS + 1],
            self.scratch_buf[i1 * CHANNELS + 1],
            self.scratch_buf[i2 * CHANNELS + 1],
            self.scratch_buf[i3 * CHANNELS + 1],
            t,
            t2,
            t3,
        );
        (
            l, r,
        )
    }

    #[inline]
    fn sample_looped(
        &self,
        pos: f64,
    ) -> (
        f32,
        f32,
    ) {
        let loop_len = self.effective_loop_len();
        let x = pos.rem_euclid(loop_len as f64);
        if self.buf_len > WRAP_XFADE_FRAMES * 2 && x < WRAP_XFADE_FRAMES as f64 {
            let t = (x / WRAP_XFADE_FRAMES as f64) as f32;
            let (al, ar) = self.sample_catmull_rom(loop_len as f64 + x);
            let (bl, br) = self.sample_catmull_rom(x);
            (
                al * (1.0 - t) + bl * t,
                ar * (1.0 - t) + br * t,
            )
        } else {
            self.sample_catmull_rom(x)
        }
    }

    /// Renders stereo f32 frames into `out`.
    pub fn render(&mut self, out: &mut [f32]) -> RenderEvents {
        let n_frames = out.len() / CHANNELS;
        let mut events = RenderEvents::default();
        match self.phase {
            DspPhase::Idle => {
                out.fill(0.0);
                events
            }
            DspPhase::Scratching => {
                if self.buf_len == 0 {
                    out.fill(0.0);
                    self.phase = DspPhase::Idle;
                    self.cur_scratch_gain = 0.0;
                    self.cur_player_gain = 1.0;
                    if self.last_sent_player_gain < 1.0 {
                        self.last_sent_player_gain = 1.0;
                        events.player_gain = Some(1.0);
                    }
                    events.finished = true;
                    return events;
                }

                let loop_len = self.effective_loop_len() as f64;
                let decay = (-1.0 / (0.14 * SAMPLE_RATE as f64)).exp();

                for i in 0..n_frames {
                    if self.elapsed_frames >= self.total_frames {
                        out[i * CHANNELS..].fill(0.0);
                        self.phase = DspPhase::Idle;
                        self.cur_scratch_gain = 0.0;
                        self.cur_player_gain = 1.0;
                        if self.last_sent_player_gain < 1.0 {
                            self.last_sent_player_gain = 1.0;
                            events.player_gain = Some(1.0);
                        }
                        events.finished = true;
                        return events;
                    }

                    let remaining = self.total_frames - self.elapsed_frames;
                    if remaining <= self.spinout_frames && self.stage != VelocityStage::Spinout {
                        self.stage_start_vel = self.velocity;
                        self.stage = VelocityStage::Spinout;
                    }

                    match self.stage {
                        VelocityStage::BackwardSpinIn {
                            frames_left,
                            total,
                        } => {
                            let next_left = frames_left.saturating_sub(1);
                            let t = (total - next_left) as f64 / total as f64;
                            let s = 0.5 * (1.0 - (PI * t).cos());
                            self.velocity =
                                self.stage_start_vel + (self.target_vel - self.stage_start_vel) * s;
                            self.stage = if next_left == 0 {
                                VelocityStage::Glide
                            } else {
                                VelocityStage::BackwardSpinIn {
                                    frames_left: next_left,
                                    total,
                                }
                            };
                        }
                        VelocityStage::ForwardGrab {
                            frames_left,
                            total,
                        } => {
                            let next_left = frames_left.saturating_sub(1);
                            let t = (total - next_left) as f64 / total as f64;
                            let s = 0.5 * (1.0 - (PI * t).cos());
                            self.velocity =
                                self.stage_start_vel + (self.target_vel - self.stage_start_vel) * s;
                            if next_left == 0 {
                                self.stage_start_vel = self.velocity;
                                self.target_vel = self.whip_target_vel;
                                self.stage = VelocityStage::ForwardWhip {
                                    frames_left: self.whip_frames,
                                    total: self.whip_frames,
                                };
                            } else {
                                self.stage = VelocityStage::ForwardGrab {
                                    frames_left: next_left,
                                    total,
                                };
                            }
                        }
                        VelocityStage::ForwardWhip {
                            frames_left,
                            total,
                        } => {
                            let next_left = frames_left.saturating_sub(1);
                            let t = (total - next_left) as f64 / total as f64;
                            let s = 0.5 * (1.0 - (PI * t).cos());
                            self.velocity =
                                self.stage_start_vel + (self.target_vel - self.stage_start_vel) * s;
                            self.stage = if next_left == 0 {
                                VelocityStage::Glide
                            } else {
                                VelocityStage::ForwardWhip {
                                    frames_left: next_left,
                                    total,
                                }
                            };
                        }
                        VelocityStage::Slew {
                            frames_left,
                            total,
                        } => {
                            let next_left = frames_left.saturating_sub(1);
                            let t = (total - next_left) as f64 / total as f64;
                            let s = 0.5 * (1.0 - (PI * t).cos());
                            self.velocity =
                                self.stage_start_vel + (self.target_vel - self.stage_start_vel) * s;
                            self.stage = if next_left == 0 {
                                VelocityStage::Glide
                            } else {
                                VelocityStage::Slew {
                                    frames_left: next_left,
                                    total,
                                }
                            };
                        }
                        VelocityStage::Glide => {
                            self.velocity = self.end_vel + (self.velocity - self.end_vel) * decay;
                        }
                        VelocityStage::Spinout => {
                            let t = (self.spinout_frames - remaining + 1) as f64
                                / self.spinout_frames as f64;
                            let s = 0.5 * (1.0 - (PI * t).cos());
                            self.velocity = self.stage_start_vel + (1.0 - self.stage_start_vel) * s;
                        }
                    }

                    let (raw_l, raw_r) = self.sample_looped(self.cursor);
                    self.cursor = (self.cursor + self.velocity).rem_euclid(loop_len);

                    let x = ((self.velocity - 1.0).abs() / 4.5).clamp(
                        0.0, 1.0,
                    );
                    let morph = (x * x * (3.0 - 2.0 * x)) as f32;
                    let alpha = 1.0 - 0.28 * morph;
                    self.lp_l += alpha * (raw_l - self.lp_l);
                    self.lp_r += alpha * (raw_r - self.lp_r);
                    let presence = 1.0 + 0.15 * morph;

                    let (scratch_gain, player_gain) = if self.reenter_frames_left > 0 {
                        self.reenter_frames_left -= 1;
                        let t = (self.reenter_total - self.reenter_frames_left) as f64
                            / self.reenter_total as f64;
                        let s = (0.5 * (1.0 - (PI * t).cos())) as f32;
                        (
                            self.reenter_start_scratch + (1.0 - self.reenter_start_scratch) * s,
                            self.reenter_start_player * (1.0 - s),
                        )
                    } else if self.elapsed_frames < self.fade_in_frames {
                        let u = self.elapsed_frames as f64 / self.fade_in_frames as f64;
                        let angle = (PI * 0.5) * u;
                        (
                            angle.sin() as f32,
                            angle.cos() as f32,
                        )
                    } else if remaining <= self.fade_out_frames {
                        let u = remaining as f64 / self.fade_out_frames as f64;
                        let angle = (PI * 0.5) * u;
                        (
                            angle.sin() as f32,
                            angle.cos() as f32,
                        )
                    } else {
                        (
                            1.0, 0.0,
                        )
                    };

                    self.cur_scratch_gain = scratch_gain;
                    self.cur_player_gain = player_gain;

                    let should_send = (player_gain - self.last_sent_player_gain).abs() >= 0.03
                        || (player_gain <= 0.001 && self.last_sent_player_gain > 0.001)
                        || (player_gain >= 0.999 && self.last_sent_player_gain < 0.999);
                    if should_send {
                        self.last_sent_player_gain = player_gain;
                        events.player_gain = Some(player_gain);
                    }

                    let gain = presence * scratch_gain;
                    out[i * CHANNELS] = (self.lp_l * gain).clamp(
                        -0.98, 0.98,
                    );
                    out[i * CHANNELS + 1] = (self.lp_r * gain).clamp(
                        -0.98, 0.98,
                    );
                    self.elapsed_frames += 1;
                }

                events
            }
        }
    }
}

struct SharedAudioState {
    dsp: ScratchDsp,
    scratch_active: bool,
}

impl SharedAudioState {
    fn new() -> Self {
        Self {
            dsp: ScratchDsp::new(),
            scratch_active: false,
        }
    }
}

struct NodeEntry {
    id: u32,
    serial: u32,
    node_name: String,
    app_name: String,
    binary: String,
    client_id: Option<u32>,
    node: Node,
    _listener: NodeListener,
    user_muted: Rc<Cell<bool>>,
    user_volume: Rc<Cell<f32>>,
    self_ducking: Rc<Cell<bool>>,
    props_known: Rc<Cell<bool>>,
}

struct ClientEntry {
    app_name: String,
    binary: String,
}

struct ActiveCapture {
    node_id: u32,
    serial: u32,
    _stream: StreamRc,
    _listener: StreamListener<()>,
}

struct EngineState {
    desktop_entry: String,
    identity: String,
    nodes: HashMap<u32, NodeEntry>,
    clients: HashMap<u32, ClientEntry>,
    matched_node_id: Option<u32>,
    ducked_node_id: Option<u32>,
    saved_duck_props: Option<(
        f32,
        bool,
    )>,
    scratch_seq: u64,
    active_capture: Option<ActiveCapture>,
    playback: Option<StreamRc>,
}

impl EngineState {
    fn new() -> Self {
        Self {
            desktop_entry: String::new(),
            identity: String::new(),
            nodes: HashMap::new(),
            clients: HashMap::new(),
            matched_node_id: None,
            ducked_node_id: None,
            saved_duck_props: None,
            scratch_seq: 0,
            active_capture: None,
            playback: None,
        }
    }
}

pub struct DiscScratchEngine {
    cmd_tx: pw::channel::Sender<Command>,
    scratch_active: Arc<AtomicBool>,
    player_ducked: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedAudioState>>,
    last_target: Mutex<
        Option<(
            String,
            String,
        )>,
    >,
    thread: Option<JoinHandle<()>>,
}

impl DiscScratchEngine {
    pub fn new() -> Result<Self, String> {
        PW_INIT.call_once(pw::init);

        let (cmd_tx, cmd_rx) = pw::channel::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let scratch_active = Arc::new(AtomicBool::new(false));
        let thread_scratch_active = Arc::clone(&scratch_active);
        let player_ducked = Arc::new(AtomicBool::new(false));
        let thread_player_ducked = Arc::clone(&player_ducked);
        let shared = Arc::new(Mutex::new(SharedAudioState::new()));
        let thread_shared = Arc::clone(&shared);

        let thread = thread::Builder::new()
            .name("pw-disc-scratch".to_owned())
            .spawn(
                move || {
                    run_pw_loop(
                        cmd_rx,
                        ready_tx,
                        thread_scratch_active,
                        thread_player_ducked,
                        thread_shared,
                    )
                },
            )
            .map_err(|e| format!("failed to spawn PipeWire thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(
                Self {
                    cmd_tx,
                    scratch_active,
                    player_ducked,
                    shared,
                    last_target: Mutex::new(None),
                    thread: Some(thread),
                },
            ),
            Ok(Err(err)) => {
                let _ = thread.join();
                Err(err)
            }
            Err(err) => {
                let _ = thread.join();
                Err(format!("PipeWire thread exited during startup: {err}"))
            }
        }
    }

    pub fn set_target(&self, desktop_entry: String, identity: String) {
        if let Ok(mut guard) = self.last_target.lock() {
            if let Some((prev_entry, prev_id)) = guard.as_ref() {
                if prev_entry == &desktop_entry && prev_id == &identity {
                    return;
                }
            }
            *guard = Some(
                (
                    desktop_entry.clone(),
                    identity.clone(),
                ),
            );
        }
        let _ = self.cmd_tx.send(
            Command::SetTarget {
                desktop_entry,
                identity,
            },
        );
    }

    pub fn scratch(&self, direction: f32, intensity: f32) {
        let _ = self.cmd_tx.send(
            Command::Scratch {
                direction,
                intensity,
            },
        );
    }

    pub fn is_scratching(&self) -> bool {
        self.scratch_active.load(Ordering::Acquire)
            || self.shared.try_lock().is_ok_and(|guard| !guard.dsp.is_idle())
    }

    pub fn is_releasing(&self) -> bool {
        self.shared.try_lock().is_ok_and(|guard| guard.dsp.is_releasing())
    }

    pub fn is_ducked(&self) -> bool {
        self.player_ducked.load(Ordering::Acquire)
    }
}

impl Drop for DiscScratchEngine {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Command::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn build_audio_format_pod() -> Option<Vec<u8>> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(AudioFormat::F32LE);
    audio_info.set_rate(SAMPLE_RATE as u32);
    audio_info.set_channels(CHANNELS as u32);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    audio_info.set_position(position);

    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };

    PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .ok()
    .map(|(cursor, _)| cursor.into_inner())
}

fn parse_props_audio(
    param: &Pod,
) -> (
    Option<bool>,
    Option<f32>,
) {
    let Ok((_, Value::Object(obj))) = PodDeserializer::deserialize_from::<Value>(param.as_bytes())
    else {
        return (
            None, None,
        );
    };
    let mut muted = None;
    let mut volume = None;
    for prop in obj.properties {
        if prop.key == spa::sys::SPA_PROP_mute {
            if let Value::Bool(m) = prop.value {
                muted = Some(m);
            }
        } else if prop.key == spa::sys::SPA_PROP_volume {
            if let Value::Float(v) = prop.value {
                volume = Some(v);
            }
        }
    }
    (
        muted, volume,
    )
}

fn set_node_props(node: &Node, volume: f32, mute: bool) {
    let obj = Object {
        type_: spa::sys::SPA_TYPE_OBJECT_Props,
        id: ParamType::Props.as_raw(),
        properties: vec![
            Property::new(
                spa::sys::SPA_PROP_volume,
                Value::Float(volume),
            ),
            Property::new(
                spa::sys::SPA_PROP_mute,
                Value::Bool(mute),
            ),
        ],
    };
    if let Ok((cursor, _)) = PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &Value::Object(obj),
    ) {
        let bytes = cursor.into_inner();
        if let Some(pod) = Pod::from_bytes(&bytes) {
            node.set_param(
                ParamType::Props,
                0,
                pod,
            );
        }
    }
}

fn normalize_candidates(desktop_entry: &str, identity: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in [desktop_entry, identity] {
        let s = raw.trim().to_ascii_lowercase();
        if s.is_empty() {
            continue;
        }
        if !out.contains(&s) {
            out.push(s.clone());
        }
        if let Some(stripped) = s.strip_prefix("mozilla ") {
            let trimmed = stripped.trim().to_owned();
            if !trimmed.is_empty() && !out.contains(&trimmed) {
                out.push(trimmed);
            }
        }
    }
    out
}

fn score_node_match(
    entry: &NodeEntry,
    clients: &HashMap<u32, ClientEntry>,
    candidates: &[String],
) -> u8 {
    if candidates.is_empty() {
        return 0;
    }

    let client = entry.client_id.and_then(|cid| clients.get(&cid));
    let fields = [
        entry.node_name.as_str(),
        entry.app_name.as_str(),
        client.map_or(
            "",
            |c| c.app_name.as_str(),
        ),
        entry.binary.as_str(),
        client.map_or(
            "",
            |c| c.binary.as_str(),
        ),
    ];

    let mut best = 0_u8;
    for field in fields {
        let f = field.trim().to_ascii_lowercase();
        if f.is_empty() {
            continue;
        }
        for cand in candidates {
            if &f == cand {
                return 3;
            }
            if f.contains(cand.as_str()) || cand.contains(f.as_str()) {
                best = best.max(2);
            }
        }
    }
    best
}

fn find_matching_node(state: &EngineState) -> Option<u32> {
    let candidates = normalize_candidates(
        &state.desktop_entry,
        &state.identity,
    );
    if candidates.is_empty() {
        return None;
    }
    state
        .nodes
        .values()
        .filter_map(
            |entry| {
                let score = score_node_match(
                    entry,
                    &state.clients,
                    &candidates,
                );
                (score > 0).then_some(
                    (
                        score, entry.id,
                    ),
                )
            },
        )
        .max_by_key(
            |&(score, id)| {
                (
                    score, id,
                )
            },
        )
        .map(|(_, id)| id)
}

fn create_capture_stream(
    core: &CoreRc,
    target_serial: u32,
    shared: Arc<Mutex<SharedAudioState>>,
) -> Result<
    (
        StreamRc,
        StreamListener<()>,
    ),
    pw::Error,
> {
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Music",
        *pw::keys::NODE_NAME => SCRATCH_CAPTURE_NODE,
        *pw::keys::APP_NAME => SCRATCH_APP_NAME,
        *pw::keys::TARGET_OBJECT => target_serial.to_string(),
        *pw::keys::STREAM_CAPTURE_SINK => "true",
        *pw::keys::NODE_PASSIVE => "true",
    };

    let stream = StreamRc::new(
        core.clone(),
        SCRATCH_CAPTURE_NODE,
        props,
    )?;
    let listener = stream
        .add_local_listener::<()>()
        .process(
            move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let datas = buffer.datas_mut();
                let Some(data) = datas.first_mut() else {
                    return;
                };
                let offset = data.chunk().offset() as usize;
                let size = data.chunk().size() as usize;
                if size == 0 {
                    return;
                }
                let Some(slice) = data.data() else {
                    return;
                };
                if slice.is_empty() {
                    return;
                }
                let offset = offset % slice.len();
                let end = offset.saturating_add(size).min(slice.len());
                if end <= offset {
                    return;
                }
                if let Ok(mut guard) = shared.try_lock() {
                    if !guard.scratch_active {
                        let bytes = &slice[offset..end];
                        guard.dsp.push_stereo_bytes(bytes);
                        #[cfg(test)]
                        test_diag::CAPTURED_FRAMES.fetch_add(
                            (bytes.len() / FRAME_BYTES) as u64,
                            std::sync::atomic::Ordering::Relaxed,
                        );
                    }
                }
            },
        )
        .register()?;

    let format_bytes = build_audio_format_pod().ok_or(pw::Error::CreationFailed)?;
    let pod = Pod::from_bytes(&format_bytes).ok_or(pw::Error::CreationFailed)?;
    let mut params = [pod];
    stream.connect(
        Direction::Input,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut params,
    )?;

    Ok(
        (
            stream, listener,
        ),
    )
}

fn reconcile_target(state: &mut EngineState, core: &CoreRc, shared: &Arc<Mutex<SharedAudioState>>) {
    let new_match = find_matching_node(state);
    if new_match == state.matched_node_id {
        if let Some(node_id) = new_match {
            if let Some(entry) = state.nodes.get(&node_id) {
                if state
                    .active_capture
                    .as_ref()
                    .is_some_and(|c| c.node_id == node_id && c.serial == entry.serial)
                {
                    ensure_target_ducked(
                        state, shared,
                    );
                    return;
                }
            }
        } else if state.active_capture.is_none() {
            return;
        }
    }

    state.matched_node_id = new_match;
    state.active_capture = None;
    if let Ok(mut guard) = shared.lock() {
        guard.dsp.clear_ring();
    }

    if let Some(node_id) = new_match {
        if let Some(entry) = state.nodes.get(&node_id) {
            if let Ok((stream, listener)) = create_capture_stream(
                core,
                entry.serial,
                Arc::clone(shared),
            ) {
                state.active_capture = Some(
                    ActiveCapture {
                        node_id,
                        serial: entry.serial,
                        _stream: stream,
                        _listener: listener,
                    },
                );
            }
        }
    }
    ensure_target_ducked(
        state, shared,
    );
}

fn ensure_target_ducked(state: &mut EngineState, shared: &Arc<Mutex<SharedAudioState>>) {
    let Some(target_id) = state.matched_node_id else {
        return;
    };
    if state.ducked_node_id == Some(target_id) {
        return;
    }
    let Some(gain) = shared
        .lock()
        .ok()
        .and_then(|guard| (!guard.dsp.is_idle()).then_some(guard.dsp.last_sent_player_gain))
    else {
        return;
    };
    if let Some((saved_vol, saved_muted)) = state.saved_duck_props {
        if let Some(entry) = state.nodes.get(&target_id) {
            if !entry.props_known.get() {
                entry.user_volume.set(saved_vol);
                entry.user_muted.set(saved_muted);
                entry.props_known.set(true);
            }
        }
    }
    let can_duck = state.nodes.get(&target_id).is_some_and(|entry| !entry.user_muted.get());
    if !can_duck {
        return;
    }
    restore_ducked_node(state);
    if let Some(entry) = state.nodes.get(&target_id) {
        entry.self_ducking.set(true);
    }
    state.ducked_node_id = Some(target_id);
    apply_player_duck(
        state, gain,
    );
}

fn apply_player_duck(state: &EngineState, gain: f32) {
    if let Some(node_id) = state.ducked_node_id {
        if let Some(entry) = state.nodes.get(&node_id) {
            if gain <= 0.001 {
                set_node_props(
                    &entry.node,
                    0.0,
                    true,
                );
            } else {
                let vol = entry.user_volume.get()
                    * gain.clamp(
                        0.0, 1.0,
                    );
                set_node_props(
                    &entry.node,
                    vol,
                    entry.user_muted.get(),
                );
            }
        }
    }
}

fn restore_ducked_node(state: &mut EngineState) {
    if let Some(node_id) = state.ducked_node_id.take() {
        if let Some(entry) = state.nodes.get(&node_id) {
            let restore_mute = entry.user_muted.get();
            let restore_vol = entry.user_volume.get();
            entry.self_ducking.set(false);
            set_node_props(
                &entry.node,
                restore_vol,
                restore_mute,
            );
            #[cfg(test)]
            if !restore_mute {
                test_diag::LAST_MUTE_RESTORED.store(
                    true,
                    std::sync::atomic::Ordering::SeqCst,
                );
            }
        }
    }
}

fn finish_scratch(
    state: &mut EngineState,
    shared: &Arc<Mutex<SharedAudioState>>,
    wd_tx: &mpsc::Sender<WatchdogCmd>,
    scratch_active: &AtomicBool,
    player_ducked: &AtomicBool,
) {
    let _ = wd_tx.send(WatchdogCmd::Disarm);
    if let Ok(mut guard) = shared.lock() {
        guard.scratch_active = false;
        guard.dsp.reset_idle();
    }
    restore_ducked_node(state);
    state.saved_duck_props = None;
    if let Some(playback) = &state.playback {
        let _ = playback.set_active(false);
    }
    scratch_active.store(
        false,
        Ordering::Release,
    );
    player_ducked.store(
        false,
        Ordering::Release,
    );
}

fn run_pw_loop(
    cmd_rx: pw::channel::Receiver<Command>,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
    scratch_active: Arc<AtomicBool>,
    player_ducked: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedAudioState>>,
) {
    let init_res = (|| -> Result<_, String> {
        let mainloop = MainLoopRc::new(None).map_err(|e| format!("MainLoopRc::new: {e}"))?;
        let context = ContextRc::new(
            &mainloop, None,
        )
        .map_err(|e| format!("ContextRc::new: {e}"))?;
        let core = context.connect_rc(None).map_err(|e| format!("ContextRc::connect_rc: {e}"))?;
        let registry = core.get_registry_rc().map_err(|e| format!("Core::get_registry_rc: {e}"))?;
        Ok(
            (
                mainloop, context, core, registry,
            ),
        )
    })();

    let (mainloop, _context, core, registry) = match init_res {
        Ok(v) => v,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let state = Rc::new(RefCell::new(EngineState::new()));
    let (evt_tx, evt_rx) = pw::channel::channel::<InternalEvent>();

    let playback = match StreamRc::new(
        core.clone(),
        SCRATCH_PLAYBACK_NODE,
        properties! {
            *pw::keys::MEDIA_TYPE => "Audio",
            *pw::keys::MEDIA_CATEGORY => "Playback",
            *pw::keys::MEDIA_ROLE => "Music",
            *pw::keys::NODE_NAME => SCRATCH_PLAYBACK_NODE,
            *pw::keys::APP_NAME => SCRATCH_APP_NAME,
            *pw::keys::NODE_LATENCY => "256/48000",
        },
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("playback StreamRc::new: {e}")));
            return;
        }
    };

    let mut scratch_render_buf = vec![0.0_f32; 4096 * CHANNELS];
    let playback_listener = match playback
        .add_local_listener::<()>()
        .process(
            {
                let shared = Arc::clone(&shared);
                let evt_tx = evt_tx.clone();
                move |stream, _| {
                    let Some(mut buffer) = stream.dequeue_buffer() else {
                        return;
                    };
                    let requested = buffer.requested() as usize;
                    let datas = buffer.datas_mut();
                    let Some(data) = datas.first_mut() else {
                        return;
                    };

                    let events = if let Some(slice) = data.data() {
                        let max_frames = slice.len() / FRAME_BYTES;
                        let n_frames = if requested > 0 {
                            requested.min(max_frames)
                        } else {
                            256.min(max_frames)
                        };
                        let needed = n_frames * CHANNELS;
                        if scratch_render_buf.len() < needed {
                            scratch_render_buf.resize(
                                needed, 0.0,
                            );
                        }
                        let out = &mut scratch_render_buf[..needed];
                        let ev = if let Ok(mut guard) = shared.try_lock() {
                            let ev = guard.dsp.render(out);
                            #[cfg(test)]
                            if guard.scratch_active {
                                test_diag::RENDERED_FRAMES.fetch_add(
                                    n_frames as u64,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                                let peak = out.iter().fold(
                                    0.0_f32,
                                    |m, &s| m.max(s.abs()),
                                );
                                test_diag::record_peak(peak);
                            }
                            ev
                        } else {
                            out.fill(0.0);
                            RenderEvents::default()
                        };
                        for (idx, sample) in out.iter().enumerate() {
                            let start = idx * mem::size_of::<f32>();
                            slice[start..start + mem::size_of::<f32>()]
                                .copy_from_slice(&sample.to_le_bytes());
                        }
                        let chunk = data.chunk_mut();
                        *chunk.offset_mut() = 0;
                        *chunk.stride_mut() = FRAME_BYTES as i32;
                        *chunk.size_mut() = (n_frames * FRAME_BYTES) as u32;
                        ev
                    } else {
                        let chunk = data.chunk_mut();
                        *chunk.offset_mut() = 0;
                        *chunk.stride_mut() = FRAME_BYTES as i32;
                        *chunk.size_mut() = 0;
                        RenderEvents::default()
                    };

                    if let Some(gain) = events.player_gain {
                        let _ = evt_tx.send(InternalEvent::SetPlayerDuck(gain));
                    }
                    if events.finished {
                        let _ = evt_tx.send(InternalEvent::ScratchFinished);
                    }
                }
            },
        )
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("playback listener register: {e}")));
            return;
        }
    };

    let format_bytes = match build_audio_format_pod() {
        Some(b) => b,
        None => {
            let _ = ready_tx.send(Err("failed to serialize audio format pod".to_owned()));
            return;
        }
    };
    let Some(format_pod) = Pod::from_bytes(&format_bytes) else {
        let _ = ready_tx.send(Err("failed to construct audio format Pod".to_owned()));
        return;
    };
    let mut params = [format_pod];
    if let Err(e) = playback.connect(
        Direction::Output,
        None,
        StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!("playback connect: {e}")));
        return;
    }
    let _ = playback.set_active(false);
    state.borrow_mut().playback = Some(playback.clone());

    let (wd_tx, wd_rx) = mpsc::channel::<WatchdogCmd>();
    let wd_evt_tx = evt_tx.clone();
    let wd_thread = thread::Builder::new()
        .name("pw-scratch-wd".to_owned())
        .spawn(
            move || {
                let mut armed: Option<u64> = None;
                loop {
                    let msg = match armed {
                        None => wd_rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                        Some(_) => wd_rx.recv_timeout(Duration::from_millis(WATCHDOG_TIMEOUT_MS)),
                    };
                    match msg {
                        Ok(WatchdogCmd::Arm(seq)) => armed = Some(seq),
                        Ok(WatchdogCmd::Disarm) => armed = None,
                        Ok(WatchdogCmd::Quit) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if let Some(seq) = armed.take() {
                                let _ = wd_evt_tx.send(InternalEvent::WatchdogExpired(seq));
                            }
                        }
                    }
                }
            },
        )
        .ok();

    let _evt_receiver = evt_rx.attach(
        mainloop.loop_(),
        {
            let state = Rc::clone(&state);
            let shared = Arc::clone(&shared);
            let wd_tx = wd_tx.clone();
            let scratch_active = Arc::clone(&scratch_active);
            let player_ducked = Arc::clone(&player_ducked);
            move |evt| match evt {
                InternalEvent::SetPlayerDuck(gain) => {
                    let (is_idle, cur_gain) = shared.lock().map_or(
                        (
                            false, gain,
                        ),
                        |g| {
                            if g.dsp.is_idle() {
                                (
                                    true, 1.0,
                                )
                            } else {
                                (
                                    false,
                                    g.dsp.last_sent_player_gain,
                                )
                            }
                        },
                    );
                    let st = state.borrow();
                    apply_player_duck(
                        &st, cur_gain,
                    );
                    player_ducked.store(
                        !is_idle && cur_gain <= 0.001,
                        Ordering::Release,
                    );
                }
                InternalEvent::ScratchFinished => {
                    let is_idle = shared.lock().map_or(
                        true,
                        |g| g.dsp.is_idle(),
                    );
                    if is_idle {
                        #[cfg(test)]
                        test_diag::SCRATCH_FINISHED.store(
                            true,
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        let mut st = state.borrow_mut();
                        finish_scratch(
                            &mut st,
                            &shared,
                            &wd_tx,
                            &scratch_active,
                            &player_ducked,
                        );
                    }
                }
                InternalEvent::WatchdogExpired(seq) => {
                    let mut st = state.borrow_mut();
                    if st.scratch_seq == seq
                        && (st.ducked_node_id.is_some() || scratch_active.load(Ordering::Acquire))
                    {
                        finish_scratch(
                            &mut st,
                            &shared,
                            &wd_tx,
                            &scratch_active,
                            &player_ducked,
                        );
                    }
                }
            }
        },
    );

    let _registry_listener = registry
        .add_listener_local()
        .global(
            {
                let registry_weak = registry.downgrade();
                let state = Rc::clone(&state);
                let core = core.clone();
                let shared = Arc::clone(&shared);
                move |obj| {
                    let Some(registry) = registry_weak.upgrade() else {
                        return;
                    };
                    let Some(props) = obj.props else {
                        return;
                    };

                    match obj.type_ {
                        ObjectType::Client => {
                            let app_name = props.get(*pw::keys::APP_NAME).unwrap_or("").to_owned();
                            let binary =
                                props.get(*pw::keys::APP_PROCESS_BINARY).unwrap_or("").to_owned();
                            let mut st = state.borrow_mut();
                            st.clients.insert(
                                obj.id,
                                ClientEntry {
                                    app_name,
                                    binary,
                                },
                            );
                            reconcile_target(
                                &mut st, &core, &shared,
                            );
                        }
                        ObjectType::Node => {
                            if props.get(*pw::keys::MEDIA_CLASS) != Some("Stream/Output/Audio") {
                                return;
                            }
                            let node_name =
                                props.get(*pw::keys::NODE_NAME).unwrap_or("").to_owned();
                            if node_name == SCRATCH_PLAYBACK_NODE
                                || node_name == SCRATCH_CAPTURE_NODE
                            {
                                return;
                            }
                            let serial = props
                                .get(*pw::keys::OBJECT_SERIAL)
                                .and_then(|s| s.parse::<u32>().ok())
                                .unwrap_or(obj.id);
                            let app_name = props.get(*pw::keys::APP_NAME).unwrap_or("").to_owned();
                            let binary =
                                props.get(*pw::keys::APP_PROCESS_BINARY).unwrap_or("").to_owned();
                            let client_id =
                                props.get(*pw::keys::CLIENT_ID).and_then(|s| s.parse::<u32>().ok());

                            let Ok(node) = registry.bind::<Node, _>(obj) else {
                                return;
                            };
                            let user_muted = Rc::new(Cell::new(false));
                            let user_volume = Rc::new(Cell::new(1.0_f32));
                            let self_ducking = Rc::new(Cell::new(false));
                            let props_known = Rc::new(Cell::new(false));
                            let listener = node
                                .add_listener_local()
                                .param(
                                    {
                                        let user_muted = Rc::clone(&user_muted);
                                        let user_volume = Rc::clone(&user_volume);
                                        let self_ducking = Rc::clone(&self_ducking);
                                        let props_known = Rc::clone(&props_known);
                                        move |seq, id, _, _, param| {
                                            if id == ParamType::Props
                                                && (!self_ducking.get()
                                                    || (seq == INITIAL_PROPS_SEQ
                                                        && !props_known.get()))
                                            {
                                                if let Some(p) = param {
                                                    let (muted, vol) = parse_props_audio(p);
                                                    if let Some(m) = muted {
                                                        user_muted.set(m);
                                                    }
                                                    if let Some(v) = vol {
                                                        user_volume.set(v);
                                                    }
                                                    props_known.set(true);
                                                }
                                            }
                                        }
                                    },
                                )
                                .register();
                            node.subscribe_params(&[ParamType::Props]);
                            node.enum_params(
                                INITIAL_PROPS_SEQ,
                                Some(ParamType::Props),
                                0,
                                u32::MAX,
                            );

                            let mut st = state.borrow_mut();
                            st.nodes.insert(
                                obj.id,
                                NodeEntry {
                                    id: obj.id,
                                    serial,
                                    node_name,
                                    app_name,
                                    binary,
                                    client_id,
                                    node,
                                    _listener: listener,
                                    user_muted,
                                    user_volume,
                                    self_ducking,
                                    props_known,
                                },
                            );
                            reconcile_target(
                                &mut st, &core, &shared,
                            );
                        }
                        _ => {}
                    }
                }
            },
        )
        .global_remove(
            {
                let state = Rc::clone(&state);
                let core = core.clone();
                let shared = Arc::clone(&shared);
                move |id| {
                    let mut st = state.borrow_mut();
                    if st.clients.remove(&id).is_some() {
                        reconcile_target(
                            &mut st, &core, &shared,
                        );
                        return;
                    }
                    if let Some(removed) = st.nodes.remove(&id) {
                        if st.ducked_node_id == Some(id) {
                            st.saved_duck_props = Some(
                                (
                                    removed.user_volume.get(),
                                    removed.user_muted.get(),
                                ),
                            );
                            st.ducked_node_id = None;
                        }
                        reconcile_target(
                            &mut st, &core, &shared,
                        );
                    }
                }
            },
        )
        .register();

    let _cmd_receiver = cmd_rx.attach(
        mainloop.loop_(),
        {
            let mainloop_weak = mainloop.downgrade();
            let state = Rc::clone(&state);
            let core = core.clone();
            let shared = Arc::clone(&shared);
            let wd_tx = wd_tx.clone();
            let scratch_active = Arc::clone(&scratch_active);
            let player_ducked = Arc::clone(&player_ducked);
            move |cmd| match cmd {
                Command::SetTarget {
                    desktop_entry,
                    identity,
                } => {
                    let mut st = state.borrow_mut();
                    if st.desktop_entry == desktop_entry && st.identity == identity {
                        return;
                    }
                    if st.ducked_node_id.is_some() || scratch_active.load(Ordering::Acquire) {
                        finish_scratch(
                            &mut st,
                            &shared,
                            &wd_tx,
                            &scratch_active,
                            &player_ducked,
                        );
                    }
                    st.saved_duck_props = None;
                    st.desktop_entry = desktop_entry;
                    st.identity = identity;
                    reconcile_target(
                        &mut st, &core, &shared,
                    );
                }
                Command::Scratch {
                    direction,
                    intensity,
                } => {
                    let mut st = state.borrow_mut();
                    let Some(target_id) = st.matched_node_id else {
                        return;
                    };
                    if !st.nodes.contains_key(&target_id) {
                        return;
                    }

                    if st.ducked_node_id != Some(target_id) {
                        restore_ducked_node(&mut st);
                    }

                    let (triggered, needs_unmark_ducked) = if let Ok(mut guard) = shared.lock() {
                        let ok = guard.dsp.trigger_scratch(
                            direction, intensity,
                        );
                        let unmark = ok && guard.dsp.last_sent_player_gain > 0.001;
                        if ok {
                            guard.scratch_active = true;
                            #[cfg(test)]
                            test_diag::SCRATCH_TRIGGERED.store(
                                true,
                                std::sync::atomic::Ordering::SeqCst,
                            );
                        }
                        (
                            ok, unmark,
                        )
                    } else {
                        (
                            false, false,
                        )
                    };

                    if !triggered {
                        return;
                    }

                    if needs_unmark_ducked {
                        player_ducked.store(
                            false,
                            Ordering::Release,
                        );
                    }
                    scratch_active.store(
                        true,
                        Ordering::Release,
                    );
                    if let Some(playback) = &st.playback {
                        let _ = playback.set_active(true);
                    }

                    if st.ducked_node_id != Some(target_id) {
                        let duck_props = st.nodes.get(&target_id).map(
                            |entry| {
                                let props = (
                                    entry.user_volume.get(),
                                    entry.user_muted.get(),
                                );
                                if !props.1 {
                                    entry.self_ducking.set(true);
                                }
                                props
                            },
                        );
                        if let Some((vol, muted)) = duck_props {
                            st.saved_duck_props = Some(
                                (
                                    vol, muted,
                                ),
                            );
                            if !muted {
                                st.ducked_node_id = Some(target_id);
                            }
                        }
                    }

                    st.scratch_seq = st.scratch_seq.wrapping_add(1);
                    let _ = wd_tx.send(WatchdogCmd::Arm(st.scratch_seq));
                }
                Command::Shutdown => {
                    let mut st = state.borrow_mut();
                    finish_scratch(
                        &mut st,
                        &shared,
                        &wd_tx,
                        &scratch_active,
                        &player_ducked,
                    );
                    if let Some(ml) = mainloop_weak.upgrade() {
                        ml.quit();
                    }
                }
            }
        },
    );

    let _ = ready_tx.send(Ok(()));
    mainloop.run();

    drop(playback_listener);
    drop(playback);
    {
        let mut st = state.borrow_mut();
        finish_scratch(
            &mut st,
            &shared,
            &wd_tx,
            &scratch_active,
            &player_ducked,
        );
        st.active_capture = None;
        st.nodes.clear();
    }
    drop(_cmd_receiver);
    drop(_evt_receiver);
    drop(_registry_listener);
    let _ = wd_tx.send(WatchdogCmd::Quit);
    drop(wd_tx);
    if let Some(handle) = wd_thread {
        let _ = handle.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill_sine(dsp: &mut ScratchDsp, frames: usize, freq_hz: f32) {
        let mut buf = Vec::with_capacity(frames);
        for i in 0..frames {
            let t = i as f32 / SAMPLE_RATE as f32;
            let s = 0.5 * (2.0 * std::f32::consts::PI * freq_hz * t).sin();
            buf.push(
                (
                    s, -s,
                ),
            );
        }
        dsp.push_stereo_frames(&buf);
    }

    #[test]
    fn silence_is_rejected() {
        let mut dsp = ScratchDsp::new();
        dsp.push_stereo_frames(
            &vec![
                (
                    0.0, 0.0
                );
                SAMPLE_RATE / 2
            ],
        );
        assert!(
            !dsp.trigger_scratch(
                -1.0, 1.0
            )
        );
        assert!(dsp.is_idle());
    }

    #[test]
    fn insufficient_audio_is_rejected() {
        let mut dsp = ScratchDsp::new();
        fill_sine(
            &mut dsp,
            MIN_VALID_FRAMES - 10,
            440.0,
        );
        assert!(
            !dsp.trigger_scratch(
                1.0, 1.0
            )
        );
        assert!(dsp.is_idle());
    }

    #[test]
    fn backward_and_forward_scratch_produce_finite_audio_and_terminate() {
        for dir in [-1.0_f32, 1.0_f32] {
            let mut dsp = ScratchDsp::new();
            fill_sine(
                &mut dsp,
                RING_FRAMES,
                440.0,
            );
            assert!(
                dsp.trigger_scratch(
                    dir, 1.0
                )
            );
            assert!(!dsp.is_idle());

            let mut out = vec![0.0_f32; 256 * CHANNELS];
            let mut peak = 0.0_f32;
            let mut finished = false;
            let mut gains: Vec<f32> = Vec::new();
            let mut saw_negative_vel = false;
            let mut saw_positive_whip_vel = false;
            for _ in 0..200 {
                let ev = dsp.render(&mut out);
                if let Some(g) = ev.player_gain {
                    gains.push(g);
                }
                if dsp.velocity < -1.0 {
                    saw_negative_vel = true;
                }
                if dsp.velocity > 2.0 {
                    saw_positive_whip_vel = true;
                }
                for &s in &out {
                    assert!(s.is_finite());
                    assert!(s.abs() <= 1.0);
                    peak = peak.max(s.abs());
                }
                if ev.finished {
                    finished = true;
                    break;
                }
            }
            assert!(
                gains.iter().any(|&g| g > 0.05 && g < 0.95),
                "expected smooth intermediate player_gain steps for dir={dir}, got {gains:?}"
            );
            assert!(
                gains.iter().any(|&g| g <= 0.001),
                "expected player_gain to reach 0.0 for dir={dir}, got {gains:?}"
            );
            assert_eq!(
                gains.last().copied(),
                Some(1.0),
                "expected player_gain to finish at 1.0 for dir={dir}"
            );
            assert!(
                (dsp.velocity - 1.0).abs() < 0.05,
                "expected velocity to spin back to ~1.0 for dir={dir}, got {}",
                dsp.velocity
            );
            assert!(
                saw_negative_vel,
                "expected negative velocity for dir={dir}"
            );
            if dir > 0.0 {
                assert!(
                    saw_positive_whip_vel,
                    "expected positive whip velocity for forward scratch"
                );
            }
            assert!(
                peak > 0.05,
                "expected non-zero audio for dir={dir}"
            );
            assert!(
                finished,
                "expected scratch to terminate for dir={dir}"
            );
            assert!(dsp.is_idle());
        }
    }

    #[test]
    fn baby_scratch_opposite_impulses_and_wrap_stay_bounded() {
        let mut dsp = ScratchDsp::new();
        fill_sine(
            &mut dsp,
            RING_FRAMES,
            330.0,
        );
        assert!(
            dsp.trigger_scratch(
                -1.0, 1.8
            )
        );

        let mut out = vec![0.0_f32; 256 * CHANNELS];
        for step in 0..400 {
            if step == 10 || step == 25 || step == 40 {
                let dir = if step % 20 == 10 {
                    1.0
                } else {
                    -1.0
                };
                assert!(
                    dsp.trigger_scratch(
                        dir, 2.0
                    )
                );
            }
            let ev = dsp.render(&mut out);
            for &s in &out {
                assert!(s.is_finite());
                assert!(s.abs() <= 1.0);
            }
            if ev.finished {
                break;
            }
        }
        assert!(dsp.is_idle());
    }

    #[test]
    fn scroll_speed_scales_velocity_and_transition_timing() {
        let mut slow = ScratchDsp::new();
        fill_sine(
            &mut slow,
            RING_FRAMES,
            440.0,
        );
        assert!(
            slow.trigger_scratch(
                -1.0, 0.4
            )
        );
        let slow_fade_in = slow.fade_in_frames;

        let mut fast = ScratchDsp::new();
        fill_sine(
            &mut fast,
            RING_FRAMES,
            440.0,
        );
        assert!(
            fast.trigger_scratch(
                -1.0, 2.5
            )
        );
        let fast_fade_in = fast.fade_in_frames;

        assert!(
            fast_fade_in < slow_fade_in,
            "expected faster scroll ({fast_fade_in}) to have shorter fade_in than slow ({slow_fade_in})"
        );

        let mut out = vec![0.0_f32; 256 * CHANNELS];
        let mut slow_peak_vel = 0.0_f64;
        for _ in 0..200 {
            let ev = slow.render(&mut out);
            slow_peak_vel = slow_peak_vel.max(slow.velocity.abs());
            if ev.finished {
                break;
            }
        }

        let mut fast_peak_vel = 0.0_f64;
        for _ in 0..200 {
            let ev = fast.render(&mut out);
            fast_peak_vel = fast_peak_vel.max(fast.velocity.abs());
            if ev.finished {
                break;
            }
        }

        assert!(
            fast_peak_vel > slow_peak_vel + 1.5,
            "expected fast peak |vel| ({fast_peak_vel}) > slow ({slow_peak_vel})"
        );
    }

    #[test]
    fn reset_idle_discards_pending_scratch_audio() {
        let mut dsp = ScratchDsp::new();
        fill_sine(
            &mut dsp,
            RING_FRAMES,
            440.0,
        );
        assert!(
            dsp.trigger_scratch(
                1.0, 1.5,
            )
        );
        let mut out = vec![0.0_f32; 256 * CHANNELS];
        let ev = dsp.render(&mut out);
        assert!(!ev.finished);
        assert!(!dsp.is_idle());

        dsp.reset_idle();
        out.fill(1.0);
        let ev = dsp.render(&mut out);
        assert!(dsp.is_idle());
        assert!(out.iter().all(|&s| s == 0.0));
        assert!(ev.player_gain.is_none());
        assert!(!ev.finished);
    }

    #[test]
    fn forward_skip_scratch_ducks_after_fade_in_and_releases_before_end() {
        let mut dsp = ScratchDsp::new();
        fill_sine(
            &mut dsp,
            RING_FRAMES,
            440.0,
        );
        assert!(
            dsp.trigger_scratch(
                1.0, 1.5,
            )
        );
        assert!(!dsp.is_releasing());

        let mut out = vec![0.0_f32; 256 * CHANNELS];
        let mut ducked_at_frame = None;
        let mut released_at_frame = None;
        let mut finished_at_frame = None;
        let mut unducked_during_body = false;
        let mut total_rendered = 0_usize;
        let mut last_gain = 1.0_f32;

        for _ in 0..200 {
            let ev = dsp.render(&mut out);
            total_rendered += 256;
            if let Some(g) = ev.player_gain {
                last_gain = g;
                if g <= 0.001 && ducked_at_frame.is_none() {
                    ducked_at_frame = Some(total_rendered);
                }
            }
            if dsp.is_releasing() && released_at_frame.is_none() {
                released_at_frame = Some(total_rendered);
            }
            if ducked_at_frame.is_some()
                && released_at_frame.is_none()
                && !ev.finished
                && last_gain > 0.001
            {
                unducked_during_body = true;
            }
            if ev.finished {
                finished_at_frame = Some(total_rendered);
                break;
            }
        }

        let ducked = ducked_at_frame.expect("expected player_gain <= 0.001 after fade_in");
        let released = released_at_frame.expect("expected is_releasing() before end");
        let finished = finished_at_frame.expect("expected scratch to terminate");
        assert!(
            ducked <= dsp.fade_in_frames + 256,
            "expected duck within fade_in ({}), got {ducked}",
            dsp.fade_in_frames
        );
        assert!(
            !unducked_during_body,
            "expected player to remain ducked until release"
        );
        assert!(
            released < finished,
            "expected release ({released}) before finish ({finished})"
        );
        assert!(
            (last_gain - 1.0).abs() < 1e-4,
            "expected player_gain to end at 1.0, got {last_gain}"
        );
        assert!(dsp.is_idle());
    }

    #[test]
    #[ignore]
    fn live_pipewire_scratch_smoke() {
        use std::{sync::atomic::Ordering, time::Instant};

        test_diag::reset();
        let engine = DiscScratchEngine::new().expect("DiscScratchEngine::new");
        engine.set_target(
            "spotify".to_owned(),
            "Spotify".to_owned(),
        );
        thread::sleep(Duration::from_millis(450));

        let captured = test_diag::CAPTURED_FRAMES.load(Ordering::SeqCst);
        println!("captured_frames={captured}");
        assert!(
            captured >= MIN_VALID_FRAMES as u64,
            "expected >= {MIN_VALID_FRAMES} captured frames, got {captured}"
        );

        let t0 = Instant::now();
        engine.scratch(
            -1.0, 1.2,
        );
        let mut saw_ducked = false;
        while !test_diag::SCRATCH_FINISHED.load(Ordering::SeqCst)
            && t0.elapsed() < Duration::from_secs(2)
        {
            if engine.is_ducked() {
                saw_ducked = true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let elapsed = t0.elapsed();
        thread::sleep(Duration::from_millis(30));
        let ducked_after = engine.is_ducked();

        let triggered = test_diag::SCRATCH_TRIGGERED.load(Ordering::SeqCst);
        let rendered_frames = test_diag::RENDERED_FRAMES.load(Ordering::SeqCst);
        let rendered_peak = f32::from_bits(test_diag::RENDERED_PEAK_BITS.load(Ordering::SeqCst));
        let finished = test_diag::SCRATCH_FINISHED.load(Ordering::SeqCst);
        let mute_restored = test_diag::LAST_MUTE_RESTORED.load(Ordering::SeqCst);
        println!(
            "triggered={triggered} saw_ducked={saw_ducked} ducked_after={ducked_after} rendered_frames={rendered_frames} rendered_peak={rendered_peak} finished={finished} elapsed={elapsed:?} mute_restored={mute_restored}"
        );

        assert!(
            triggered,
            "expected scratch to trigger"
        );
        assert!(
            saw_ducked,
            "expected engine.is_ducked() to become true during scratch"
        );
        assert!(
            !ducked_after,
            "expected engine.is_ducked() to return to false after finish"
        );
        assert!(
            finished,
            "expected scratch to finish"
        );
        assert!(
            elapsed >= Duration::from_millis(200),
            "expected >=200ms real-time scratch playback, got {elapsed:?}"
        );
        assert!(
            rendered_peak > 0.01,
            "expected non-zero rendered playback peak, got {rendered_peak}"
        );
        assert!(
            mute_restored,
            "expected target node mute to be restored"
        );
    }
}
