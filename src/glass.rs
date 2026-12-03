//! The liquid glass finish: colours, the wallpaper behind the panel and smooth-edged shapes.
//! Nothing here runs on a timer. The glass is painted again only when what it shows changes.

use crate::model::Status;
use crate::prefs;
use std::ptr::null_mut;
use std::time::SystemTime;
use windows_sys::Win32::Foundation::COLORREF;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// A 0xRRGGBB colour and how strongly it covers what is under it.
pub type Ink = (u32, f32);

/// Left, top, right and bottom inside a canvas.
pub type Area = [f32; 4];

#[derive(Clone, Copy, PartialEq)]
pub struct Palette {
    pub dark: bool,
    /// High Contrast: flat system colours and no wallpaper.
    pub plain: bool,
    /// The glass leans toward this colour, at least this strongly.
    tint: u32,
    least: f32,
    /// White laid over the whole sheet.
    lift: f32,
    /// Stands in for the wallpaper when Windows cannot paint it.
    pub fallback: u32,
    pub edge: u32,
    pub text: u32,
    pub quiet: u32,
    /// Figures that may no longer be true.
    pub faded: u32,
    pub accent: u32,
    /// Round and capsule buttons at rest, under the pointer and pressed.
    pub face: Ink,
    pub hover: Ink,
    pub press: Ink,
    /// Behind a button that has no face of its own.
    pub wash: Ink,
    /// The raised row that holds details or a question.
    pub raised: Ink,
    /// The edge of a button: top, sides and bottom.
    pub rim: [Ink; 3],
    pub button: u32,
    pub danger: u32,
    pub on_danger: u32,
    pub warn: Ink,
}

pub const DARK: Palette = Palette {
    dark: true,
    plain: false,
    tint: 0x091218,
    least: 0.26,
    lift: 0.045,
    fallback: 0x1A262D,
    edge: 0x3F616B,
    text: 0xF4FAFC,
    quiet: 0xC6D6DC,
    faded: 0x97ABB4,
    accent: 0x6FE0EA,
    face: (0xFFFFFF, 0.09),
    hover: (0xFFFFFF, 0.19),
    press: (0xFFFFFF, 0.05),
    wash: (0xFFFFFF, 0.10),
    raised: (0xFFFFFF, 0.07),
    rim: [(0xFFFFFF, 0.36), (0xFFFFFF, 0.08), (0xFFFFFF, 0.14)],
    button: 0xF4FAFC,
    danger: 0xFF8A7D,
    on_danger: 0x2A0A06,
    warn: (0xFF6E60, 0.24),
};

pub const LIGHT: Palette = Palette {
    dark: false,
    plain: false,
    tint: 0xEEF7FA,
    least: 0.50,
    lift: 0.0,
    fallback: 0xC9D8DE,
    edge: 0xA9C3CB,
    text: 0x0B1B22,
    quiet: 0x2C414A,
    faded: 0x587079,
    accent: 0x08687A,
    face: (0xFFFFFF, 0.52),
    hover: (0xFFFFFF, 0.90),
    press: (0x0B1B22, 0.08),
    wash: (0xFFFFFF, 0.55),
    raised: (0xFFFFFF, 0.42),
    rim: [(0xFFFFFF, 1.0), (0x0B1B22, 0.13), (0x0B1B22, 0.18)],
    button: 0x0B1B22,
    danger: 0xA8201A,
    on_danger: 0xFFFFFF,
    warn: (0xA8201A, 0.14),
};

impl Palette {
    pub fn current() -> Self {
        let mut contrast = HIGHCONTRASTW {
            cbSize: size_of::<HIGHCONTRASTW>() as u32,
            ..Default::default()
        };
        let size = contrast.cbSize;
        // SAFETY: a sized struct for the setting being read.
        unsafe {
            SystemParametersInfoW(SPI_GETHIGHCONTRAST, size, (&raw mut contrast).cast(), 0);
        }
        if contrast.dwFlags & HCF_HIGHCONTRASTON != 0 {
            return Self::system();
        }
        if prefs::dark_apps() { DARK } else { LIGHT }
    }

    fn system() -> Self {
        // SAFETY: plain query. Colours swap red and blue, which is its own inverse.
        let get = |index| swap(unsafe { GetSysColor(index) });
        let (window, text) = (get(COLOR_WINDOW), get(COLOR_WINDOWTEXT));
        let (face, button) = (get(COLOR_BTNFACE), get(COLOR_BTNTEXT));
        let pick = get(COLOR_HIGHLIGHT);
        Self {
            dark: false,
            plain: true,
            tint: window,
            least: 1.0,
            lift: 0.0,
            fallback: window,
            edge: text,
            text,
            quiet: text,
            faded: get(COLOR_GRAYTEXT),
            accent: pick,
            face: (face, 1.0),
            hover: (face, 1.0),
            press: (face, 1.0),
            wash: (window, 0.0),
            raised: (window, 0.0),
            rim: [(button, 1.0); 3],
            button,
            danger: pick,
            on_danger: get(COLOR_HIGHLIGHTTEXT),
            warn: (face, 1.0),
        }
    }
}

/// 0xRRGGBB to the 0x00BBGGRR that GDI takes, and back.
pub fn swap(color: u32) -> COLORREF {
    (color & 0xFF) << 16 | color & 0xFF00 | color >> 16 & 0xFF
}

fn mix(under: u32, over: u32, amount: f32) -> u32 {
    let channel = |shift: u32| {
        let (a, b) = (
            (under >> shift & 0xFF) as f32,
            (over >> shift & 0xFF) as f32,
        );
        ((a + (b - a) * amount + 0.5) as u32) << shift
    };
    channel(16) | channel(8) | channel(0)
}

fn split(color: u32) -> [f32; 3] {
    [16, 8, 0].map(|shift| (color >> shift & 0xFF) as f32)
}

// These three run for every pixel. Written out, because the size-first build does not unroll
// the array helpers.
#[inline(always)]
fn join([r, g, b]: [f32; 3], add: f32) -> u32 {
    // The conversion to a byte stops at 0 and 255 by itself.
    let byte = |c: f32| (c + add + 0.5) as u8 as u32;
    byte(r) << 16 | byte(g) << 8 | byte(b)
}

#[inline(always)]
fn blend([r, g, b]: [f32; 3], [x, y, z]: [f32; 3], amount: f32) -> [f32; 3] {
    [
        r + (x - r) * amount,
        g + (y - g) * amount,
        b + (z - b) * amount,
    ]
}

#[inline(always)]
fn slide([r, g, b]: [f32; 3], [x, y, z]: [f32; 3], [i, j, k]: [f32; 3]) -> [f32; 3] {
    [r + x - i, g + y - j, b + z - k]
}

/// Relative luminance, as the contrast rules define it.
fn luminance(rgb: [f32; 3]) -> f32 {
    let [r, g, b] = rgb.map(|c| {
        let c = c / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn contrast(a: f32, b: f32) -> f32 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

// ---- the wallpaper --------------------------------------------------------------------------

/// How much smaller than the screen the kept copy of the wallpaper is.
const SHRINK: i32 = 4;

/// What is on the desktop, kept small. Read again only when Windows may have changed it.
#[derive(PartialEq)]
pub struct Backdrop {
    left: i32,
    top: i32,
    w: usize,
    h: usize,
    pixels: Vec<u32>,
}

impl Backdrop {
    /// Ask Windows to paint the wallpaper that is set now, however it is fitted, on every screen.
    pub fn capture() -> Option<Self> {
        // SAFETY: plain queries.
        let (left, top, w, h) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        if w < SHRINK || h < SHRINK {
            return None;
        }
        // The full-size copy lives only until it has been shrunk.
        let mut full = Canvas::new(w, h)?;
        // SAFETY: our own memory DC, moved so that screen places land in the bitmap.
        let painted = unsafe {
            SetViewportOrgEx(full.dc, -left, -top, null_mut());
            PaintDesktop(full.dc)
        };
        (painted != 0).then(|| Self::shrink(left, top, full.pixels(), w as usize, h as usize))
    }

    /// One flat colour everywhere.
    pub fn solid(color: u32) -> Self {
        Self {
            left: 0,
            top: 0,
            w: 1,
            h: 1,
            pixels: vec![color],
        }
    }

    fn shrink(left: i32, top: i32, full: &[u32], width: usize, height: usize) -> Self {
        let step = SHRINK as usize;
        let (w, h) = (width / step, height / step);
        let mut pixels = Vec::with_capacity(w * h);
        let mut sums = vec![[0u32; 3]; w];
        for y in 0..h {
            sums.fill([0; 3]);
            for row in full[y * step * width..][..step * width].chunks_exact(width) {
                for (sum, block) in sums.iter_mut().zip(row.chunks_exact(step)) {
                    for p in block {
                        sum[0] += p >> 16 & 0xFF;
                        sum[1] += p >> 8 & 0xFF;
                        sum[2] += p & 0xFF;
                    }
                }
            }
            let count = (step * step) as u32;
            pixels.extend(
                sums.iter()
                    .map(|[r, g, b]| (r / count) << 16 | (g / count) << 8 | (b / count)),
            );
        }
        Self {
            left,
            top,
            w,
            h,
            pixels,
        }
    }

    /// The kept pixels around a rectangle of the screen, and where their first one sits.
    fn cut(&self, at: (i32, i32), size: (i32, i32), margin: i32) -> (Plane, i32, i32) {
        let low = |screen: i32, edge: i32| (screen - margin - edge).div_euclid(SHRINK);
        let (x0, y0) = (low(at.0, self.left), low(at.1, self.top));
        let w = ((size.0 + 2 * margin) / SHRINK + 3) as usize;
        let h = ((size.1 + 2 * margin) / SHRINK + 3) as usize;
        let mut rgb = Vec::with_capacity(w * h);
        for y in 0..h {
            let row = (y0 + y as i32).clamp(0, self.h as i32 - 1) as usize * self.w;
            for x in 0..w {
                let column = (x0 + x as i32).clamp(0, self.w as i32 - 1) as usize;
                rgb.push(split(self.pixels[row + column]));
            }
        }
        (Plane { w, h, rgb }, x0, y0)
    }
}

/// When Windows last rewrote its copy of the wallpaper. A slideshow may announce nothing else.
pub fn wallpaper_stamp() -> Option<SystemTime> {
    let roaming = std::path::PathBuf::from(std::env::var_os("APPDATA")?);
    let copy = roaming.join("Microsoft\\Windows\\Themes\\TranscodedWallpaper");
    std::fs::metadata(copy).ok()?.modified().ok()
}

/// A small patch of colour that can be read between its pixels.
#[derive(Clone)]
struct Plane {
    w: usize,
    h: usize,
    rgb: Vec<[f32; 3]>,
}

impl Plane {
    fn at(&self, x: f32, y: f32) -> [f32; 3] {
        let x = x.clamp(0.0, (self.w - 1) as f32);
        let y = y.clamp(0.0, (self.h - 1) as f32);
        let (x0, y0) = (x as usize, y as usize);
        let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
        let (fx, fy) = (x - x0 as f32, y - y0 as f32);
        let get = |x: usize, y: usize| self.rgb[y * self.w + x];
        blend(
            blend(get(x0, y0), get(x1, y0), fx),
            blend(get(x0, y1), get(x1, y1), fx),
            fy,
        )
    }

    /// Three box passes each way, which is close to a Gaussian blur.
    fn blur(&mut self, radius: usize) {
        let (w, h) = (self.w, self.h);
        let mut out = self.rgb.clone();
        for _ in 0..3 {
            for y in 0..h {
                smear(&self.rgb, &mut out, y * w, 1, w, radius);
            }
            for x in 0..w {
                smear(&out, &mut self.rgb, x, w, h, radius);
            }
        }
    }

    fn saturate(&mut self, amount: f32) {
        for rgb in &mut self.rgb {
            let grey = 0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2];
            *rgb = rgb.map(|c| (grey + (c - grey) * amount).clamp(0.0, 255.0));
        }
    }
}

/// One running average along a line of `count` pixels, `step` apart.
fn smear(
    from: &[[f32; 3]],
    to: &mut [[f32; 3]],
    first: usize,
    step: usize,
    count: usize,
    radius: usize,
) {
    let at = |i: isize| from[first + i.clamp(0, count as isize - 1) as usize * step];
    let r = radius as isize;
    let mut sum = [0.0f32; 3];
    for i in -r..=r {
        sum = slide(sum, at(i), [0.0; 3]);
    }
    let share = 1.0 / (2 * radius + 1) as f32;
    for i in 0..count as isize {
        to[first + i as usize * step] = blend([0.0; 3], sum, share);
        sum = slide(sum, at(i + r + 1), at(i - r));
    }
}

/// Tint the glass only as far as the wallpaper behind it needs for readable quiet text.
fn tint_for(p: &Palette, frost: &Plane) -> f32 {
    const WANTED: f32 = 5.2;
    // A quick grey is enough to rank the patches. Only the chosen one is measured properly.
    let grey = |c: &[f32; 3]| 0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2];
    let mut seen: Vec<[f32; 3]> = frost.rgb.iter().step_by(3).copied().collect();
    // The brightest patches threaten light text, the darkest threaten dark text.
    let edge = seen.len() / 50;
    let at = if p.dark { seen.len() - 1 - edge } else { edge };
    let worst = *seen
        .select_nth_unstable_by(at, |a, b| grey(a).total_cmp(&grey(b)))
        .1;
    let text = luminance(split(p.quiet));
    let mut amount = p.least;
    while amount < 0.94 {
        let glass = blend(worst, split(p.tint), amount);
        let glass = blend(glass, [255.0; 3], p.lift);
        if contrast(luminance(glass), text) >= WANTED {
            break;
        }
        amount += 0.02;
    }
    amount
}

// ---- drawing --------------------------------------------------------------------------------

/// A bitmap that both GDI and the shapes below can draw into.
pub struct Canvas {
    pub dc: HDC,
    pub bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u32,
    pub w: i32,
    pub h: i32,
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Option<Self> {
        let (w, h) = (w.max(1), h.max(1));
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h; // top row first
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        let mut bits = null_mut();
        // SAFETY: both objects are freed in Drop, or here when the second one fails.
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bitmap);
            SetBkMode(dc, TRANSPARENT as i32);
            Some(Self {
                dc,
                bitmap,
                old,
                bits: bits.cast(),
                w,
                h,
            })
        }
    }

    fn pixels(&mut self) -> &mut [u32] {
        // SAFETY: the bitmap holds exactly w times h pixels, and GDI has finished with them.
        unsafe {
            GdiFlush();
            std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize)
        }
    }

    /// Start from the part of another canvas at this position.
    pub fn copy(&mut self, from: &Canvas, x: i32, y: i32) {
        // SAFETY: two live memory DCs.
        unsafe { BitBlt(self.dc, 0, 0, self.w, self.h, from.dc, x, y, SRCCOPY) };
    }

    pub(crate) fn show(&self, dc: HDC, x: i32, y: i32) {
        // SAFETY: the target DC is live for this call.
        unsafe { BitBlt(dc, x, y, self.w, self.h, self.dc, 0, 0, SRCCOPY) };
    }

    /// The whole panel, for a window at this place on screen. The wallpaper behind it is
    /// frosted, bent near the rounded edge and lit from the top left. Returns the tint used.
    pub fn glass(&mut self, p: &Palette, wall: &Backdrop, at: (i32, i32), scale: f32) -> f32 {
        let (w, h) = (self.w, self.h);
        if p.plain {
            self.pixels().fill(p.tint);
            return 1.0;
        }
        let (band, bend, radius) = (14.0 * scale, 20.0 * scale, 8.0 * scale);
        let margin = bend as i32 + (24.0 * scale) as i32;
        let (mut soft, x0, y0) = wall.cut(at, (w, h), margin);
        soft.saturate(1.35);
        let mut frost = soft.clone();
        frost.blur((2.0 * scale).round() as usize);
        frost.saturate(1.1);
        let amount = tint_for(p, &frost);
        let tint = split(p.tint);

        // From a place on the panel to a place in the patch.
        let shrink = 1.0 / SHRINK as f32;
        let shift_x = (at.0 - wall.left) as f32 * shrink - x0 as f32 - 0.5;
        let shift_y = (at.1 - wall.top) as f32 * shrink - y0 as f32 - 0.5;
        let (half_w, half_h) = (w as f32 / 2.0, h as f32 / 2.0);
        let finish = |colour, cover, shine| blend(blend(colour, tint, cover), [255.0; 3], shine);
        // Away from the rim the glass is one recipe everywhere. It is mixed once for each kept
        // wallpaper pixel, and only smoothed for each screen pixel.
        let sheet: Vec<[f32; 3]> = frost
            .rgb
            .iter()
            .map(|rgb| finish(*rgb, amount, p.lift))
            .collect();
        let mut line = vec![[0.0; 3]; frost.w];
        let deep = |v: f32, length: i32| v >= band && v <= length as f32 - band;
        for (y, out) in self.pixels().chunks_exact_mut(w as usize).enumerate() {
            let fy = y as f32 + 0.5;
            let deep_row = deep(fy, h);
            if deep_row {
                let at = (fy * shrink + shift_y).max(0.0);
                let top = (at as usize).min(frost.h - 2);
                let (above, below) = sheet[top * frost.w..][..2 * frost.w].split_at(frost.w);
                for ((mixed, a), b) in line.iter_mut().zip(above).zip(below) {
                    *mixed = blend(*a, *b, at - top as f32);
                }
            }
            for (x, pixel) in out.iter_mut().enumerate() {
                let fx = x as f32 + 0.5;
                let colour = if deep_row && deep(fx, w) {
                    let at = (fx * shrink + shift_x).max(0.0);
                    let left = (at as usize).min(line.len() - 2);
                    blend(line[left], line[left + 1], at - left as f32)
                } else {
                    let (cx, cy) = (fx - half_w, fy - half_h);
                    let (qx, qy) = (cx.abs() - (half_w - radius), cy.abs() - (half_h - radius));
                    let inside = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius;
                    let depth = (-inside).max(0.0);
                    // Which way the edge faces here.
                    let (nx, ny) = if qx > 0.0 && qy > 0.0 {
                        let length = qx.hypot(qy);
                        (qx / length, qy / length)
                    } else if qx > qy {
                        (1.0, 0.0)
                    } else {
                        (0.0, 1.0)
                    };
                    let (nx, ny) = (nx.copysign(cx), ny.copysign(cy));
                    let t = (1.0 - depth / band).max(0.0);
                    let pull = t * t * t * bend;
                    let sx = (fx - nx * pull) * shrink + shift_x;
                    let sy = (fy - ny * pull) * shrink + shift_y;
                    let colour = blend(frost.at(sx, sy), soft.at(sx, sy), t * t);
                    let facing = nx * -0.55 + ny * -0.83;
                    let lit = facing.max(0.0).powi(3) + 0.55 * (-facing).max(0.0).powi(4);
                    let edge = (1.0 - depth / (1.4 * scale)).max(0.0) * (0.18 + 0.76 * lit);
                    let glow = (1.0 - depth / (9.0 * scale)).max(0.0).powi(2) * 0.22 * lit;
                    let shine = (edge + glow + p.lift).min(1.0);
                    finish(colour, amount * (1.0 - 0.5 * t * t), shine)
                };
                // Half a step of ordered noise hides the bands a dark gradient would show.
                let noise = ((x * 37 + y * 17) % 16) as f32 / 16.0 - 0.5;
                *pixel = join(colour, noise);
            }
        }
        amount
    }

    /// Fill where the distance function is negative, with smooth edges.
    pub fn shape(&mut self, ink: Ink, distance: impl Fn(f32, f32) -> f32) {
        self.shade(|x, y| (ink, distance(x, y)));
    }

    /// As `shape`, with a colour that may differ from place to place.
    fn shade(&mut self, at: impl Fn(f32, f32) -> (Ink, f32)) {
        let w = self.w;
        for (i, pixel) in self.pixels().iter_mut().enumerate() {
            let (x, y) = ((i as i32 % w) as f32 + 0.5, (i as i32 / w) as f32 + 0.5);
            let (ink, distance) = at(x, y);
            let cover = (0.5 - distance).clamp(0.0, 1.0);
            if cover > 0.0 {
                *pixel = mix(*pixel, ink.0, cover * ink.1);
            }
        }
    }

    /// The whole canvas, moved in by this much on every side.
    pub fn inset(&self, by: f32) -> Area {
        [by, by, self.w as f32 - by, self.h as f32 - by]
    }

    /// A rounded box, filled or with an outline of this width.
    pub fn round(&mut self, ink: Ink, area: Area, radius: f32, outline: Option<f32>) {
        match outline {
            None => self.shape(ink, |x, y| boxed(area, radius, x, y)),
            Some(width) => self.shape(ink, |x, y| {
                (boxed(area, radius, x, y) + width / 2.0).abs() - width / 2.0
            }),
        }
    }

    /// The edge of a glass button, which catches the light at the top.
    pub fn rim(&mut self, inks: [Ink; 3], area: Area, radius: f32, width: f32) {
        let [top, side, bottom] = inks;
        let middle = (area[1] + area[3]) / 2.0;
        let half = ((area[3] - area[1]) / 2.0).max(1.0);
        self.shade(|x, y| {
            // -1 at the top edge, 0 half way down, 1 at the bottom edge.
            let height = ((y - middle) / half).clamp(-1.0, 1.0);
            let turn = height.abs().powi(4);
            let end = if height < 0.0 { top } else { bottom };
            let ink = (mix(side.0, end.0, turn), side.1 + (end.1 - side.1) * turn);
            let distance = (boxed(area, radius, x, y) + width / 2.0).abs() - width / 2.0;
            (ink, distance)
        });
    }

    pub fn dot(&mut self, ink: Ink, x: f32, y: f32, radius: f32) {
        self.shape(ink, |px, py| (px - x).hypot(py - y) - radius);
    }

    pub fn stroke(&mut self, ink: Ink, from: (f32, f32), to: (f32, f32), width: f32) {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        self.shape(ink, |x, y| {
            let along = ((x - from.0) * dx + (y - from.1) * dy) / (dx * dx + dy * dy);
            let along = along.clamp(0.0, 1.0);
            (x - from.0 - dx * along).hypot(y - from.1 - dy * along) - width / 2.0
        });
    }

    /// Filled bead for running, ring for closed, diamond for unknown. `size` is its width.
    pub fn mark(&mut self, p: &Palette, status: Status, x: f32, y: f32, size: f32) {
        let outer = size / 2.0;
        let width = size * 0.19;
        match status {
            Status::Running { .. } => {
                self.dot((p.accent, 1.0), x, y, outer);
                if p.dark {
                    self.dot(
                        (0xFFFFFF, 0.65),
                        x - outer * 0.18,
                        y - outer * 0.38,
                        outer * 0.34,
                    );
                }
            }
            Status::Closed => self.shape((p.quiet, 1.0), |px, py| {
                ((px - x).hypot(py - y) - outer + width / 2.0).abs() - width / 2.0
            }),
            Status::Unknown | Status::Checking => self.shape((p.quiet, 1.0), |px, py| {
                let d = ((px - x).abs() + (py - y).abs() - outer * 1.2) * 0.707;
                (d + width / 2.0).abs() - width / 2.0
            }),
        }
    }
}

/// Distance to a rounded box. Negative inside.
fn boxed(area: Area, radius: f32, x: f32, y: f32) -> f32 {
    let [left, top, right, bottom] = area;
    let dx = (x - (left + right) / 2.0).abs() - ((right - left) / 2.0 - radius);
    let dy = (y - (top + bottom) / 2.0).abs() - ((bottom - top) / 2.0 - radius);
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: our own objects, deselected before they are freed.
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bitmap);
            DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinking_averages_each_block() {
        let (black, white) = (0x000000, 0xFFFFFF);
        let row = [black, black, white, white, white, white, white, white];
        let full: Vec<u32> = row.repeat(4);
        let small = Backdrop::shrink(0, 0, &full, 8, 4);
        assert_eq!((small.w, small.h), (2, 1));
        assert_eq!(small.pixels, [0x7F7F7F, white]);
    }

    #[test]
    fn quiet_text_reads_on_any_wallpaper() {
        for palette in [DARK, LIGHT] {
            for colour in [0x000000, 0xFFFFFF, 0xFFD23F, 0x5B5BD6, 0x808080] {
                let mut canvas = Canvas::new(200, 120).unwrap();
                canvas.glass(&palette, &Backdrop::solid(colour), (0, 0), 1.0);
                let middle = canvas.pixels()[60 * 200 + 100];
                let ratio = contrast(luminance(split(middle)), luminance(split(palette.quiet)));
                assert!(ratio >= 4.5, "{colour:06X} dark={} {ratio}", palette.dark);
            }
        }
    }

    #[test]
    fn the_glass_shows_what_is_behind_it() {
        // Left half red, right half blue.
        let wall = Backdrop {
            left: 0,
            top: 0,
            w: 100,
            h: 40,
            pixels: [[0xC02020; 50], [0x2020C0; 50]].concat().repeat(40),
        };
        let mut canvas = Canvas::new(400, 100).unwrap();
        canvas.glass(&DARK, &wall, (0, 20), 1.0);
        let (left, right) = (
            canvas.pixels()[50 * 400 + 60],
            canvas.pixels()[50 * 400 + 340],
        );
        assert!(left >> 16 > left & 0xFF, "{left:06X}");
        assert!(right & 0xFF > right >> 16, "{right:06X}");
    }
}
