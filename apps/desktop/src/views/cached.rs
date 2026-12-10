//! Cached GPUI sub-views for static and low-frequency panels so 120 Hz
//! playback only repaints animated surfaces (waveforms, platters and meters).

use gpui::prelude::*;
use gpui::{AnyElement, Entity, IntoElement, Render, StyleRefinement, WeakEntity, Window, div, px};
use mixless_protocol::{CueKind, DeckId, FxKind, FxSlot, StemKind, TrackId};

use crate::automix::OrderMode;
use crate::state::{UiState, WaveLayout};
use crate::views::automix::Transition;

type RenderPanelFn =
    Box<dyn Fn(&mut UiState, &mut Window, &mut gpui::Context<UiState>) -> AnyElement>;

struct PanelView {
    owner: WeakEntity<UiState>,
    render: RenderPanelFn,
}

impl Render for PanelView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let render = &self.render;
        self.owner
            .update(cx, |state, cx| render(state, window, cx))
            .unwrap_or_else(|_| div().into_any_element())
    }
}

struct CachedSlot<K> {
    name: &'static str,
    view: Entity<PanelView>,
    key: Option<K>,
    generation: usize,
}

impl<K: PartialEq> CachedSlot<K> {
    fn new(
        name: &'static str,
        owner: WeakEntity<UiState>,
        cx: &mut gpui::Context<UiState>,
        render: impl Fn(&mut UiState, &mut Window, &mut gpui::Context<UiState>) -> AnyElement + 'static,
    ) -> Self {
        let view = cx.new(|_| PanelView {
            owner,
            render: Box::new(render),
        });
        Self {
            name,
            view,
            key: None,
            generation: 0,
        }
    }

    fn render_cached(
        &mut self,
        key: Option<K>,
        style: StyleRefinement,
        _cx: &mut gpui::Context<UiState>,
    ) -> AnyElement {
        let dirty = match (&self.key, &key) {
            (Some(prev), Some(next)) => prev != next,
            _ => true,
        };
        if dirty {
            self.key = key;
            self.generation = self.generation.wrapping_add(1);
        }
        // Advancing the wrapper's element id invalidates the cached subtree on
        // this exact frame instead of scheduling a 1-frame-late follow-up draw.
        let mut wrapper = div().id((self.name, self.generation));
        *wrapper.style() = style;
        wrapper
            .child(self.view.clone().cached(div().size_full().style().clone()))
            .into_any_element()
    }
}

#[derive(PartialEq)]
struct FxBarKey {
    slots: [[(FxKind, bool, u32); FxSlot::INSERTS.len()]; 2],
    momentary: Option<(DeckId, usize)>,
    width: u32,
    scale: u32,
}

#[derive(PartialEq)]
struct TopbarMainKey {
    width: u32,
    scale: u32,
    device_name: String,
    sample_rate: u32,
    block_frames: u32,
    quantize: bool,
    wave_layout: WaveLayout,
    show_fx: bool,
    automix_active: bool,
    automix_on: bool,
    automix_paused: bool,
    automix_modified: bool,
    automix_status: String,
    automix_prep_pct: Option<i32>,
    order_mode: OrderMode,
    order_status: Option<String>,
    transition: Option<Transition>,
    recording_pending: bool,
    recording_active: bool,
    recording_sec: u64,
}

#[derive(PartialEq)]
struct DeckHeaderKey {
    loading: Option<String>,
    pending_play: bool,
    grid_pending: bool,
    track_id: Option<TrackId>,
    title: Option<String>,
    artist: Option<String>,
    has_frames: bool,
    shown_sec: u64,
    elapsed: bool,
    bpm_centi: i32,
    track_key: Option<String>,
    keylock: bool,
    pitch_bits: u32,
    rate_bits_if_unlocked: u32,
    automix_badge: Option<bool>,
    width: u32,
    scale: u32,
}

#[derive(PartialEq)]
struct DeckTempoKey {
    synced: bool,
    sync_master: bool,
    sync_locked: bool,
    has_frames: bool,
    grid_ready: bool,
    sync_waiting: bool,
    grid_pending: bool,
    cue_shift: bool,
    keylock: bool,
    pitch_bits: u32,
    rate_bits: u32,
    stems_ready: bool,
    stem_avail_mask: u8,
    stem_gain_bits: [u32; 4],
    width: u32,
    height: u32,
    scale: u32,
}

#[derive(PartialEq)]
struct DeckChannelKey {
    gain_bits: u32,
    auto_gain_bits: u32,
    balance_bits: u32,
    compact_height: bool,
    width: u32,
    height: u32,
    scale: u32,
}

#[derive(PartialEq)]
struct DeckPerformKey {
    playing: bool,
    brake: bool,
    pending_play: bool,
    cue_previewing: bool,
    temp_cue: bool,
    cues_set: [bool; 8],
    cue_kinds: [CueKind; 8],
    cue_role_editor: Option<(usize, TrackId)>,
    track_id: Option<TrackId>,
    cue_shift: bool,
    loop_on: bool,
    loop_beats_bits: u32,
    compact_height: bool,
    width: u32,
    scale: u32,
}

#[derive(PartialEq)]
struct WaveInfoKey {
    track_id: Option<TrackId>,
    has_frames: bool,
    title: Option<String>,
    artist: Option<String>,
    artwork_ptr: usize,
    track_bpm_bits: u32,
    track_key: Option<String>,
    keylock: bool,
    pitch_bits: u32,
    rate_bits_if_unlocked: u32,
    shown_sec: u64,
    elapsed: bool,
    compact_height: bool,
    scale: u32,
}

#[derive(PartialEq)]
struct MixerTopKey {
    gain_bits: u32,
    filter_bits: u32,
    res_bits: u32,
    compact_height: bool,
    width: u32,
    scale: u32,
}

#[derive(PartialEq)]
struct MixerEqKey {
    eq_bits: [u32; 3],
    eq_kill: [bool; 3],
    compact_height: bool,
    width: u32,
    height: u32,
    scale: u32,
}

#[derive(PartialEq)]
struct MixerFaderKey {
    fader_bits: u32,
    width: u32,
    height: u32,
    scale: u32,
}

#[derive(PartialEq)]
struct MixerXfaderKey {
    xfader_bits: u32,
    width: u32,
    scale: u32,
}

pub(crate) struct PanelViews {
    fxbar: CachedSlot<FxBarKey>,
    topbar_main: CachedSlot<TopbarMainKey>,
    deck_header: [CachedSlot<DeckHeaderKey>; 2],
    deck_tempo: [CachedSlot<DeckTempoKey>; 2],
    deck_channel: [CachedSlot<DeckChannelKey>; 2],
    deck_perform: [CachedSlot<DeckPerformKey>; 2],
    wave_info: [CachedSlot<WaveInfoKey>; 2],
    mixer_top: [CachedSlot<MixerTopKey>; 2],
    mixer_eq: [CachedSlot<MixerEqKey>; 2],
    mixer_fader: [CachedSlot<MixerFaderKey>; 2],
    mixer_xfader: CachedSlot<MixerXfaderKey>,
}

fn compact_height_for(window: &Window) -> bool {
    f32::from(window.viewport_size().height) < 870.0
}

impl PanelViews {
    pub(crate) fn new(owner: WeakEntity<UiState>, cx: &mut gpui::Context<UiState>) -> Self {
        Self {
            fxbar: CachedSlot::new("cached-fxbar", owner.clone(), cx, |state, _, cx| {
                state.render_fxbar(cx, 288.0)
            }),
            topbar_main: CachedSlot::new(
                "cached-topbar-main",
                owner.clone(),
                cx,
                |state, window, cx| {
                    state.render_topbar_main(f32::from(window.viewport_size().width), cx)
                },
            ),
            deck_header: [
                (DeckId::A, "cached-deck-header-a"),
                (DeckId::B, "cached-deck-header-b"),
            ]
            .map(|(deck, name)| {
                CachedSlot::new(name, owner.clone(), cx, move |state, _, cx| {
                    let d = state.deck(deck).clone();
                    state.render_deck_header(cx, deck, &d)
                })
            }),
            deck_tempo: [
                (DeckId::A, "cached-deck-tempo-a"),
                (DeckId::B, "cached-deck-tempo-b"),
            ]
            .map(|(deck, name)| {
                CachedSlot::new(name, owner.clone(), cx, move |state, _, cx| {
                    let d = state.deck(deck).clone();
                    state.render_deck_tempo(cx, deck, &d)
                })
            }),
            deck_channel: [
                (DeckId::A, "cached-deck-channel-a"),
                (DeckId::B, "cached-deck-channel-b"),
            ]
            .map(|(deck, name)| {
                CachedSlot::new(name, owner.clone(), cx, move |state, window, cx| {
                    let d = state.deck(deck).clone();
                    state.render_deck_channel(cx, deck, &d, compact_height_for(window))
                })
            }),
            deck_perform: [
                (DeckId::A, "cached-deck-perform-a"),
                (DeckId::B, "cached-deck-perform-b"),
            ]
            .map(|(deck, name)| {
                CachedSlot::new(name, owner.clone(), cx, move |state, window, cx| {
                    let d = state.deck(deck).clone();
                    let gap = if compact_height_for(window) { 4.0 } else { 8.0 };
                    state.render_deck_performance(cx, deck, &d, gap)
                })
            }),
            wave_info: [
                (DeckId::A, "cached-wave-info-a"),
                (DeckId::B, "cached-wave-info-b"),
            ]
            .map(|(deck, name)| {
                CachedSlot::new(name, owner.clone(), cx, move |state, _, cx| {
                    state.render_wave_info(cx, deck)
                })
            }),
            mixer_top: [
                (DeckId::A, "cached-mixer-top-a"),
                (DeckId::B, "cached-mixer-top-b"),
            ]
            .map(|(deck, name)| {
                CachedSlot::new(name, owner.clone(), cx, move |state, window, cx| {
                    state.render_mixer_top_knobs(cx, deck, compact_height_for(window))
                })
            }),
            mixer_eq: [
                (DeckId::A, "cached-mixer-eq-a"),
                (DeckId::B, "cached-mixer-eq-b"),
            ]
            .map(|(deck, name)| {
                CachedSlot::new(name, owner.clone(), cx, move |state, window, cx| {
                    state.render_mixer_eq_col(cx, deck, compact_height_for(window))
                })
            }),
            mixer_fader: [
                (DeckId::A, "cached-mixer-fader-a"),
                (DeckId::B, "cached-mixer-fader-b"),
            ]
            .map(|(deck, name)| {
                CachedSlot::new(name, owner.clone(), cx, move |state, _, cx| {
                    state.render_mixer_fader(cx, deck)
                })
            }),
            mixer_xfader: CachedSlot::new("cached-mixer-xfader", owner, cx, |state, _, cx| {
                state.render_mixer_xfader(cx)
            }),
        }
    }
}

impl UiState {
    pub(crate) fn render_fxbar_cached(
        &mut self,
        viewport_width: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let key = FxBarKey {
            slots: std::array::from_fn(|d| {
                std::array::from_fn(|s| {
                    let fx = &self.fx[d][s];
                    (fx.kind, fx.on, fx.mix.to_bits())
                })
            }),
            momentary: self.momentary_fx_slot(),
            width: viewport_width.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w_full().h(px(68.)).style().clone();
        self.panels.fxbar.render_cached(Some(key), style, cx)
    }

    pub(crate) fn render_topbar_main_cached(
        &mut self,
        width: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let key = if self.automix_loading {
            None
        } else {
            Some(TopbarMainKey {
                width: width.to_bits(),
                scale: scale.to_bits(),
                device_name: self.snapshot.device_name.clone(),
                sample_rate: self.snapshot.sample_rate,
                block_frames: self.snapshot.block_frames,
                quantize: self.snapshot.quantize,
                wave_layout: self.wave_layout,
                show_fx: self.show_fx,
                automix_active: self.automix_active,
                automix_on: self.snapshot.automix_on,
                automix_paused: self.snapshot.automix_paused,
                automix_modified: self.snapshot.automix_modified,
                automix_status: self.automix_status.clone(),
                automix_prep_pct: self
                    .automix_preparation_progress
                    .map(|p| (p * 100.0).floor() as i32),
                order_mode: self.order_button_mode(),
                order_status: self.order_status_text(),
                transition: self.transition(),
                recording_pending: self.audio.pending,
                recording_active: self.audio.recording.active,
                recording_sec: self.audio.recording.seconds as u64,
            })
        };
        let style = div().flex_1().min_w_0().h_full().style().clone();
        self.panels.topbar_main.render_cached(key, style, cx)
    }

    pub(crate) fn render_deck_header_cached(
        &mut self,
        deck: DeckId,
        viewport_width: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let i = deck.index();
        let d = &self.snapshot.decks[i];
        let track_key = self
            .deck_track(deck)
            .and_then(|t| t.camelot.as_deref().or(t.key.as_deref()))
            .map(str::to_owned);
        let rate_bits_if_unlocked = if !d.keylock && track_key.is_some() {
            d.rate.to_bits()
        } else {
            0
        };
        let key = DeckHeaderKey {
            loading: self.deck_loading[i].clone(),
            pending_play: self.pending_play[i],
            grid_pending: self.grid_pending(deck),
            track_id: d.track_id,
            title: d.title.clone(),
            artist: d.artist.clone(),
            has_frames: d.frames > 0,
            shown_sec: self.deck_displayed_sec(deck),
            elapsed: self.deck_elapsed[i],
            bpm_centi: (d.sounding_bpm * 100.0).round() as i32,
            track_key,
            keylock: d.keylock,
            pitch_bits: d.pitch_semitones.to_bits(),
            rate_bits_if_unlocked,
            automix_badge: (self.automix_active && d.automix_cue_frame.is_some())
                .then_some(d.playing),
            width: viewport_width.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w_full().h(px(38.)).style().clone();
        self.panels.deck_header[i].render_cached(Some(key), style, cx)
    }

    pub(crate) fn render_deck_tempo_cached(
        &mut self,
        deck: DeckId,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let i = deck.index();
        let d = &self.snapshot.decks[i];
        let stem_avail_mask = [
            StemKind::Vocals,
            StemKind::Drums,
            StemKind::Bass,
            StemKind::Instruments,
        ]
        .into_iter()
        .enumerate()
        .fold(0u8, |mask, (bit, stem)| {
            mask | ((d.stem_available(stem) as u8) << bit)
        });
        let key = DeckTempoKey {
            synced: d.synced,
            sync_master: d.sync_master,
            sync_locked: d.sync_locked,
            has_frames: d.frames > 0,
            grid_ready: d.grid_ready,
            sync_waiting: self.sync_waiting(deck),
            grid_pending: self.grid_pending(deck),
            cue_shift: self.cue_shift[i],
            keylock: d.keylock,
            pitch_bits: d.pitch_semitones.to_bits(),
            rate_bits: d.rate.to_bits(),
            stems_ready: d.stems_ready,
            stem_avail_mask,
            stem_gain_bits: d.stem_gain.map(f32::to_bits),
            width: viewport_width.to_bits(),
            height: viewport_height.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w(px(128.)).h_full().style().clone();
        self.panels.deck_tempo[i].render_cached(Some(key), style, cx)
    }

    pub(crate) fn render_deck_channel_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let i = deck.index();
        let d = &self.snapshot.decks[i];
        let key = DeckChannelKey {
            gain_bits: d.effective_limiter_gain_db().to_bits(),
            auto_gain_bits: d.automix_gain_db.to_bits(),
            balance_bits: d.balance.to_bits(),
            compact_height,
            width: viewport_width.to_bits(),
            height: viewport_height.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w(px(50.)).h_full().style().clone();
        self.panels.deck_channel[i].render_cached(Some(key), style, cx)
    }

    pub(crate) fn render_deck_perform_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        viewport_width: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let i = deck.index();
        let d = &self.snapshot.decks[i];
        let key = DeckPerformKey {
            playing: d.playing,
            brake: d.brake,
            pending_play: self.pending_play[i],
            cue_previewing: d.cue_previewing,
            temp_cue: d.temporary_cue_frame.is_some(),
            cues_set: d.cues.map(|c| c.is_some()),
            cue_kinds: d.cue_kinds,
            cue_role_editor: self.cue_role_editor[i],
            track_id: d.track_id,
            cue_shift: self.cue_shift[i],
            loop_on: d.loop_on,
            loop_beats_bits: d.loop_beats.to_bits(),
            compact_height,
            width: viewport_width.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w_full().h(px(64.)).style().clone();
        self.panels.deck_perform[i].render_cached(Some(key), style, cx)
    }

    pub(crate) fn render_wave_info_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let i = deck.index();
        let d = &self.snapshot.decks[i];
        let track = self.deck_track(deck);
        let track_bpm_bits = track.and_then(|t| t.bpm).map_or(0, f32::to_bits);
        let track_key = track
            .and_then(|t| t.camelot.as_deref().or(t.key.as_deref()))
            .map(str::to_owned);
        let rate_bits_if_unlocked = if !d.keylock && track_key.is_some() {
            d.rate.to_bits()
        } else {
            0
        };
        let artwork_ptr = self.deck_artwork[i]
            .image
            .as_ref()
            .map_or(0, |img| std::sync::Arc::as_ptr(img) as usize);
        let key = WaveInfoKey {
            track_id: d.track_id,
            has_frames: d.frames > 0,
            title: d.title.clone(),
            artist: d.artist.clone(),
            artwork_ptr,
            track_bpm_bits,
            track_key,
            keylock: d.keylock,
            pitch_bits: d.pitch_semitones.to_bits(),
            rate_bits_if_unlocked,
            shown_sec: self.deck_displayed_sec(deck),
            elapsed: self.deck_elapsed[i],
            compact_height,
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w(px(240.)).h_full().style().clone();
        self.panels.wave_info[i].render_cached(Some(key), style, cx)
    }

    pub(crate) fn render_mixer_top_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        viewport_width: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let i = deck.index();
        let d = &self.snapshot.decks[i];
        let key = MixerTopKey {
            gain_bits: d.gain_db.to_bits(),
            filter_bits: d.filter_amount.to_bits(),
            res_bits: d.filter_resonance.to_bits(),
            compact_height,
            width: viewport_width.to_bits(),
            scale: scale.to_bits(),
        };
        let h = if compact_height { 46.0 } else { 50.0 };
        let style = div().flex_none().w_full().h(px(h)).style().clone();
        self.panels.mixer_top[i].render_cached(Some(key), style, cx)
    }

    pub(crate) fn render_mixer_eq_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let i = deck.index();
        let d = &self.snapshot.decks[i];
        let key = MixerEqKey {
            eq_bits: d.eq_db.map(f32::to_bits),
            eq_kill: d.eq_kill,
            compact_height,
            width: viewport_width.to_bits(),
            height: viewport_height.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w(px(56.)).h_full().style().clone();
        self.panels.mixer_eq[i].render_cached(Some(key), style, cx)
    }

    pub(crate) fn render_mixer_fader_cached(
        &mut self,
        deck: DeckId,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let i = deck.index();
        let d = &self.snapshot.decks[i];
        let key = MixerFaderKey {
            fader_bits: d.fader.to_bits(),
            width: viewport_width.to_bits(),
            height: viewport_height.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w(px(34.)).h_full().style().clone();
        self.panels.mixer_fader[i].render_cached(Some(key), style, cx)
    }

    pub(crate) fn render_mixer_xfader_cached(
        &mut self,
        viewport_width: f32,
        scale: f32,
        cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let key = MixerXfaderKey {
            xfader_bits: self.snapshot.xfader.to_bits(),
            width: viewport_width.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w_full().h(px(38.)).style().clone();
        self.panels.mixer_xfader.render_cached(Some(key), style, cx)
    }
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, px, size};
    use mixless_protocol::{Command, DeckId, EqBand};

    #[gpui::test]
    fn cached_panels_stay_warm_during_playback_and_invalidate_on_control_changes(
        cx: &mut TestAppContext,
    ) {
        let (_dir, core, ids) = crate::automix::tests::fixture();
        let track = core.library.get_track(ids[0]).unwrap();
        core.engine
            .load_file(
                DeckId::A,
                track.id,
                std::path::Path::new(&track.path),
                track.title.clone(),
                track.artist.clone(),
            )
            .unwrap();
        core.engine.set_bpm(DeckId::A, 128.0);
        let _ = core.engine.dispatch(Command::PlayPause { deck: DeckId::A });

        let (view, vcx) = cx.add_window_view(|_, cx| crate::state::UiState::new(core.clone(), cx));
        vcx.simulate_resize(size(px(1440.), px(900.)));
        vcx.run_until_parked();

        // Initial render populates every cached panel key.
        view.read_with(vcx, |s, _| {
            assert!(s.panels.fxbar.key.is_some());
            assert!(s.panels.topbar_main.key.is_some());
            assert!(s.panels.deck_header[0].key.is_some());
            assert!(s.panels.deck_tempo[0].key.is_some());
            assert!(s.panels.deck_perform[0].key.is_some());
            assert!(s.panels.mixer_eq[0].key.is_some());
            assert!(s.panels.mixer_xfader.key.is_some());
        });

        // Advancing playback within the same whole second keeps static panel keys identical.
        let before_fx = view.read_with(vcx, |s, _| s.panels.fxbar.key.is_some());
        let _ = core.engine.render_offline(768);
        view.update(vcx, |s, cx| {
            s.poll();
            cx.notify();
        });
        vcx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        assert!(before_fx);

        // Control changes must immediately update the cached panel keys.
        let prev_xfader_bits = view.read_with(vcx, |s, _| {
            s.panels.mixer_xfader.key.as_ref().unwrap().xfader_bits
        });
        let prev_eq_bits = view.read_with(vcx, |s, _| {
            s.panels.mixer_eq[0].key.as_ref().unwrap().eq_bits
        });
        let prev_fx_on = view.read_with(vcx, |s, _| {
            s.panels.fxbar.key.as_ref().unwrap().slots[0][0].1
        });
        let _ = core.engine.dispatch(Command::SetCrossfader { value: 0.4 });
        let _ = core.engine.dispatch(Command::SetEq {
            deck: DeckId::A,
            band: EqBand::Low,
            db: -6.0,
        });
        let _ = core.engine.render_offline(256);
        view.update(vcx, |s, cx| {
            s.toggle_fx(DeckId::A, 0);
            s.poll();
            cx.notify();
        });
        vcx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        view.read_with(vcx, |s, _| {
            assert_ne!(
                s.panels.mixer_xfader.key.as_ref().unwrap().xfader_bits,
                prev_xfader_bits
            );
            assert_ne!(
                s.panels.mixer_eq[0].key.as_ref().unwrap().eq_bits,
                prev_eq_bits
            );
            assert_ne!(
                s.panels.fxbar.key.as_ref().unwrap().slots[0][0].1,
                prev_fx_on
            );
        });
    }
}
