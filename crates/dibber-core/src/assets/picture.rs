//! What code can do to a picture without a model: remove its background, fit
//! it to size, spot the plain failures, and draw placeholders.
//!
//! Some image models draw real transparency, and that is used as it is. The
//! others are asked for a flat backdrop ([`BACKDROP`]), and this takes it out.
//! They never hit the exact colour, shade it unevenly and add soft shadows, so
//! a pixel counts as backdrop when it is a lighter or darker version of the
//! colour at the edges.

use std::collections::VecDeque;
use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, Result};
use image::imageops::{self, FilterType};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

/// How the prompt asks for a backdrop that can be removed. A glow mixes with
/// it, and what comes out has a pink halo.
pub const BACKDROP: &str = "One single subject, whole and centred with empty space around it, on a flat plain \
     magenta #FF00FF background. No shadow, no ground, no glow around it, no text.";
/// The backdrop's colour, for a clear picture that goes to a model without transparency.
const MAGENTA: Rgba<u8> = Rgba([255, 0, 255, 255]);

/// How far from the backdrop's colour still counts, reached from the edge.
const NEAR: f32 = 48.0;
/// The same for the heart of a patch enclosed by the subject, such as between
/// its legs. Stricter: it could be part of the subject.
const ENCLOSED: f32 = 24.0;
/// How dark a soft shadow on the backdrop gets. Darker is a colour of its own:
/// a purple monster is no shadow.
const DARKEST: f32 = 0.7;
/// The same for a painted shadow on the ground (`ground_shadow`).
const PAINTED: f32 = 0.45;

/// Turn what the model drew into the asset: background out if it should be
/// transparent, scaled to `width` x `height`, as PNG. Err = what is wrong
/// with it, in words for the next try.
pub fn finish(raw: &[u8], width: u32, height: u32, transparent: bool) -> Result<Vec<u8>, String> {
    let drawn = image::load_from_memory(raw).map_err(|e| format!("it isn't a readable image: {e}"))?;
    if !has_clear(&drawn) && is_blank(&drawn.to_rgb8()) {
        return Err("it is blank".into());
    }
    let out = if transparent {
        let (cut, _) = subject(&drawn)?;
        let mut canvas = RgbaImage::new(width, height);
        let fitted = scale_down(cut, width, height);
        let (x, y) = ((width - fitted.width()) / 2, (height - fitted.height()) / 2);
        imageops::replace(&mut canvas, &fitted, x.into(), y.into());
        DynamicImage::ImageRgba8(canvas)
    } else {
        DynamicImage::ImageRgb8(without_frame(drawn.to_rgb8())).resize_to_fill(width, height, FilterType::Lanczos3)
    };
    png(&out).map_err(|e| format!("{e:#}"))
}

/// Make a finished surface join up with itself on all sides. Models can't:
/// they light the middle, and a map of it looks like a chessboard.
pub fn repeating(finished: &[u8]) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(finished).map_err(|e| format!("{e}"))?.to_rgb8();
    let (w, h) = img.dimensions();
    // Even out the light: what is left of it at a few pixels is the unevenness.
    let light = imageops::resize(&img, 6, 6, FilterType::Triangle);
    let mean: [f32; 3] =
        std::array::from_fn(|c| light.pixels().map(|p| f32::from(p.0[c])).sum::<f32>() / light.pixels().len() as f32);
    let light = imageops::resize(&light, w, h, FilterType::CatmullRom);
    let mut even = RgbImage::from_fn(w, h, |x, y| {
        let (p, l) = (img.get_pixel(x, y).0, light.get_pixel(x, y).0);
        Rgb(std::array::from_fn(|c| {
            (f32::from(p[c]) * (mean[c] / f32::from(l[c]).max(1.0)).clamp(0.6, 1.6)).round().min(255.0) as u8
        }))
    });
    // Near an edge, show what lies half a picture away: there, one side
    // continues the other. One direction after the other leaves no corner.
    for across in [true, false] {
        let from = even.clone();
        let side = if across { w } else { h };
        for (x, y, p) in even.enumerate_pixels_mut() {
            let at = if across { x } else { y };
            let far = if across { ((x + w / 2) % w, y) } else { (x, (y + h / 2) % h) };
            let inside = at.min(side - 1 - at) as f32 / side as f32;
            let t = ((inside - 0.06) / 0.1).clamp(0.0, 1.0);
            let keep = t * t * (3.0 - 2.0 * t);
            let other = from.get_pixel(far.0, far.1).0;
            p.0 =
                std::array::from_fn(|c| (f32::from(p.0[c]) * keep + f32::from(other[c]) * (1.0 - keep)).round() as u8);
        }
    }
    png(&DynamicImage::ImageRgb8(even)).map_err(|e| format!("{e:#}"))
}

/// Did the model draw real transparency?
pub fn is_clear(raw: &[u8]) -> bool {
    image::load_from_memory(raw).is_ok_and(|img| has_clear(&img))
}

fn has_clear(img: &DynamicImage) -> bool {
    if !img.color().has_alpha() {
        return false;
    }
    let img = img.to_rgba8();
    img.pixels().filter(|p| p.0[3] < 16).count() * 100 > img.pixels().len()
}

/// A clear picture on the backdrop, for changing it with a model that can't
/// draw transparency.
pub fn on_backdrop(raw: &[u8]) -> Result<Vec<u8>> {
    let img = image::load_from_memory(raw)?.to_rgba8();
    let mut canvas = RgbaImage::from_pixel(img.width(), img.height(), MAGENTA);
    imageops::overlay(&mut canvas, &img, 0, 0);
    png(&DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(canvas).to_rgb8()))
}

/// The subject alone, cropped, and where its corner was.
fn subject(img: &DynamicImage) -> Result<(RgbaImage, (u32, u32)), String> {
    if !has_clear(img) {
        return cut_out(&img.to_rgb8());
    }
    let img = img.to_rgba8();
    let (w, h) = img.dimensions();
    let edge = |x: u32, y: u32| x == 0 || y == 0 || x == w - 1 || y == h - 1;
    let touching = img.enumerate_pixels().filter(|(x, y, p)| edge(*x, *y) && p.0[3] > 128).count();
    if touching * 25 > 2 * (w + h) as usize {
        return Err("the subject is cut off at the edge of the picture".into());
    }
    let seen = || img.enumerate_pixels().filter(|(.., p)| p.0[3] > 8);
    if seen().count() * 100 < (w * h) as usize {
        return Err("there is nothing in it but background".into());
    }
    let (x0, x1) = seen().fold((w, 0), |(a, b), (x, ..)| (a.min(x), b.max(x)));
    let (y0, y1) = seen().fold((h, 0), |(a, b), (_, y, _)| (a.min(y), b.max(y)));
    Ok((imageops::crop_imm(&img, x0, y0, x1 - x0 + 1, y1 - y0 + 1).to_image(), (x0, y0)))
}

/// Asked for a ground tile, models draw a picture of one: with a white margin,
/// a line around it and round corners. Side by side in a game that is a grid
/// of white lines. Only an even margin with a straight edge on all four sides
/// goes; a subject on a white page has neither.
fn without_frame(mut img: RgbImage) -> RgbImage {
    for _ in 0..3 {
        let (w, h) = img.dimensions();
        let most = w.min(h) * 15 / 100;
        let margin = img.get_pixel(0, 0).0;
        let same = |x: u32, y: u32| img.get_pixel(x, y).0.iter().zip(margin).all(|(a, b)| a.abs_diff(b) < 28);
        // How much of the line `d` pixels from a side is margin.
        let share = |side: usize, d: u32| {
            let n = if side < 2 { w } else { h };
            let on = (0..n).filter(|i| match side {
                0 => same(*i, d),
                1 => same(*i, h - 1 - d),
                2 => same(d, *i),
                _ => same(w - 1 - d, *i),
            });
            on.count() as f32 / n as f32
        };
        let depth = |side: usize| (0..most).take_while(|d| share(side, *d) > 0.9).count() as u32;
        let depths = [0, 1, 2, 3].map(depth);
        let step = (w.min(h) / 50).max(1);
        let straight = |side: usize| share(side, depths[side] + step) < 0.35;
        if most < 4 || depths.iter().any(|d| *d == 0 || *d + step >= most) || !(0..4).all(straight) {
            break;
        }
        // Round corners reach further in.
        let mut more = 1;
        let corner = |m: u32| {
            let [t, b, l, r] = depths.map(|d| d + m);
            [(l, t), (w - 1 - r, t), (l, h - 1 - b), (w - 1 - r, h - 1 - b)].iter().any(|(x, y)| same(*x, *y))
        };
        while more < w.min(h) / 16 && corner(more) {
            more += 1;
        }
        let [t, b, l, r] = depths.map(|d| d + more + 1);
        img = imageops::crop_imm(&img, l, t, w - l - r, h - t - b).to_image();
    }
    img
}

/// `finish` for a cut-out that was made by changing `base`: placed and scaled
/// like it, so the subject doesn't jump or shrink when code swaps the two.
pub fn finish_like(raw: &[u8], base: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let alone = || finish(raw, width, height, true);
    let (Ok(img), Ok(base)) = (image::load_from_memory(raw), image::load_from_memory(base)) else { return alone() };
    let ((cut, at), Ok((like, from))) = (subject(&img)?, subject(&base)) else { return alone() };
    if (img.width(), img.height()) != (base.width(), base.height()) {
        return alone();
    }
    let (w, h) = (width as f32, height as f32);
    let (lw, lh) = (like.width() as f32, like.height() as f32);
    let scale = (w / lw).min(h / lh);
    let place =
        |at: u32, from: u32, side: f32, like: f32| (side - like * scale) / 2.0 + (at as f32 - from as f32) * scale;
    let (x, y) = (place(at.0, from.0, w, lw), place(at.1, from.1, h, lh));
    let (cw, ch) = (cut.width() as f32 * scale, cut.height() as f32 * scale);
    if x < -1.0 || y < -1.0 || x + cw > w + 1.0 || y + ch > h + 1.0 {
        return alone(); // something was added around it that needs the room
    }
    let mut canvas = RgbaImage::new(width, height);
    let fitted = scale_down(cut, (cw.round() as u32).max(1), (ch.round() as u32).max(1));
    imageops::overlay(&mut canvas, &fitted, x.round() as i64, y.round() as i64);
    png(&DynamicImage::ImageRgba8(canvas)).map_err(|e| format!("{e:#}"))
}

/// `finish` for an image that shares its frame with `base`, from which it was
/// made: cut out along the very same outline. A dark style darkens the
/// backdrop too, and looking for it again ate a dark tile once.
pub fn finish_framed(raw: &[u8], base: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    if is_clear(raw) || is_clear(base) {
        return finish(raw, width, height, true); // the model knows the outline itself
    }
    let read = |b: &[u8]| image::load_from_memory(b).map(|i| i.to_rgb8());
    let (Ok(img), Ok(base)) = (read(raw), read(base)) else { return finish(raw, width, height, true) };
    if is_blank(&img) {
        return Err("it is blank".into());
    }
    let Ok((mut cut, (x0, y0))) = cut_out(&base) else { return finish(raw, width, height, true) };
    let (w, h) = cut.dimensions();
    // Something sticks out: the frame moved or grew, so that outline doesn't
    // fit. Less than the outline only means that the tile itself was eaten.
    let moved = cut_out(&img).is_ok_and(|(own, at)| {
        let past = |a: u32, b: u32| a.saturating_sub(b) * 40 > w.max(h);
        past(x0, at.0) || past(y0, at.1) || past(at.0 + own.width(), x0 + w) || past(at.1 + own.height(), y0 + h)
    });
    if moved || img.dimensions() != base.dimensions() {
        return finish(raw, width, height, true);
    }
    let outline = cut.clone();
    for (x, y, p) in cut.enumerate_pixels_mut().filter(|(.., p)| p.0[3] > 0) {
        let mut from = (x, y);
        if p.0[3] < 255 {
            // The rim is tinted by the backdrop, so it takes the colour beside it.
            let beside = (y.saturating_sub(2)..=(y + 2).min(h - 1))
                .flat_map(|j| (x.saturating_sub(2)..=(x + 2).min(w - 1)).map(move |i| (i, j)));
            from = beside
                .filter(|(i, j)| outline.get_pixel(*i, *j).0[3] == 255)
                .min_by_key(|(i, j)| i.abs_diff(x) + j.abs_diff(y))
                .unwrap_or(from);
        }
        let Rgb([r, g, b]) = *img.get_pixel(x0 + from.0, y0 + from.1);
        *p = Rgba([r, g, b, p.0[3]]);
    }
    let mut canvas = RgbaImage::new(width, height);
    let fitted = scale_down(cut, width, height);
    let (x, y) = ((width - fitted.width()) / 2, (height - fitted.height()) / 2);
    imageops::replace(&mut canvas, &fitted, x.into(), y.into());
    png(&DynamicImage::ImageRgba8(canvas)).map_err(|e| format!("{e:#}"))
}

/// One part in this many of the picture is a speck, not a part of the subject.
const SPECK: usize = 20_000;

/// The subject alone, cropped, with everything else transparent, and where
/// its corner was.
fn cut_out(img: &RgbImage) -> Result<(RgbaImage, (u32, u32)), String> {
    let (w, h) = img.dimensions();
    let (wu, hu) = (w as usize, h as usize);
    let at = |x: usize, y: usize| y * wu + x;
    let back = Backdrop::sample(img);
    // On a dark backdrop all colours are closer together: a wizard lost the
    // staff he held. So there, less counts as the same.
    let zoom = back.contrast();
    let far: Vec<f32> = img.enumerate_pixels().map(|(x, y, p)| back.distance(x, y, p, DARKEST) * zoom).collect();

    // From the edges inwards, through everything that looks like backdrop.
    let mut out = vec![false; wu * hu];
    let edge = (0..wu).flat_map(|x| [at(x, 0), at(x, hu - 1)]).chain((0..hu).flat_map(|y| [at(0, y), at(wu - 1, y)]));
    let edge: Vec<usize> = edge.collect();
    let touching = edge.iter().filter(|i| far[**i] >= NEAR).count();
    if touching * 25 > edge.len() {
        return Err("the subject is cut off at the edge of the picture, or the background isn't plain".into());
    }
    flood(&edge, &mut out, wu, |i| far[i] < NEAR);
    ground_shadow(img, &back, zoom, &mut out);

    // Patches the subject encloses, if they are clearly backdrop and not specks.
    let mut seen = out.clone();
    for i in 0..far.len() {
        if !seen[i] && far[i] < ENCLOSED {
            // Its rim is tinted by the subject, so it reaches as far as outside.
            let patch = flood(&[i], &mut seen, wu, |j| far[j] < NEAR);
            if patch.len() * SPECK > far.len() {
                patch.into_iter().for_each(|j| out[j] = true);
            }
        }
    }

    // Specks in the empty space: a dot of four pixels in a corner once counted
    // as part of the subject, and pushed a tile out of its middle.
    let mut seen = out.clone();
    for i in 0..seen.len() {
        if !seen[i] {
            let speck = flood(&[i], &mut seen, wu, |_| true);
            if speck.len() * SPECK <= far.len() {
                speck.into_iter().for_each(|j| out[j] = true);
            }
        }
    }

    let glow = glow(img, &back, &out);
    let kept = out.iter().filter(|o| !**o).count() as f32 / out.len() as f32;
    if kept < 0.01 {
        return Err("there is nothing in it but background".into());
    }
    if kept > 0.95 {
        return Err("the background isn't plain, so it can't be removed".into());
    }

    // Trim the tinted rim, then soften it.
    let solid = |x: i64, y: i64| x >= 0 && y >= 0 && x < w as i64 && y < h as i64 && !out[at(x as usize, y as usize)];
    let near =
        |x: u32, y: u32, r: i64| (-r..=r).flat_map(move |dy| (-r..=r).map(move |dx| (x as i64 + dx, y as i64 + dy)));
    let mut core = vec![false; wu * hu];
    for y in 0..h {
        for x in 0..w {
            core[at(x as usize, y as usize)] = near(x, y, 1).all(|(i, j)| solid(i, j));
        }
    }
    let mut cut = RgbaImage::new(w, h);
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for (x, y, p) in cut.enumerate_pixels_mut() {
        let inside = |(i, j): &(i64, i64)| {
            *i >= 0 && *j >= 0 && *i < w as i64 && *j < h as i64 && core[at(*i as usize, *j as usize)]
        };
        let Rgb([r, g, b]) = *img.get_pixel(x, y);
        if let Some(clear) = glow[at(x as usize, y as usize)] {
            *p = clear;
        } else if core[at(x as usize, y as usize)] {
            *p = Rgba([r, g, b, 255]);
        } else {
            // The rim is tinted by the backdrop, so it takes the colour of the subject beside it.
            let (mut sum, mut on) = ([0u32; 3], 0u32);
            for (i, j) in near(x, y, 1).filter(inside) {
                let q = img.get_pixel(i as u32, j as u32).0;
                (0..3).for_each(|k| sum[k] += u32::from(q[k]));
                on += 1;
            }
            let [r, g, b] = sum.map(|s| (s / on.max(1)) as u8);
            *p = Rgba([r, g, b, (on * 255 / 9) as u8]);
        }
        if p.0[3] > 0 {
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
    }
    if x1 < x0 {
        return Err("there is nothing in it but background".into());
    }
    Ok((imageops::crop_imm(&cut, x0, y0, x1 - x0 + 1, y1 - y0 + 1).to_image(), (x0, y0)))
}

/// A shadow painted on the ground is darker than what else counts as backdrop.
/// Its colour can't tell it from a purple subject, but it lies low and is
/// smaller than what casts it.
fn ground_shadow(img: &RgbImage, back: &Backdrop, zoom: f32, out: &mut [bool]) {
    let width = img.width() as usize;
    let rows = || (0..out.len()).filter(|i| !out[*i]).map(|i| i / width);
    let (Some(top), Some(bottom)) = (rows().min(), rows().max()) else { return };
    let subject = rows().count();
    let is_shadow = |i: usize| {
        let (x, y) = ((i % width) as u32, (i / width) as u32);
        i / width > (top + bottom) / 2 && back.distance(x, y, img.get_pixel(x, y), PAINTED) * zoom < NEAR
    };
    // It starts beside pixels that are out already.
    let beside = |i: usize| {
        [i.checked_sub(1), i.checked_sub(width), Some(i + 1), Some(i + width)]
            .into_iter()
            .flatten()
            .any(|j| out.get(j) == Some(&true))
    };
    let from: Vec<usize> = (0..out.len()).filter(|i| !out[*i] && beside(*i)).collect();
    let mut with = out.to_vec();
    if flood(&from, &mut with, width, is_shadow).len() * 3 < subject {
        out.copy_from_slice(&with);
    }
}

/// Light around the subject, such as a glowing crystal's, fades into the
/// backdrop, so its pixels are a mix of both: what they would be without the
/// backdrop. Only what is reached through a smooth fade counts. A subject of
/// about the backdrop's colour starts with a sharp edge.
fn glow(img: &RgbImage, back: &Backdrop, out: &[bool]) -> Vec<Option<Rgba<u8>>> {
    const SMOOTH: u8 = 14;
    const LEFT: f32 = 0.06;
    let (w, h) = img.dimensions();
    let at = |x: u32, y: u32| (y * w + x) as usize;
    let mut found = vec![None; out.len()];
    let mut next: VecDeque<(u32, u32)> =
        (0..h).flat_map(|y| (0..w).map(move |x| (x, y))).filter(|(x, y)| out[at(*x, *y)]).collect();
    while let Some((x, y)) = next.pop_front() {
        let from = img.get_pixel(x, y).0;
        let around = [(x.wrapping_sub(1), y), (x + 1, y), (x, y.wrapping_sub(1)), (x, y + 1)];
        for (i, j) in around.into_iter().filter(|(i, j)| *i < w && *j < h) {
            let to = img.get_pixel(i, j).0;
            if out[at(i, j)] || found[at(i, j)].is_some() || (0..3).any(|k| from[k].abs_diff(to[k]) > SMOOTH) {
                continue;
            }
            let b = back.at(i, j);
            let pink = |c: [f32; 3]| c[0].min(c[2]) - c[1];
            let p = to.map(f32::from);
            let share = (pink(p) / pink(b).max(1.0)).clamp(0.0, 1.0);
            if share < LEFT {
                continue;
            }
            let own = |k: usize| ((p[k] - share * b[k]) / (1.0 - share).max(0.05)).clamp(0.0, 255.0) as u8;
            found[at(i, j)] = Some(Rgba([own(0), own(1), own(2), ((1.0 - share) * 255.0) as u8]));
            next.push_back((i, j));
        }
    }
    found
}

/// Scale to fit, weighing colours by how solid they are, so what is clear
/// doesn't bleed into the edge.
fn scale_down(mut img: RgbaImage, width: u32, height: u32) -> RgbaImage {
    for p in img.pixels_mut() {
        let a = u32::from(p.0[3]);
        (0..3).for_each(|i| p.0[i] = (u32::from(p.0[i]) * a / 255) as u8);
    }
    let mut out = DynamicImage::ImageRgba8(img).resize(width, height, FilterType::Lanczos3).to_rgba8();
    for p in out.pixels_mut() {
        let a = u32::from(p.0[3]).max(1);
        (0..3).for_each(|i| p.0[i] = (u32::from(p.0[i]) * 255 / a).min(255) as u8);
        if p.0[3] > 247 {
            p.0[3] = 255; // the filter rings a little
        }
    }
    out
}

/// Mark everything reachable from `from` through pixels that `pass`. Returns them.
fn flood(from: &[usize], mark: &mut [bool], width: usize, pass: impl Fn(usize) -> bool) -> Vec<usize> {
    let size = mark.len();
    let mut found = vec![];
    let mut next: VecDeque<usize> = VecDeque::new();
    let mut visit = |i: usize, next: &mut VecDeque<usize>| {
        if !mark[i] && pass(i) {
            mark[i] = true;
            found.push(i);
            next.push_back(i);
        }
    };
    from.iter().for_each(|i| visit(*i, &mut next));
    while let Some(i) = next.pop_front() {
        let x = i % width;
        if x > 0 {
            visit(i - 1, &mut next);
        }
        if x + 1 < width {
            visit(i + 1, &mut next);
        }
        if i >= width {
            visit(i - width, &mut next);
        }
        if i + width < size {
            visit(i + width, &mut next);
        }
    }
    found
}

/// The backdrop's colour, which drifts across the picture: one sample per
/// corner, blended in between.
struct Backdrop {
    corners: [[f32; 3]; 4],
    size: (f32, f32),
}

impl Backdrop {
    fn sample(img: &RgbImage) -> Self {
        let (w, h) = img.dimensions();
        let n = (w.min(h) / 16).max(1);
        let corner = |x0: u32, y0: u32| {
            let mut c = [0; 3].map(|_| Vec::with_capacity((n * n) as usize));
            for y in y0..y0 + n {
                for x in x0..x0 + n {
                    let p = img.get_pixel(x, y).0;
                    (0..3).for_each(|i| c[i].push(p[i]));
                }
            }
            c.map(|mut v| {
                v.sort_unstable();
                v[v.len() / 2] as f32
            })
        };
        Self {
            corners: [corner(0, 0), corner(w - n, 0), corner(0, h - n), corner(w - n, h - n)],
            size: (w.max(2) as f32 - 1.0, h.max(2) as f32 - 1.0),
        }
    }

    /// How much weaker it is than the magenta that was asked for, from 1 up.
    fn contrast(&self) -> f32 {
        let strength = |c: &[f32; 3]| (c[0].max(c[2]) - c[1]).max(1.0);
        let weakest = self.corners.iter().map(strength).fold(f32::MAX, f32::min);
        (180.0 / weakest).clamp(1.0, 3.0)
    }

    fn at(&self, x: u32, y: u32) -> [f32; 3] {
        let (u, v) = (x as f32 / self.size.0, y as f32 / self.size.1);
        let [a, b, c, d] = &self.corners;
        std::array::from_fn(|i| (a[i] * (1.0 - u) + b[i] * u) * (1.0 - v) + (c[i] * (1.0 - u) + d[i] * u) * v)
    }

    /// How far a pixel is from the backdrop there, ignoring brightness: a
    /// shadow on the backdrop is still backdrop.
    fn distance(&self, x: u32, y: u32, p: &Rgb<u8>, darkest: f32) -> f32 {
        let back = self.at(x, y);
        let p: [f32; 3] = p.0.map(f32::from);
        let dot = |m: &[f32; 3], n: &[f32; 3]| m.iter().zip(n).map(|(s, t)| s * t).sum::<f32>();
        let k = (dot(&p, &back) / dot(&back, &back).max(1.0)).clamp(darkest, 1.2);
        let off: [f32; 3] = std::array::from_fn(|i| p[i] - k * back[i]);
        // In the dark all colours come closer together, so there it has to match better.
        dot(&off, &off).sqrt() * (DARKEST / k).max(1.0).powi(2)
    }
}

/// One flat colour, give or take noise.
fn is_blank(img: &RgbImage) -> bool {
    let small = imageops::thumbnail(img, 64, 64);
    let mean: [f32; 3] =
        std::array::from_fn(|i| small.pixels().map(|p| p.0[i] as f32).sum::<f32>() / small.pixels().len() as f32);
    let spread = small.pixels().map(|p| (0..3).map(|i| (p.0[i] as f32 - mean[i]).powi(2)).sum::<f32>()).sum::<f32>();
    (spread / small.pixels().len() as f32).sqrt() < 4.0
}

fn png(img: &DynamicImage) -> Result<Vec<u8>> {
    let mut out = Cursor::new(vec![]);
    img.write_to(&mut out, ImageFormat::Png)?;
    Ok(out.into_inner())
}

/// The finished PNG in the format its path asks for.
pub fn encode(finished: &[u8], path: &Path) -> Result<Vec<u8>> {
    let format = ImageFormat::from_path(path).with_context(|| format!("{} isn't an image file", path.display()))?;
    if format == ImageFormat::Png {
        return Ok(finished.to_vec());
    }
    let img = image::load_from_memory(finished)?;
    let img = if format == ImageFormat::Jpeg { DynamicImage::ImageRgb8(img.to_rgb8()) } else { img };
    let mut out = Cursor::new(vec![]);
    img.write_to(&mut out, format).with_context(|| format!("writing {}", path.display()))?;
    Ok(out.into_inner())
}

/// The squares of a placeholder's grid.
pub const GRID: u32 = 32;

/// A stand-in until the real image is made: a box in a colour of its own with
/// a grid and a rim. On plain grey nobody saw that a surface was drawn forty
/// times too large, or which box was the road and which the grass.
pub fn placeholder(path: &str, width: u32, height: u32, transparent: bool) -> Result<Vec<u8>> {
    let (w, h) = (width.max(1), height.max(1));
    let turn = path.bytes().fold(7u32, |n, b| n.wrapping_mul(31).wrapping_add(b.into())) % 360;
    // A light, muted colour from its place on the colour wheel.
    let part = |shift: f32| (turn as f32 + shift).to_radians().cos().mul_add(38.0, 178.0) as u8;
    let fill = [part(0.0), part(240.0), part(120.0)];
    let rim = (w.min(h) / 32).max(1);
    let img = RgbaImage::from_fn(w, h, |x, y| {
        let edge = x < rim || y < rim || w - x <= rim || h - y <= rim;
        let line = x % GRID == 0 || y % GRID == 0;
        let shade = if edge {
            0.45
        } else if line {
            0.75
        } else {
            1.0
        };
        let [r, g, b] = fill.map(|v| (f32::from(v) * shade) as u8);
        Rgba([r, g, b, if transparent && !edge && !line { 150 } else { 255 }])
    });
    png(&DynamicImage::ImageRgba8(img))
}

/// A picture for the model that judges it: large, on plain grey.
pub fn for_judging(finished: &[u8]) -> Result<Vec<u8>> {
    let img = image::load_from_memory(finished)?;
    on_grey(&[img.resize(512, 512, FilterType::Lanczos3).to_rgba8()])
}

/// A photo or a drawing of someone else's, for a chat model to look at.
pub fn for_showing(file: &[u8]) -> Result<Vec<u8>> {
    let img = image::load_from_memory(file)?;
    let img = if img.width().max(img.height()) > 1024 { img.resize(1024, 1024, FilterType::Triangle) } else { img };
    on_grey(&[img.to_rgba8()])
}

/// Small art at the size it is used, side by side. A picture of its own: next
/// to the large one, the model took the small copy for part of the drawing.
pub fn at_real_size(finished: &[Vec<u8>]) -> Result<Option<Vec<u8>>> {
    let all: Vec<RgbaImage> =
        finished.iter().map(|b| Ok(image::load_from_memory(b)?.to_rgba8())).collect::<Result<_>>()?;
    let small = !all.is_empty() && all.iter().all(|i| i.width().max(i.height()) < 256);
    small.then(|| on_grey(&all)).transpose()
}

fn on_grey(row: &[RgbaImage]) -> Result<Vec<u8>> {
    const GAP: u32 = 24;
    let width = row.iter().map(|i| i.width() + GAP).sum::<u32>() + GAP;
    let height = row.iter().map(|i| i.height()).max().unwrap_or(0) + 2 * GAP;
    let mut canvas = RgbaImage::from_pixel(width, height, Rgba([128, 128, 128, 255]));
    let mut x = GAP;
    for img in row {
        imageops::overlay(&mut canvas, img, i64::from(x), i64::from(GAP));
        x += img.width() + GAP;
    }
    png(&DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(canvas).to_rgb8()))
}

/// Several finished images on one sheet, all the same height, numbered from 1.
pub fn sheet(finished: &[Vec<u8>]) -> Result<Vec<u8>> {
    const CELL: u32 = 300;
    const PER_ROW: u32 = 4;
    let n = finished.len() as u32;
    let rows = n.div_ceil(PER_ROW).max(1);
    let mut canvas = RgbaImage::from_pixel(n.clamp(1, PER_ROW) * CELL, rows * CELL, Rgba([128, 128, 128, 255]));
    for (i, bytes) in (0u32..).zip(finished) {
        let img = image::load_from_memory(bytes)?.resize(CELL - 24, CELL - 48, FilterType::Lanczos3).to_rgba8();
        let (x, y) = (i % PER_ROW * CELL, i / PER_ROW * CELL);
        imageops::overlay(&mut canvas, &img, i64::from(x + (CELL - img.width()) / 2), i64::from(y + 40));
        write_number(&mut canvas, i + 1, x + 12, y + 8);
    }
    png(&DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(canvas).to_rgb8()))
}

/// White digits on black. Each digit is 3x5 dots, one row per three bits.
fn write_number(canvas: &mut RgbaImage, number: u32, x: u32, y: u32) {
    const DOT: u32 = 4;
    const DIGITS: [u16; 10] =
        [0o75557, 0o26227, 0o71747, 0o71717, 0o55711, 0o74717, 0o74757, 0o71111, 0o75757, 0o75717];
    let digits: Vec<usize> = number.to_string().bytes().map(|b| usize::from(b - b'0')).collect();
    let on = |dx: u32, dy: u32| {
        // One dot of black around every digit.
        let (col, row) = (dx / DOT, dy / DOT);
        let (digit, col) = (digits.get((col / 4) as usize), col % 4);
        (1..=5).contains(&row) && col > 0 && digit.is_some_and(|d| DIGITS[*d] >> (3 * (5 - row) + (3 - col)) & 1 == 1)
    };
    for dy in 0..7 * DOT {
        for dx in 0..(4 * digits.len() as u32 + 1) * DOT {
            let shade = if on(dx, dy) { 255 } else { 0 };
            canvas.put_pixel(x + dx, y + dy, Rgba([shade, shade, shade, 255]));
        }
    }
}

/// The main colours of some finished images, as `#rrggbb`, most used first.
pub fn palette(finished: &[Vec<u8>]) -> Vec<String> {
    let mut found: std::collections::BTreeMap<[u8; 3], [u64; 4]> = Default::default();
    for img in finished.iter().filter_map(|b| image::load_from_memory(b).ok()) {
        // Every image counts the same, whatever its size.
        for p in img.thumbnail(96, 96).to_rgba8().pixels().filter(|p| p.0[3] > 200) {
            let sum = found.entry([p.0[0] / 48, p.0[1] / 48, p.0[2] / 48]).or_default();
            (0..3).for_each(|i| sum[i] += u64::from(p.0[i]));
            sum[3] += 1;
        }
    }
    let mut all: Vec<[u64; 4]> = found.into_values().collect();
    all.sort_by_key(|s| std::cmp::Reverse(s[3]));
    all.iter().take(6).map(|[r, g, b, n]| format!("#{:02x}{:02x}{:02x}", r / n, g / n, b / n)).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A disc on an uneven backdrop with a soft shadow and a hole in it, the
    /// way image models draw one.
    pub(crate) fn drawn(subject: [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_fn(256, 256, |x, y| {
            let (dx, dy) = (x as f32 - 128.0, y as f32 - 110.0);
            let r = (dx * dx + dy * dy).sqrt();
            let shade = 1.0 - (y as f32 / 256.0) * 0.12 - if (y as f32 - 200.0).abs() < 12.0 { 0.25 } else { 0.0 };
            if (18.0..70.0).contains(&r) {
                Rgb(subject)
            } else {
                Rgb([(235.0 * shade) as u8, (15.0 * shade) as u8, (140.0 * shade) as u8])
            }
        });
        png(&DynamicImage::ImageRgb8(img)).unwrap()
    }

    #[test]
    fn takes_out_an_uneven_backdrop_its_shadow_and_the_hole() {
        let out = finish(&drawn([250, 250, 250]), 64, 64, true).unwrap();
        let img = image::load_from_memory(&out).unwrap().to_rgba8();
        assert_eq!(img.dimensions(), (64, 64));
        assert_eq!(img.get_pixel(0, 0).0[3], 0, "corner");
        assert_eq!(img.get_pixel(32, 32).0[3], 0, "the hole");
        assert_eq!(img.get_pixel(32, 5).0, [250, 250, 250, 255], "the subject fills the size");
        let pink = img.pixels().filter(|p| p.0[3] > 20 && p.0[0] > p.0[1].saturating_add(40)).count();
        assert_eq!(pink, 0);
    }

    fn disc(colour: impl Fn(f32) -> Rgba<u8>) -> Vec<u8> {
        let far = |x: u32, y: u32| (x as f32 - 128.0).hypot(y as f32 - 128.0);
        png(&DynamicImage::ImageRgba8(RgbaImage::from_fn(256, 256, |x, y| colour(far(x, y))))).unwrap()
    }

    #[test]
    fn real_transparency_is_used_as_it_is() {
        // Pink on purpose: nothing is taken for backdrop.
        let raw = disc(|r| {
            Rgba([
                255,
                0,
                255,
                if r < 60.0 {
                    255
                } else if r < 80.0 {
                    100
                } else {
                    0
                },
            ])
        });
        assert!(is_clear(&raw) && !is_clear(&on_backdrop(&raw).unwrap()));
        let img = image::load_from_memory(&finish(&raw, 160, 160, true).unwrap()).unwrap().to_rgba8();
        let alpha = |x: u32| img.get_pixel(x, 80).0[3];
        assert!(alpha(80) == 255 && (90..110).contains(&alpha(10)) && img.get_pixel(1, 1).0[3] == 0);
        assert!(finish(&disc(|r| Rgba([9, 9, 9, if r < 150.0 { 255 } else { 0 }])), 64, 64, true).is_err(), "cut off");
    }

    #[test]
    fn a_speck_does_not_move_the_subject() {
        let raw = RgbImage::from_fn(300, 300, |x, y| match () {
            _ if (100..200).contains(&x) && (60..160).contains(&y) => Rgb([150, 100, 50]),
            _ if (3..5).contains(&x) && y == 290 => Rgb([255, 255, 255]),
            _ => Rgb([245, 20, 180]),
        });
        let (cut, at) = cut_out(&raw).unwrap();
        assert!(cut.width() <= 102 && cut.height() <= 102, "{:?} at {at:?}", cut.dimensions());
    }

    #[test]
    fn a_dark_painted_shadow_goes_whole() {
        // Colours of a real drawing: only the middle of its shadow went, and
        // the rest was a hook beside a boulder that no new drawing got rid of.
        let raw = RgbImage::from_fn(200, 150, |x, y| {
            let inside = |cx: f32, cy: f32, rx: f32, ry: f32| {
                ((x as f32 - cx) / rx).powi(2) + ((y as f32 - cy) / ry).powi(2) < 1.0
            };
            match () {
                _ if inside(90.0, 70.0, 37.0, 27.0) => Rgb([140, 138, 150]),
                _ if inside(90.0, 70.0, 40.0, 30.0) => Rgb([17, 14, 16]),
                _ if inside(110.0, 95.0, 45.0, 14.0) => Rgb([152, 1, 91]),
                _ => Rgb([255, 20, 182]),
            }
        });
        let (cut, _) = cut_out(&raw).unwrap();
        assert!(cut.width() <= 82 && cut.height() <= 62, "only the boulder is left: {:?}", cut.dimensions());
    }

    #[test]
    fn a_purple_subject_is_no_shadow_and_a_glow_has_no_halo() {
        let back = [250.0, 5.0, 250.0];
        let img = |raw: Vec<u8>| image::load_from_memory(&finish(&raw, 160, 160, true).unwrap()).unwrap().to_rgba8();
        let ogre = img(disc(|r| if r < 60.0 { Rgba([128, 0, 128, 255]) } else { Rgba([250, 5, 250, 255]) }));
        assert_eq!(ogre.get_pixel(80, 80).0, [128, 0, 128, 255]);
        let crystal = img(disc(|r| {
            let light = (1.0 - (r - 30.0) / 60.0).clamp(0.0, 1.0);
            let mix = |i: usize, l: f32| (l * light + back[i] * (1.0 - light)) as u8;
            Rgba([mix(0, 90.0), mix(1, 220.0), mix(2, 250.0), 255])
        }));
        assert_eq!(crystal.get_pixel(80, 80).0[3], 255);
        let pink = crystal.pixels().filter(|p| p.0[3] > 40 && p.0[0] > p.0[1].saturating_add(40)).count();
        assert_eq!(pink, 0);
    }

    #[test]
    fn a_tile_loses_its_frame_and_a_white_page_stays() {
        let draw = |tile: bool| {
            let img = RgbImage::from_fn(200, 200, |x, y| {
                let from_edge = x.min(y).min(199 - x).min(199 - y);
                let round = (x as f32 - 100.0).hypot(y as f32 - 100.0) < 80.0;
                Rgb(match from_edge {
                    0..10 if tile => [255, 255, 255],
                    10..12 if tile => [0, 0, 0],
                    _ if tile || round => [40, 160 + (x % 20) as u8, 40],
                    _ => [255, 255, 255],
                })
            });
            let out = finish(&png(&DynamicImage::ImageRgb8(img)).unwrap(), 100, 100, false).unwrap();
            image::load_from_memory(&out).unwrap().to_rgb8()
        };
        let tile = draw(true);
        assert!([(0, 0), (99, 50), (50, 0), (0, 99)].iter().all(|(x, y)| tile.get_pixel(*x, *y).0[1] > 140));
        assert!(tile.pixels().all(|p| p.0[0] < 100), "no white left");
        let page = draw(false);
        assert_eq!(page.get_pixel(0, 0).0, [255; 3]);
        assert_eq!(page.get_pixel(50, 6).0, [255; 3], "not cropped");
    }

    #[test]
    fn a_variant_keeps_the_place_and_size_of_its_base() {
        let art = |extra: Option<(u32, u32)>| {
            let img = RgbImage::from_fn(256, 256, |x, y| {
                let body = (60..200).contains(&x) && (100..170).contains(&y);
                let more = extra.is_some_and(|(top, end)| (180..200).contains(&x) && (top..end).contains(&y));
                if body || more { Rgb([20, 60, 20]) } else { Rgb([255, 0, 255]) }
            });
            png(&DynamicImage::ImageRgb8(img)).unwrap()
        };
        let solid = |b: Vec<u8>| {
            let img = image::load_from_memory(&b).unwrap().to_rgba8();
            let row = |y: u32| (0..70).filter(|x| img.get_pixel(*x, y).0[3] > 128).count();
            (row(35), row(12))
        };
        let base = art(None);
        assert_eq!(solid(finish(&base, 70, 70, true).unwrap()), (70, 0));
        let (body, hat) = solid(finish_like(&art(Some((80, 100))), &base, 70, 70).unwrap());
        assert!(body == 70 && hat > 5, "the hat fits above the same body: {body} {hat}");
        // A pole too tall for the picture: then all of it shows, smaller.
        assert!(solid(finish_like(&art(Some((10, 100))), &base, 70, 70).unwrap()).0 < 70);
    }

    #[test]
    fn a_sheet_numbers_its_images() {
        let one = placeholder("a.png", 64, 64, true).unwrap();
        let img = image::load_from_memory(&sheet(&vec![one; 5]).unwrap()).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (1200, 600));
        // A 1 has no dot at its top left, a 5 has.
        assert_eq!((img.get_pixel(18, 14).0[0], img.get_pixel(18, 314).0[0]), (0, 255));
    }

    #[test]
    fn a_palette_lists_the_most_used_colours_first() {
        let img = RgbImage::from_fn(96, 96, |x, _| if x < 64 { Rgb([200, 20, 20]) } else { Rgb([10, 10, 100]) });
        let colours = palette(&[png(&DynamicImage::ImageRgb8(img)).unwrap()]);
        assert_eq!(colours[..2], ["#c81414", "#0a0a64"]);
    }

    #[test]
    fn says_what_is_wrong() {
        let flat = |c| png(&DynamicImage::ImageRgb8(RgbImage::from_pixel(128, 128, Rgb(c)))).unwrap();
        assert!(finish(b"nope", 8, 8, false).unwrap_err().contains("readable"));
        assert!(finish(&flat([9, 9, 9]), 8, 8, false).unwrap_err().contains("blank"));
        let cut_off = RgbImage::from_fn(128, 128, |x, y| {
            if (30..100).contains(&x) && y > 40 { Rgb([20, 200, 20]) } else { Rgb([255, 0, 255]) }
        });
        let cut_off = png(&DynamicImage::ImageRgb8(cut_off)).unwrap();
        assert!(finish(&cut_off, 64, 64, true).unwrap_err().contains("cut off"));
        assert!(finish(&cut_off, 64, 64, false).is_ok(), "fine for a picture that isn't cut out");
    }

    #[test]
    fn opaque_pictures_fill_their_size_and_keep_their_format() {
        let out = finish(&drawn([10, 20, 30]), 120, 40, false).unwrap();
        for name in ["a.png", "a.jpg", "a.webp"] {
            let bytes = encode(&out, Path::new(name)).unwrap();
            assert_eq!(image::guess_format(&bytes).unwrap(), ImageFormat::from_path(name).unwrap());
            let img = image::load_from_memory(&bytes).unwrap();
            assert_eq!((img.width(), img.height()), (120, 40));
        }
        assert!(encode(&out, Path::new("a.svg")).is_err());
    }

    #[test]
    fn placeholders_have_the_right_size_and_are_always_the_same() {
        let p = placeholder("a.png", 48, 20, true).unwrap();
        let img = image::load_from_memory(&p).unwrap();
        assert_eq!((img.width(), img.height()), (48, 20));
        assert_eq!(p, placeholder("a.png", 48, 20, true).unwrap());
        assert_ne!(p, placeholder("b.png", 48, 20, true).unwrap(), "each has its own colour");
    }

    #[test]
    fn a_surface_joins_up_with_itself() {
        // Bright in the middle and darker to one side, with grain.
        let img = RgbImage::from_fn(128, 96, |x, y| {
            let d = (x as f32 - 50.0).hypot(y as f32 - 48.0);
            let v = 200.0 - d + ((x * 7 + y * 13) % 11) as f32;
            Rgb([v as u8 / 2, v as u8, 40])
        });
        let out = repeating(&png(&DynamicImage::ImageRgb8(img.clone())).unwrap()).unwrap();
        let out = image::load_from_memory(&out).unwrap().to_rgb8();
        let step = |i: &RgbImage| {
            let row = (0..96).map(|y| i.get_pixel(0, y).0[1].abs_diff(i.get_pixel(127, y).0[1])).max();
            let col = (0..128).map(|x| i.get_pixel(x, 0).0[1].abs_diff(i.get_pixel(x, 95).0[1])).max();
            row.max(col).unwrap()
        };
        assert!(step(&img) > 25 && step(&out) < 20, "{} then {}", step(&img), step(&out));
        assert_eq!(out.dimensions(), (128, 96));
    }

    /// Look at real drawings: `DIBBER_TEST_ART=<folder> cargo test cuts_out_real_art -- --ignored`
    #[test]
    fn a_framed_set_is_cut_along_one_outline() {
        // The same dark tile twice, the second time on a backdrop gone as dark.
        let tile = |back: [u8; 3], x0: u32| {
            let img = RgbImage::from_fn(200, 200, |x, y| {
                let inside = (x0..x0 + 120).contains(&x) && (40..160).contains(&y);
                let middle = (90..110).contains(&x) && (90..110).contains(&y);
                Rgb(if middle {
                    [250, 220, 40]
                } else if inside {
                    [40, 30, 50]
                } else {
                    back
                })
            });
            png(&DynamicImage::ImageRgb8(img)).unwrap()
        };
        let base = tile([200, 30, 160], 40);
        let member = tile([70, 35, 70], 40);
        let read = |b: Vec<u8>| image::load_from_memory(&b).unwrap().to_rgba8();
        let (a, b) = (read(finish(&base, 60, 60, true).unwrap()), read(finish_framed(&member, &base, 60, 60).unwrap()));
        assert!(a.pixels().zip(b.pixels()).all(|(a, b)| a.0[3] == b.0[3]), "the same outline");
        assert_eq!(b.get_pixel(10, 10).0, [40, 30, 50, 255], "the dark tile is whole");

        // A tile somewhere else is cut out on its own.
        let moved = tile([200, 30, 160], 60);
        assert_eq!(finish_framed(&moved, &base, 60, 60), finish(&moved, 60, 60, true));
    }

    #[test]
    #[ignore = "needs a folder of drawings"]
    fn cuts_out_real_art() {
        let dir = std::path::PathBuf::from(std::env::var("DIBBER_TEST_ART").unwrap());
        for f in std::fs::read_dir(&dir).unwrap().flatten().map(|f| f.path()) {
            let name = f.file_stem().unwrap().to_string_lossy().to_string();
            let t = std::time::Instant::now();
            let raw = std::fs::read(&f).unwrap();
            // With a base, they are members of its framed set.
            let made = match std::env::var("DIBBER_TEST_BASE") {
                Ok(base) => finish_framed(&raw, &std::fs::read(base).unwrap(), 200, 200),
                Err(_) => finish(&raw, 200, 200, true),
            };
            match made {
                Ok(p) => {
                    std::fs::create_dir_all(dir.join("out")).unwrap();
                    std::fs::write(dir.join("out").join(format!("{name}.png")), for_judging(&p).unwrap()).unwrap();
                    println!("{name}: {:.1?}", t.elapsed());
                }
                Err(e) => println!("{name}: {e}"),
            }
        }
    }
}
