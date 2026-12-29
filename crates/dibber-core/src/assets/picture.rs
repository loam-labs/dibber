//! What code can do to a picture without a model: remove its background, fit
//! it to size, spot the plain failures, and draw placeholders.
//!
//! Image models can't draw transparency. They are asked for a flat backdrop
//! instead ([`BACKDROP`]), and this takes it out. They never hit the exact
//! colour, shade it unevenly and add soft shadows, so a pixel counts as
//! backdrop when it is a lighter or darker version of the colour at the edges.

use std::collections::VecDeque;
use std::io::Cursor;
use std::path::Path;

use anyhow::{Context, Result};
use image::imageops::{self, FilterType};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};

/// How the prompt asks for a backdrop that can be removed.
pub const BACKDROP: &str = "One single subject, whole and centred with empty space around it, on a flat plain \
     magenta #FF00FF background. No shadow, no ground, no text.";

/// How far from the backdrop's colour still counts, reached from the edge.
const NEAR: f32 = 48.0;
/// The same for a patch enclosed by the subject, such as between its legs.
/// Stricter: it could be part of the subject.
const ENCLOSED: f32 = 24.0;

/// Turn what the model drew into the asset: background out if it should be
/// transparent, scaled to `width` x `height`, as PNG. Err = what is wrong
/// with it, in words for the next try.
pub fn finish(raw: &[u8], width: u32, height: u32, transparent: bool) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(raw).map_err(|e| format!("it isn't a readable image: {e}"))?.to_rgb8();
    if is_blank(&img) {
        return Err("it is blank".into());
    }
    let out = if transparent {
        let cut = cut_out(&img)?;
        let mut canvas = RgbaImage::new(width, height);
        let fitted = scale_down(cut, width, height);
        let (x, y) = ((width - fitted.width()) / 2, (height - fitted.height()) / 2);
        imageops::replace(&mut canvas, &fitted, x.into(), y.into());
        DynamicImage::ImageRgba8(canvas)
    } else {
        DynamicImage::ImageRgb8(img).resize_to_fill(width, height, FilterType::Lanczos3)
    };
    png(&out).map_err(|e| format!("{e:#}"))
}

/// The subject alone, cropped, with everything else transparent.
fn cut_out(img: &RgbImage) -> Result<RgbaImage, String> {
    let (w, h) = img.dimensions();
    let (wu, hu) = (w as usize, h as usize);
    let at = |x: usize, y: usize| y * wu + x;
    let back = Backdrop::sample(img);
    let far: Vec<f32> = img.enumerate_pixels().map(|(x, y, p)| back.distance(x, y, p)).collect();

    // From the edges inwards, through everything that looks like backdrop.
    let mut out = vec![false; wu * hu];
    let edge = (0..wu).flat_map(|x| [at(x, 0), at(x, hu - 1)]).chain((0..hu).flat_map(|y| [at(0, y), at(wu - 1, y)]));
    let edge: Vec<usize> = edge.collect();
    let touching = edge.iter().filter(|i| far[**i] >= NEAR).count();
    if touching * 25 > edge.len() {
        return Err("the subject is cut off at the edge of the picture, or the background isn't plain".into());
    }
    flood(&edge, &mut out, wu, |i| far[i] < NEAR);

    // Patches the subject encloses, if they are clearly backdrop and not specks.
    let mut seen = out.clone();
    for i in 0..far.len() {
        if !seen[i] && far[i] < ENCLOSED {
            let patch = flood(&[i], &mut seen, wu, |j| far[j] < ENCLOSED);
            if patch.len() * 20_000 > far.len() {
                patch.into_iter().for_each(|j| out[j] = true);
            }
        }
    }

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
        if core[at(x as usize, y as usize)] {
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
        let alpha = p.0[3];
        if alpha > 0 {
            (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
        }
    }
    if x1 < x0 {
        return Err("there is nothing in it but background".into());
    }
    Ok(imageops::crop_imm(&cut, x0, y0, x1 - x0 + 1, y1 - y0 + 1).to_image())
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

    /// How far a pixel is from the backdrop there, ignoring brightness: a
    /// shadow on the backdrop is still backdrop.
    fn distance(&self, x: u32, y: u32, p: &Rgb<u8>) -> f32 {
        let (u, v) = (x as f32 / self.size.0, y as f32 / self.size.1);
        let [a, b, c, d] = &self.corners;
        let back: [f32; 3] =
            std::array::from_fn(|i| (a[i] * (1.0 - u) + b[i] * u) * (1.0 - v) + (c[i] * (1.0 - u) + d[i] * u) * v);
        let p: [f32; 3] = p.0.map(f32::from);
        let dot = |m: &[f32; 3], n: &[f32; 3]| m.iter().zip(n).map(|(s, t)| s * t).sum::<f32>();
        let k = (dot(&p, &back) / dot(&back, &back).max(1.0)).clamp(0.55, 1.2);
        let off: [f32; 3] = std::array::from_fn(|i| p[i] - k * back[i]);
        dot(&off, &off).sqrt()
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

/// A stand-in of the right size: grey with a cross, so nobody mistakes it for art.
pub fn placeholder(width: u32, height: u32, transparent: bool) -> Result<Vec<u8>> {
    let (w, h) = (width.max(1), height.max(1));
    let line = (w.min(h) / 32).max(1) as i64;
    let img = RgbaImage::from_fn(w, h, |x, y| {
        let along = (x as i64 * h as i64) / w as i64;
        let cross = (y as i64 - along).abs() < line || (y as i64 - (h as i64 - 1 - along)).abs() < line;
        let rim = (x as i64) < line || (y as i64) < line || (w - x) as i64 <= line || (h - y) as i64 <= line;
        match (cross || rim, transparent) {
            (true, _) => Rgba([120, 120, 120, 255]),
            (false, true) => Rgba([170, 170, 170, 120]),
            (false, false) => Rgba([200, 200, 200, 255]),
        }
    });
    png(&DynamicImage::ImageRgba8(img))
}

/// A picture for the model that judges it: large, on plain grey.
pub fn for_judging(finished: &[u8]) -> Result<Vec<u8>> {
    let img = image::load_from_memory(finished)?;
    on_grey(&[img.resize(512, 512, FilterType::Lanczos3).to_rgba8()])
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
        let p = placeholder(48, 20, true).unwrap();
        let img = image::load_from_memory(&p).unwrap();
        assert_eq!((img.width(), img.height()), (48, 20));
        assert_eq!(p, placeholder(48, 20, true).unwrap());
    }

    /// Look at real drawings: `DIBBER_TEST_ART=<folder> cargo test cuts_out_real_art -- --ignored`
    #[test]
    #[ignore = "needs a folder of drawings"]
    fn cuts_out_real_art() {
        let dir = std::path::PathBuf::from(std::env::var("DIBBER_TEST_ART").unwrap());
        for f in std::fs::read_dir(&dir).unwrap().flatten().map(|f| f.path()) {
            let name = f.file_stem().unwrap().to_string_lossy().to_string();
            let t = std::time::Instant::now();
            match finish(&std::fs::read(&f).unwrap(), 200, 200, true) {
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
