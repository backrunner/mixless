# AutoMix evaluation, observer version 10

The dry observer reads exported `TrackAnalysis` and `MixPlan` JSON independently
of the planner's candidate scores. Use one reference analysis for every variant.
Python 3.10+ and its standard library suffice for scoring. The rendered benchmark
also needs the Rust examples and local audio. Keep all personal data outside Git.

## Comparing four and six stems

Use the same unweighted analyses and path list in playback order. Supply an
isolated model and cache directory. Install the requested DeFormer checkpoint
and note model first. Replace `m` with `s` for a separate S run. Record the
inference backend and precision with the results. Keep the output private.

```sh
cargo build --locked --release -p mixless-mixplan --features audit --example automix-audit
cargo build --locked --release -p mixless-analyze --example deep-audit --example render-set --example perceptual-bench
target/release/examples/deep-audit raw.json paths.json MODELS CACHE four.json four
target/release/examples/deep-audit raw.json paths.json MODELS CACHE six.json m
python3 scripts/compare-stem-layouts.py --four four.json --six six.json --paths paths.json --models MODELS --cache CACHE --output target/matched
```

The default keeps both queues fixed. `--best` freezes the four-stem Best
permutation for both runs. Each planner carries entry time, pitch, rate and
recent strategies across the queue and looks ahead one track. The JSON
harness passes empty cue lists. Use the desktop audit to test user cues.
Omit all three of `--paths`, `--models` and `--cache` for a dry run.

Each plan uses its own native evidence. Both dry observations use the **same**
v3 recording measurements, so the observer sees the same notes, pitch evidence,
energy reference and clocks. The four-stem Other envelope also controls Keys
and SFX in this projection. Six-stem controls stay independent. A shared
reference can inherit separation errors. It cannot establish separator fidelity.
The two 48 kHz renders use their actual, separate caches. Scoring checks the
native analysis and plan hashes, the common reference, original file hashes
and ordered pairs. The four-stem scoring command uses `--reference six.json`
in addition to its native `--analyses four.json`.

Read `comparison.json` for routing counts, fallbacks, per-transition values
and paired differences (six minus four). The denominator is the intersection
of measured occurrences **for each axis**. Keep coverage and unscored cases
alongside the means. `transition_quality` includes provisional content scores.
`complete_quality` restricts it to fully observed content on both sides.
Include boundary cuts in the queue result and report
the subset with independent controls separately. Repeated cold pairs and
continuous queues answer different questions. Never pool them as independent
examples. Internal candidate scores have layout-specific costs and are
unsuitable for comparing releases.

## Drop Cut

The planner compares the last two local bars before the cut with the first
two landing bars. It measures level against each song's active reference and
checks low and high energy shares independently. A stronger natural continuation
can raise the expected level or spectral support by at most 3 dB. Rhythm uses
the actual lead-in. Averaging the two landing bars in dB exposes a brief hit
followed by a hole. The deficit is the larger of the level loss and twice
the smaller of the activity loss and the larger spectral-share loss, floored
at zero. A darker sound alone or a half-time groove alone is insufficient.
The penalty rises from zero at 3 to 0.20 near 6. At 6 the planner skips that
candidate. Incomplete measurements leave the previous decision unchanged.

The observer locates the cut at B's launch for a boundary cut and at the
crossfader centre for a catalogue fade with pre-roll.
`drop_landing` independently compares up to two bars
(maximum four seconds) per side on the playback clock. The rendered check
uses median K-weighted master level and low/high shares in 400 ms windows
wholly to one side of the cut. The dry check uses routed reference power.
Both use aligned source onset density for rhythmic support. A decrease in
activity and spectral support can flag a weak landing even at constant
loudness. The observer uses the same deficit rule without a prediction of
A's continuation. This is an engineering indicator, not a loudness unit.
It participates in the existing energy check at 3 / 6 / 9 and the progression
movement loss ramps from 3 to 9, taking the worse loss once. Missing context
or unsupported exchanges stay unknown. Review flagged audio for intentional
breaks. Pass `--drop-cut` to the paired CLI to probe eligible candidates
separately from normal AutoMix selection. Read each layout's `drop_cuts`
for dry and rendered measurements. The full queue still includes fallbacks.
Only compare drop landings when both layouts actually selected a Drop Cut.

## Rendered transition scores, version 6

Run on a fixed queue first. Retain the audio, audit, routing, analysis and plan
from **one** render. Use a new output path for each set. The independent dry
observer needs one analysis per track ID. The renderer takes playback order.

```sh
cargo run --release --locked -p mixless-analyze --example render-set -- analyses.json paths.json plans.json MODELS CACHE set.wav
cargo run --release --locked -p mixless-analyze --example perceptual-bench -- set.wav set.audit.json set.routing.jsonl analyses.json plans.json pcm.json --sources paths.json
python3 scripts/evaluate-automix.py --analyses analyses.json --plans plans.json --output observer.json
python3 scripts/benchmark-natural-mix.py score --eval observer.json --plans plans.json --analyses analyses.json --pcm pcm.json --output set.score.json
python3 scripts/benchmark-natural-mix.py summarize first.score.json second.score.json --output corpus.json
python3 scripts/benchmark-natural-mix.py compare --baseline old.score.json --candidate new.score.json
```

Pass the same ordered source paths to both Rust examples. New renders record
BLAKE3 hashes in the audit. Measurement checks these before decoding. An older
audit without hashes can be remeasured with independently verified originals.
Its report marks `source_hashes_checked` false. File duration, sample rate, track
order and routing clocks are checked separately. Rerun the observer to include
per-deck audible intervals. Omitting `--sources` preserves the v3 measurement
and scoring path. PCM v4 with aligned originals now produces score v6.
Re-score both sides from frozen inputs before comparing different plans.

Each numeric quality axis in `quality.transitions` and `quality.summary` uses 0–100.
Higher means fewer measured disruptions. The weights are engineering choices
pending listening calibration. Keep raw measurements and blind listening pairs.

| Field | Definition |
| --- | --- |
| `spectral_naturalness` | Excess spectral motion and imbalance after accounting for audible sources |
| `level_continuity` | Unexplained K-weighted level steps, dips and surges, including silence |
| `output_naturalness` | Equal mean of the two master measurements |
| `progression_match` | 30% phrase placement, 35% section continuity, 35% energy and groove movement |
| `quality_before_content` | 60% output naturalness and 40% progression match |
| `content_fit` | Musical continuity at the audible change of foreground |
| `sound_quality` | 75% of `quality_before_content` and 25% content fit for the **same occurrence**. This was `transition_quality` up to version 5 |
| `transition_quality` | Geometric mean of `sound_quality` and the observer's [mixing](#mixing) score for the same occurrence |

`sound_quality` hears tone, level and continuity, not whether anything was mixed.
In one ten-transition render, replacing every blend with a hard cut left it at 76.8
against 77.0, and starting every incoming record a beat late left it at 75.4. The
same edits take `transition_quality` from 67.6 to 52.0 and 0. `spectral_naturalness`
compares the master with the full recordings, so a passage that deliberately plays
only some stems can lose points without a fault. Listen before treating that loss
as a regression. `composite_naturalness` is gated by the mean mixing score too.

Every 50 ms, measure 400 ms of the actual master. Use up to four seconds on
either side, clipped at neighbouring exchanges. Only complete solo windows
count as context. Each side needs at least eight active windows and eight
adjacent comparisons. Include 200 ms on either side of the exchange so cuts
have a measurable seam. Positions are relative to `incoming_start` in seconds.

- For each of seven bands, take the wider envelope of the two references'
  P10–P90 energy shares. Compare the square roots of normalized powers with
  the nearest point in this envelope. This retains quiet bands without the
  extreme jumps of dB differences near a spectral null. Also compute Hellinger
  distance between adjacent windows and subtract the larger solo P90 motion.
  To catch broad treble loss under strong bass, take the RMS over bands of
  `1 − sqrt((smaller share + 0.001) / (larger share + 0.001))` relative to the
  envelope. The floor reduces the weight of bands more than 30 dB below total
  energy. The largest of the three losses counts. An intermediate colour can be legitimate
  even when the songs differ. The largest contributor lists a band and signed
  percentage-point change, relative to the envelope for a balance excursion.
- Apply the same two-sided reference to loudness in LUFS and absolute steps in
  LU. Ignore sub-JND ripples up to 0.5 LU (`u = max(0, x − 0.5)`), then convert
  excess to loss `1 − 10^(−(u² / (u + 1)) / 18)`. At or below −70 LUFS level
  loss is one and colour is unknown. Count anomalous window centres at 3 LU
  excess or 0.25 spectral loss. Duration is the number of centres times 50 ms,
  including window smoothing. These cutoffs affect reporting only.
- Preserve these measurements in `unadjusted_output`. For PCM v4, decode each
  original separately and use the same stereo FFT and K filters at 48 kHz.
  Interpolate the actual source frame counters logged by the engine. Skip
  missing, recycled, stopped or discontinuous positions. Match to the nearest
  50 ms source centre. The original 400 ms spans remain in source time.
  Stretching and pitch shifting can still cause small timing or colour errors.
- Estimate each track's constant level offset from the median master minus
  source level in at least eight active solo windows on its own side. The dry
  observer records `heard_runs_wall_seconds` per deck. Use all decks heard at
  any point in the current 400 ms window. Build a reference from the aligned,
  trimmed recordings weighted by each deck's share of routing power gain.
  Compare the level and whole spectrum to this mixture. For jumps, hold
  the midpoint shares fixed and compare signed level and square-root spectrum
  changes across the flanking windows when the same decks participate.
  Preserve the original loss for missing evidence and silence. Report the
  measured windows and estimated offsets in `attribution`. Compare
  `quality_before_content` to the total to isolate the content term within
  one scoring run. Use frozen v4 reports for historical results.
- Each master axis scores `100 × (1 − loss)`. Weight mean loss 30%, worst
  rolling second 50% and peak loss 20%. Use the higher mean loss of the whole
  exchange and the interval between first incoming and last outgoing sound
  (including a gap if reversed), with 200 ms on either side. The worst second
  and peak always cover the whole exchange. For a short exchange use all centres
  in place of one second. Require at least half the windows overall and in
  each eligible rolling interval. Preserve the time of the peak. Listen to
  isolated impacts and intentional filter sweeps before treating them as faults.
- Progression uses the dry observer's first and last heard source positions.
  Find each nearest phrase mark of confidence at least 0.5 in local bars.
  Allow a quarter bar for pickups and tails, with full loss at two bars.
  Apply the same ramp to distance inside a drop or chorus, scaled by relative
  bar energy. Check whether a departing build lands on a build, drop or chorus
  at the actual transfer, even when B entered much earlier. An intentional
  unresolved build or a mislabelled section can trigger this screen.
- A marked build can resolve on the other track while A's percussion trails.
  To count this, require a measured tonal release within half a local bar of
  A's peak onset, directly after a build. Both peak starts need phrase marks
  within a quarter bar. B must enter by a quarter bar into its peak, be heard
  at A's exit, and its peak must start within one B bar of A's tonal release.
  A's last sound must leave during B's opening peak bar. Require negative
  voice crossing checks and zero detected vocal phrase damage. Only then use
  `peak_handoff_release` for A's phrase and section scores. Keep the residual
  exit and actual join for the movement check. These are conservative musical
  hypotheses pending listening calibration.
- Movement uses bar RMS (50%), kick salience (25%) and onset density (25%),
  each normalized to its nonzero track P75 and capped at one. Charge only
  the signed change exceeding either source's natural movement across the
  handoff. During audible overlap also compare successive changes on both
  warped source clocks. Use the worse of the join and the largest four-step
  mean disagreement within a continuous run. A short cut has only the join.
  A rhythmic complement can legitimately have different contours.
- `review.local_harmony_fit` is 100 times one minus mean pitch-adjusted interval
  roughness when notes cover at least 80% of the eligible overlap time.
  A cut with no tonal overlap has no simultaneous harmony measurement.

### Musical continuity

Read `quality.transitions[index].content` alongside the aligned master.
The dry model estimates the change of foreground from the reference stems,
warped source clocks and automation. It cannot establish human preference.

1. Between first heard B and last heard A, choose the split minimizing B's
   share of normalized routed power before it plus A's share after it. Use
   50 ms cells and each deck's heard intervals. Across a gap use separate
   departure and arrival times. This accounts for muted pre-roll.
2. Measure the previous bar of A and the next bar of B, then repeat over
   the adjacent quarter bars. Report source seconds, signed offsets from
   confident phrase marks, relative onset density and mean power shares
   for voice, drums, instruments and instrument lows. Replacement is the
   increase in B's mean share across the split, floored at zero.
3. Take the larger of the change in track-relative onset density and the
   total variation distance between lane shares. Multiply by replacement
   and a placement factor. Use 0.25 within a quarter bar of **both** marks,
   rising linearly to 1 when either side is at least a bar from a mark.
   An offset alone incurs no content loss. A slow blend can change roles
   without replacing the entire foreground at once.
4. Compare the pitch-class distributions of exposed, transposed notes across
   each window, even for a cut. Subtract mean within-side interval roughness
   from cross-side roughness, floor at zero and multiply by the lesser tonal
   share and replacement. This estimates pitch contrast across time.
   Report simultaneous roughness separately. Its loss rises from zero at
   a measured mean of 0.4 to one at 1, scaled by observed duration up to
   200 ms. A passing note has less weight than sustained exposure.
5. Use the largest loss from the role or density change, either pitch window,
   simultaneous roughness and the measured energy fraction lost from an
   exposed vocal phrase. Score 100 times one minus this loss. Inspect
   `largest_loss` and the adjusted values in `losses`, especially for
   deliberate contrasts and key changes.

Require 80% sample coverage per bar. Below 10% tonal share on either side,
the sequential pitch comparison is inapplicable. Otherwise require a note
transcription covering half the weighted tonal power on both sides. Cells
only count if notes describe 80% of exposed tonal power. Insufficient bar
evidence leaves content and the combined score null. Missing quarter-bar
notes, insufficient eligible overlap coverage or unavailable vocal loss
leave a provisional score with `status: partial`. Check `unknown` on each
row and `partial_content` in the summary. A provisional score cannot pass
the complete comparison gate.

Unobserved edges, unsupported dry processing, missing sections or weak phrase
evidence can leave progression and the combined score null. Keep any measured
master score. Without PCM, both the combined score and
`composite_naturalness` are null. A corpus pools individual transitions, reports
linear-interpolated P10, minimum, worst occurrence, coverage and bounds assigning
0 or 100 to each missing score. Bounds describe missing evidence only.

The score CLI checks plan and analysis SHA-256 against the PCM measurement
and observer inputs, then checks occurrence order. This does not authenticate
the original WAV or its production settings. Compare checks matched reference
hashes, source hashes, versions, pair order, individual scores, means, P10, minima and lost
coverage. A drop greater than 2.0 points on a set mean or P10, or greater than
5.5 points on an individual transition or minimum, triggers review. Missing transition
evidence prevents a complete pass. Evaluate changed Best queues separately.

## Handoff review, version 1

For PCM v4, inspect `quality.summary.seam.cases` and the corresponding
`quality.transitions[index].seam`. Indices are zero-based within each set.
These are listening prompts. They leave all numeric scores and the
non-regression gate unchanged. A short overlap or hard cut alone triggers
no flag. Offsets are seconds from incoming transport start, including for a
delayed launch. The dry observer estimates audibility in 50 ms cells at its
selected threshold (default 2% of each track's active P75 power).

| Flag | Evidence for review |
| --- | --- |
| `fast_entry` | Incoming amplitude gain rises by at least 0.5 in 100 ms and a master rise within 200 ms of that interval's midpoint exceeds its allowance by at least 3 LU |
| `entry_level_step`, `exit_level_step` | Upward or downward master step at least 6 LU beyond allowance near the first incoming or last outgoing sound |
| `bass_share_loss` | Both aligned originals have at least 10% of their energy in 20–80 Hz and the master's share is at most a quarter of the smaller share for at least 200 ms |
| `audibility_gap` | Both decks are below threshold for at least 200 ms and the master stays at least 6 LU below an available solo-adjusted original for at least 200 ms within the gap |

Search 200 ms either side of each heard boundary. For `attack`, freeze the
incoming stem powers at first audibility and sample dry controls every 10 ms
to isolate the gain ramp from a musical accent. For `entry` and `exit`, keep
the largest excess between adjacent 400 ms master windows. Allow the larger
solo P90 step or a larger same-direction step on an original heard continuously
across both window centres. `attack_step` retains the coincident rise even if
a larger drop occurs nearby. One event can explain several flags.

Check bass between the boundaries with a 200 ms margin inside the scheduled
exchange. Its duration counts consecutive 50 ms centres of overlapping 400 ms
spectra. Missing or ineligible frames break the run. A filter sweep can be
intentional. `gap.seconds` uses the longest break between the decks' audible
intervals, including breaks inside a fragmented blend. `gap.attenuated_seconds`
reports the longest supported run. The master can still contain sound.

Only observed boundaries are evaluated. `partial` and `missing_heard_edges`
indicate incomplete evidence. A flag takes precedence in `status`, so inspect
the individual measurements and `both_edges` coverage as well. For beat sync
and harmony, `not_applicable` means zero eligible exposure. `limited` means
complete exposure no longer than the legacy tolerance (1 s and 2 s respectively).
Partial and unknown evidence remain explicit. These thresholds are engineering
choices pending listening calibration.

Re-score saved PCM v4 inputs with the same review version before pooling or
comparing. `compare` lists added and removed flags and lost measurements in
`seam_changes`. Check lost evidence before interpreting a removed flag.

## Rendered continuity

Observer 9 follows the outgoing source through the natural release of a delayed
filter swap. The dry observer reports an incoming drum build as unsupported.
Use the actual engine output to measure the repeated drum hits.

The `perceptual-bench` example writes PCM v4 with sources or v3 without. Pass that JSON to
`benchmark-natural-mix.py score --pcm`. Both reports retain a per-transition
`continuity` object for the preceding four seconds, the transition and the
following four seconds. Timing starts when the incoming transport starts and
ends at the outgoing release. Both boundaries come from the plan clock relative
to the recorded launch, including when re-measuring older renders. A running
transport may still be muted. Compare reports generated with the same versions.

| Field | Meaning |
| --- | --- |
| `level_ratio` | Quieter over louder amplitude from adjacent 400 ms K-weighted windows, sampled every 50 ms. Both windows below −70 LUFS give no observation. |
| `shared_spectrum` | Sum of the smaller normalized energy shares across seven stereo bands for the same adjacent windows. Insensitive to uniform gain. A silent spectrum is unavailable. |
| `pulse_repetition` | Strongest positive normalized correlation of centered spectral onset strength at lags of 300 to 800 ms, in complete two-second windows every 100 ms. Measures persistence of a pulse, including subdivisions. It cannot establish beat phase or correct downbeats. |

The `landing` object reports K-weighted levels for four consecutive quarters of
the last complete master bar and the first 400 ms after release. The first to
fourth quarter change is `rise_lu`. The change across the release is `impact_lu`.
These signed quantities describe a build and its payoff separately. They use
the integrated clock and require a complete final bar after incoming start.

For each dimension, `context_rank` compares every measured transition window
with each neighboring context window. It gives the fraction with stronger
continuity, splitting ties and weighting the two sides equally. A value of 0.5
means parity. A missing side leaves the rank unknown. This relative scale helps
compare a quiet break with a busy passage without treating steady volume as
the goal of every mix.

Each measurement ranges from zero to one. Use the median for typical behavior,
the tenth percentile for weak passages and the minimum offset in seconds from
incoming start to locate the weakest window. Check measured and total window
counts. Missing evidence is null. Use the nearby solo context and matched
alternatives for the same pair. A deliberate drop may have a large level or
spectrum change with a strong pulse through the build. Shared timbre alone
cannot certify two melodies fit. These observations stay separate from the
legacy weighted axes until listening preferences are available for calibration.

## Measurement definitions

These definitions describe the current observer. Thresholds are engineering
assumptions, not listening-calibrated probabilities or preregistered accuracy
claims. The reported examples motivate mechanisms, not track-specific exceptions.

| Concern | Measurement | Interpretation / counterexample |
| --- | --- | --- |
| Silent preparation counted as mixing | Seconds both decks exceed 2% of their active reference power; audible master bars | A 30-bar preparation followed by a cut is not a 30-bar blend |
| Off-beat drums or rhythmic instruments | Local reference-grid period error after playback rates, and folded phase error, during audible drum or onset-bearing instrument overlap | Half/double representations are equivalent; low-confidence grids are unknown, not aligned |
| Matched beats but an abrupt change in drum activity | Absolute difference of heard drum-onset activity between adjacent one-second windows, including cuts | Aligned grids do not imply similar rhythmic density; natural fills can also produce this diagnostic |
| Clashing vocals/chords | Pitch-shifted chroma interval roughness weighted by the quieter heard tonal foreground | A compatible key label does not prove local note compatibility; intentional dissonance can be valid |
| Fading an unfinished voice | Seconds of active/held outgoing voice attenuated more than 6 dB while still intended to be heard, plus notes crossing the final audible exit or first audible entry | A vocal stem intentionally absent for the whole transition is not a truncated phrase; quiet held notes count |
| Peak energy collapsing | 1-second dry-power deficit against the louder available unmixed source, conditional on outgoing energy remaining above half its active reference | Natural release into a quiet arrangement is separate from attenuating an ongoing peak |
| Crowded foreground | Seconds both post-control tonal mid/high bands exceed 10% reference power | This is competition exposure, not a verdict that all layering sounds bad |
| Sudden chord entrance | Largest 250 ms positive control-induced tonal amplitude rise, weighted by source power | Natural source attacks are not control jumps; boundary cuts must be measured too |
| Set-wide pitch drift | Absolute semitone-seconds through transitions, intervening solo playback and final track; maximum offset; audible vocal exposure during pitch motion | Native restoration can reduce burden but must not bend a held vocal |
| Waiting for a second drop / playing out | Legacy cuts, fallback and terminal counts; delay after the first complete observed drop | Structure labels are diagnostics, not independent musical truth or proof of a feasible earlier exit |
| Missed percussion withdrawal cues | Explicit annotated-event recall/offset, when annotations are supplied | Detector output cannot serve as its own ground truth; missing annotations remain unavailable |

Sampling uses 50 ms wall time, not a fixed fraction of the planner's bars. Source
clocks, rate, pitch, equal-power crossfader, level, three EQ bands, logarithmic
filter interpolation and per-stem envelopes are combined. V2 uses measured
bass power capped at the combined backing power in each band. The remainder
belongs to Other. Older frames without the measurement assign the backing
low band to bass. V3 uses the signed three-band power matrices to combine
Vocals, Drums, Other, Bass, Keys and SFX, including within-deck cancellation.
Isolated lane powers determine the musical role proportions. Each source is
normalized to its 75th percentile active band power. This is a controlled
equal-active-level comparison, not a reconstruction of hardware trim or LUFS.

The power observer uses representative frequencies of 70/600/5000 Hz.
It does not model cross-deck cancellation, limiter, separator leakage, resonance or
wet FX tails. Loop/scratch/insert processing is excluded and reported explicitly;
FX sends are also unavailable because a dry estimate cannot establish heard continuity. Grid phase is conditional on
the reference grid and its confidence, not independent PCM beat accuracy.
Drum-only grid diagnostics are reported separately from broader rhythmic
foreground diagnostics. The latter include instruments with measured onsets in
the surrounding second and can flag pads with weak attacks; inspect those cases
before attributing a timing fault to the planner. Sub-millisecond agreement with
the same grid used for planning is numerical consistency, not PCM precision.
Chroma uses separate heard vocal and instrumental notes. V3 also separates
Bass and Keys. Muted parts and SFX cannot supply pitch evidence.
At least 80% of heard tonal power must have note evidence; otherwise harmony is
unknown. V2 instrument notes combine bass and Other. Octaves remain ambiguous.
The grid-confidence floor is 0.15. Active voice uses activity >= 0.35 or a held
note of confidence >= 0.5; an exposed vocal phrase needs 0.2% reference power at
some point. These are observer assumptions, not tuning changes to the planner.
Quantitative improvements do not establish listening quality.

## Measurement contract

The uncalibrated `integrity.score` is retired (`null`). The dry observer's score
is described in [DJ practice comparison](#dj-practice-comparison). Its point
values are stated and uncalibrated. `instrument_bed_gap_seconds` remains an arrangement descriptor;
`voice_carried_bed_gap_seconds` reports the part carried by an audible voice.
`foreground_gap_seconds` screens for removal of the outgoing vocal/instrument
foreground relative to its natural continuation. A louder, still-muted incoming
track does not establish a lost foreground. Version 7 corrects that false positive;
both sides of a comparison must be recomputed. This screen covers the scheduled
overlap only: a zero-bar cut has no overlap exposure, so a smaller value alone
does not establish better arrival. Compare equal post-exit context and render
the actual arrival when choosing between a cut and a longer arrangement.
The same reference correction applies to `peak_deficit_db`: compare heard power
with the outgoing track's natural power, not a louder silent incoming peak.
Incoming note/voice damage and foreground competition remain separate screens.
Drums alone cannot hide this risk. An intentional percussion bridge may still
trigger it and needs review. Vocal phrase loss remains separate from instrumental
control observations, even when another voice carries the foreground.

Exposed vocal episodes bridge rests of two normalized pulses (also test one and
three). Inspect the whole episode after muting or before revealing it. Report
at least 150 ms of exposure with more than 10% control-induced energy loss and
150 ms below half gain. Sustained instrument notes use the same exposure/loss
diagnostics, on confidence >= 0.5 notes held at least one normalized pulse.
These legacy descriptors are not sentence detection. Overlapping held notes are merged;
sequential notes are not automatically a complete melodic phrase. Low-band
instrument power is only an approximate bass contribution. Human annotations
are still required for lyric and melodic phrase completeness.

Observer v6 also reports `instrument_note_events`. It retains each note's pitch,
attack and release instead of treating overlapping pitches as one sentence.
Five samples across each note describe a hidden attack, attenuated release and
maximum tonal-lane power-gain change per reference pulse, relative to that note's
maximum sampled gain (constant level trim cannot manufacture a damaged note).
This diagnostic pulse is normalized from the recording's global BPM to 80–160
BPM; it does not follow local tempo changes. It is not a local beat-accuracy
measurement.
The analysis does not
isolate each note's energy or reliably distinguish lead, accompaniment and
reverberation. These are control observations for review, not phrase-damage
labels or a listening score. Entirely unplayed notes do not count as damaged
heard notes. Missing local evidence is counted separately. The legacy merged
`sustained_instrument_risk_pairs` is retained as a descriptor for old audits;
it no longer raises a phrase-damage regression alert on its own. Comparisons
require both reports to use v6 and inspect individual changed note observations.

Source-to-wall inversion uses the same source clock as sampling, including
incoming launch, rate ramps, short explicit curves and solo recovery. Exposure
is measured in wall seconds. Outgoing phrase context inside the previous
transition uses that transition's actual incoming controls. Remaining solo
context assumes unity lanes, retaining modeled rate and pitch; it does not
reconstruct live user fader edits. Non-monotone source curves, nonpositive rates,
loops, scratches, inserts and sends remain unknown.

`handoff` separates:

- Nominal file time remaining, last observed outgoing sound and tonal foreground,
  first observed incoming sound, and active source content remaining.
- The raw source's last above-threshold frame from container EOF. Digital silent
  padding changes file duration but not the observed active endpoint. This is
  not a semantic Outro detector; quiet musical tails require sensitivity review.
- Accumulated overlap, individual runs, longest uninterrupted run, and a separate
  gap-tolerant span. The latter bridges observed rests up to half a normalized
  local pulse, capped at 250 ms; unknown gaps are never bridged. Weak grids make
  this descriptor unavailable. The span includes bridged rests; accumulated
  overlap does not. Neither is a musical acceptance gate.
- Lower/upper overlap bounds and explicit eligible/observed/unknown seconds.
  `audible_overlap_seconds` and `audible_overlap_bars` at pair level are lower
  bounds, not known zero when evidence is unavailable.
  Bounds describe the scheduled overlap window; unmodeled wet tails outside
  that window are not bounded by the observer.
- `legacy_tail_short`, the old 8%-or-8-second / under-four-clock-bars screen.
  It returns `null` for an unobserved terminal overlap or unsupported DSP. A
  known early nominal exit can be false even if overlap is unknown. This field
  and the four-bar descriptor intentionally remain clock-alias-sensitive and
  must not serve as regression gates. Physical seconds are reported alongside.
- `heard_tail_position`, applying the legacy tail window to the estimated heard
  endpoint and observed active source span. It says nothing about transition
  quality. If no outgoing sound is observed in the one-second pre-context or
  transition window, the endpoint remains unknown rather than becoming `t_out`.

Every threshold is a signal-observer assumption. One/two/five percent mean
relative power, not a hearing threshold or fader percentage. `--sensitivity`
retains all three settings. Source-contained drop counts are renamed
`source_contained_drop_count`: they describe positions, never certify that a
complete drop was heard. Existing recordings are regression material, not an
untouched listening holdout. Rendering and numeric correctness are separate
from listening acceptance.

Missing observations report coverage, not a good score. Foreground diagnostics
with frame holes are partial. Unsupported plans contribute unknown eligible
exposure to each signal metric and have unavailable continuity diagnostics.
Reports from older observer versions must be recomputed; cross-version quality
comparisons are refused. Frozen-plan schema audits must explicitly describe
measurement changes instead of claiming planner improvements.

Version 2 corrects maximum absolute pitch accounting: include audible opening
solo playback and exclude offsets carried through empty or inaudible solo spans.
The semitone-second burden and transition measurements are unchanged.

Version 3 corrects source clocks when a plan omits its explicit source curve:
integrate rate against the device clock from the actual source origin and incoming
launch bar. Extend short curves through remaining recovery time. The outgoing
stop uses the scheduled overlap boundary, including zero-bar cuts, rather than
the end of a possibly longer source curve. Previously, an incoming cut could be
measured against its silent intro at source zero and falsely report extreme
energy loss. Recompute older reports before comparing their measurements;
version-2 snapshots remain historical evidence. These corrections do not change
the production planner or audio renderer. Loop processing remains unsupported.

Version 8 reads `incoming_varispeed`. An incoming deck playing with key lock
off sounds transposed by its speed, so its pitch is the pitch lane plus
`12 * log2(rate)` in the chroma, pitch-burden and pitch-motion measurements.
Plans without the field measure exactly as in version 7.

Drum-onset activity is the source's normalized drum onset feature multiplied by
the square root of its heard normalized drum power. Adjacent one-second windows
are compared at each 50 ms step, using 0.1/0.25/0.5 diagnostic thresholds. This
combines rhythm activity with level/EQ/stem masking, without treating a change of
rhythm as inherently wrong. It is a flux-activity proxy, not a count of drum hits.

Every metric includes eligible/observed exposure or an explicit unavailable
result. No overlap is not a perfect rhythm/harmony score. Report per-set values,
macro averages over sets (keep Downloads separate), worst pairs and coverage.
Also report 1/2/5% audibility, 20/30/50 ms phase tolerance, 3/6/9 dB voice/energy
threshold sensitivity without selecting the threshold that flatters a variant.

## DJ practice comparison

Each run also reports `realism` (version 4), computed from the measurements above
and the plan's own rate and pitch lanes. It never reads planner scores.

| Score | Question |
| --- | --- |
| `fault_score` | Does anything go wrong? The nine checks below, unchanged from version 3 |
| `mix_score` | Are the two records mixed? See [Mixing](#mixing) |
| `score` | `sqrt(fault_score * mix_score)`, the headline |

Version 3 used `fault_score` as the headline. A hard cut overlaps nothing, so it
passed most checks and scored like a blend. Moving the incoming record one beat
off also left most scores unchanged. Do not compare headlines across versions.
Read both parts: a gain in one can hide a loss in the other.

### Checks

| Check | Deviates when (strict / default / lenient) |
| --- | --- |
| `structure` | Any plan violation |
| `tempo` | Heard rate change beyond what the pair requires exceeds 5 / 10 / 20% |
| `key` | Heard transposition exceeds 0 / 1 / 2 semitones, one more when native keys clash |
| `settle` | The incoming track ends the plan more than 2 / 5 / 10% off the tempo the next pair makes useful, or transposed by more than 0 / 1 / 2 semitones |
| `exit` | The outgoing track plays out to its tail with under 6 s of heard overlap; lenient accepts it |
| `beat_sync` | More than 1 s of rhythmic overlap is over 20 / 30 / 50 ms off the grid |
| `harmony` | More than 2 s of tonal overlap has roughness over 0.25 / 0.4 / 0.55 |
| `vocals` | Over 0.5 s of exposed voice is attenuated by 3 / 6 / 9 dB, or a vocal phrase loses more than 0 / 0 / 25% of its energy; strict also rejects a note crossing the audible entry or exit |
| `energy` | Drop Cut deficit of 3 / 6 / 9, over 1 s of 3 / 6 / 9 dB peak deficit, a foreground gap over 0.5 / 1 / 2 s, or abrupt tonal loss inside an overlap; strict also counts the instant replacement at a cut |

A playlist can hold any tracks in any order, so the planner is not charged for
what the queue demands:

- Tempo. `forced_tempo_adjustment` is the smallest per-deck change that
  beatmatches the two native tempos when both decks meet in the middle, with half
  and double time folded. Only the change beyond it (`tempo_excess`) is judged.
- Key. When the native Camelot keys are neither equal, relative nor adjacent, one
  extra semitone is allowed at every level. An unknown key claims no allowance.
  Labels under 0.55 confidence still count and are reported as
  `weak_key_label_pairs`, because a wrong label can grant the allowance.

Tempo and key are charged to the transition that introduces them: the incoming
deck answers for what is heard and for the state it keeps, the outgoing deck only
when its carried state moves.

The queue allowance ends with the overlap. `settle` reads the state the plan
leaves, solo restoration included (`incoming_offset_end`). A kept tempo offset
is useful only towards the point where this track and the next meet in the
middle; the rest is `kept_tempo_excess`. A kept transposition has no allowance.
A track that returns to its own tempo and key after the handoff passes `settle`
even though `tempo` and `key` record what the overlap needed.

`exit` separates a cut from a play-out. A cut in the middle of a record is a
transition; a record that runs to the last 8% of its sounding length (at least
8 s) and is replaced almost unmixed is a safe handoff, not a mix. The nominal
exit stands in when no outgoing sound was observed at the cut.

### Score

Each check earns 1 point when it passes strict, 0.8 at default, 0.5 at lenient
and 0 otherwise. A transition's `fault_score` is

`100 * (0.6 * mean check points + 0.4 * clean)`

where `clean` is 1 with no deviation at default, 0.5 with none at lenient and 0
otherwise. A clean transition therefore scores at least 88, one that is clean
only at lenient at most 76.7, and one with a check failing at every level at
most 53.3. A flawed transition still keeps the points of the checks it passes.
Each run score is the mean over scored transitions.

A transition whose missing evidence could still hide a deviation is unscored. It
is excluded from the mean and bounds it through `score_bounds` (0 and 100 for
each unscored transition). A deviation known at every level is scored on the
observed checks. `clean_rate` and `clean_rate_bounds` report the same counts per
level without points.

The point values, the 0.4 clean share and every limit are engineering
assumptions. Report the three levels and the per-check counts beside the score.
`fault_score` treats a clean mid-record cut and a clean blend alike.

### Mixing

`mixing` (version 1) reads the observer's source clocks, stems and controls every
50 ms. Stem power is averaged over 0.4 s, so the gap between two kicks is not
silence.

`100 * sync * (1 - 0.6 * low_end) * (0.6 * blend + 0.4 * placement)`

| Term | Meaning |
| --- | --- |
| `sync` | Share of shared rhythm in which both decks are at the same place in the bar. Full credit within 0.1 beat, none beyond 0.25. Half and double time share bar lines |
| `low_end` | Beats in which two kicks, or two basslines, are each within 6 dB of their own record's usual low end. Loss runs from 2 to 8 beats. One record's bass under the other's kick is an ordinary layer |
| `blend` | Beats in which both records are heard and the quieter is within 12 dB of the louder, up to 32 |
| `placement` | Half for the change of hands landing on a four-bar phrase line, half for the two records' phrases agreeing. Kick and bass are placed separately |

`kind` is `blend`, `cut` (under four shared beats), `drop_cut` or `gap`. A drop cut
stops A on a phrase line and starts B on the downbeat of a peak; it earns half of
the blend credit. In a gap, A has run down to silence before B is heard; it scores 0.
A pair without downbeats, phrase marks or a supported path stays unscored.

The 32 beats come from the first peak of the transition lengths in Kim et al.,
section 6.3. They publish no shares, so longer blends earn no more. Every other
limit is an engineering assumption. The run also describes repeated techniques
without scoring them, because repetition can be a style.

The version was checked against known-bad edits of real plans, each compared with
its own original: one beat off, half a bar off, phrases three bars apart, doubled
low end, and a hard cut in place of a blend. See the
[validation record](../../.agents/history/2026-12-23-automix-mixing-score.md) for
the results, including the control that missed its limit. Known weak points:

- An original that already carries the defect cannot get worse, so report the
  controls for all pairs and for intact originals.
- Phrase agreement uses the nearest mark. Around an irregular phrase the previous
  and the next mark can disagree by one or two bars.
- `sync` counts rhythmic instruments. An arpeggio over a beat at another tempo is
  charged even when it is quiet.

### Published DJ shares

`dj_reference` compares each played track with shares measured in 1,557 real DJ
mixes (24,202 played tracks) by Kim et al., "A Computational Analysis of
Real-World DJ Mixes using Mix-To-Track Subsequence Alignment", ISMIR 2020
([arXiv:2008.10267](https://arxiv.org/abs/2008.10267), sections 6.1 and 6.2):

| Published share of played tracks | Value |
| --- | ---: |
| Tempo adjusted by less than 5% | 86.1% |
| Tempo adjusted by less than 10% | 94.5% |
| Tempo adjusted by less than 20% | 98.6% |
| Transposed | 2.5% |
| Transposed tracks moved by one semitone | 94.3% |

A track's tempo adjustment is the heard-time-weighted mean of `|rate - 1|` over
its entrance, solo playback and exit; transposition is the largest heard offset.
`chance_under_reference` is the binomial probability of at least the observed
number of outlying tracks if the run followed the published share.
`mean_gap_percentage_points` averages the absolute difference of the four shares.

These shares use no queue allowance and do not enter the score. That population
is mostly House and Trance, and its DJs chose compatible tracks, so a gap on an
arbitrary playlist describes the queue as much as the planner. `queue` counts the
pairs with a forced tempo change of at least 5% and with clashing native keys.
The paper shows transition lengths peaking at every 32 beats without publishing
shares, so `overlap` (heard and nominal bars, blends of at least four heard bars)
stays a descriptor.

`compare-automix.py` reports `realism` before and after. It raises
`realism_score`, `realism_fault_score` or `realism_mix_score` when that run score
drops and `realism_deviating_transitions` when any level gains a deviating
transition. None of this is listening
acceptance, and no reference DJ mix of the evaluated playlists exists yet.
Recorded human transitions for the same tracks would be the direct comparison.

## Reproduce

Build `automix-audit` with `--features trace` at both revisions, using separate
Cargo target directories, and retain each binary with its SHA-256. Cargo's shared
example output path can otherwise still name the other checkout's executable.
Use SQLite's backup API to obtain consistent copies. Reanalyze only the new copy.
Then generate all fixed/Best comparisons (the output directory must be new):

```
python3 scripts/plan-automix-matrix.py --baseline /path/to/old-audit --candidate /path/to/new-audit --old-db old.db --new-db current.db --baseline-revision OLD --candidate-revision NEW --output evidence
```

This harness refuses snapshots containing manual cues rather than ignoring them.
Source content hashes must be verified against the actual audio separately; the
matrix generator checks agreement between snapshots, not current file contents.

```
python3 scripts/evaluate-automix.py --analyses reference.json --plans plans.json --output report.json
python3 scripts/evaluate-automix.py --manifest evidence/matrix.json --output comparison.json --sensitivity
python3 -m unittest discover -s scripts/automix_eval -p 'test_*.py'
```

Compare all playlists with one review report, keeping fixed queues and fresh Best
as separate named comparisons:

```
python3 scripts/compare-automix.py --manifest comparisons.json --output review.json
```

`comparisons.json` contains a `comparisons` array. Each entry supplies `name`,
`analyses`, `baseline` and `candidate`; paths are relative to the manifest and the
last two refer to observer reports produced with `--sensitivity`. Optional
`baseline_run` and `candidate_run` select a named run in multi-run reports.

The comparison checks reference-analysis hashes, observer version/settings,
track occurrence counts and explicit queue/cycle coverage when supplied. Both
incoming and outgoing multiplicities must agree: skipping a duplicate cannot
improve coverage. It retains terminal candidates as descriptors; increasing
terminal counts, reducing nominal four-bar overlap or removing an instrumental
bed does not automatically declare deterioration.

Risk review covers technical violations, vocal/held-note loss, missing foreground,
abrupt tonal removal and evidence coverage. Compare each occurrence as well as
totals when adjacencies and occurrence identities match. Inherited state changes
are reported explicitly. `review_required` requests inspection;
`incomplete_evidence` means unchanged missing evidence prevents a complete
comparison. `no_regression_detected` is never listening acceptance. The CLI's
`review_required` is true for either of the first two states.

Signal review also flags increased exposure at every existing rhythm, harmony,
voice, energy and foreground threshold, plus additional unknown exposure.
For unchanged adjacencies, compare each queue occurrence as well as the totals:
one pair's improvement cannot conceal another pair's added gap or conflict.
Longer legitimate overlap can increase these exposures too; the flag requires
inspection and does not declare that the transition sounds worse.

A manifest contains `reference_analyses` and `runs`, each with `name`, `set`,
`variant`, `order` and `plans`. Paths are relative to the manifest. Optional
`annotations` contains a list of `{track_id, time_sec, tolerance_sec}` and
`cues` maps track IDs to automatic cue times. Human annotations must be recorded
before comparing variants. Input SHA-256 hashes and observer settings are saved.

Compare fixed orders first, then freshly planned Best orders separately: changing
the pairs changes the task. Compare the pre-series baseline on old analyses, the
baseline on current analyses, and current planner on current analyses to separate
analysis and planner effects. Previously inspected recordings and alternate
encodings belong to the regression group. None of the existing sets constitutes
an untouched holdout. Review synthetic negative cases and gain/time/tempo/grid
representation transformations before interpreting real-set results. Do not tune
production thresholds against this report alone.

## Explicit cycles and duplicate playlist entries

A run may supply `evaluated_pairs`, `cycle_size` and `queue_entries`. The latter
is one `{entry_id, track_id}` per plan source plus the final successor. Entry IDs
identify playlist occurrences, so two entries of the same recording have distinct
IDs; the same occurrence repeats its ID on the next cycle. Cycle metadata is
validated against every plan and repeated entry sequence. `evaluated_pairs`
excludes any extra following context edges from counts while retaining their
position for solo-context accounting. Per-cycle reports label complete/partial
cycles and include the last-to-first handoff. Without this explicit metadata the
report says `sequence_only` and never guesses a cycle from unique track IDs.

Example run for two repeated occurrences of one recording, one full cycle and
one following context edge:

```json
{
  "name": "order",
  "plans": "plans.json",
  "evaluated_pairs": 2,
  "cycle_size": 2,
  "queue_entries": [
    {"entry_id": "playlist:0", "track_id": 7},
    {"entry_id": "playlist:1", "track_id": 7},
    {"entry_id": "playlist:0", "track_id": 7},
    {"entry_id": "playlist:1", "track_id": 7}
  ]
}
```
