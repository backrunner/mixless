//! Source-anchored waveform textures. Playback moves cached pixels instead of
//! resampling the peak envelope every display frame (which makes it breathe).
use super::*;
use gpui::{ContentMask, RenderImage, point, size};
use std::{
    collections::{HashMap, HashSet},
    sync::mpsc::{Receiver, Sender, channel},
};

const WIDTH: i64 = 512;
const MAX_TILES: usize = 32;
/// Quantize tile step into fine log-spaced buckets (~0.54% wide) so tempo glides
/// and micro-PLL bends reuse GPU-scaled cached tiles instead of thrashing.
const STEP_BUCKETS_PER_OCTAVE: f64 = 128.0;
/// Maximum bucket distance (~9%) allowed when painting adjacent cached tiles
/// while the exact bucket renders asynchronously on the background thread.
const MAX_FALLBACK_BUCKET_DELTA: i32 = 16;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    index: i64,
    step: u64,
    frames: u64,
    height: u16,
    vertical: bool,
}
type Reply = (Key, Arc<RenderImage>);
#[derive(Default)]
struct Store {
    images: HashMap<Key, (Arc<RenderImage>, u64)>,
    tick: u64,
    pending: HashSet<Key>,
    tx: Option<Sender<Key>>,
    rx: Option<Receiver<Reply>>,
}
#[derive(Default)]
pub(super) struct TileCache(Mutex<Store>);

fn step_bucket(step: f64) -> i32 {
    (step.log2() * STEP_BUCKETS_PER_OCTAVE).round() as i32
}

fn bucket_step(bucket: i32) -> f64 {
    (bucket as f64 / STEP_BUCKETS_PER_OCTAVE).exp2()
}

fn tile_range(frame: f64, frames: f64, fpp: f64, anchor: f64, span: f64, step: f64) -> (i64, i64) {
    let first = (((frame - anchor * fpp) / step / WIDTH as f64).floor() as i64).max(0);
    let last = (((frame + (span - anchor) * fpp) / step / WIDTH as f64).floor() as i64)
        .min((frames / step / WIDTH as f64).floor() as i64);
    (first, last)
}

impl TileCache {
    pub(super) fn poll(&self) -> bool {
        let mut guard = self.0.lock().unwrap();
        let cache = &mut *guard;
        let mut changed = false;
        while let Some(Ok((key, image))) = cache.rx.as_ref().map(|rx| rx.try_recv()) {
            cache.pending.remove(&key);
            let tick = cache.tick;
            cache.tick = tick.wrapping_add(1);
            cache.images.insert(key, (image, tick));
            while cache.images.len() > MAX_TILES {
                if let Some((&old, _)) = cache.images.iter().min_by_key(|(_, (_, t))| *t) {
                    cache.images.remove(&old);
                } else {
                    break;
                }
            }
            changed = true;
        }
        changed
    }

    fn request(cache: &mut Store, data: &Arc<WaveCache>, key: Key) {
        // Bound stale requests when a user resizes or scrubs rapidly.
        if cache.pending.len() >= 12 || !cache.pending.insert(key) {
            return;
        }
        if cache.tx.is_none() {
            let (tx, requests) = channel::<Key>();
            let (replies, rx) = channel();
            let data = Arc::downgrade(data);
            std::thread::spawn(move || {
                while let Ok(key) = requests.recv() {
                    let Some(data) = data.upgrade() else { break };
                    let image = render(&data, key);
                    if replies.send((key, Arc::new(image))).is_err() {
                        break;
                    }
                }
            });
            cache.tx = Some(tx);
            cache.rx = Some(rx);
        }
        let _ = cache.tx.as_ref().unwrap().send(key);
    }

    fn collect(
        &self,
        data: &Arc<WaveCache>,
        frame: f64,
        frames: f64,
        fpp: f64,
        anchor: f64,
        span: f64,
        raw_step: f64,
        height: u16,
        vertical: bool,
    ) -> (f64, Vec<(i64, Arc<RenderImage>)>, bool) {
        let target_bucket = step_bucket(raw_step);
        let tile_step = bucket_step(target_bucket);
        let (first, last) = tile_range(frame, frames, fpp, anchor, span, tile_step);
        let frames_bits = frames.to_bits();
        let step_bits = tile_step.to_bits();

        let mut guard = self.0.lock().unwrap();
        let cache = &mut *guard;
        let mut images = Vec::with_capacity((last - first + 1).max(0) as usize);
        let mut missing = false;
        for index in first..=last + 1 {
            let key = Key {
                index,
                step: step_bits,
                frames: frames_bits,
                height,
                vertical,
            };
            let hit = if let Some((image, lru)) = cache.images.get_mut(&key) {
                let tick = cache.tick;
                cache.tick = tick.wrapping_add(1);
                *lru = tick;
                Some(image.clone())
            } else {
                None
            };
            if let Some(image) = hit {
                if index <= last {
                    images.push((index, image));
                }
            } else {
                Self::request(cache, data, key);
                if index <= last {
                    missing = true;
                }
            }
        }
        if !missing {
            return (tile_step, images, false);
        }

        // During a tempo glide or minor resize, reuse already-cached tiles from
        // the nearest scale bucket while the exact bucket renders asynchronously.
        let mut candidate_steps: Vec<(i32, u64)> = Vec::new();
        for key in cache.images.keys() {
            if key.frames != frames_bits
                || key.height != height
                || key.vertical != vertical
                || key.step == step_bits
            {
                continue;
            }
            if candidate_steps.iter().any(|(_, s)| *s == key.step) {
                continue;
            }
            let alt_step = f64::from_bits(key.step);
            let delta = (step_bucket(alt_step) - target_bucket).abs();
            if delta <= MAX_FALLBACK_BUCKET_DELTA {
                candidate_steps.push((delta, key.step));
            }
        }
        candidate_steps.sort_by_key(|(delta, _)| *delta);

        for (_, alt_step_bits) in candidate_steps {
            let alt_step = f64::from_bits(alt_step_bits);
            let (alt_first, alt_last) = tile_range(frame, frames, fpp, anchor, span, alt_step);
            if alt_first > alt_last {
                continue;
            }
            let all_present = (alt_first..=alt_last).all(|index| {
                cache.images.contains_key(&Key {
                    index,
                    step: alt_step_bits,
                    frames: frames_bits,
                    height,
                    vertical,
                })
            });
            if all_present {
                let mut alt_images = Vec::with_capacity((alt_last - alt_first + 1) as usize);
                for index in alt_first..=alt_last {
                    let key = Key {
                        index,
                        step: alt_step_bits,
                        frames: frames_bits,
                        height,
                        vertical,
                    };
                    if let Some((image, lru)) = cache.images.get_mut(&key) {
                        let tick = cache.tick;
                        cache.tick = tick.wrapping_add(1);
                        *lru = tick;
                        alt_images.push((index, image.clone()));
                    }
                }
                return (alt_step, alt_images, false);
            }
        }

        (tile_step, images, true)
    }
}

fn render(data: &WaveCache, key: Key) -> RenderImage {
    let step = f64::from_bits(key.step);
    let frames = f64::from_bits(key.frames);
    let columns_per_pixel = (step * data.columns as f64 / frames) as f32;
    let height = key.height as u32;
    let bg = theme::PANEL_INSET;
    let background = [
        (bg.b * 255.) as u8,
        (bg.g * 255.) as u8,
        (bg.r * 255.) as u8,
        255,
    ];
    let (w, h) = if key.vertical {
        (height, (WIDTH + 2) as u32)
    } else {
        ((WIDTH + 2) as u32, height)
    };
    let mut pixels = image::RgbaImage::from_pixel(w, h, image::Rgba(background));
    let center = height as f32 * 0.5;
    let half = center * 0.93;
    for x in 0..WIDTH + 2 {
        // One-pixel gutters agree exactly with the neighbouring tile. Their
        // opaque background prevents alpha buildup at fractional translations.
        let source = (key.index * WIDTH + x - 1) as f64 + 0.5;
        let frame = source * step;
        if frame < 0. || frame >= frames {
            continue;
        }
        let column = data.sample(frame / frames * data.columns as f64, columns_per_pixel);
        let top = center - column.pos * half;
        let bottom = center + column.neg * half;
        for y in top.floor().max(0.) as u32..bottom.ceil().min(height as f32) as u32 {
            let coverage = ((y as f32 + 1.).min(bottom) - (y as f32).max(top)).clamp(0., 1.);
            let color = [column.color.b, column.color.g, column.color.r];
            let mut p = background;
            for c in 0..3 {
                p[c] = (background[c] as f32 * (1. - coverage) + color[c] * 255. * coverage).round()
                    as u8;
            }
            if key.vertical {
                pixels.put_pixel(y, x as u32, image::Rgba(p));
            } else {
                pixels.put_pixel(x as u32, y, image::Rgba(p));
            }
        }
    }
    RenderImage::new(vec![image::Frame::new(pixels)])
}

pub(super) fn paint(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    vertical: bool,
    data: &Arc<WaveCache>,
    frame: f64,
    frames: f64,
    fpp: f64,
    anchor: f64,
) {
    let scale = window.scale_factor() as f64;
    let (origin, span, thickness) = if vertical {
        (
            pf(bounds.origin.y),
            pf(bounds.size.height),
            pf(bounds.size.width),
        )
    } else {
        (
            pf(bounds.origin.x),
            pf(bounds.size.width),
            pf(bounds.size.height),
        )
    };
    let span = span as f64;
    let step = fpp / scale;
    if !step.is_finite() || step <= 0. || frames <= 0. {
        return;
    }
    let height = (thickness as f64 * scale).ceil().clamp(8., 384.) as u16;
    let (paint_step, images, missing) = data.tiles.collect(
        data, frame, frames, fpp, anchor, span, step, height, vertical,
    );
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        if missing {
            raster::paint(window, bounds, vertical, data, frame, frames, fpp, anchor);
        }
        for (index, image) in images {
            let x =
                origin as f64 + anchor + (((index * WIDTH - 1) as f64 * paint_step) - frame) / fpp;
            let length = px(((WIDTH + 2) as f64 * paint_step / fpp) as f32);
            let image_bounds = if vertical {
                Bounds {
                    origin: point(bounds.origin.x, px(x as f32)),
                    size: size(bounds.size.width, length),
                }
            } else {
                Bounds {
                    origin: point(px(x as f32), bounds.origin.y),
                    size: size(length, bounds.size.height),
                }
            };
            let _ = window.paint_image(image_bounds, image_bounds, px(0.).into(), image, 0, false);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn texture_gutters_are_identical_and_source_pixels_do_not_depend_on_playhead() {
        let data = WaveCache::new(Arc::new(Waveform {
            columns: 3,
            duration_sec: 1.,
            peak: vec![10, 255, 120],
            peak_pos: vec![],
            peak_neg: vec![],
            rms: vec![4, 80, 40],
            low: vec![255, 0, 0],
            low_mid: vec![0, 0, 0],
            mid: vec![0, 255, 0],
            high: vec![0, 0, 255],
            detail_pos: vec![],
            detail_neg: vec![],
            detail_rms: vec![],
        }));
        let key = Key {
            index: 0,
            step: 40f64.to_bits(),
            frames: 48000f64.to_bits(),
            height: 96,
            vertical: false,
        };
        let a = render(&data, key);
        let b = render(&data, Key { index: 1, ..key });
        let again = render(&data, key);
        assert_eq!(a.as_bytes(0), again.as_bytes(0));
        let stride = (WIDTH + 2) as usize * 4;
        for y in 0..96 {
            assert_eq!(
                &a.as_bytes(0).unwrap()
                    [y * stride + WIDTH as usize * 4..y * stride + (WIDTH as usize + 2) * 4],
                &b.as_bytes(0).unwrap()[y * stride..y * stride + 8]
            );
        }
    }

    #[test]
    fn tempo_glide_reuses_quantized_and_nearby_tiles_without_raster_fallback() {
        let data = Arc::new(WaveCache::new(Arc::new(Waveform {
            columns: 64,
            duration_sec: 120.,
            peak: vec![180; 64],
            peak_pos: vec![],
            peak_neg: vec![],
            rms: vec![90; 64],
            low: vec![200; 64],
            low_mid: vec![80; 64],
            mid: vec![120; 64],
            high: vec![60; 64],
            detail_pos: vec![],
            detail_neg: vec![],
            detail_rms: vec![],
        })));
        let frames = 48_000.0 * 120.0;
        let fpp_base = 300.0;
        let scale = 2.0;
        let span = 800.0;
        let anchor = 400.0;
        let frame = 48_000.0 * 30.0;
        let height = 96;

        // Pre-seed exact bucket tiles at base tempo.
        let base_step = bucket_step(step_bucket(fpp_base / scale));
        let (first, last) = tile_range(frame, frames, fpp_base, anchor, span, base_step);
        {
            let mut store = data.tiles.0.lock().unwrap();
            for index in first..=last + 1 {
                let key = Key {
                    index,
                    step: base_step.to_bits(),
                    frames: frames.to_bits(),
                    height,
                    vertical: false,
                };
                store.images.insert(key, (Arc::new(render(&data, key)), 1));
            }
        }

        // Subtle ULP / micro-PLL jitter lands in the exact same bucket.
        let fpp_micro = fpp_base * 1.0008;
        let (paint_step, images, missing) = data.tiles.collect(
            &data,
            frame,
            frames,
            fpp_micro,
            anchor,
            span,
            fpp_micro / scale,
            height,
            false,
        );
        assert!(!missing);
        assert_eq!(paint_step, base_step);
        assert!(!images.is_empty());

        // Crossing into the next bucket during a tempo glide still serves
        // nearby cached tiles instead of falling back to CPU raster::paint.
        let fpp_glide = fpp_base * 1.02;
        let (paint_step, images, missing) = data.tiles.collect(
            &data,
            frame,
            frames,
            fpp_glide,
            anchor,
            span,
            fpp_glide / scale,
            height,
            false,
        );
        assert!(!missing);
        assert_eq!(paint_step, base_step);
        assert!(!images.is_empty());
    }
}
