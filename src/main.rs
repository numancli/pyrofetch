//! Pyrofetch: an animated front end for fastfetch.
//!
//! fastfetch supplies the facts (panel.jsonc). This program forges a ray-marched 3D
//! logo next to them, strikes it, and lets the shockwave burn the text into place.
//!
//! Everything solid is drawn with sextant blocks (2x3 pixels per cell) and everything
//! that glows with braille dots, so no background is painted around the logo and a
//! transparent terminal stays transparent.

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("Pyrofetch supports Linux and macOS only");

use std::f32::consts::PI;
use std::fmt::Write as _;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

// ───────────────────────────── tunables ─────────────────────────────

const T_FORGE: f32 = 0.25; // molten front starts climbing
const T_STRIKE: f32 = 1.75; // logo complete: flash, shockwave, sparks
const T_END: f32 = 4.6; // animation is over, the still frame remains
const YAW_REST: f32 = 0.42; // resting angle of the logo, radians
const PITCH: f32 = 0.10;
const WAVE_SPEED: f32 = 62.0; // shockwave, logo units per second
const GRAVITY: f32 = 26.0;
const BAR_TOTAL: Rgb = [58, 63, 72]; // display.bar.color.total in panel.jsonc

// ───────────────────────────── libc bits ─────────────────────────────

#[cfg(target_os = "linux")]
mod sys {
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Termios {
        pub flags: [u32; 4], // iflag, oflag, cflag, lflag
        line: u8,
        cc: [u8; 32],
        speed: [u32; 2],
    }
    pub type Nfds = u64;
    pub const TIOCGWINSZ: u64 = 0x5413;
    pub const ICANON: u32 = 0o2;
    pub const ECHO: u32 = 0o10;
}
#[cfg(target_os = "macos")]
mod sys {
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Termios {
        pub flags: [u64; 4], // iflag, oflag, cflag, lflag
        cc: [u8; 20],
        speed: [u64; 2],
    }
    pub type Nfds = u32;
    pub const TIOCGWINSZ: u64 = 0x4008_7468;
    pub const ICANON: u64 = 0x100;
    pub const ECHO: u64 = 0x8;
}
use sys::{Nfds, Termios, ECHO, ICANON, TIOCGWINSZ};

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}
extern "C" {
    fn ioctl(fd: i32, req: u64, ...) -> i32;
    fn poll(fds: *mut PollFd, n: Nfds, timeout: i32) -> i32;
    fn tcgetattr(fd: i32, t: *mut Termios) -> i32;
    fn tcsetattr(fd: i32, act: i32, t: *const Termios) -> i32;
    fn signal(sig: i32, handler: usize) -> usize;
}
static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn on_signal(_: i32) {
    STOP.store(true, Ordering::Relaxed);
}

/// columns, rows, height/width ratio of one cell
fn term_size() -> Option<(usize, usize, f32)> {
    if let Ok(s) = std::env::var("PYROFETCH_SIZE") {
        let (w, h) = s.split_once('x')?;
        return Some((w.parse().ok()?, h.parse().ok()?, 2.0));
    }
    let mut ws = [0u16; 4];
    if unsafe { ioctl(1, TIOCGWINSZ, ws.as_mut_ptr()) } != 0 || ws[0] == 0 || ws[1] == 0 {
        return None;
    }
    let mut aspect = 2.0;
    if ws[2] > 0 && ws[3] > 0 {
        let a = (ws[3] as f32 / ws[0] as f32) / (ws[2] as f32 / ws[1] as f32);
        if (1.4..3.0).contains(&a) {
            aspect = a;
        }
    }
    Some((ws[1] as usize, ws[0] as usize, aspect))
}

/// True when a key is waiting. It is left unread, so whatever was typed during the
/// intro still reaches the shell prompt afterwards.
fn key_waiting() -> bool {
    let mut p = PollFd { fd: 0, events: 1, revents: 0 };
    unsafe { poll(&mut p, 1, 0) > 0 && p.revents & 1 != 0 }
}

/// Puts the terminal back however the program ends.
struct TermGuard {
    saved: Option<Termios>,
    alt: bool,
}
impl TermGuard {
    fn new(alt: bool) -> Self {
        // plain integers, so all zeroes is a valid value
        let mut t: Termios = unsafe { std::mem::zeroed() };
        let ok = unsafe { tcgetattr(0, &mut t) } == 0;
        if ok {
            let mut raw = t;
            raw.flags[3] &= !(ICANON | ECHO);
            unsafe { tcsetattr(0, 0, &raw) };
        }
        for s in [1, 2, 15] {
            unsafe { signal(s, on_signal as *const () as usize) };
        }
        emit(if alt { "\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H" } else { "\x1b[?25l" });
        TermGuard { saved: ok.then_some(t), alt }
    }
}
impl Drop for TermGuard {
    fn drop(&mut self) {
        emit(if self.alt { "\x1b[0m\x1b[?1049l\x1b[?25h" } else { "\x1b[0m\x1b[?25h" });
        if let Some(t) = self.saved {
            unsafe { tcsetattr(0, 0, &t) };
        }
    }
}

fn emit(s: &str) {
    let mut o = std::io::stdout().lock();
    let _ = o.write_all(s.as_bytes());
    let _ = o.flush();
}

// ───────────────────────────── small maths ─────────────────────────────

type Rgb = [u8; 3];
type V3 = [f32; 3];

fn add(a: V3, b: V3) -> V3 {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}
fn mul(a: V3, k: f32) -> V3 {
    [a[0] * k, a[1] * k, a[2] * k]
}
fn dot(a: V3, b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn norm(a: V3) -> V3 {
    mul(a, 1.0 / dot(a, a).sqrt().max(1e-6))
}
fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}
fn mix3(a: V3, b: V3, t: f32) -> V3 {
    [mix(a[0], b[0], t), mix(a[1], b[1], t), mix(a[2], b[2], t)]
}
fn smooth(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
fn lerp_rgb(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    std::array::from_fn(|i| mix(a[i] as f32, b[i] as f32, t).round() as u8)
}
/// linear light -> sRGB with a soft shoulder
fn to_srgb(c: V3) -> Rgb {
    c.map(|v| {
        let v = v.max(0.0);
        let v = if v < 0.6 { v } else { 0.6 + 0.4 * (1.0 - (-(v - 0.6) / 0.4).exp()) };
        (v.powf(1.0 / 2.2) * 255.0).round() as u8
    })
}
fn hash(x: i32, y: i32, s: i32) -> f32 {
    let mut h = (x.wrapping_mul(374761393))
        .wrapping_add(y.wrapping_mul(668265263))
        .wrapping_add(s.wrapping_mul(1274126177)) as u32;
    h = (h ^ (h >> 13)).wrapping_mul(1274126177);
    h ^= h >> 16;
    (h & 0xffffff) as f32 / 16777216.0
}
fn noise(x: f32, y: f32, s: i32) -> f32 {
    let (xi, yi) = (x.floor(), y.floor());
    let (fx, fy) = (smooth(0.0, 1.0, x - xi), smooth(0.0, 1.0, y - yi));
    let (xi, yi) = (xi as i32, yi as i32);
    mix(
        mix(hash(xi, yi, s), hash(xi + 1, yi, s), fx),
        mix(hash(xi, yi + 1, s), hash(xi + 1, yi + 1, s), fx),
        fy,
    )
}
struct Rng(u32);
impl Rng {
    fn f(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 >> 8) as f32 / 16777216.0
    }
    fn range(&mut self, a: f32, b: f32) -> f32 {
        a + (b - a) * self.f()
    }
}

/// Light given off by hot metal, linear. 0 = cold, 1 = white hot.
fn glow(h: f32) -> V3 {
    const STOPS: [(f32, V3); 6] = [
        (0.0, [0.0, 0.0, 0.0]),
        (0.22, [0.16, 0.006, 0.010]),
        (0.45, [0.72, 0.045, 0.040]),
        (0.65, [1.05, 0.22, 0.050]),
        (0.85, [1.25, 0.66, 0.20]),
        (1.0, [1.5, 1.25, 0.85]),
    ];
    let h = h.clamp(0.0, 1.0);
    for w in STOPS.windows(2) {
        if h <= w[1].0 {
            return mix3(w[0].1, w[1].1, (h - w[0].0) / (w[1].0 - w[0].0));
        }
    }
    STOPS[5].1
}
fn glow_rgb(h: f32) -> Rgb {
    to_srgb(glow(h))
}

// ───────────────────────────── the logo as a distance field ─────────────────────────────

const GRID: usize = 208;
const SPAN: f32 = 26.0; // the field covers -13..13 on both axes

#[derive(Clone, Copy, PartialEq)]
enum Logo {
    Arch,
    Apple,
}

impl Logo {
    /// $PYROFETCH_LOGO, or the mark of the system this was built for.
    fn pick() -> Logo {
        match std::env::var("PYROFETCH_LOGO").as_deref() {
            Ok("arch") => Logo::Arch,
            Ok("apple") => Logo::Apple,
            _ if cfg!(target_os = "macos") => Logo::Apple,
            _ => Logo::Arch,
        }
    }
}

struct Field {
    grid: Vec<f32>,
    logo: Logo,
}

impl Field {
    /// Signed distance to the logo outline (negative inside), sampled on a grid.
    fn build(logo: Logo) -> Field {
        let shapes = match logo {
            Logo::Arch => vec![arch_outline()],
            Logo::Apple => apple_outline(),
        };
        let mut g = vec![0f32; GRID * GRID];
        std::thread::scope(|s| {
            for (band, rows) in g.chunks_mut(GRID * GRID / 4).enumerate() {
                let shapes = &shapes;
                s.spawn(move || {
                    for (i, out) in rows.iter_mut().enumerate() {
                        let gy = band * (GRID / 4) + i / GRID;
                        let cell = |v: usize| v as f32 / (GRID - 1) as f32 * SPAN - SPAN / 2.0;
                        let (x, y) = (cell(i % GRID), cell(gy));
                        // the shapes do not overlap, so the nearest one decides
                        *out = shapes.iter().map(|s| polygon_distance(s, x, y)).fold(f32::MAX, f32::min);
                    }
                });
            }
        });
        Field { grid: g, logo }
    }
    /// Half thickness of the solid at signed distance `d` from the outline.
    fn thickness(&self, d: f32) -> f32 {
        let rise = 0.62 * (-d).max(0.0);
        0.75 + match self.logo {
            Logo::Arch => rise,
            // no narrow limbs to ridge: swell quickly, then level off like a cushion
            Logo::Apple => 2.4 * (1.0 - (-rise / 2.4).exp()),
        }
    }
    fn at(&self, x: f32, y: f32) -> f32 {
        let k = (GRID - 1) as f32 / SPAN;
        let m = GRID as f32 - 1.001;
        let (gx, gy) = (((x + SPAN / 2.0) * k).clamp(0.0, m), ((y + SPAN / 2.0) * k).clamp(0.0, m));
        let (ix, iy) = (gx as usize, gy as usize);
        let (fx, fy) = (gx - ix as f32, gy - iy as f32);
        let p = iy * GRID + ix;
        let g = &self.grid;
        mix(mix(g[p], g[p + 1], fx), mix(g[p + GRID], g[p + GRID + 1], fx), fy)
    }
}

fn arch_outline() -> Vec<(f32, f32)> {
    // Relative cubic segments of the Arch Linux mark on a 24x24 canvas.
    const START: (f32, f32) = (11.39, 0.605);
    const SEGS: [[f32; 6]; 16] = [
        [-1.014, 2.487, -1.626, 4.115, -2.755, 6.527],
        [0.693, 0.734, 1.543, 1.589, 2.923, 2.554],
        [-1.484, -0.61, -2.496, -1.224, -3.252, -1.86],
        [-1.446, 3.016, -3.710, 7.312, -8.306, 15.569],
        [3.612, -2.085, 6.412, -3.37, 9.021, -3.862],
        [-0.12, -0.50, -0.175, -1.02, -0.171, -1.547],
        [0.001, -0.04, 0.002, -0.08, 0.003, -0.115],
        [0.058, -2.315, 1.261, -4.095, 2.687, -3.973],
        [1.426, 0.120, 2.534, 2.096, 2.478, 4.409],
        [-0.010, 0.43, -0.06, 0.85, -0.146, 1.243],
        [2.58, 0.505, 5.352, 1.787, 8.914, 3.844],
        [-0.702, -1.293, -1.33, -2.459, -1.929, -3.57],
        [-0.943, -0.73, -1.926, -1.682, -3.933, -2.713],
        [1.38, 0.359, 2.367, 0.772, 3.137, 1.234],
        [-6.09, -11.334, -6.582, -12.84, -8.67, -17.74],
        [0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    ];
    trace_cubics(START, &SEGS)
}

/// The Apple mark: body and leaf.
fn apple_outline() -> Vec<Vec<(f32, f32)>> {
    const BODY: [[f32; 6]; 12] = [
        [-0.948, 0.0, -2.415, -1.078, -3.96, -1.04],
        [-2.04, 0.027, -3.91, 1.183, -4.961, 3.014],
        [-2.117, 3.675, -0.546, 9.103, 1.519, 12.09],
        [1.013, 1.454, 2.208, 3.09, 3.792, 3.039],
        [1.52, -0.065, 2.09, -0.987, 3.935, -0.987],
        [1.831, 0.0, 2.35, 0.987, 3.96, 0.948],
        [1.637, -0.026, 2.676, -1.48, 3.676, -2.948],
        [1.156, -1.688, 1.636, -3.325, 1.662, -3.415],
        [-0.039, -0.013, -3.182, -1.221, -3.22, -4.857],
        [-0.026, -3.04, 2.48, -4.494, 2.597, -4.559],
        [-1.429, -2.09, -3.623, -2.324, -4.39, -2.376],
        [-2.0, -0.156, -3.675, 1.09, -4.61, 1.09],
    ];
    const LEAF: [[f32; 6]; 4] = [
        [0.843, -1.012, 1.4, -2.427, 1.245, -3.83],
        [-1.207, 0.052, -2.662, 0.805, -3.532, 1.818],
        [-0.78, 0.896, -1.454, 2.338, -1.273, 3.714],
        [1.338, 0.104, 2.715, -0.688, 3.559, -1.701],
    ];
    vec![trace_cubics((12.152, 6.896), &BODY), trace_cubics((15.53, 3.83), &LEAF)]
}

/// Flattens relative cubic segments on a 24x24 canvas into a polygon around the origin.
fn trace_cubics(start: (f32, f32), segs: &[[f32; 6]]) -> Vec<(f32, f32)> {
    let (mut x, mut y) = start;
    let mut pts = vec![];
    for s in segs {
        for i in 0..10 {
            let t = i as f32 / 10.0;
            let u = 1.0 - t;
            let (b1, b2, b3) = (3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            let px = x + b1 * s[0] + b2 * s[2] + b3 * s[4];
            let py = y + b1 * s[1] + b2 * s[3] + b3 * s[5];
            pts.push((px - 12.0, 12.0 - py));
        }
        x += s[4];
        y += s[5];
    }
    pts
}

fn polygon_distance(pts: &[(f32, f32)], x: f32, y: f32) -> f32 {
    let mut best = f32::MAX;
    let mut inside = false;
    for i in 0..pts.len() {
        let (ax, ay) = pts[i];
        let (bx, by) = pts[(i + 1) % pts.len()];
        let (ex, ey) = (bx - ax, by - ay);
        let (wx, wy) = (x - ax, y - ay);
        let l = ex * ex + ey * ey;
        let t = if l > 0.0 { ((wx * ex + wy * ey) / l).clamp(0.0, 1.0) } else { 0.0 };
        let (dx, dy) = (wx - ex * t, wy - ey * t);
        best = best.min(dx * dx + dy * dy);
        if (ay > y) != (by > y) && x < ex * (y - ay) / (by - ay) + ax {
            inside = !inside;
        }
    }
    if inside { -best.sqrt() } else { best.sqrt() }
}

// ───────────────────────────── scene state at one instant ─────────────────────────────

struct Pose {
    yaw: f32,
    front: f32,  // height of the molten edge; nothing exists above it
    flash: f32,  // whole-body heat right after a strike
    ember: f32,  // heat that lingers in the feet
    glint: f32,  // position of the light band sweeping over the face
    time: f32,
}

impl Pose {
    fn intro(t: f32) -> Pose {
        let u = (t / (T_END - 0.7)).clamp(0.0, 1.0);
        let ease = 1.0 - (1.0 - u).powi(3);
        let climb = ((t - T_FORGE) / (T_STRIKE - T_FORGE)).clamp(0.0, 1.0);
        let since = t - T_STRIKE;
        Pose {
            yaw: YAW_REST - (1.0 - ease) * PI * 3.0,
            front: if t < T_FORGE { -99.0 } else { mix(-12.0, 12.6, climb.powf(0.9)) + since.max(0.0) * 26.0 },
            flash: if since > 0.0 { (-since / 0.30).exp() } else { 0.0 },
            ember: mix(0.75, 0.58, smooth(T_STRIKE, T_END, t)),
            glint: mix(-22.0, 24.0, (t - (T_END - 1.05)) / 0.9),
            time: t.min(T_END),
        }
    }
}

struct Pixel {
    c: V3,
    a: f32,
}

struct Tracer<'a> {
    f: &'a Field,
    p: &'a Pose,
    sy: f32,
    cy: f32,
    sp: f32,
    cp: f32,
}

impl<'a> Tracer<'a> {
    fn new(f: &'a Field, p: &'a Pose) -> Self {
        Tracer { f, p, sy: p.yaw.sin(), cy: p.yaw.cos(), sp: PITCH.sin(), cp: PITCH.cos() }
    }
    // view -> object space and back
    fn inv(&self, v: V3) -> V3 {
        let (y, z) = (v[1] * self.cp + v[2] * self.sp, -v[1] * self.sp + v[2] * self.cp);
        [v[0] * self.cy - z * self.sy, y, v[0] * self.sy + z * self.cy]
    }
    fn fwd(&self, v: V3) -> V3 {
        let (x, z) = (v[0] * self.cy + v[2] * self.sy, -v[0] * self.sy + v[2] * self.cy);
        [x, v[1] * self.cp - z * self.sp, v[1] * self.sp + z * self.cp]
    }
    fn edge(&self, x: f32, z: f32) -> f32 {
        self.p.front + (noise(x * 0.55 + 9.0, z * 0.5 + self.p.time * 5.0, 3) - 0.5) * 3.4
    }
    /// Chiselled solid: thickness grows with the distance from the outline, so the
    /// faces meet in a ridge along the middle of every limb.
    fn dist(&self, p: V3) -> f32 {
        let d = self.f.at(p[0], p[1]);
        let h = self.f.thickness(d);
        let body = d.max((p[2].abs() - h) * 0.85);
        if self.p.front > 16.0 { body } else { body.max((p[1] - self.edge(p[0], p[2])) * 0.7) }
    }
    fn trace(&self, sx: f32, sy: f32) -> Option<V3> {
        const CAM: f32 = 58.0;
        let o = self.inv([0.0, 0.0, CAM]);
        let dir = norm(self.inv([sx, sy, -CAM]));
        // clip the ray to the bounding box
        let (mut t0, mut t1) = (0.0f32, 1e9f32);
        for (i, b) in IntoIterator::into_iter([12.3f32, 11.7, 3.6]).enumerate() {
            let k = 1.0 / if dir[i].abs() < 1e-6 { 1e-6 } else { dir[i] };
            let (a, c) = ((-b - o[i]) * k, (b - o[i]) * k);
            t0 = t0.max(a.min(c));
            t1 = t1.min(a.max(c));
        }
        let mut t = t0;
        for _ in 0..56 {
            if t > t1 {
                return None;
            }
            let p = add(o, mul(dir, t));
            let d = self.dist(p);
            if d < 0.03 {
                return Some(self.shade(p, dir));
            }
            t += (d * 0.9).max(0.03);
        }
        None
    }
    fn shade(&self, p: V3, dir: V3) -> V3 {
        const E: f32 = 0.16;
        let g = |i: usize| {
            let (mut a, mut b) = (p, p);
            a[i] += E;
            b[i] -= E;
            self.dist(a) - self.dist(b)
        };
        let on = norm([g(0), g(1), g(2)]);
        let n = self.fwd(on);
        let v = mul(self.fwd(dir), -1.0);
        let face = smooth(0.25, 0.6, on[2].abs());

        // crimson lacquer on the faces, gunmetal on the cut sides
        let base = mix3([0.050, 0.056, 0.072], [0.52, 0.016, 0.030], face);
        let key = norm([-0.55, 0.62, 0.62]);
        let fill = norm([0.75, -0.1, 0.5]);
        let kd = dot(n, key).max(0.0);
        let fd = dot(n, fill).max(0.0);
        let mut c = mul(base, 0.10 + 1.15 * kd + 0.16 * fd);

        // reflections of an imaginary studio: one tall soft box, one low strip
        let r = add(mul(n, 2.0 * dot(n, v)), mul(v, -1.0));
        let boxy = smooth(0.35, 0.75, dot(r, key)).powi(2);
        let strip = smooth(0.10, 0.0, (r[1] + 0.25).abs()) * smooth(-0.2, 0.5, r[0]);
        // polished metal tints what it reflects
        let tint = mix3([0.62, 0.68, 0.80], [1.0, 0.085, 0.105], face);
        c = add(c, mul(tint, boxy * mix(0.30, 0.55, face)));
        c = add(c, mul([1.0, 0.12, 0.16], strip * 0.22));
        let half = norm(add(key, v));
        c = add(c, mul([1.0, 0.62, 0.56], dot(n, half).max(0.0).powi(90) * 0.55));
        let rim = (1.0 - dot(n, v).max(0.0)).powi(3) * smooth(-0.3, 0.7, n[0]);
        c = add(c, mul([0.95, 0.06, 0.10], rim * 0.75));

        // the key light hangs above, so the piece falls into shadow towards the floor
        let s = self.fwd(p);
        c = mul(c, mix(0.34, 1.12, smooth(-13.0, 9.0, s[1] - s[0] * 0.25)));

        // light band that sweeps over the finished piece
        let band = (-(s[0] + s[1] * 0.55 - self.p.glint).powi(2) / 2.6).exp();
        c = add(c, mul([1.0, 0.80, 0.74], band * (0.20 + 0.55 * kd)));

        // heat: brightest at the molten edge, patchy as it cools, lingering in the feet
        let patch = noise(p[0] * 0.8, p[1] * 0.8 - self.p.time * 0.5, 7);
        let below = (self.edge(p[0], p[2]) - p[1]).max(0.0);
        let edge = (-below / mix(1.8, 6.5, patch)).exp() * 1.05;
        let feet = smooth(-6.5, -12.5, p[1] + (patch - 0.5) * 5.0) * self.p.ember;
        let h = edge.max(self.p.flash * mix(0.75, 1.1, patch)).max(feet);
        add(mul(c, 1.0 - 0.6 * h.min(1.0)), glow(h))
    }
}

// ───────────────────────────── cells ─────────────────────────────

#[derive(Clone, Copy, PartialEq)]
struct Cell {
    ch: char,
    fg: Rgb,
    bg: Option<Rgb>,
    bold: bool,
}
const EMPTY: Cell = Cell { ch: ' ', fg: [0; 3], bg: None, bold: false };

fn block_char(mask: usize, rows: usize) -> char {
    if rows == 2 {
        return [' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█'][mask];
    }
    match mask {
        0 => ' ',
        21 => '▌',
        42 => '▐',
        63 => '█',
        m => char::from_u32(0x1FB00 + m as u32 - 1 - (m > 21) as u32 - (m > 42) as u32).unwrap(),
    }
}

/// Best two-colour approximation of one cell's pixels.
fn fit_cell(px: &[Pixel], rows: usize) -> Cell {
    let n = px.len();
    let solid = (0..n).filter(|&i| px[i].a >= 0.5).fold(0usize, |m, i| m | 1 << i);
    if solid == 0 {
        return EMPTY;
    }
    let col: [V3; 6] = std::array::from_fn(|i| {
        if i < n && px[i].a > 0.0 { to_srgb(mul(px[i].c, 1.0 / px[i].a)).map(|v| v as f32) } else { [0.0; 3] }
    });
    let mean = |mask: usize| {
        let k = mask.count_ones().max(1) as f32;
        mul((0..n).filter(|i| mask >> i & 1 == 1).fold([0.0; 3], |s, i| add(s, col[i])), 1.0 / k)
    };
    let rgb = |c: V3| c.map(|v| v.round() as u8);
    let full = (1usize << n) - 1;
    if solid != full {
        return Cell { ch: block_char(solid, rows), fg: rgb(mean(solid)), bg: None, bold: false };
    }
    // the split that maximises between-group variance has the least error
    let all = mean(full);
    let (mut best, mut pick) = (0.0, full);
    for m in 1..full / 2 + 1 {
        let (a, b) = (mean(m), mean(full ^ m));
        let k = m.count_ones() as f32;
        let (da, db) = (add(a, mul(all, -1.0)), add(b, mul(all, -1.0)));
        let e = k * dot(da, da) + (n as f32 - k) * dot(db, db);
        if e > best {
            best = e;
            pick = m;
        }
    }
    if best < 12.0 {
        return Cell { ch: '█', fg: rgb(all), bg: None, bold: false };
    }
    Cell { ch: block_char(pick, rows), fg: rgb(mean(pick)), bg: Some(rgb(mean(full ^ pick))), bold: false }
}

// ───────────────────────────── the fastfetch panel ─────────────────────────────

type Line = Vec<Cell>;

/// The panel used until the user has one of their own.
#[cfg(not(target_os = "macos"))]
const DEFAULT_PANEL: &str = include_str!("../panel.jsonc");
#[cfg(target_os = "macos")]
const DEFAULT_PANEL: &str = include_str!("../panel.macos.jsonc");

/// $PYROFETCH_CONFIG, or ~/.config/pyrofetch/panel.jsonc, which is created on first run.
fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("PYROFETCH_CONFIG") {
        return p.into();
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
    let dir = base.join("pyrofetch");
    let file = dir.join("panel.jsonc");
    if !file.exists() {
        let written = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&file, DEFAULT_PANEL));
        if let Err(e) = written {
            eprintln!("pyrofetch: cannot write {}: {e}", file.display());
        }
    }
    file
}

fn fastfetch() -> Command {
    let mut c = Command::new("fastfetch");
    c.arg("-c").arg(config_path()).args(["--logo", "none", "--pipe", "false"]);
    c
}

fn read_panel() -> Vec<Line> {
    // fastfetch reports its parent process as the shell unless it is a known wrapper
    // such as `time`. Borrow that name while it runs so your real shell is shown.
    // (Written through /proc because live mode calls this from a second thread.)
    #[cfg(target_os = "linux")]
    let comm = format!("/proc/{0}/task/{0}/comm", std::process::id());
    #[cfg(target_os = "linux")]
    let _ = std::fs::write(&comm, "time");
    let mut cmd = fastfetch();
    // macOS has no /proc to do that with, but fastfetch can be told to look further up
    #[cfg(target_os = "macos")]
    cmd.env("FFTS_IGNORE_PARENT", "1");
    let out = cmd.stdin(Stdio::null()).stderr(Stdio::null()).output();
    #[cfg(target_os = "linux")]
    let _ = std::fs::write(&comm, "pyrofetch");
    match out {
        Ok(o) => parse_ansi(&String::from_utf8_lossy(&o.stdout)),
        Err(_) => vec![],
    }
}

const TEXT: Rgb = [201, 204, 209];
const ANSI16: [Rgb; 16] = [
    [14, 16, 20], [217, 43, 58], [111, 143, 120], [201, 161, 90],
    [107, 127, 153], [138, 122, 153], [111, 146, 150], [201, 204, 209],
    [58, 63, 72], [240, 74, 88], [143, 176, 154], [224, 185, 108],
    [140, 160, 187], [168, 152, 182], [143, 178, 182], [236, 238, 241],
];

fn parse_ansi(s: &str) -> Vec<Line> {
    let mut lines = vec![];
    let (mut fg, mut bold) = (TEXT, false);
    for raw in s.lines() {
        let mut line = vec![];
        let mut it = raw.chars().peekable();
        while let Some(c) = it.next() {
            if c != '\x1b' {
                if !c.is_control() && !matches!(c, '\u{fe00}'..='\u{fe0f}' | '\u{200b}'..='\u{200f}' | '\u{300}'..='\u{36f}') {
                    line.push(Cell { ch: c, fg, bg: None, bold });
                }
                continue;
            }
            match it.next() {
                Some('[') => {}
                Some(']') => {
                    // OSC, e.g. a hyperlink: skip to BEL or ST
                    while let Some(c) = it.next() {
                        if c == '\x07' || (c == '\x1b' && it.next().is_some()) {
                            break;
                        }
                    }
                    continue;
                }
                _ => continue,
            }
            let mut arg = String::new();
            let mut fin = ' ';
            for c in it.by_ref() {
                if ('@'..='~').contains(&c) {
                    fin = c;
                    break;
                }
                arg.push(c);
            }
            if fin == 'C' {
                let n = arg.parse().unwrap_or(1usize).min(200);
                line.extend(std::iter::repeat_n(EMPTY, n));
            }
            if fin != 'm' {
                continue;
            }
            let v: Vec<u16> = arg.split([';', ':']).map(|p| p.parse().unwrap_or(0)).collect();
            let mut i = 0;
            while i < v.len() {
                match v[i] {
                    0 => (fg, bold) = (TEXT, false),
                    1 => bold = true,
                    22 => bold = false,
                    39 => fg = TEXT,
                    n @ 30..=37 => fg = ANSI16[n as usize - 30],
                    n @ 90..=97 => fg = ANSI16[n as usize - 82],
                    38 if v.get(i + 1) == Some(&2) && v.len() > i + 4 => {
                        fg = [v[i + 2] as u8, v[i + 3] as u8, v[i + 4] as u8];
                        i += 4;
                    }
                    38 if v.get(i + 1) == Some(&5) && v.len() > i + 2 => {
                        let n = v[i + 2] as usize;
                        fg = match n {
                            0..=15 => ANSI16[n],
                            16..=231 => [(n - 16) / 36, (n - 16) / 6 % 6, (n - 16) % 6]
                                .map(|k| if k == 0 { 0 } else { (55 + 40 * k) as u8 }),
                            _ => [(8 + 10 * (n.min(255) - 232)) as u8; 3],
                        };
                        i += 2;
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        while line.last().is_some_and(|c| c.ch == ' ') {
            line.pop();
        }
        lines.push(line);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

/// Fits the panel to the terminal: blank lines go first when it is short, and the
/// gauges shrink to half length when it is narrow, which leaves the logo more room.
fn fit_panel(panel: &[Line], w: usize, h: usize) -> Vec<Line> {
    let mut p = panel.to_vec();
    if p.len() > h {
        p.retain(|l| !l.is_empty());
    }
    let pw = p.iter().map(|l| l.len()).max().unwrap_or(0);
    if w < pw + 46 {
        for l in &mut p {
            if let Some(s) = l.iter().position(|c| c.ch == '━') {
                let n = l[s..].iter().take_while(|c| c.ch == '━').count();
                let mut i = 0;
                l.retain(|_| {
                    i += 1;
                    !(s..s + n).contains(&(i - 1)) || (i - 1 - s) % 2 == 0
                });
            }
        }
    }
    p
}

/// "load" row for live mode, styled like the fastfetch gauges.
fn load_line(load: f32, temp: Option<f32>) -> Line {
    let n = (load * 12.0).round() as usize;
    let col = if load < 0.5 { [143, 176, 154] } else if load < 0.8 { [224, 185, 108] } else { [240, 74, 88] };
    let mut s = String::from("\x1b[38;2;217;43;58m󰈸  \x1b[38;2;140;150;166mload     ");
    let _ = write!(s, "\x1b[38;2;{};{};{}m{}", col[0], col[1], col[2], "━".repeat(n));
    let _ = write!(s, "\x1b[38;2;58;63;72m{}", "━".repeat(12 - n));
    let _ = write!(s, "\x1b[38;2;{};{};{}m {:.0}%\x1b[0m", col[0], col[1], col[2], load * 100.0);
    if let Some(t) = temp {
        let _ = write!(s, " · {t:.0}°C");
    }
    parse_ansi(&s).pop().unwrap_or_default()
}

// ───────────────────────────── layout ─────────────────────────────

struct Layout {
    w: usize,
    h: usize,
    logo: Option<(usize, usize, usize, usize)>, // x, y, cols, rows
    px: usize,                                  // panel origin
    py: usize,
    unit_x: f32, // logo units per column / per row
    unit_y: f32,
}

impl Layout {
    fn new(w: usize, h: usize, aspect: f32, panel: &[Line], center: bool) -> Layout {
        let pw = panel.iter().map(|l| l.len()).max().unwrap_or(0);
        let ph = panel.len();
        const MARGIN: usize = 2;
        const GAP: usize = 4;
        let room = w.saturating_sub(pw + MARGIN + GAP + 1);
        // rows wanted by the logo, then limited by the width that is left
        let want = if center { h.saturating_sub(4).clamp(12, 30) } else { ph.clamp(12, 24) };
        let cols_for = |r: usize| (r as f32 * aspect).round() as usize;
        let mut rows = want;
        while rows > 0 && cols_for(rows) > room {
            rows -= 1;
        }
        // too narrow for a decent logo beside the panel: put it on top if there is height
        let spare = h.saturating_sub(ph + if center { 3 } else { 4 });
        let mut tall = spare.min(20);
        while tall > 0 && cols_for(tall) + 2 > w {
            tall -= 1;
        }
        if rows < 13 && tall >= 10 {
            let cols = cols_for(tall);
            let unit_y = 25.6 / tall as f32;
            let px = if center { w.saturating_sub(pw) / 2 } else { MARGIN.min(w.saturating_sub(pw)) };
            let height = if center { h } else { tall + 1 + ph };
            let y0 = if center { (spare - tall) / 2 } else { 0 };
            return Layout {
                w,
                h: height,
                logo: Some(((px + pw / 2).saturating_sub(cols / 2), y0, cols, tall)),
                px,
                py: y0 + tall + 1,
                unit_x: unit_y / aspect,
                unit_y,
            };
        }
        let ok = rows >= 9;
        let cols = if ok { cols_for(rows) } else { 0 };
        let block = if ok { cols + GAP + pw } else { pw };
        let x0 = if center { w.saturating_sub(block) / 2 } else { MARGIN };
        let height = if center { h } else { ph.max(if ok { rows } else { 0 }) };
        let unit_y = 25.6 / rows.max(1) as f32;
        Layout {
            w,
            h: height,
            logo: ok.then_some((x0, (height - rows.min(height)) / 2, cols, rows)),
            px: if ok { x0 + cols + GAP } else { x0 },
            py: height.saturating_sub(ph) / 2,
            unit_x: unit_y / aspect,
            unit_y,
        }
    }
    /// centre of the logo in cells
    fn heart(&self) -> (f32, f32) {
        match self.logo {
            Some((x, y, c, r)) => (x as f32 + c as f32 / 2.0, y as f32 + r as f32 / 2.0 - 0.012 * r as f32),
            None => (0.0, self.h as f32 / 2.0),
        }
    }
    fn floor(&self) -> f32 {
        -12.1
    }
}

// ───────────────────────────── sparks ─────────────────────────────

#[derive(Clone, Copy)]
enum Kind {
    Drawn, // pulled in to feed the forge
    Spark, // thrown out, falls and bounces
    Ember, // drifts up
}
struct Particle {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    age: f32,
    life: f32,
    heat: f32,
    kind: Kind,
}

struct World {
    ps: Vec<Particle>,
    rng: Rng,
    acc: f32,
}

impl World {
    fn new() -> World {
        World { ps: vec![], rng: Rng(0x1A2C_AB1E), acc: 0.0 }
    }
    fn strike(&mut self, f: &Field, yaw: f32) {
        for _ in 0..230 {
            // start on the silhouette so the burst has the logo's shape
            let (mut x, mut y) = (0.0, 0.0);
            for _ in 0..20 {
                x = self.rng.range(-12.0, 12.0);
                y = self.rng.range(-11.4, 11.4);
                if (-0.9..0.2).contains(&f.at(x, y)) {
                    break;
                }
            }
            x *= yaw.cos();
            let a = y.atan2(x) + self.rng.range(-0.5, 0.5);
            let v = self.rng.range(6.0, 40.0);
            let life = self.rng.range(0.5, 1.7);
            self.ps.push(Particle {
                x, y, vx: a.cos() * v, vy: a.sin() * v * 0.8 + 5.0, age: 0.0, life, heat: 1.0, kind: Kind::Spark,
            });
        }
    }
    /// `feed`: strength of the inward pull, `rise`: embers per second
    fn step(&mut self, dt: f32, l: &Layout, f: &Field, pose: &Pose, feed: f32, rise: f32) {
        let (hx, _) = l.heart();
        let left = -hx * l.unit_x;
        let right = (l.w as f32 - hx) * l.unit_x;
        let top = l.h as f32 * l.unit_y / 2.0;
        let front = pose.front.clamp(-11.5, 11.0);
        let forging = pose.front > -20.0 && pose.front < 12.5;

        self.acc += dt * (feed * 210.0 + rise);
        while self.acc >= 1.0 {
            self.acc -= 1.0;
            let r = &mut self.rng;
            if r.f() * (feed * 210.0 + rise) < rise {
                let x = r.range(-10.5, 10.5);
                let (vx, vy, life, heat) = (r.range(-1.0, 1.0), r.range(3.0, 8.0), r.range(0.8, 2.4), r.range(0.55, 0.85));
                self.ps.push(Particle { x, y: l.floor() + 0.4, vx, vy, age: 0.0, life, heat, kind: Kind::Ember });
            } else if r.f() < 0.62 {
                let x = r.range(left, right.min(44.0));
                let y = r.range(-top, top * 0.9);
                let (vx, vy) = (r.range(-6.0, 6.0), r.range(-2.0, 10.0));
                self.ps.push(Particle { x, y, vx, vy, age: 0.0, life: 1.3, heat: 0.6, kind: Kind::Drawn });
            } else if forging {
                for _ in 0..12 {
                    let x = r.range(-12.0, 12.0);
                    if f.at(x, front) < 0.0 {
                        let (vx, vy, life) = (r.range(-13.0, 13.0), r.range(3.0, 17.0), r.range(0.25, 0.8));
                        self.ps.push(Particle {
                            x: x * pose.yaw.cos(), y: front, vx, vy, age: 0.0, life, heat: 0.95, kind: Kind::Spark,
                        });
                        break;
                    }
                }
            }
        }
        let floor = l.floor();
        self.ps.retain_mut(|p| {
            p.age += dt;
            match p.kind {
                Kind::Spark => {
                    p.vy -= GRAVITY * dt;
                    p.vx *= 1.0 - 1.1 * dt;
                    if p.y < floor && p.vy < 0.0 {
                        p.y = floor;
                        p.vy *= -0.38;
                        p.vx *= 0.7;
                    }
                }
                Kind::Ember => {
                    let sway = noise(p.y * 0.35, p.x * 0.35 + pose.time, 11) - 0.5;
                    p.vx += sway * 26.0 * dt;
                    p.vx *= 1.0 - 1.5 * dt;
                }
                Kind::Drawn => {
                    let (dx, dy) = (-p.x, front - p.y);
                    let d = (dx * dx + dy * dy).sqrt().max(0.5);
                    if d < 1.8 {
                        return false;
                    }
                    let pull = 95.0 * dt;
                    p.vx += (dx / d - dy / d * 0.35) * pull;
                    p.vy += (dy / d + dx / d * 0.35) * pull;
                    p.vx *= 1.0 - 2.2 * dt;
                    p.vy *= 1.0 - 2.2 * dt;
                }
            }
            p.x += p.vx * dt;
            p.y += p.vy * dt;
            p.age < p.life
        });
    }
}

// ───────────────────────────── one frame ─────────────────────────────

const BAYER: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

struct Frame<'a> {
    l: &'a Layout,
    f: &'a Field,
    pose: &'a Pose,
    world: &'a World,
    panel: &'a [Line],
    wave: f32,   // seconds since the last strike (negative: not yet)
    reveal: f32, // seconds since the text wave started; large = fully shown
    rows: usize, // pixel rows per cell: 3 = sextants, 2 = quadrants
    floor: f32,  // brightness of the light pool under the logo
}

impl Frame<'_> {
    fn render(&self) -> Vec<Cell> {
        let l = self.l;
        let mut grid = vec![EMPTY; l.w * l.h];
        self.draw_logo(&mut grid);
        self.draw_dots(&mut grid);
        self.draw_text(&mut grid);
        grid
    }

    fn draw_logo(&self, grid: &mut [Cell]) {
        let l = self.l;
        let Some((lx, ly, cols, rows)) = l.logo else { return };
        if self.pose.front < -20.0 {
            return;
        }
        let tr = Tracer::new(self.f, self.pose);
        let (hx, hy) = l.heart();
        let sub = self.rows;
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).min(4);
        // rows are dealt out like cards so the workers finish together
        std::thread::scope(|s| {
            let mut decks: Vec<Vec<(usize, &mut [Cell])>> = (0..workers).map(|_| vec![]).collect();
            for (y, row) in grid.chunks_mut(l.w).enumerate() {
                if (ly..ly + rows).contains(&y) {
                    decks[y % workers].push((y, row));
                }
            }
            for deck in decks {
                let tr = &tr;
                s.spawn(move || {
                    for (y, row) in deck {
                        for x in lx..(lx + cols).min(l.w) {
                            let px: [Pixel; 6] = std::array::from_fn(|i| {
                                let mut p = Pixel { c: [0.0; 3], a: 0.0 };
                                if i >= sub * 2 {
                                    return p;
                                }
                                // 2x2 rays per pixel
                                for k in 0..4 {
                                    let fx = ((i % 2) as f32 + 0.25 + 0.5 * (k % 2) as f32) / 2.0;
                                    let fy = ((i / 2) as f32 + 0.25 + 0.5 * (k / 2) as f32) / sub as f32;
                                    let sx = (x as f32 + fx - hx) * l.unit_x;
                                    let sy = (hy - y as f32 - fy) * l.unit_y;
                                    if let Some(c) = tr.trace(sx, sy) {
                                        p.c = add(p.c, mul(c, 0.25));
                                        p.a += 0.25;
                                    }
                                }
                                p
                            });
                            row[x] = fit_cell(&px[..sub * 2], sub);
                        }
                    }
                });
            }
        });
    }

    /// Sparks, shockwave and the pool of light, as braille dots in the empty cells.
    fn draw_dots(&self, grid: &mut [Cell]) {
        let l = self.l;
        let (dw, dh) = (l.w * 2, l.h * 4);
        let mut heat = vec![0f32; dw * dh];
        let (hx, hy) = l.heart();
        let (ux, uy) = (l.unit_x / 2.0, l.unit_y / 4.0);
        let mut plot = |x: f32, y: f32, h: f32| {
            let (dx, dy) = (x / ux + hx * 2.0, hy * 4.0 - y / uy);
            if dx >= 0.0 && dy >= 0.0 && (dx as usize) < dw && (dy as usize) < dh {
                let c = &mut heat[dy as usize * dw + dx as usize];
                *c = c.max(h);
            }
        };
        for p in &self.world.ps {
            let fade = 1.0 - p.age / p.life;
            let h = match p.kind {
                Kind::Drawn => p.heat * (p.age * 5.0).min(1.0),
                Kind::Spark => p.heat * (0.35 + 0.65 * fade),
                Kind::Ember => p.heat * (0.25 + 0.75 * fade),
            };
            // short trail along the direction of travel
            let speed = (p.vx * p.vx + p.vy * p.vy).sqrt();
            let n = ((speed * 0.028 / uy) as usize).min(7);
            for i in 0..=n {
                let k = i as f32 * uy / speed.max(1.0);
                plot(p.x - p.vx * k, p.y - p.vy * k, h * (1.0 - 0.6 * i as f32 / (n + 1) as f32));
            }
        }
        if (0.0..2.0).contains(&self.wave) && l.logo.is_some() {
            let r = self.wave * WAVE_SPEED;
            let power = (1.0 - self.wave / 1.6).max(0.0);
            for y in 0..dh {
                for x in 0..dw {
                    let (px, py) = ((x as f32 + 0.5 - hx * 2.0) * ux, (hy * 4.0 - y as f32 - 0.5) * uy);
                    let d = (px * px + py * py).sqrt() - r;
                    if !(-7.0..0.8).contains(&d) {
                        continue;
                    }
                    let i = if d > 0.0 { 1.0 - d / 0.8 } else { (d / 1.9).exp() } * power;
                    if i * 0.95 > (BAYER[y % 4][x % 4] as f32 + 0.5) / 16.0 {
                        heat[y * dw + x] = heat[y * dw + x].max(0.25 + 0.7 * i);
                    }
                }
            }
        }
        if self.floor > 0.0 && l.logo.is_some() {
            let fy = l.floor() - 0.15;
            for y in 0..dh {
                for x in 0..dw {
                    let (px, py) = ((x as f32 + 0.5 - hx * 2.0) * ux, (hy * 4.0 - y as f32 - 0.5) * uy);
                    let (ex, ey) = (px / 15.5, (py - fy) / 1.7);
                    let i = (1.0 - (ex * ex + ey * ey)).max(0.0) * self.floor;
                    if i * 0.8 > (BAYER[y % 4][x % 4] as f32 + 0.5) / 16.0 {
                        heat[y * dw + x] = heat[y * dw + x].max(0.2 + 0.30 * i);
                    }
                }
            }
        }
        const BIT: [[u32; 2]; 4] = [[1, 8], [2, 16], [4, 32], [64, 128]];
        for cy in 0..l.h {
            for cx in 0..l.w {
                let c = &mut grid[cy * l.w + cx];
                let (mut bits, mut top) = (0, 0f32);
                for (sy, row) in BIT.iter().enumerate() {
                    for (sx, b) in row.iter().enumerate() {
                        let h = heat[(cy * 4 + sy) * dw + cx * 2 + sx];
                        if h > 0.12 {
                            bits |= b;
                            top = top.max(h);
                        }
                    }
                }
                if bits == 0 {
                    continue;
                }
                if c.ch == ' ' {
                    *c = Cell { ch: char::from_u32(0x2800 + bits).unwrap(), fg: glow_rgb(top), bg: None, bold: false };
                } else if top > 0.6 && c.ch == '█' {
                    // a hot spark in front of the metal
                    *c = Cell { ch: char::from_u32(0x2800 + bits).unwrap(), fg: glow_rgb(top), bg: Some(c.fg), bold: false };
                }
            }
        }
    }

    fn draw_text(&self, grid: &mut [Cell]) {
        let l = self.l;
        let (hx, hy) = l.heart();
        let tick = (self.reveal * 24.0) as i32;
        for (row, line) in self.panel.iter().enumerate() {
            let y = l.py + row;
            if y >= l.h {
                break;
            }
            // gauge on this line: [start, end) of the bar, and how many cells are filled
            let start = line.iter().position(|c| c.ch == '━');
            let gauge = start.map(|s| {
                let n = line[s..].iter().take_while(|c| c.ch == '━').count();
                let full = line[s..s + n].iter().take_while(|c| c.fg != BAR_TOTAL).count();
                (s, n, full)
            });
            let arrival = |col: usize| {
                let (dx, dy) = (((l.px + col) as f32 - hx) * l.unit_x, (y as f32 - hy) * l.unit_y);
                (dx * dx + dy * dy).sqrt() / WAVE_SPEED
            };
            let fill = gauge.map_or(1.0, |(s, _, _)| {
                let u = ((self.reveal - arrival(s) - 0.35) / 0.95).clamp(0.0, 1.0);
                1.0 - (1.0 - u).powi(3)
            });
            // the percentage counts up together with its bar
            let mut text: Vec<char> = line.iter().map(|c| c.ch).collect();
            if let (Some((s, n, _)), true) = (gauge, fill < 1.0) {
                if let Some(p) = text[s + n..].iter().position(|&c| c == '%').map(|p| p + s + n) {
                    let from = text[..p].iter().rposition(|c| !c.is_ascii_digit()).map_or(0, |i| i + 1);
                    if let Ok(v) = text[from..p].iter().collect::<String>().parse::<f32>() {
                        let now = format!("{:>1$}", (v * fill) as u32, p - from);
                        text.splice(from..p, now.chars());
                    }
                }
            }
            for (col, cell) in line.iter().enumerate() {
                let x = l.px + col;
                let ch = text[col];
                if x >= l.w || cell.ch == ' ' {
                    continue;
                }
                let age = self.reveal - arrival(col) - hash(col as i32, row as i32, 5) * 0.10;
                if age < 0.0 {
                    continue;
                }
                let mut c = Cell { ch, ..*cell };
                if let Some((s, n, full)) = gauge {
                    if (s..s + n).contains(&col) {
                        let i = (col - s) as f32;
                        let head = fill * full as f32;
                        c.fg = if i < head {
                            // shade along the bar, white hot where the metal is still flowing
                            let shade = lerp_rgb([20, 22, 27], cell.fg, 0.45 + 0.55 * (i + 1.0) / full as f32);
                            let hot = if fill < 1.0 { (1.0 - (head - i) / 4.0).max(0.0) * (1.0 - fill).sqrt() } else { 0.0 };
                            lerp_rgb(shade, glow_rgb(0.95), hot * 1.6)
                        } else {
                            BAR_TOTAL
                        };
                    }
                }
                if age < 0.24 {
                    // still slag: a random braille cell, resolving into the glyph
                    let r = 1 + (hash(col as i32, row as i32, tick) * 254.0) as u32;
                    c.ch = char::from_u32(0x2800 + r).unwrap();
                    c.fg = glow_rgb(1.0 - age * 1.3);
                } else {
                    c.fg = lerp_rgb(glow_rgb(0.72), c.fg, (age - 0.24) / 0.5);
                }
                grid[y * l.w + x] = c;
            }
        }
    }
}

// ───────────────────────────── terminal output ─────────────────────────────

/// macOS Terminal before version 26 has neither truecolor nor sextants.
fn basic_terminal() -> bool {
    let var = |k| std::env::var(k).unwrap_or_default();
    var("TERM_PROGRAM") == "Apple_Terminal" && !matches!(var("COLORTERM").as_str(), "truecolor" | "24bit")
}

/// True when colours have to be picked from the 256-colour palette.
fn palette_only() -> bool {
    static PALETTE: OnceLock<bool> = OnceLock::new();
    *PALETTE.get_or_init(|| match std::env::var("PYROFETCH_COLOR").as_deref() {
        Ok("256") => true,
        Ok("truecolor") => false,
        _ => basic_terminal(),
    })
}

fn oklab(c: Rgb) -> V3 {
    let [r, g, b] = c.map(|v| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    });
    let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

/// Closest entry of the 256-colour palette (6x6x6 cube and grey ramp) to the eye. A
/// plain RGB distance turns crimson into pink, so this one compares in Oklab and
/// minds a shift in hue more than one in brightness.
fn nearest_256(c: Rgb) -> u8 {
    static ENTRIES: OnceLock<Vec<V3>> = OnceLock::new();
    let entries = ENTRIES.get_or_init(|| {
        let level = |i: u8| if i == 0 { 0 } else { 55 + 40 * i };
        let cube = (0..216u8).map(|i| [i / 36, i / 6 % 6, i % 6].map(level));
        cube.chain((0..24u8).map(|i| [8 + 10 * i; 3])).map(oklab).collect()
    });
    let want = oklab(c);
    let chroma = |c: V3| (c[1] * c[1] + c[2] * c[2]).sqrt();
    let error = |e: V3| {
        let (dl, da, db) = (e[0] - want[0], e[1] - want[1], e[2] - want[2]);
        let dc = chroma(e) - chroma(want);
        let hue = (da * da + db * db - dc * dc).max(0.0);
        dl * dl + dc * dc + 6.0 * hue
    };
    let best = (0..entries.len()).min_by(|&a, &b| error(entries[a]).total_cmp(&error(entries[b])));
    16 + best.unwrap_or(0) as u8
}

/// `layer` is 38 for the text colour and 48 for the background.
fn push_colour(out: &mut String, layer: u8, c: Rgb) {
    let _ = if palette_only() {
        write!(out, "\x1b[{layer};5;{}m", nearest_256(c))
    } else {
        write!(out, "\x1b[{layer};2;{};{};{}m", c[0], c[1], c[2])
    };
}

fn sgr(out: &mut String, c: &Cell, last: &mut Option<Cell>) {
    let same = |f: fn(&Cell) -> (Rgb, bool)| last.as_ref().is_some_and(|l| f(l) == f(c));
    let bg_same = last.as_ref().is_some_and(|l| l.bg == c.bg);
    if !same(|c| ([0; 3], c.bold)) {
        out.push_str(if c.bold { "\x1b[1m" } else { "\x1b[22m" });
    }
    if !same(|c| (c.fg, false)) {
        push_colour(out, 38, c.fg);
    }
    if !bg_same {
        match c.bg {
            Some(b) => push_colour(out, 48, b),
            None => out.push_str("\x1b[49m"),
        }
    }
    *last = Some(*c);
}

/// Writes only what changed since the previous frame, using relative moves so the
/// picture can live in the normal screen and stay in the scrollback.
struct Painter {
    w: usize,
    prev: Vec<Cell>,
    row: usize,
}

impl Painter {
    fn new(w: usize, h: usize) -> Painter {
        // make room below the cursor, then come back to the first line
        emit(&format!("\r{}\x1b[{}A\r", "\n".repeat(h), h));
        Painter { w, prev: vec![EMPTY; w * h], row: 0 }
    }
    /// Clears the picture after the terminal became `w` columns wide. Lines longer than
    /// that have been wrapped, so the first line may be further up than it was.
    fn erase(&mut self, w: usize) {
        let up: usize = self.prev.chunks(self.w).take(self.row)
            .map(|r| r.iter().rposition(|c| c.ch != ' ').map_or(1, |i| i / w + 1))
            .sum();
        emit(&if up > 0 { format!("\x1b[0m\r\x1b[{up}A\x1b[J") } else { "\x1b[0m\r\x1b[J".into() });
    }
    fn go(&mut self, out: &mut String, row: usize) {
        if row > self.row {
            let _ = write!(out, "\x1b[{}B", row - self.row);
        } else if row < self.row {
            let _ = write!(out, "\x1b[{}A", self.row - row);
        }
        self.row = row;
    }
    fn paint(&mut self, grid: &[Cell]) {
        let mut out = String::with_capacity(16384);
        out.push_str("\x1b[?2026h\x1b[0m");
        let mut last = Some(EMPTY);
        last.as_mut().unwrap().fg = [1, 2, 3]; // force the first colour
        for y in 0..grid.len() / self.w {
            let mut at = usize::MAX; // column the cursor is known to be in
            for x in 0..self.w {
                let i = y * self.w + x;
                if grid[i] == self.prev[i] {
                    continue;
                }
                if at != x {
                    self.go(&mut out, y);
                    out.push('\r');
                    if x > 0 {
                        let _ = write!(out, "\x1b[{x}C");
                    }
                }
                sgr(&mut out, &grid[i], &mut last);
                out.push(grid[i].ch);
                at = x + 1;
            }
        }
        out.push_str("\x1b[0m\r\x1b[?2026l");
        emit(&out);
        self.prev.copy_from_slice(grid);
    }
    /// Turn trailing blanks into truly empty cells so later resizes do not wrap them,
    /// and leave the cursor on the line below.
    fn finish(&mut self) {
        let mut out = String::from("\x1b[0m");
        let h = self.prev.len() / self.w;
        for y in 0..h {
            let row = &self.prev[y * self.w..(y + 1) * self.w];
            let end = row.iter().rposition(|c| c.ch != ' ').map_or(0, |i| i + 1);
            if end < self.w {
                self.go(&mut out, y);
                out.push('\r');
                if end > 0 {
                    let _ = write!(out, "\x1b[{end}C");
                }
                out.push_str("\x1b[K");
            }
        }
        self.go(&mut out, h);
        out.push('\r');
        emit(&out);
    }
}

/// A frame as plain lines, for pipes and `pyrofetch still`.
fn print_static(grid: &[Cell], w: usize) {
    let mut out = String::new();
    for row in grid.chunks(w) {
        let end = row.iter().rposition(|c| c.ch != ' ').map_or(0, |i| i + 1);
        let mut last = None;
        for c in &row[..end] {
            sgr(&mut out, c, &mut last);
            out.push(c.ch);
        }
        out.push_str("\x1b[0m\n");
    }
    emit(&out);
}

// ───────────────────────────── modes ─────────────────────────────

fn floor_light(t: f32) -> f32 {
    smooth(0.0, 0.9, t) * (1.0 + 0.9 * if t > T_STRIKE { (-(t - T_STRIKE) / 0.5).exp() } else { 0.0 })
}

/// Advances the intro and renders it.
struct Show<'a> {
    f: &'a Field,
    l: Layout,
    panel: Vec<Line>,
    world: World,
    rows: usize,
    t: f32,
}

impl Show<'_> {
    fn advance(&mut self, to: f32) {
        const DT: f32 = 1.0 / 60.0;
        while self.t < to {
            let was = self.t;
            self.t = (self.t + DT).min(to);
            let pose = Pose::intro(self.t);
            if was < T_STRIKE && self.t >= T_STRIKE {
                self.world.strike(self.f, pose.yaw);
            }
            let feed = smooth(0.0, 0.3, self.t) * (1.0 - smooth(T_STRIKE - 0.45, T_STRIKE - 0.1, self.t));
            let rise = 34.0 * smooth(T_STRIKE, T_STRIKE + 0.3, self.t) * (1.0 - smooth(T_END - 2.0, T_END - 1.3, self.t));
            if self.l.logo.is_some() {
                self.world.step(self.t - was, &self.l, self.f, &pose, feed, rise);
            }
        }
    }
    fn frame(&self, t: f32) -> Vec<Cell> {
        let quiet = World::new();
        let last = t >= T_END;
        Frame {
            l: &self.l,
            f: self.f,
            pose: &Pose::intro(t),
            world: if last { &quiet } else { &self.world },
            panel: &self.panel,
            wave: t - T_STRIKE,
            reveal: if last { 99.0 } else { t - T_STRIKE },
            rows: self.rows,
            floor: floor_light(t),
        }
        .render()
    }
}

fn plain() -> ! {
    let e = fastfetch().exec();
    eprintln!("pyrofetch: cannot run fastfetch: {e}");
    eprintln!("Install it first: https://github.com/fastfetch-cli/fastfetch");
    std::process::exit(1);
}

/// CPU ticks since boot: (all, idle)
#[cfg(target_os = "macos")]
fn cpu_times() -> (u64, u64) {
    extern "C" {
        fn mach_host_self() -> u32;
        fn host_statistics(host: u32, flavor: i32, info: *mut u32, count: *mut u32) -> i32;
    }
    const HOST_CPU_LOAD_INFO: i32 = 3;
    // every call to mach_host_self takes another reference to the port, so ask once
    static HOST: OnceLock<u32> = OnceLock::new();
    let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
    let mut ticks = [0u32; 4]; // user, system, idle, nice
    let mut count = ticks.len() as u32;
    if unsafe { host_statistics(host, HOST_CPU_LOAD_INFO, ticks.as_mut_ptr(), &mut count) } != 0 {
        return (0, 0);
    }
    (ticks.iter().map(|&v| v as u64).sum(), ticks[2] as u64)
}

/// CPU ticks since boot: (all, idle)
#[cfg(target_os = "linux")]
fn cpu_times() -> (u64, u64) {
    let s = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    let v: Vec<u64> = s.lines().next().unwrap_or("").split_whitespace().skip(1).take(8).filter_map(|x| x.parse().ok()).collect();
    (v.iter().sum(), v.get(3).unwrap_or(&0) + v.get(4).unwrap_or(&0))
}

/// Package temperature, found once by sensor name. macOS has no such files, so the
/// load row simply leaves the temperature out there.
fn temp_sensor() -> Option<PathBuf> {
    for d in std::fs::read_dir("/sys/class/hwmon").ok()?.flatten() {
        let name = std::fs::read_to_string(d.path().join("name")).unwrap_or_default();
        if ["coretemp", "k10temp", "zenpower", "cpu_thermal"].contains(&name.trim()) {
            return Some(d.path().join("temp1_input"));
        }
    }
    None
}

fn live(f: &Field, first: Vec<Line>, rows: usize) {
    // fastfetch runs on its own thread so a slow module never drops a frame
    let (tx, rx) = mpsc::channel::<Vec<Line>>();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(2));
        let p = read_panel();
        if !p.is_empty() && tx.send(p).is_err() {
            break;
        }
    });
    let sensor = temp_sensor();
    let read_temp = || {
        let s = std::fs::read_to_string(sensor.as_ref()?).ok()?;
        s.trim().parse::<f32>().ok().map(|t| t / 1000.0)
    };
    // the load row goes right above the first gauge
    let with_load = |p: &[Line], load: f32, temp: Option<f32>| {
        let mut p = p.to_vec();
        let at = p.iter().position(|l| l.iter().any(|c| c.ch == '━')).unwrap_or(p.len());
        p.insert(at, load_line(load, temp));
        p
    };
    let _guard = TermGuard::new(true);
    let mut facts = first;
    let mut load = 0.0f32;
    let mut shown = 0.0f32;
    let mut temp = read_temp();
    let mut times = cpu_times();
    let mut sampled = Instant::now();
    let mut world = World::new();
    let mut size = (0, 0);
    let mut painter: Option<Painter> = None;
    let clock = Instant::now();
    let mut t = 0.0f32;
    let mut struck = T_STRIKE;
    let mut fired = false;
    loop {
        let frame_start = Instant::now();
        if STOP.load(Ordering::Relaxed) {
            return;
        }
        if key_waiting() {
            let mut b = [0u8; 64];
            let n = std::io::stdin().read(&mut b).unwrap_or(0);
            if n == 0 || b[..n].iter().any(|k| matches!(k, b'q' | b'Q' | 3)) || (n == 1 && b[0] == 27) {
                return;
            }
            if b[..n].contains(&b' ') && t > T_STRIKE {
                struck = t;
                fired = false;
            }
        }
        while let Ok(p) = rx.try_recv() {
            facts = p;
        }
        if sampled.elapsed() > Duration::from_millis(900) {
            let now = cpu_times();
            let total = now.0.saturating_sub(times.0).max(1);
            load = 1.0 - (now.1.saturating_sub(times.1) as f32 / total as f32).clamp(0.0, 1.0);
            times = now;
            temp = read_temp();
            sampled = Instant::now();
        }
        let Some((w, h, aspect)) = term_size() else { return };
        let panel = fit_panel(&with_load(&facts, load, temp), w, h.saturating_sub(2));
        let l = Layout::new(w, h, aspect, &panel, true);
        if size != (w, h) {
            size = (w, h);
            emit("\x1b[0m\x1b[2J\x1b[H");
            painter = Some(Painter { w, prev: vec![EMPTY; w * h], row: 0 });
        }

        let now = clock.elapsed().as_secs_f32();
        let dt = (now - t).min(0.1);
        t = now;
        shown += (load - shown) * (1.0 - (-dt * 2.0).exp());
        let since = t - struck;
        // the forge burns as hot as the CPU works
        let breathe = 0.5 + 0.5 * (t * 1.7).sin();
        let mut pose = Pose::intro(t.min(T_END));
        pose.time = t;
        pose.ember = (0.34 + 0.75 * shown + 0.06 * breathe).max(if t < T_END { pose.ember } else { 0.0 });
        if t > T_END - 0.7 {
            // pick up a slow turn from standstill
            let k = t - (T_END - 0.7);
            pose.yaw = YAW_REST + 0.55 * (k - 1.5 * (1.0 - (-k / 1.5).exp()));
            pose.glint = 99.0;
        }
        if struck > T_STRIKE {
            pose.flash = (-since / 0.30).exp();
        }
        if !fired && since >= 0.0 {
            world.strike(f, pose.yaw);
            fired = true;
        }
        let feed = smooth(0.0, 0.3, t) * (1.0 - smooth(T_STRIKE - 0.45, T_STRIKE - 0.1, t));
        let rise = smooth(T_STRIKE, T_STRIKE + 0.5, t) * (9.0 + 90.0 * shown);
        if l.logo.is_some() {
            world.step(dt, &l, f, &pose, feed, rise);
        }
        let mut grid = Frame {
            l: &l, f, pose: &pose, world: &world, panel: &panel,
            wave: since,
            reveal: if struck > T_STRIKE { 99.0 } else { t - T_STRIKE },
            rows,
            floor: floor_light(t.min(T_END)) * (0.85 + 0.5 * shown + 0.1 * breathe)
                + if struck > T_STRIKE { 0.8 * (-since / 0.5).exp() } else { 0.0 },
        }
        .render();
        let hint = "space strike · q quit";
        if h > 3 && t > T_END {
            let x0 = w.saturating_sub(hint.chars().count()) / 2;
            for (i, ch) in hint.chars().enumerate().filter(|(i, _)| x0 + i < w) {
                let fg = lerp_rgb([12, 13, 17], [90, 96, 104], (t - T_END) / 0.8);
                grid[(h - 1) * w + x0 + i] = Cell { ch, fg, bg: None, bold: false };
            }
        }
        painter.as_mut().unwrap().paint(&grid);

        // smooth for the intro and strikes, easy on the battery otherwise
        let fps = if t < T_END || since < 2.0 { 60 } else { 24 };
        if let Some(rest) = Duration::from_micros(1_000_000 / fps).checked_sub(frame_start.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

const HELP: &str = "\
pyrofetch: fastfetch, forged.

  pyrofetch            play the animation, then leave the result in the terminal
  pyrofetch live       keep it burning: slow turn, live stats, heat follows CPU load
                       (space strikes again, q quits)
  pyrofetch still      only the finished picture
  pyrofetch shot 1.8   print the frame at 1.8 seconds, for screenshots and debugging
  pyrofetch --version

Any key skips the intro, and what you type still reaches the prompt.
Edit the panel in ~/.config/pyrofetch/panel.jsonc, a normal fastfetch config.

  PYROFETCH_CONFIG=path   use another panel
  PYROFETCH_BLOCKS=quad   use quadrant blocks if your terminal lacks sextants
  PYROFETCH_LOGO=apple    logo to forge: arch or apple (default: your system's)
  PYROFETCH_COLOR=256     use the 256-colour palette, or force truecolor
  PYROFETCH_SIZE=110x32   pretend the terminal has this size
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map_or("", |s| s.trim_start_matches('-'));
    if matches!(mode, "h" | "help") {
        return emit(HELP);
    }
    if matches!(mode, "V" | "version") {
        return emit(concat!("pyrofetch ", env!("CARGO_PKG_VERSION"), "\n"));
    }
    if !matches!(mode, "" | "live" | "still" | "shot") {
        eprint!("pyrofetch: unknown option '{}'\n\n{HELP}", args[0]);
        std::process::exit(2);
    }
    let tty = std::io::stdout().is_terminal();
    let term = std::env::var("TERM").unwrap_or_default();
    let size = term_size().or((!tty).then_some((100, 40, 2.0)));
    let Some((mut w, mut h, mut aspect)) = size.filter(|_| !matches!(term.as_str(), "linux" | "dumb" | "")) else { plain() };

    let facts = read_panel();
    if facts.is_empty() {
        plain();
    }
    let rows = if std::env::var("PYROFETCH_BLOCKS").map_or(basic_terminal(), |v| v.starts_with("quad")) { 2 } else { 3 };
    let field = Field::build(Logo::pick());

    if mode == "live" && tty {
        return live(&field, facts, rows);
    }
    // two prompt lines and one spare must still fit below the picture
    let panel = fit_panel(&facts, w, h.saturating_sub(3));
    let l = Layout::new(w, h, aspect, &panel, false);
    let height = l.h;
    let fits = height + 1 <= h;
    let mut show = Show { f: &field, l, panel, world: World::new(), rows, t: 0.0 };
    if mode == "shot" {
        let t: f32 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(T_END);
        show.advance(t);
        return print_static(&show.frame(t), w);
    }
    if mode == "still" || !tty || !fits {
        return print_static(&show.frame(T_END), w);
    }

    let _guard = TermGuard::new(false);
    let mut painter = Painter::new(w, height);
    let clock = Instant::now();
    loop {
        let start = Instant::now();
        let t = clock.elapsed().as_secs_f32();
        if let Some(now) = term_size().filter(|s| (s.0, s.1) != (w, h)) {
            // tiling window managers resize a new terminal right after it opens, so
            // lay everything out again and carry on where the animation was
            (w, h, aspect) = now;
            painter.erase(w);
            show.panel = fit_panel(&facts, w, h.saturating_sub(3));
            show.l = Layout::new(w, h, aspect, &show.panel, false);
            if show.l.h + 1 > h {
                return print_static(&show.frame(T_END), w);
            }
            painter = Painter::new(w, show.l.h);
        }
        if t >= T_END || STOP.load(Ordering::Relaxed) || key_waiting() {
            painter.paint(&show.frame(T_END));
            painter.finish();
            return;
        }
        show.advance(t);
        painter.paint(&show.frame(t));
        if let Some(rest) = Duration::from_micros(16_666).checked_sub(start.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_picks_the_nearest_entry() {
        assert_eq!(nearest_256([0, 0, 0]), 16);
        assert_eq!(nearest_256([255, 255, 255]), 231);
        assert_eq!(nearest_256([255, 0, 0]), 196);
        assert_eq!(nearest_256([58, 58, 58]), 237);
        assert_eq!(nearest_256([95, 135, 175]), 67);
        // the crimson of the logo and panel stays red instead of turning pink
        assert_eq!(nearest_256([217, 43, 58]), 160);
    }

    #[test]
    fn logos_are_solid_where_they_should_be() {
        let arch = Field::build(Logo::Arch);
        assert!(arch.at(0.0, 5.0) < 0.0 && arch.at(0.0, -10.0) > 0.0);
        let apple = Field::build(Logo::Apple);
        assert!(apple.at(0.0, -2.0) < 0.0, "body");
        assert!(apple.at(2.5, 9.5) < 0.0, "leaf");
        assert!(apple.at(8.5, 0.0) > 0.0, "bite");
        assert!(apple.at(-10.5, 10.5) > 0.0, "corner");
    }
}
