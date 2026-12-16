//! Read live controls on the host. A plan can be armed for minutes before it
//! owns a lane, and a manual gesture only takes over that particular lane.
use super::*;

impl Shared {
    pub(in crate::engine) fn snapshot_automix_fx(&self, snap: &mut EngineSnapshot) {
        let auto = &self.automation;
        if snap.automix_paused {
            return;
        }
        let cancelled = auto.cancelled.load(Ordering::Acquire);
        let started = snap.automix_on && snap.automix_progress > 0.;
        let send = &self.sends[0];
        let owned = send.automated.load(Ordering::Acquire);
        let kind = EffectKind::from_id(send.kind.load(Ordering::Acquire));
        let drums = auto.drum_decks.load(Ordering::Acquire);
        let preset = auto.send_preset.load(Ordering::Acquire);
        for (i, d) in snap.decks.iter().enumerate() {
            if !d.playing || d.track_id.is_none() {
                continue;
            }
            let fx = &mut snap.automix_fx[i];
            fx.filter = d.filter_amount.abs() > 0.001
                && (auto.perf.filter_active(i) || (started && cancelled & bit(i, 2) == 0));
            if !started {
                continue;
            }
            if d.send > 0.
                && cancelled & bit(i, 3) == 0
                && (owned || !preset)
                && !send.bypass.load(Ordering::Acquire)
            {
                fx.send = Some(kind);
            }
            if d.fx[INSERT].on
                && self.decks[i].inserts[INSERT]
                    .automated
                    .load(Ordering::Acquire)
            {
                fx.insert = Some(INSERT);
            }
            fx.drum_build = drums & (1 << i) != 0 && cancelled & bit(i, 8) == 0;
        }
        if owned
            && auto.send_tail_frames.load(Ordering::Acquire) > 0
            && snap.automix_fx.iter().all(|fx| fx.send.is_none())
        {
            snap.automix_fx_tail = Some(kind);
        }
    }
}
