//! Bounded asynchronous library thumbnails. No SQL, decoding or full-size
//! waveform allocation in the UI render loop.
use super::*;
mod playheads;
mod sampling;
use mixless_protocol::{Cue, Track, TrackId};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

pub struct Preview {
    wave: Vec<cache::Column>,
    cues: Vec<Cue>,
    duration: f32,
    sample_rate: u32,
    image: Mutex<Option<((u32, u32), Arc<gpui::RenderImage>)>>,
}

impl Preview {
    fn rasterize(
        wave: &[cache::Column],
        width: f32,
        height: f32,
        scale: f32,
    ) -> ((u32, u32), Arc<gpui::RenderImage>) {
        let w = (width * scale).round().clamp(1., 4096.) as u32;
        let h = (height * scale).round().clamp(1., 256.) as u32;
        let bg = theme::PANEL_INSET;
        let background = [
            (bg.b * 255.) as u8,
            (bg.g * 255.) as u8,
            (bg.r * 255.) as u8,
            255,
        ];
        let mut pixels = image::RgbaImage::from_pixel(w, h, image::Rgba(background));
        let center = h as f32 * 0.5;
        let half = (height * 0.5 - 4.).max(1.) * scale;
        let columns = wave.len() as f64;
        if columns > 0. {
            let cpp = (columns / w as f64) as f32;
            for x in 0..w {
                let column = sampling::sample(wave, (x as f64 + 0.5) / w as f64 * columns, cpp);
                let top = center - column.pos * half;
                let bottom = center + column.neg * half;
                for y in top.floor().max(0.) as u32..bottom.ceil().min(h as f32) as u32 {
                    let coverage =
                        ((y as f32 + 1.).min(bottom) - (y as f32).max(top)).clamp(0., 1.);
                    let color = [column.color.b, column.color.g, column.color.r];
                    let mut p = background;
                    for c in 0..3 {
                        p[c] = (background[c] as f32 * (1. - coverage) + color[c] * 255. * coverage)
                            .round() as u8;
                    }
                    pixels.put_pixel(x, y, image::Rgba(p));
                }
            }
        }
        (
            (w, h),
            Arc::new(gpui::RenderImage::new(vec![image::Frame::new(pixels)])),
        )
    }

    fn render_image(&self, width: f32, height: f32, scale: f32) -> Option<Arc<gpui::RenderImage>> {
        let w = (width * scale).round().clamp(1., 4096.) as u32;
        let h = (height * scale).round().clamp(1., 256.) as u32;
        let mut slot = self.image.lock().unwrap();
        if let Some(((cw, ch), img)) = slot.as_ref()
            && *cw == w
            && *ch == h
        {
            return Some(img.clone());
        }
        let (dims, image) = Self::rasterize(&self.wave, width, height, scale);
        *slot = Some((dims, image.clone()));
        Some(image)
    }
}
#[derive(Clone)]
struct Key {
    six: bool,
    track: TrackId,
    hash: String,
    analyzed: bool,
    revision: u64,
    columns: usize,
    raster_dims: Option<(f32, f32, f32)>,
}
impl Key {
    fn covers(&self, other: &Self) -> bool {
        self.six == other.six
            && self.track == other.track
            && self.hash == other.hash
            && self.analyzed == other.analyzed
            && self.revision == other.revision
            && self.columns >= other.columns
    }
}
type Reply = (Key, Option<Arc<Preview>>);
#[derive(Default)]
struct Inner {
    entries: HashMap<TrackId, (Key, Arc<Preview>)>,
    order: VecDeque<TrackId>,
    pending: HashSet<TrackId>,
    retry: HashMap<TrackId, Instant>,
    revisions: HashMap<TrackId, u64>,
    tx: Option<Sender<Key>>,
    rx: Option<Receiver<Reply>>,
}
#[derive(Clone, Default)]
pub struct PreviewStore(Arc<Mutex<Inner>>);
impl PreviewStore {
    #[cfg(test)]
    fn get(
        &self,
        track: &Track,
        core: &Arc<crate::state::AppCore>,
        columns: usize,
    ) -> Option<Arc<Preview>> {
        self.get_with_dims(track, core, columns, None)
    }

    fn get_with_dims(
        &self,
        track: &Track,
        core: &Arc<crate::state::AppCore>,
        columns: usize,
        raster_dims: Option<(f32, f32, f32)>,
    ) -> Option<Arc<Preview>> {
        let mut state = self.0.lock().unwrap();
        let key = Key {
            six: core.six_stems(),
            track: track.id,
            hash: track.content_hash.clone(),
            analyzed: track.analyzed,
            revision: *state.revisions.get(&track.id).unwrap_or(&0),
            columns,
            raster_dims,
        };
        // Stale-while-revalidate: a key change queues a refresh but keeps the
        // last preview on screen instead of blanking the row.
        let stale = match state.entries.get(&track.id) {
            Some((old, p)) if old.covers(&key) => return Some(p.clone()),
            Some((old, p)) if old.six == key.six => Some(p.clone()),
            Some(_) => None,
            None => None,
        };
        if state
            .retry
            .get(&track.id)
            .is_some_and(|t| t.elapsed() < Duration::from_millis(750))
            // At most one queued request per track. A further resize is
            // picked up by the next paint after poll, without a decode backlog.
            || !state.pending.insert(track.id)
        {
            return stale;
        }
        if state.tx.is_none() {
            let (tx, requests) = mpsc::channel::<Key>();
            let (replies, rx) = mpsc::channel();
            let core = Arc::downgrade(core);
            std::thread::spawn(move || {
                while let Ok(key) = requests.recv() {
                    let Some(core) = core.upgrade() else {
                        break;
                    };
                    let result = (|| {
                        let track = core.library.get_track(key.track).ok()?;
                        if track.content_hash != key.hash {
                            return None;
                        }
                        let wave = core.library.load_waveform(key.track).ok()??;
                        let sample_rate =
                            core.library.cue_sample_rate(key.track).ok()?.unwrap_or(0);
                        let cues = if sample_rate > 0 {
                            core.library.cues_for(key.track, key.six).ok()?
                        } else {
                            vec![]
                        };
                        let overview = cache::overview(&wave, key.columns);
                        // Pre-rasterize on the background worker so scrolling never
                        // executes 75k-pixel software rasterization on the 120 Hz UI thread.
                        let pre_raster = key
                            .raster_dims
                            .filter(|(w, h, _)| *w >= 1. && *h >= 1. && !overview.is_empty())
                            .map(|(w, h, scale)| Preview::rasterize(&overview, w, h, scale));
                        Some(Arc::new(Preview {
                            wave: overview,
                            duration: wave.duration_sec,
                            sample_rate,
                            cues,
                            image: Mutex::new(pre_raster),
                        }))
                    })();
                    if replies.send((key, result)).is_err() {
                        break;
                    }
                    core.wake_ui();
                }
            });
            state.tx = Some(tx);
            state.rx = Some(rx);
        }
        let _ = state.tx.as_ref().unwrap().send(key);
        stale
    }
    pub fn poll(&self) -> bool {
        let mut state = self.0.lock().unwrap();
        let mut changed = false;
        while let Some(Ok((key, value))) = state.rx.as_ref().map(|rx| rx.try_recv()) {
            state.pending.remove(&key.track);
            if state.revisions.get(&key.track).copied().unwrap_or(0) != key.revision {
                // Clearing the old request must wake a cached, paused table
                // so it can enqueue the current revision.
                changed = true;
                continue;
            }
            if let Some(value) = value {
                state.order.retain(|id| *id != key.track);
                state.order.push_back(key.track);
                state.entries.insert(key.track, (key, value));
                changed = true;
                // Keep memory bounded (~128 recent thumbnails instead of 256)
                // while covering ~16x a typical visible viewport.
                while state.order.len() > 128 {
                    let id = state.order.pop_front().unwrap();
                    state.entries.remove(&id);
                }
            } else {
                state.retry.insert(key.track, Instant::now());
            }
        }
        changed
    }
    /// The next `get` revalidates, but the current preview keeps rendering
    /// until the worker replaces it; only LRU eviction drops an entry.
    pub fn invalidate(&self, id: TrackId) {
        let mut s = self.0.lock().unwrap();
        *s.revisions.entry(id).or_default() += 1;
        s.retry.remove(&id);
    }
}

pub fn positions(
    decks: &[mixless_protocol::DeckSnapshot; 2],
    frames: [f64; 2],
) -> [Option<f32>; 2] {
    std::array::from_fn(|i| {
        let d = &decks[i];
        (d.track_id.is_some() && d.frames > 0 && frames[i].is_finite())
            .then(|| (frames[i] / d.frames as f64).clamp(0., 1.) as f32)
    })
}

pub fn element(
    previews: &PreviewStore,
    track: &Track,
    core: &Arc<crate::state::AppCore>,
    overlay: super::mix_overlay::Overlay,
    positions: [Option<f32>; 2],
) -> impl IntoElement {
    let previews = previews.clone();
    let track = track.clone();
    let core = core.clone();
    render(
        move |bounds, window, _| {
            // Layout is resolved here, so flex columns and Retina scale
            // contribute their actual physical width, even after resize.
            let w = pf(bounds.size.width);
            let h = pf(bounds.size.height);
            let scale = window.scale_factor();
            let columns = sampling::resolution(w, scale);
            previews.get_with_dims(&track, &core, columns, Some((w, h, scale)))
        },
        overlay,
        positions,
    )
}

fn render(
    resolve: impl FnOnce(Bounds<Pixels>, &mut Window, &mut gpui::App) -> Option<Arc<Preview>> + 'static,
    overlay: super::mix_overlay::Overlay,
    positions: [Option<f32>; 2],
) -> impl IntoElement {
    div()
        .relative()
        .flex_1()
        .min_w(px(280.))
        .h(px(34.))
        .bg(theme::PANEL_INSET)
        .overflow_hidden()
        .child(
            canvas(resolve, move |bounds, preview, window, _| {
                let Some(p) = preview else {
                    return;
                };
                if p.wave.is_empty() {
                    return;
                }
                let width = pf(bounds.size.width);
                let height = pf(bounds.size.height);
                if let Some(image) = p.render_image(width, height, window.scale_factor()) {
                    let _ = window.paint_image(bounds, bounds, px(0.).into(), image, 0, false);
                }
                markers::flags(
                    window,
                    bounds,
                    false,
                    p.cues.iter().map(|c| {
                        (
                            c.frame as f32 / p.sample_rate.max(1) as f32 / p.duration.max(0.001)
                                * width,
                            c.index as usize,
                        )
                    }),
                );
                super::mix_overlay::paint(overlay, p.duration, bounds, window);
            })
            .size_full(),
        )
        // Playback position is available even while the thumbnail is loading
        // or absent. Keep it above waveform, cue and transition layers.
        .child(playheads::element(positions))
}

#[cfg(test)]
mod tests;
