//! Judge an incoming peak by the audible arrangement over a complete bar.
//! Continuing outgoing drums or a carried singer can supply part of its weight;
//! a silent lane does not need to finish a nominal fade on the same downbeat.
use crate::PlanContext;
use mixless_protocol::MixPlan;

struct PeakSample {
    us: [f32; 16],
    raw_sum: f32,
}

/// Candidate-independent incoming-peak sample coordinates and unmixed sums,
/// computed once per `evaluation::choose` call.
pub(super) struct PreparedPeaks {
    peaks: Vec<PeakSample>,
    /// True iff every sample point used by `arrival::preserved` and
    /// `experience::entry::covered` lies strictly inside `(0, n)` on the
    /// exact `1/32`-bar projection grid.
    pub(super) all_on_grid32: bool,
}

impl PreparedPeaks {
    pub(super) fn new(p: &MixPlan, ctx: &PlanContext<'_>, reference: [f32; 2], n: f32) -> Self {
        let end_in_sec = p.incoming_source.sample(n);
        let grid = crate::grid::Grid(ctx.incoming);
        let mut peaks = Vec::new();
        let mut all_on_grid32 = true;
        let on_grid32 = |u: f32| {
            u > 0. && u < n && {
                let step = u * 32.;
                (step as usize) as f32 == step
            }
        };
        for peak in crate::drops::peaks(ctx.incoming) {
            if peak.0 < p.t_in_b - 0.05 || peak.0 >= end_in_sec + 0.001 {
                continue;
            }
            let start = super::bar_at(&p.incoming_source, peak.0);
            let source_end = grid.sec(grid.beat(peak.0) + grid.meter());
            let end_uncapped = super::bar_at(&p.incoming_source, source_end);
            if peak.0 < end_in_sec - 0.05 {
                let end = end_uncapped.min(n);
                let mut us = [0f32; 16];
                let mut raw_sum = 0f32;
                for i in 0..16 {
                    let u = start + (end - start) * (i as f32 + 0.5) / 16.;
                    us[i] = u;
                    if !on_grid32(u) {
                        all_on_grid32 = false;
                    }
                    raw_sum += 10f32.powf(
                        crate::level::unmixed(ctx.incoming, p.incoming_source.sample(u)) / 10.,
                    ) / reference[1];
                }
                peaks.push(PeakSample { us, raw_sum });
            }
            // `experience::entry::established_entry` calls `covered` when
            // `source_end <= end_in_sec + 0.001` using uncapped `end_uncapped`.
            if source_end <= end_in_sec + 0.001 && all_on_grid32 {
                for i in 0..16 {
                    let u = start + (end_uncapped - start) * (i as f32 + 0.5) / 16.;
                    if !on_grid32(u) {
                        all_on_grid32 = false;
                        break;
                    }
                }
            }
        }
        Self {
            peaks,
            all_on_grid32,
        }
    }

    pub(super) fn preserved(
        &self,
        p: &MixPlan,
        ctx: &PlanContext<'_>,
        reference: [f32; 2],
    ) -> bool {
        for peak in &self.peaks {
            let mut heard_sum = 0f32;
            let mut fg_raw_sum = 0f32;
            let mut fg_heard_sum = 0f32;
            for &u in &peak.us {
                let heard = crate::level::deck_power(p, ctx.outgoing, ctx.incoming, u);
                heard_sum += heard[0] / reference[0] + heard[1] / reference[1];
                if let Some((raw, heard)) =
                    crate::level::foreground_power(p, ctx.outgoing, ctx.incoming, u)
                {
                    fg_raw_sum += raw[1] / reference[1];
                    fg_heard_sum += heard[0] / reference[0] + heard[1] / reference[1];
                }
            }
            // Match the outgoing peak's complete-bar 3 dB budget. A loud kit
            // cannot conceal an otherwise removed incoming foreground either.
            if heard_sum < peak.raw_sum * 0.5
                || (fg_raw_sum / 16. > 0.02 && fg_heard_sum < fg_raw_sum * 0.125)
            {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
pub(super) fn preserved(p: &MixPlan, ctx: &PlanContext<'_>, reference: [f32; 2]) -> bool {
    let n = p.summary.as_ref().map_or(0., |s| s.length_bars as f32);
    PreparedPeaks::new(p, ctx, reference, n).preserved(p, ctx, reference)
}
