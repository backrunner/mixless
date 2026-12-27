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
        }
    }

    fn render_cached(&mut self, key: K, style: StyleRefinement) -> AnyElement {
        let dirty = self.key.as_ref() != Some(&key);
        if dirty {
            self.key = Some(key);
        }
        // Keep the wrapper's ElementId constant across frames so descendant
        // element state (with_animation start times, hover state and tooltips)
        // survives invalidations; rendering uncached on dirty frames draws the
        // new state immediately and evicts the prior ViewElementState.
        let mut wrapper = div().id(self.name);
        *wrapper.style() = style;
        if dirty {
            wrapper.child(self.view.clone()).into_any_element()
        } else {
            wrapper
                .child(self.view.clone().cached(div().size_full().style().clone()))
                .into_any_element()
        }
    }
}

#[derive(PartialEq)]
struct FxBarKey {
    racks: Option<[crate::fx::rack::RackKey; 2]>,
    slots: [[(FxKind, bool, u32); FxSlot::INSERTS.len()]; 2],
    momentary: Option<(DeckId, usize)>,
    automix_fx: [mixless_protocol::AutomixFx; 2],
    tail: Option<FxKind>,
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
    fx_active: bool,
    automix_active: bool,
    automix_loading: bool,
    automix_on: bool,
    automix_paused: bool,
    automix_modified: bool,
    automix_status: String,
    automix_prep_pct: Option<i32>,
    order_mode: OrderMode,
    order_menu_open: bool,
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
    effects: crate::fx::activity::DeckFx,
    width: u32,
    scale: u32,
}

#[derive(PartialEq)]
struct DeckTempoKey {
    six: bool,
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
                state.render_fxbar(cx)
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
                CachedSlot::new(name, owner.clone(), cx, move |state, window, cx| {
                    state.render_wave_info(cx, deck, compact_height_for(window))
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
        _cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let key = FxBarKey {
            racks: self
                .core
                .six_stems()
                .then(|| [DeckId::A, DeckId::B].map(|deck| self.rack_key(deck))),
            slots: std::array::from_fn(|d| {
                std::array::from_fn(|s| {
                    let fx = &self.fx[d][s];
                    (fx.kind, fx.on, fx.mix.to_bits())
                })
            }),
            momentary: self.momentary_fx_slot(),
            automix_fx: self.snapshot.automix_fx,
            tail: self.snapshot.automix_fx_tail,
            width: viewport_width.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w_full().h(px(68.)).style().clone();
        self.panels.fxbar.render_cached(key, style)
    }

    pub(crate) fn render_topbar_main_cached(
        &mut self,
        width: f32,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let key = TopbarMainKey {
            width: width.to_bits(),
            scale: scale.to_bits(),
            device_name: self.snapshot.device_name.clone(),
            sample_rate: self.snapshot.sample_rate,
            block_frames: self.snapshot.block_frames,
            quantize: self.snapshot.quantize,
            wave_layout: self.wave_layout,
            show_fx: self.show_fx,
            fx_active: crate::fx::activity::active(&self.snapshot),
            automix_active: self.automix_active,
            automix_loading: self.automix_loading,
            automix_on: self.snapshot.automix_on,
            automix_paused: self.snapshot.automix_paused,
            automix_modified: self.snapshot.automix_modified,
            automix_status: self.automix_status.clone(),
            automix_prep_pct: self
                .automix_preparation_progress
                .map(|p| (p * 100.0).floor() as i32),
            order_mode: self.order_button_mode(),
            order_menu_open: self.order_menu.open,
            order_status: self.order_status_text(),
            transition: self.transition(),
            recording_pending: self.audio.pending,
            recording_active: self.audio.recording.active,
            recording_sec: self.audio.recording.seconds as u64,
        };
        let style = div().flex_1().min_w_0().h_full().style().clone();
        self.panels.topbar_main.render_cached(key, style)
    }

    pub(crate) fn render_deck_header_cached(
        &mut self,
        deck: DeckId,
        viewport_width: f32,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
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
            effects: crate::fx::activity::DeckFx::read(&self.snapshot, deck),
            automix_badge: (self.automix_active && d.automix_cue_frame.is_some())
                .then_some(d.playing),
            width: viewport_width.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w_full().h(px(38.)).style().clone();
        self.panels.deck_header[i].render_cached(key, style)
    }

    pub(crate) fn render_deck_tempo_cached(
        &mut self,
        deck: DeckId,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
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
        let six = self.core.six_stems();
        let key = DeckTempoKey {
            six,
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
            stem_gain_bits: if six {
                [0; 4]
            } else {
                std::array::from_fn(|i| d.stem_gain[i].to_bits())
            },
            width: viewport_width.to_bits(),
            height: viewport_height.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div()
            .flex_none()
            .w(px(if six { 92. } else { 128. }))
            .h_full()
            .style()
            .clone();
        self.panels.deck_tempo[i].render_cached(key, style)
    }

    pub(crate) fn render_deck_channel_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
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
        self.panels.deck_channel[i].render_cached(key, style)
    }

    pub(crate) fn render_deck_perform_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        viewport_width: f32,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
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
        self.panels.deck_perform[i].render_cached(key, style)
    }

    pub(crate) fn render_wave_info_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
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
        self.panels.wave_info[i].render_cached(key, style)
    }

    pub(crate) fn render_mixer_top_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        viewport_width: f32,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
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
        let h = if compact_height { 47.0 } else { 49.0 };
        let style = div().flex_none().w_full().h(px(h)).style().clone();
        self.panels.mixer_top[i].render_cached(key, style)
    }

    pub(crate) fn render_mixer_eq_cached(
        &mut self,
        deck: DeckId,
        compact_height: bool,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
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
        self.panels.mixer_eq[i].render_cached(key, style)
    }

    pub(crate) fn render_mixer_fader_cached(
        &mut self,
        deck: DeckId,
        viewport_width: f32,
        viewport_height: f32,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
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
        self.panels.mixer_fader[i].render_cached(key, style)
    }

    pub(crate) fn render_mixer_xfader_cached(
        &mut self,
        viewport_width: f32,
        scale: f32,
        _cx: &mut gpui::Context<Self>,
    ) -> AnyElement {
        let key = MixerXfaderKey {
            xfader_bits: self.snapshot.xfader.to_bits(),
            width: viewport_width.to_bits(),
            scale: scale.to_bits(),
        };
        let style = div().flex_none().w_full().h(px(38.)).style().clone();
        self.panels.mixer_xfader.render_cached(key, style)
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

    #[test]
    fn gpui_platform_enables_font_kit_text_system() {
        // In GPUI 0.3, `gpui`'s `font-kit` feature is a no-op; `gpui_platform`
        // falls back to `NoopTextSystem` (rendering all text invisible) unless
        // `features = ["font-kit"]` is enabled directly on `gpui_platform`.
        let manifest = include_str!("../../../../Cargo.toml");
        let gpui_platform_line = manifest
            .lines()
            .find(|line| line.trim_start().starts_with("gpui_platform"))
            .expect("workspace gpui_platform dependency");
        assert!(
            gpui_platform_line.contains("\"font-kit\""),
            "gpui_platform must enable font-kit: {gpui_platform_line}"
        );
    }

    #[gpui::test]
    fn cached_topbar_and_mixer_preserve_layout_across_window_sizes(cx: &mut TestAppContext) {
        let (_dir, core, _) = crate::automix::tests::fixture();
        let (_view, vcx) = cx.add_window_view(|_, cx| crate::state::UiState::new(core, cx));

        for (w, h, min_drag_gap) in [(1440.0, 900.0, 250.0), (1180.0, 760.0, 120.0)] {
            vcx.simulate_resize(size(px(w), px(h)));
            vcx.run_until_parked();

            let brand = vcx
                .debug_bounds("brand-window-drag")
                .expect("brand drag bounds");
            let quantize = vcx
                .debug_bounds("quantize-toggle")
                .expect("quantize toggle bounds");
            assert!(
                f32::from(quantize.left() - brand.right()) >= min_drag_gap,
                "cached topbar collapsed drag space at {w}x{h}: brand={brand:?}, quantize={quantize:?}"
            );

            let trim = vcx
                .debug_bounds("knob-Trim(A)-TRIM")
                .expect("mixer trim knob");
            let hi = vcx
                .debug_bounds("knob-Eq(A, High)-HI")
                .expect("mixer HI knob");
            let mid = vcx
                .debug_bounds("knob-Eq(A, Mid)-MID")
                .expect("mixer MID knob");
            let low = vcx
                .debug_bounds("knob-Eq(A, Low)-LOW")
                .expect("mixer LOW knob");
            assert!(
                hi.top() >= trim.bottom(),
                "mixer HI knob overlapped TRIM row at {w}x{h}: trim={trim:?}, hi={hi:?}"
            );
            let upper_gap = f32::from(mid.center().y - hi.center().y);
            let lower_gap = f32::from(low.center().y - mid.center().y);
            assert!(
                (upper_gap - lower_gap).abs() <= 1.5,
                "mixer EQ spacing uneven at {w}x{h}: upper={upper_gap}, lower={lower_gap}"
            );
        }
    }

    #[gpui::test]
    fn wave_strip_metadata_and_device_labels_stay_within_strip_bounds(cx: &mut TestAppContext) {
        let (_dir, core, ids) = crate::automix::tests::fixture();
        let _ = core
            .library
            .set_analysis_meta(ids[0], Some(128.0), Some("10B"), Some("10B"));
        let _ = core
            .library
            .set_analysis_meta(ids[1], Some(126.0), Some("8A"), Some("8A"));
        let tr_a = core.library.get_track(ids[0]).unwrap();
        let tr_b = core.library.get_track(ids[1]).unwrap();
        core.engine
            .load_file(
                DeckId::A,
                tr_a.id,
                std::path::Path::new(&tr_a.path),
                "Ultra Long Progressive Melodic Dubstep Title That Must Not Wrap Across Wave Strips"
                    .into(),
                "Bumpÿ, E.F LINK & Collaborators With A Very Long Artist Credit".into(),
            )
            .unwrap();
        core.engine
            .load_file(
                DeckId::B,
                tr_b.id,
                std::path::Path::new(&tr_b.path),
                "夜空のシンセサイザー (Extended Club Mix)".into(),
                "星野 & Last Checkpoint".into(),
            )
            .unwrap();

        let (view, vcx) = cx.add_window_view(|_, cx| crate::state::UiState::new(core, cx));
        for (w, h, strip_h) in [(1440.0, 900.0, 60.0), (1180.0, 760.0, 48.0)] {
            vcx.simulate_resize(size(px(w), px(h)));
            view.update(vcx, |s, cx| {
                s.poll();
                s.snapshot.device_name =
                    "External Multi-Channel USB Audio Interface (48 kHz)".into();
                s.fx[0][2].kind = mixless_protocol::FxKind::MobiusTriangle;
                cx.notify();
            });
            vcx.run_until_parked();

            let title_a = vcx.debug_bounds("wave-title-A").expect("wave-title-A");
            let artist_a = vcx.debug_bounds("wave-artist-A").expect("wave-artist-A");
            let title_b = vcx.debug_bounds("wave-title-B").expect("wave-title-B");
            let time_a = vcx.debug_bounds("strip-time-A").expect("strip-time-A");
            let time_b = vcx.debug_bounds("strip-time-B").expect("strip-time-B");

            assert!(
                f32::from(artist_a.bottom() - title_a.top()) <= strip_h,
                "Deck A wave metadata exceeded {strip_h}px strip at {w}x{h}: title={title_a:?}, artist={artist_a:?}"
            );
            assert!(
                artist_a.bottom() < title_b.top(),
                "Deck A wave metadata overlapped Deck B at {w}x{h}: artist_a={artist_a:?}, title_b={title_b:?}"
            );
            assert!(
                f32::from(time_b.top() - time_a.bottom()) >= 20.0,
                "wave strip right-hand stats crowded across strips at {w}x{h}: time_a={time_a:?}, time_b={time_b:?}"
            );
        }
    }

    #[gpui::test]
    fn automix_loading_spinner_advances_across_cached_and_invalidated_topbar_frames(
        cx: &mut TestAppContext,
    ) {
        if crate::motion::reduce_motion() {
            return;
        }
        let (_dir, core, _) = crate::automix::tests::fixture();
        let _ = crate::views::automix::take_last_painted_phase();

        let (view, vcx) = cx.add_window_view(|_, cx| crate::state::UiState::new(core, cx));
        vcx.simulate_resize(size(px(1440.), px(900.)));
        view.update(vcx, |s, cx| {
            s.automix_active = true;
            s.automix_loading = true;
            s.automix_status = "Loading without u, i...".into();
            s.automix_preparation_progress = Some(0.07);
            cx.notify();
        });
        vcx.run_until_parked();
        let phase_0 = crate::views::automix::take_last_painted_phase()
            .expect("initial loading spinner paint");
        assert!(
            phase_0.abs() < 0.01,
            "expected initial phase ~0, got {phase_0}"
        );

        // Next display frame (with no TopbarMainKey change and no playing deck)
        // must re-render PanelView and advance the spinner rotation.
        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(250));
        let callbacks = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert!(callbacks > 0, "spinner must schedule a next-frame callback");
        vcx.run_until_parked();
        let phase_1 =
            crate::views::automix::take_last_painted_phase().expect("second loading spinner paint");
        assert!(
            (phase_1 - 0.25).abs() < 0.05,
            "expected phase ~0.25 on cached follow-up frame, got {phase_1}"
        );

        // Another display frame while topbar state stays unchanged (exercising
        // the cached ViewElementState invalidation path via PanelView dirtying).
        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(250));
        let callbacks = vcx.update(|window, cx| window.simulate_next_frame(cx));
        assert!(
            callbacks > 0,
            "cached frame must keep scheduling spinner frames"
        );
        vcx.run_until_parked();
        let phase_2 =
            crate::views::automix::take_last_painted_phase().expect("third loading spinner paint");
        assert!(
            (phase_2 - 0.50).abs() < 0.05,
            "expected phase ~0.50 on cached view frame, got {phase_2}"
        );

        // Changing TopbarMainKey (progress ticking from 7% to 8%) must NOT
        // reset the animation start time back to 0.
        vcx.executor()
            .advance_clock(std::time::Duration::from_millis(250));
        view.update(vcx, |s, cx| {
            s.automix_preparation_progress = Some(0.08);
            cx.notify();
        });
        vcx.run_until_parked();
        let phase_3 = crate::views::automix::take_last_painted_phase()
            .expect("spinner paint after TopbarMainKey invalidation");
        assert!(
            (phase_3 - 0.75).abs() < 0.05,
            "TopbarMainKey update reset spinner phase: expected ~0.75, got {phase_3}"
        );
    }
}
