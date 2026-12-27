# DeFormer and six-stem verification

Four stems remain the default. To opt in, select **6 stems** under
**Preferences → General → Library → Stem mixer**. See the
[deck controls](../../apps/site/content/docs/decks.md#six-stems-in-the-development-build)
and [model requirements](../../apps/site/content/docs/storage.md#six-stems-in-the-development-build).

Each mode has its own stem cache, analysis records, automatic cues, order
version and mixer automation. Both use the same track files,
manual cues and musical search for tempo, phrasing and key. The six-stem
planner reads v3 evidence and keeps a separate envelope for each audible
group. Switching the mixer waits for both decks and AutoMix to stop.

M and S share that six-stem contract. The cache records the checkpoint for
each song so that analysis and playback use the same separation. The model
choice for new jobs can change without invalidating completed songs.

## What the comparison supports

- Keep [four stems](#four-stem-regression-result) as the reproducible
  baseline. In the [matched set](#musical-choices-on-the-matched-playlist),
  six of ten transitions had confirmed exact local keys on four stems.
  With system voice detection, M and S each had two. A different
  transition or less overlap can leave the local key unconfirmed.
  The [110-pair comparison](#all-ordered-pairs-in-the-matched-set) found
  fewer fallbacks and more continuity flags with six stems.
- Choose six for independent Keys and SFX control. [Bass and drum
  handoffs](#bass-and-drum-transitions) benefited in some passages, but
  [manual controls](#same-11-songs-on-both-checkpoints) can sound different,
  especially with bass muted. Use the [listening comparison](#short-listening-comparison)
  to check the same passage across all three models.
- Budget for preparation. [Separation](#native-reference-and-resource-checks)
  took longer than playback on the test Mac. With cached analysis, the
  [planner](#automix-planning-cost) kept the same search budget. The
  [moving-deck test](#preparing-while-the-outgoing-deck-advances) and
  [callback measurements](#callback-cost) cover different parts of the
  live path. None of them establishes a general listening preference.

## Matched AutoMix scores

Follow the [paired evaluation](../../scripts/automix_eval/README.md#comparing-four-and-six-stems)
to compare the same queue on native layouts with a common observer. The Drop Cut
change advances the four-stem order version to 50 and the six-stem order version
to 2. Rebuild both orders and re-score both runs before comparing. The historical
replays below used earlier versions.

### Matched replay with observer 10

Five recordings yielded 20 ordered pairs, each planned from rest and rendered
through its own 48 kHz mixer. The six-stem run used DeFormer-M in fast mode
on MLX. Both runs used the same v3 measurements. Realism v4 and rendered quality v6
use different checks. Scores below use only occurrences measured on both sides.

| Measurement | Four | Six | Paired |
| --- | ---: | ---: | ---: |
| Plan realism | 68.98 | 67.76 | 17/20 |
| Master naturalness | 85.85 | 87.59 | 20/20 |
| Level continuity | 87.84 | 91.29 | 20/20 |
| Progression match | 73.53 | 73.86 | 15/20 |
| Transition quality including partial content | 74.75 | 80.87 | 12/20 |
| Transition quality with complete content | 79.69 | 83.07 | 7/20 |

Six plans had distinct Keys or SFX controls. Re-rendering those same six
plans with Keys and SFX following Other isolated the extra controls. The
independent version averaged 0.24 points higher on master naturalness and
0.36 lower on the four available transition quality scores. Changing the
separation can also change the selected material, timing and strategy.

With carried deck state, master naturalness was 91.61 versus 90.09 on the
original relative order and 78.16 versus 91.68 on the frozen four-stem Best
order. Each order had four handoffs. These recordings repeat across runs.
The results depend on the order and coverage and do not establish a general
advantage for either mixer.

A separate four-stem regression replay kept all 100 default plans unchanged,
including one Drop Cut. In 543 targeted attempts the planner selected 61 Drop
Cuts before the change and 57 after. Four weak landings from the same build
were removed. One further landing kept its review flag. This probe measures
candidate selection under a requested strategy, not prevalence in AutoMix.

## Test setup

The original four-stem controls, v2 separation and order version 49 were the reference.
Use an isolated copy of the library and cache. Compare the original and candidate
builds with the same analysis, cues, playlist order, device sample rate and
compensation. Check all transitions, including fallbacks, and hash interleaved
floating-point PCM. Compare the six-stem render separately. A plan score, a
matching hash and a null test each answer different questions. Only a listening
test can confirm musical quality.

The final replay reproduced the saved plans, move lists and PCM digests
for all 160 renders at 48 kHz. These included 100 four-stem transitions
against the original and 60 six-stem transitions against earlier results
in the same configuration. The latter included 40 single-checkpoint and
20 mixed-checkpoint renders. The combined 314,869,277 stereo frames
include repeated transitions. The separate [consecutive handoff
test](#changing-the-preferred-model-with-both-checkpoints-cached) checks
the live deck state between plans.

### Repeating the playlist comparison

Use a fresh, private directory containing a database backup, local tracks
and a copy of the stem cache. Give each run a new output directory. The
regular audit files include track paths, titles and analyses. Keep them
out of the repository. With `MIXLESS_SET_AUDIT_RENDER=1` every song must
have current, aligned stems for the selected layout. The audit fails
if only dry audio or another checkpoint is available.

```sh
export MIXLESS_SET_AUDIT_DB="$PWD/target/test-library/library.db"
export MIXLESS_SET_AUDIT_STEMS="$PWD/target/test-library/stem-cache"
export MIXLESS_SET_AUDIT_PLAYLIST=1
export MIXLESS_SET_AUDIT_OUTPUT="$PWD/target/audit-four"
export MIXLESS_SET_AUDIT_RENDER=1
unset MIXLESS_SET_AUDIT_SIX MIXLESS_SET_AUDIT_NATIVE_VOCALS
cargo test --locked --release -p mixless-desktop --bin mixless \
  audit_real_set_sequence -- --ignored --nocapture --test-threads=1
```

Choose the playlist ID from the backup. For six stems set
`MIXLESS_SET_AUDIT_SIX=m` or `s`. Existing v3 analyses keep their own
checkpoint. For each plan the audit starts a fresh 48 kHz offline engine,
loads both decks through the desktop reader, applies the carried pitch and
rate and cues up to one second early. It renders the plan duration plus
four seconds in one call, with normal offline compensation. It checks that
the transition finishes with finite, nonzero output and saves a BLAKE3
digest of the interleaved little-endian f32 stream in `renders.json`.
No audio file is exported. For a frozen control run compare `plans.json`,
`moves.json` and `renders.json` byte for byte under the same conditions.

To check two consecutive transitions on the same pair of decks, use
`audit_chained_playback` in the command above. Set
`MIXLESS_SET_AUDIT_TRACKS` to four comma-separated track IDs in order
and use an empty output directory. The fourth song supplies lookahead.
With rendering enabled, `chain.json` records the checkpoint pair and PCM
digest for each handoff, plus the frame, rate and pitch reached on each
incoming deck. Set `MIXLESS_SET_AUDIT_PLANS` to a separate JSON file path
to retain both plans.

## Native integration

Use a short stereo music fixture with audible notes. Put the two pinned ONNX
files in `MIXLESS_MODEL_DIR`. Its `six` child holds Basic Pitch and the two
[DeFormer](https://huggingface.co/facebook/DeFormer) checkpoints for this
three-way test. The app only downloads the selected checkpoint. Respect the
[noncommercial license](https://creativecommons.org/licenses/by-nc/4.0/).
Use Apple silicon, macOS 14 or later, the prepared MLX runtime and enough
available memory for M.

```sh
export MIXLESS_MODEL_DIR="$PWD/target/models"
export MIXLESS_STEM_TEST_AUDIO="$PWD/target/test-music.wav"
cargo test --locked --release -p mixless-desktop --bin mixless \
  analysis::deep::tests::native -- --ignored --nocapture --test-threads=1
cargo test --locked --release -p mixless-engine callback_budget \
  -- --ignored --nocapture --test-threads=1
```

Each test imports the source into a temporary library, renders during native
inference, checks the selected model and SQL partition, reloads the analysis,
plans a transition, then plays both decks under fresh inference. For repeatable
latency comparisons, run one test at a time without a concurrent build.

## Checkpoint and mixer comparison

```sh
for model in m s
do
  MIXLESS_DEFORMER="$model" MIXLESS_STEMS_BACKEND=mlx \
    cargo run --locked --release -p mixless-stems --example benchmark-six -- \
    "$MIXLESS_STEM_TEST_AUDIO" "$MIXLESS_MODEL_DIR/six" \
    "target/bench-$model" 0 4 1
done
```

For a reference, run the same 176400 samples through the matching upstream
checkpoint with the same normalization and no additional shifts. Combine
piano and keys, then subtract vocals, drums, bass, keys and effects from the
original for Other. Set `MIXLESS_BENCH_REFERENCE_DIR` to a directory with
`vocals.wav`, `drums.wav`, `bass.wav`, `keys.wav`, `sfx.wav` and `other.wav`.
Use interleaved 44.1 kHz stereo float WAVs in a separate directory.
The tool records the maximum absolute difference, RMS error divided by
reference RMS and correlation for each lane in `benchmark.json`. Ratios
with zero denominators are null. It saves the first failing render and
exits nonzero if any sample differs by at least 0.001. Compare the summed
error separately. Quiet sources can have high relative error even when
their absolute energy is low.

For a full-precision check on Apple silicon, run the same benchmark with
`MIXLESS_BENCH_MLX_F32=1` and a new output directory. This selects
float32 weights and activations for the MLX separator and reports
`deformer-m-mlx-f32` or `deformer-s-mlx-f32`. Use local verified weights
and allow extra memory. Only the benchmark reads this option. The app
and normal benchmark use float16 for MLX with float32 reductions where
needed. Neither run changes any song cache.

For a control comparison with four stems, use the same recording and source
clock, undo the per-file scaling in each cache manifest, and group Keys, SFX
and Other together. Measure the result of applying equal control values in
each frequency band. Inspect exposed bass and high-frequency drum passages
individually. Planner timing excludes decoding, inference, file I/O and cache
warm-up. Alternate the two planners on each pair at the same search budget.

## Native reference and resource checks

Measured on an Apple M5 Max with 18 logical CPUs, 64 GiB of unified memory and
macOS 27.3. A four-second 44.1 kHz stereo excerpt went through the native MLX
graph and the upstream PyTorch graph with matching checkpoints. Both outputs
were grouped into the six mixer lanes before comparison. Relative error is
the RMS of the difference divided by the reference RMS, across all samples
and lanes. Initial peak footprint includes the native benchmark process and
transcription, as reported by `/usr/bin/time -l` before the changes below.

| Checkpoint | Relative error | Peak absolute error | Peak error after summing six WAVs against dry | Peak footprint |
| --- | ---: | ---: | ---: | ---: |
| DeFormer-M | −57.38 dB | 0.00132 | 1.32e−7 | 4.26 GB |
| DeFormer-S | −54.33 dB | 0.00225 | 1.60e−7 | 3.18 GB |

Both float16 runs exceeded the benchmark's strict 0.001 per-sample limit
against the PyTorch reference. The largest difference was in Other in
both cases. Repeating each native run against its own earlier render gave
zero difference on all six lanes. The diagnostic full-precision CPU
implementation on M had a peak difference of 1.28e−6 against PyTorch.
It took about 24 minutes for four seconds of music. It is never selected
as an automatic fallback.

With the same 4 s input, both diagnostic float32 MLX runs passed the
unchanged 0.001 peak limit against PyTorch. The peak differences were
1.33e−6 for M and 1.27e−6 for S. The relative errors were −117.13 dB
and −118.01 dB. The corresponding processes peaked at 6.55 GB and
4.30 GB. These results test numerical agreement, not audibility. The
app retains the smaller float16 working set.

We also tried float32 around a float16 transformer in an experimental
build. The encoder, source projections and decoder used float32. On the
same input, M reached 0.000878 peak error and S reached 0.000413.
Peak footprints were 4.53 and 3.37 GB, compared with 3.53 and 2.48 GB
in the corresponding half-precision controls. These single runs also used
different fusion tile sizes. They show a possible accuracy trade-off,
without establishing the cost or worst-case error on a playlist.

The least correlated lane was quiet SFX on M, at −64.86 dBFS in the reference
and a correlation of 0.98961. These are numerical checks on one excerpt.
The residual tests reconstruction. It cannot measure leakage between lanes
or establish the perceived quality of a transition.

We next changed how MLX packs time and frequency rows. It now collects
six independent rows at a time before reshaping them, drops the previous
input before concatenation and caps the allocator cache at 512 MiB.
Attention still sees all twelve sources.

For each checkpoint, eight fresh processes alternated the original and
revised graph in ABBA and BAAB order on the same six seconds of music.
Each run spans two overlapping windows and the same transcription step.
All sixteen renders had zero sample difference from their respective
native controls. All six WAVs and the note JSON were byte-identical.

| Checkpoint | Highest process footprint, before | After | Median separation, before | After |
| --- | ---: | ---: | ---: | ---: |
| M | 4.33 GB | 3.62 GB | 28.61 s | 28.48 s |
| S | 3.12 GB | 2.57 GB | 9.18 s | 9.30 s |

Footprint includes the rest of the benchmark process. Time covers
separation only. These are short runs on the same host. They cannot
predict throughput for a library or the available memory on an 8 GiB Mac.

In four more paired runs of the release benchmark the six WAVs and notes
still matched. One M process peaked at 6.30 GB, well above its other three
runs at 3.62 GB. The cause of the outlier is unknown. S peaked at 2.53 GB
in this repeat and reached 3.20 GB in earlier allocator trials.

### First preparation and cached playback

We used the 39.027 s stereo *Night Shift* demo for three rounds of the
desktop processor. Each recording started with an empty stem cache and
verified, locally available models. The second pass used the completed
cache in a fresh process. The order rotated from four, M, S to S, four, M
and then M, S, four. We timed the processor and playback read, including
model verification, note analysis and FLAC encoding on first use. Source
decoding, downloads and rendering are outside the timer.

| Mode | First preparation, median (range) | Cached, median (range) | Highest first-run footprint |
| --- | ---: | ---: | ---: |
| Four | 18.19 s (13.01–20.59) | 0.12 s (0.12–0.13) | 6.71 GB |
| M | 574.94 s (550.77–608.71) | 0.12 s (0.12–0.43) | 4.03 GB |
| S | 193.53 s (166.12–215.33) | 0.13 s (0.10–0.13) | 4.74 GB |

The host load varied during the runs. The second M attempt returned a
request to use S under actual OS memory pressure. We repeated it after
pressure subsided. The table covers the nine completed pairs. The
process peaks include rendering the comparison clips. Each completed
cold and cached render reproduced its corresponding control, including
all six non-neutral settings on four stems and nine on each checkpoint.

One S process reached 4,735,484,912 bytes. That exceeds the initial
3.5 GiB allowance for S even with the 39 s PCM estimate. We increased the
fixed allowance to 4.5 GiB for S and kept 6 GiB for M. The check also
accounts for track length at 5,064,000 bytes per second and leaves one
eighth of system memory free, capped at 8 GiB. With 16 GiB total,
normal pressure and ten logical cores, a four-minute track needs about
9.13 GiB available for M or 7.63 GiB for S. With 8 GiB total, S needs
about 6.63 GiB available for the same track. The scheduler checks again
with the actual duration. These are estimates. Peak usage can vary.

### Memory during separation

We sampled the process footprint after decoding, during each separation
window, at cache publication, at playback and after release. Across six
additional S runs on the demo, five peaked between 2.62 and 2.64 GB. One
reached 4.85 GB by 15% of separation. M reached 5.91 GB by 84%. Both
peaks preceded transcription. The six-stem clips still matched. The two
four-stem runs peaked during note extraction at 6.72 and 6.73 GB and
failed the cross-build comparison of the six altered clips. See
[four-stem regression](#four-stem-regression-result). An earlier attempt
also stopped on a diagnostic assertion that expected the two live kernel
counters to be ordered. We recorded them independently on the repeat.

We then traced six new S processes with eight passes each over the same
four seconds. One process rose from 2.79 to 9.17 GB within 0.40 s while
processing joint attention. MLX's own peak stayed near 1.71 GB. All
48 predictions reproduced the native control. The process readings do
not identify which component retained the memory.

On Apple silicon, the DeFormer worker now samples its own physical
footprint at the start of every window and between tiles. Above 3.5 GiB
of growth on M or 2.5 GiB on S it pauses submission, drains the stream
and clears free MLX buffers. It can resume the same window after a
256 MiB margin returns. If memory stays high for 100 checks 10 ms apart,
the worker requests S or four stems. Cancellation takes precedence.
System pressure is still checked independently. Work already submitted
can complete before this takes effect, so this is not a hard memory cap.

We fed a sequence of 38 readings from the 9.17 GB incident into a private
build during two real predictions on each model. Each paused once and
resumed. All four predictions matched the prior native output on every
sample. The note files matched as well. Separate controls with the
original OS readings completed without a pause. Replaying readings tests
the response to the spike without recreating the same allocation.

On a further 32 S and 8 M predictions with real memory readings, no
drain was necessary. Physical footprint peaked at 2.90 GB for S and
3.61 GB for M. The six lanes and notes matched in every four-second
run. A release benchmark repeated both precisions on both checkpoints.
All four sets of WAVs, notes and reference errors matched their own
controls. Both float16 runs still exceeded the 0.001 reference limit.
Both float32 runs passed.

We repeated the 39.027 s demo in five fresh processes with the memory
checks enabled, alternating S and M. The two M processes peaked at
4.46 and 4.33 GB. The three S processes peaked between 2.62 and 2.64 GB.
All five reached their peak during separation. All ten playback renders
per run matched their respective controls sample for sample. The earlier
9.17 GB spike did not recur in these runs.

### Model selection and memory pressure

Both checkpoint downloads were tested from empty directories with the pinned
hashes. An isolated desktop test then served those same files over loopback
and injected resource readings. The downloader, audio decoder, MLX and ONNX
sessions, cache, SQL store and deck loading ran normally.

- With 16 GiB simulated total memory, admission started on M at 14 GiB
  available. Dropping to 8 GiB before separation requested S without
  fetching M. At 4.5 GiB the mixer waited for playback to stop before
  switching to four stems.
- A second run applied sustained warning pressure during M and critical
  pressure during S. The first track finished on S. The second stayed in
  the queue while a deck played. Only the first track had a published cache.
  With 8 GiB available, reselecting six stems cancelled the pending switch
  and S finished the interrupted track without another model download.
- A third song then triggered a switch to four stems at 4.5 GiB available.
  The loaded deck kept its original PCM and playhead across the switch
  after pausing. Re-enabling six stems reused the first track's S audio
  and analysis under an M preference.
- A development app with the MLX runtime removed from its test search path
  selected the four-stem CPU backend and produced a v2 cache. Separate
  launches with the full runtime produced v2 and v3 caches as selected.
- M and S need the same five aligned PCM buffers per deck. Boundary tests
  cover a 400-second 48 kHz source on an 8 GiB budget that only fits four
  stems, and a 240-second 192 kHz source exceeding both playback limits.
  In the latter case the track remains playable as original stereo.

We also launched the development bundle three times with the complete
runtime, isolated libraries, six stems requested and real OS memory
readings. Under limited memory a short fixture finished on S. With less
memory the app selected four stems and wrote only to the four-stem table.
Separation was disabled in this middle run to check startup routing alone.
The six-stem preference remained set. After memory recovered, the same
fixture in a fresh library finished on M. We checked the checkpoint hashes
in the two completed separations.

A low-memory switch restores the four-stem mixer. Its original admission
check still applies to new separations. For example, with 16 GiB total
memory and a four-minute source, the estimate including the reserve is
6.90 GiB for four stems and 7.63 GiB for S. At 4.5 GiB available the
four-stem queue must wait. Existing four-stem audio can play immediately.

In another isolated test we supplied the demo's four- and six-stem caches
without any DeFormer weights. We simulated critical pressure while deck A
played six stems. A request for an uncached song queued a change. After
pausing, deck A returned to the cached four stems with the same dry audio
and playhead. Manual loading played deck B in stereo while its four-stem
job waited at 4.5 GiB available and under critical pressure. Turning off
background analysis cancelled that job. The first check incorrectly
expected the analysis modification time to stay fixed. Cache hits update
that time. A repeat verified unchanged file identities and contents,
including all audio lanes. Neither run created a six-stem model folder.

We repeated this with actual downloads over loopback, fresh model
sessions, a working cache and a fourth song. The simulated VM samples
were capped by the real host readings. In one attempt the host itself
came under pressure, the first observed prediction was already S and
a request to return to M after running four stems stayed on four.
That run failed the forced-M check. We required a confirmed M prediction
before injecting a warning, and waited for M to fit before requesting
it again. No resource or callback limit was changed.

The next run confirmed M → S under sustained warning pressure, an
interrupt on S, cancellation of a pending switch and reuse of S under
the M preference. At 4.5 GiB available, deck A recovered its original
four stems. The other song started on B with no stems. Both kept playing
through critical pressure. Restoring the available memory resumed the
waiting job and attached four stems to B without another request. The
cached files on A kept their identities and contents. The server received
one request per separator and two for Basic Pitch, one per layout.

With the revised S budget, we repeated both the change before download
and the two-deck test. In a third run only the process footprint was
forced high during M and then S. Both drained the GPU stream. Continued
growth first triggered S and then a queued return to four. The first
song's S files remained valid. Both decks resumed the expected layout,
with the same transfer counts as the pressure test.

Pressure injection tests the decision logic. The measured footprints are
hardware observations, not guarantees for a smaller Mac. These runs used
offline rendering and did not exercise a physical audio interface.

### Inference process shutdown

One offline diagnostic returned the expected M → S capacity error and
then aborted during ONNX Runtime 1.29.0 teardown. The macOS report showed
a mutex error in the telemetry response handler while the main thread
shut down the uploader. It does not identify the request payload.
The app, CLI tools and Cargo now set
[`ORT_DISABLE_TELEMETRY=1`](https://github.com/microsoft/onnxruntime/blob/v1.29.0/docs/Privacy.md#disabling-telemetry)
before runtime initialization. Set it in the parent environment when
running a raw test executable outside Cargo. The API flag alone is too late.

A separate probe loaded the pinned dylib and created an ORT environment.
For each inherited value (unset, 0, 1), ten processes returned normally
and ten returned a synthetic capacity error with exit status 1. None
aborted. In three additional processes held after initialization, macOS
`sample` showed no uploader stack and `lsof` saw no open Internet sockets
at the sampling point. A subsequent M run with the real MLX graph also
had no uploader stack or open Internet sockets when sampled. That process
hit the same M → S pressure guard after another eight windows and exited
with status 1 as expected, without aborting. We also ran the development
bundle's `--check-model-download` command with the variable unset and
again with the inherited value 0. Both used the bundled runtime and the
pinned BS-RoFormer and Basic Pitch cache, and returned 0. These checks
do not constitute a packet capture.

## Four-stem regression result

The control used revision `673fde9`, with a private copy of 106 recordings
and their existing v2 stem caches. The candidate used the same inputs in
four-stem mode. Six playlists contributed 10, 21, 28, 13, 5 and 23 transitions.
The comparison included fallback cuts and plans without stem moves.

- All 100 serialized plans and all 100 sets of moves matched byte for byte.
  This held after the six-stem EQ optimization and again on a fresh
  database copy after updating the branch base to `ab31a70` and fixing the
  resource retry. A release build from an empty Cargo target directory
  reproduced the same 100 plans and moves. The test also checked reuse
  of selected plans during staging.
- All 100 BLAKE3 digests of interleaved stereo f32 audio matched. The offline
  engine rendered 174,014,844 frames at 48 kHz, including the lead-in and tail.
  Each render completed its transition and had finite, nonzero output.
  All 100 digests matched again after the EQ change and on the build
  with the keyboard and stem-buffer lifetime fixes. The final resampler
  build repeated all 100 transitions against the same original control.
  Every plan, move list and audio digest still matched.
- The locked workspace suite passed 1,329 tests across 30 suites, with 49
  ignored in a serial run. A concurrent debug run had exceeded the existing
  15-second staging deadline in the unload test. We kept that deadline.
  Alternating the control and candidate passed four times each in both
  debug and release.
  Intel macOS cross-compilation passed. Under Rosetta the Intel binaries
  passed 26 library and package tests (one ignored) and seven desktop tests.
  These included four-stem fallback without fetching a checkpoint, mode
  changes, stale repairs, settings and rack navigation. No physical Intel
  Mac was tested.

We also compared the standalone four-stem planner on 133 saved v2
analyses. Opening the isolated backup in the original library grouped 27
additional analyses into a temporary folder playlist. The source files for
these rows were absent from the copy. For each of 126 adjacent pairs we
used four settings without cues. With harmonic matching and Subtle moves,
we toggled stem playback. With stems and Active moves, we tested both
unshifted playback without harmonic matching and a shifted outgoing deck
with matching enabled. The shifted deck alternated between 97% with
a semitone up and 103% with a semitone down, with a 6 s minimum start.
All 504 serialized plan hashes and all move lists matched the original,
including 25 plans reporting a failure and 33 reporting a fallback.
Only the six original playlists contributed audio to the comparison.

### Opening the same backup with both library versions

The original desktop test opened a schema 5 backup. The candidate then
added the three six-stem tables at schema 6. On the 11-song set we ran
four, M, original four, S preference, candidate four and original four
in that order. Every four-stem plan and move list matched the initial
control. Both six-stem runs used M on all songs and agreed exactly.
The 133 legacy analyses, 660 cue rows and 133 cue versions were unchanged.
Once populated, the 11 new analyses, 64 generated cues and 11 cue versions
also survived all later opens. Both SQLite integrity and foreign-key
checks passed. This tested the library and planner in isolated processes.
It does not exercise the app's downgrade dialog.

### Recomputing the four stems

We also ran the same 39.027 s demo from empty caches. The first comparison
of instrumented builds failed on two of four paired runs. Two sets of
results occurred even within the original build. Dry playback matched.
The largest difference across the six adjusted renders was 0.000160
on the normalized output scale. All 258 notes agreed on lane, pitch,
onset and end. Confidence differed by at most 0.000406. All eight
cross-reads of the two caches reproduced their own audio exactly.

We isolated this to the alignment of the temporary split-complex arrays
in the existing macOS FFT. With the same input and FFT setup, 4,096
pointer-offset pairs produced two sets of results per transform direction.
The 16 cases with both arrays aligned to 64 bytes agreed with each other.
All remaining cases agreed with each other.

Two private builds used the same four-stem source and pinned weights.
One used the main branch at `ab31a70`, the other the six-stem branch in
four-stem mode. In both builds we fixed the array addresses modulo 64
to 0 or 16 bytes independently for the input FFT, main-thread inverse,
worker inverses and band measurements. All 16 pairs matched exactly across
the two builds, including spectra, four FLAC files, the analysis manifest
and all seven playback renders. These combinations reproduced the earlier
differences. We left the original transform and v2 caches unchanged.
Comparisons of existing playlists above always use identical cached audio.

## Full-song separation and controls

The 29 songs in one playlist used a mix of 12 M caches and 17 S caches.
This deliberately exercises an M/S boundary. The runs used FLAC storage at
44.1 kHz. Measurements include the successful separation, transcription,
encoding and verification passes. Machine load varied considerably.
The two rows use different music and cannot rank the checkpoints.

| Checkpoint | Music duration | Processing time | Median processing time / song duration | Cache size |
| --- | ---: | ---: | ---: | ---: |
| M | 42.9 min | 519.3 min | 12.23× | 2.19 GB |
| S | 63.5 min | 192.9 min | 2.40× | 3.22 GB |

An interruption under real memory pressure returned a four-stem capacity
signal on both an M attempt and a subsequent S attempt. Both discarded
the unfinished song. The first 24 songs remained readable. The test harness
retried the last five with S after memory pressure subsided. The attempts
that did not finish are excluded from the times above. A separate test with
controlled pressure, described above, covers the automatic switch in the app.

For each song we compared the existing four-stem signal with the six-stem
signal after regrouping Keys, SFX and Other. We restored each file's gain
and changed only one mix control at a time. A 4,096-sample Hann transform
with 50% overlap accumulated stereo power below 150 Hz, from 150 Hz to
2 kHz and above 2 kHz. We excluded bands contributing less than 0.1% of
the original energy. Values are absolute differences in the most affected
band per song, in dB. They measure the effect on the whole mix.

| Control | 50% median | 50% p90 | 50% maximum | Mute maximum |
| --- | ---: | ---: | ---: | ---: |
| Vocals | 0.13 | 0.35 | 0.47 | 0.88 |
| Drums | 0.22 | 0.43 | 0.57 | 1.41 |
| Bass | 0.15 | 0.32 | 0.44 | 0.70 |
| Instruments as a group | 0.39 | 0.74 | 0.88 | 2.16 |
| Drums linked to SFX throughout | 0.54 | 0.77 | 1.05 | 2.46 |

Linking SFX to drums throughout brought the high band closer to the old
drum control on just 2 of 29 songs at half mix. The planner checks individual
passages instead. Solo sources can differ more than the full mix. One vocal
lane measured −16.2 dB relative to the original with four stems and −21.8 dB
with six. Its half-mix difference was just 0.20 dB. Six-stem reassembly after
FLAC decoding had peak absolute error below 6e−8 across all 29 recordings.
This test uses the dry residual for Other and cannot assess source purity.

Whole-song averages hide local differences. We also pooled eight adjacent
STFT frames at a time (418 ms span, 46 ms hop), excluding windows with
less than 1% of the song's mean power and bands below 0.1% of local power
or −60 dBFS. The table compares the level remaining after the same control
move in each mixer. Each band is measured separately. Percentages count
overlapping windows, so they are not independent observations.

| Control and band | Half mix median absolute difference | Half mix p90 | Half mix over 3 dB | Mute over 3 dB |
| --- | ---: | ---: | ---: | ---: |
| Vocals 150 Hz–2 kHz | 0.04 dB | 0.56 dB | 0.35% | 2.05% |
| Drums above 2 kHz | 0.19 dB | 0.99 dB | 1.49% | 7.68% |
| Bass below 150 Hz | 0.09 dB | 1.02 dB | 3.41% | 13.89% |
| Grouped instruments 150 Hz–2 kHz | 0.22 dB | 1.26 dB | 1.62% | 18.11% |

At half bass, 1.24% of the low-band windows were over 3 dB louder with
six stems and 2.17% were over 3 dB quieter. A fixed boost or cut cannot
correct both. A mute can leave very little energy on one side of a comparison.
The six-stem mixer does not apply a fixed EQ correction to manual controls.

### Same 11 songs on both checkpoints

A second playlist had 41 minutes of music. We prepared every song on M and
S, checked each stored checkpoint hash, and compared both with the existing
four-stem caches. These 11 songs are separate from the mixed 29-song set.
The five stored FLAC lanes and their analyses occupied 2.07 GB for M and
2.03 GB for S. After restoring their scales, the maximum absolute error
between the sum of the six controls at unity and the original was 7.46e−8
or less.

This table uses the same windowing and level gates as above. Percentages
are the share of eligible windows where the two rendered levels differed
by more than 3 dB. Half mix means linear gain 0.5 on just that control.

| Control and band | Windows | M vs four, half | S vs four, half | S vs M, half | S vs M, mute |
| --- | ---: | ---: | ---: | ---: | ---: |
| Vocals 150 Hz–2 kHz | 51,355 | 0.26% | 0.25% | 0.16% | 1.44% |
| Drums above 2 kHz | 50,918 | 0.36% | 0.35% | 0.05% | 1.29% |
| Bass below 150 Hz | 48,496 | 4.49% | 3.40% | 1.78% | 12.48% |
| Grouped instruments 150 Hz–2 kHz | 51,355 | 1.30% | 1.45% | 0.26% | 8.52% |

At half bass, the M/S difference exceeded 3 dB in 0.67% of the 25,609
windows where the low band supplied at least 30% of the original power.
In one song it exceeded 3 dB in 8.05% of eligible low-band windows using
the original gate. Each checkpoint was closer to four in some passages.
Even when the largest whole-song band difference between M and S was
only 0.48 dB at half mix, the local differences mattered.

The 11 completed S runs took 133 minutes, excluding three interruptions.
During the M runs, the OS repeatedly reported pressure. For this comparison
a diagnostic runner retained complete windows, keyed by model, position
and input spectrum, and verified the output checksums on reuse. A two-window
fixture matched a clean run byte for byte on all five WAVs and the analysis.
The app only publishes complete tracks and discards unfinished work.

The runner finished 1,225 windows. Eight songs took multiple attempts.
Of 486 minutes spent in the M runner, about 243 were spent on attempts
interrupted by pressure, including work recovered on retry. These times
exclude waits between processes and three earlier attempts without window
reuse. The difference in host load and retry handling prevents a controlled
speed comparison.

### Short listening comparison

For a comparison without library tracks, use the
[Night Shift demo](../../apps/site/static/media/night-shift/mix.mp3).
This is one existing stereo mix of Slipstream into In Reverse. Separate
it with each checkpoint independently. The fixture decodes to 1,721,088
stereo frames at 44.1 kHz. Render deck A at the original rate with the
crossfader fully left, channel fader 1, master 0.8, neutral EQ and the
same engine settings for every pass. Settle the controls for 48 blocks of
256 frames before starting the deck.

| Control | Four | M | S |
| --- | ---: | ---: | ---: |
| All controls at unity | −19.9 | −19.9 | −19.9 |
| Bass at 50% | −20.6 | −20.6 | −20.7 |
| Bass muted | −20.9 | −20.9 | −21.0 |
| Drums at 50% | −22.2 | −22.5 | −22.4 |
| Drums muted | −23.4 | −24.1 | −23.9 |
| Vocals alone | −25.4 | −25.8 | −26.3 |
| Instruments together | −27.1 | −27.7 | −27.8 |
| Keys alone | — | −27.0 | −27.1 |
| SFX alone | — | −48.7 | −43.6 |
| Other alone | — | −33.6 | −33.4 |

Values are integrated LUFS over the clip before audition level matching.
Instruments combines Other, Keys and SFX in six-stem mode. The three
unity renders were sample-identical to playing the demo through the
same engine without attaching stems. The offline comparison used that
reference plus 24 variations. At 24-bit FLAC the largest sample error
against the engine renders was 1.19e−7. Both WebKit and Chromium decoded
the 25 clips locally with the correct frame count. With level matching
enabled, the louder versions of a setting and the reference are reduced
to the quietest integrated loudness in that group.

Try four seconds from 8.00 s with the bass control at half, then 31.75 s
with drums at half. These windows maximize summed squared differences
between four and each six-stem render below 150 Hz and above 4.5 kHz,
respectively, on a quarter-second grid. SFX and Keys have much of their
energy near 9.25 s and 9.75 s. Check the vocal at 33.75 s. These selected
windows expose differences. They do not establish which version sounds
better or how AutoMix would plan the transition.

## Why piano joins Keys and guitar stays in Other

A diagnostic build decoded all 12 heads on 200 four-second excerpts from
106 songs, one excerpt per side of each control transition. Each excerpt was
centered on the source interval and clamped to the file. Only the inner three
seconds counted. We required eight consecutive 50 ms frames with at least
−24 dB of energy relative to the mix. Quiet and silent frames were excluded.
The app only decodes the source heads needed for its six controls.

| Excerpts with sustained signal | M | S |
| --- | ---: | ---: |
| Piano | 72 | 69 |
| Keys head alone | 169 | 166 |
| Sum of piano and keys | 185 | 182 |
| Piano and keys simultaneously | 57 | 54 |
| Guitar | 34 | 35 |
| Guitar and remaining Other simultaneously | 16 | 17 |
| SFX | 63 | 60 |

M and S agreed on presence in 191 of the 200 merged keyboard excerpts
and 187 of the guitar excerpts. The small guitar count matters. Of the
41 excerpts where either model found guitar, they agreed on only 28.

At that same threshold the models disagreed on bass presence in 8
excerpts, drums in 13 and SFX in 31. To flag possible treble moving
between drums and SFX, we looked for 400 ms with all of these conditions.

- Above 4 kHz, the SFX source had more than half the power of the dry
  treble and drums had less than 40%.
- Dry treble and full-band drums each reached −25 dB relative to the dry mix.

Each model flagged three excerpts, with two in common. The screen uses
the 2,048-point Hann spectra of the 50 ms frames. It detects energy
distribution, not instrument identity. A blanket drum-to-SFX link would
also move intentional effects. Selecting a different checkpoint for
a new song can change that decision, so cached plans and audio must
use the same separation.

For M we also compared Basic Pitch on each group with transcription of
its components. We used the strongest audible pitch class with at least
0.55 confidence and a 200 ms note, gated by local RMS and a strength
threshold of 0.002. In 109 excerpts the keyboard sum had a sustained
note. Separate transcriptions yielded 118. For Other and its parts, the
counts were 54 and 60. Where both methods found a note, their leading pitch
classes agreed in 90.8% and 92.4% of frames respectively.

We projected those notes onto the control plans using the actual deck
clocks, gain, EQ and pitch. Both excerpts covered a simultaneous audible
interval in 40 of the 100 transitions, totaling 99.35 seconds. Neither method
triggered a sustained keyboard clash there. The additional notes are
hypotheses without ground truth. We kept one analysis per audible group
and tested the clash response separately on controlled intervals. The
sample cannot establish that every guitar or keyboard is correctly assigned.

### When only the keyboard is playing

Four regression tests cover the difference between a control position and
an audible source. A keyboard note on its own can answer a voice. When
keyboards are also playing under the voice, a few vocal notes cannot undo
a marginal key correction for two overlapping accompaniments. SFX, a
muted keyboard and an open control on a silent track have no vote.

The planner measures Keys and Other together after applying their own
gains to the three bands, including the signed cross-products. In a
synthetic eight-bar exchange the piano stopped at 6.125 seconds. Reading
only the unused Other control had placed its exit at 16 seconds. The same
test keeps the full 16 seconds for guitar when the closed keyboard is
silent. A separate test puts just one instrument in each band in turn.
Reducing it under an incoming singer qualifies as a deliberate handoff.
Lowering the whole channel by the same amount and turning down an unused
stem does not. When source evidence is missing, the fallback checks every
incoming control before crediting a full entrance.

We replayed all ten matched transitions on M and S with system voice
detection enabled and disabled. The 40 plans, sets of performance moves
and BLAKE3 digests of 95,471,779 stereo frames matched the pre-fix
six-stem build. The same comparison passed after the resampler change.
The synthetic cases exposed behavior these songs missed.

### Very quiet instruments

For bass, keys and other instruments, the transcriber requires at least one
50 ms stereo frame with RMS above 0.0001 (−80 dBFS), including the final
partial frame. This uses the same floor as the planner's tonal audibility
check. The sources remain playable either way. Once a lane qualifies we keep
the transcription of the entire song. Vocals keep their more sensitive
signal check. Tests cover sparse peaks, a quiet pickup and opposite polarity
between channels.

We also tested deleting individual notes from the analysis of 40 songs
across two playlists. An instrument note that is quiet next to a drum hit
can still establish a key. Even removing only keyboard and residual notes
that never clear the lower of 0.001 RMS or 8% of the strongest lane changed
one late entry from 13.56 s to 96.37 s and triggered a continuity warning.
Requiring every transcribed note, including vocals, to clear both thresholds
at least once increased fallback plans on the 29-song set from three to four.
The result held with the optional system voice classifier on and off.

For that comparison we reapplied the stored transcripts to the same dry
analysis and recomputed chroma and automatic cues. With the classifier
off, the unmodified replay reproduced all 38 desktop plans. All instrument
groups on these 40 recordings reached at least 0.05 RMS in one frame, so
the whole-lane check keeps their original evidence. The six-stem planner
still tests local level and note duration before attenuating keys or
delaying a bass exchange.

## AutoMix planning cost

We timed all 28 adjacent pairs on preloaded analyses, with default source
offsets and no manual cues. The test excluded decoding, separation, preview
rendering and the deck's gain compensation pass. It measured isolated pairs.
The sequence test below also considers preceding and upcoming transitions.
We alternated which ran first, discarded one warm-up per pair and measured
four trials per mode. The search budget was unchanged. Each value below
uses the median for each pair. Wall times are measured on the host.
CPU times include worker threads. A separate GPU analysis ran during the test.

| Metric | Four stems | Six stems |
| --- | ---: | ---: |
| Median wall time per pair | 83.1 ms | 83.6 ms |
| p90 wall time per pair | 135.3 ms | 122.9 ms |
| Sum of pair wall times | 2.237 s | 2.290 s |
| Sum of pair CPU times | 17.230 s | 16.673 s |

Total wall time increased 2.4% in this run. One pair took 2.4 times as
long. A separate 50-run measurement starting from fixed musical choices
put the median six-stem refinement at 159 µs of CPU time and p90 at 485 µs.
Manual EQ parameters are outside the candidate search.

The desktop sequence test deliberately loaded the first 24 prepared songs
with the last five unavailable. All five affected pairs used full-track
cuts without four-stem data. Completing the playlist changed only those
five plans. With all 29 songs ready, six stems were used by 20 of 28
transitions. The four-stem sequence used stem automation on 18. The number
of fallback plans changed from four to three. Fallback status changed on
five pairs, including two new fallbacks. The count alone does not establish
a musical improvement.

On the 11 matched songs, we also benchmarked each of the ten pairs with
all three sets of analyses. After warming each pair, we tested all six
execution orders twice, for 360 timed calls. All 30 combinations of pair
and layout or checkpoint gave the same plan hash across their 12 trials.
We ran no other audio or build job during this comparison.

| Preloaded pair planning | Four | M | S |
| --- | ---: | ---: | ---: |
| Median pair wall time | 133.1 ms | 115.2 ms | 119.5 ms |
| Sum of pair median wall times | 1.421 s | 1.251 s | 1.385 s |
| Sum of pair median CPU times | 10.190 s | 8.021 s | 8.523 s |

All three selected the same strategy on only two pairs. One M pair took
1.72 times as long as four. This small set does not predict a speedup.

We repeated the 360-call test after the keyboard checks, then ran another
360 calls with system voice detection on for the M and S analyses. Other
jobs were using about 12 to 13 logical cores on the 18-core host at the
start of each run. These are medians of the ten pair medians.

| Preloaded pair planning under load | Four | M | S |
| --- | ---: | ---: | ---: |
| Original comparison inputs | 185.3 ms | 157.9 ms | 168.8 ms |
| With system voice detection for six stems | 185.7 ms | 163.9 ms | 157.9 ms |

The same inputs reproduced all 30 original plan hashes. With the classifier
enabled, six of ten isolated pairs changed on each checkpoint. All 12
repetitions agreed for every pair within a condition. No pair failed.
The slowest ratio between six and four reached 1.68, even though the
medians were lower. These isolated calls start from neutral offsets.
A playlist can carry different offsets into the next pair.

### Musical choices on the matched playlist

The source duration and tempo analysis agreed for all 11 songs. The
four-stem and S global key labels agreed throughout. M changed one
low-confidence label from F major to its relative D minor (0.05 to 0.07).
The local key test uses only a transition's overlap and requires sufficient
shared pitched material. It can leave the result unconfirmed.

| Desktop sequence | Stem automation | Exact | Compatible | Unconfirmed |
| --- | ---: | ---: | ---: | ---: |
| Existing four-stem evidence | 10 | 6 | 3 | 1 |
| M | 10 | 2 | 4 | 4 |
| S | 10 | 1 | 6 | 3 |
| M with system voice detection | 10 | 2 | 4 | 4 |
| S with system voice detection | 9 | 2 | 5 | 3 |

Both six-stem runs started the second song at 12.83 s instead of 65.63 s.
This changed the pitch carried into later songs. Holding the four-stem
timings and pitch fixed, and assigning the original Instruments envelope
to Other, Keys and SFX, yielded three exact matches on M and one on S.
The evidence itself also changes the local result. All five sequences
completed without fallback. With system voice detection enabled, S chose
one direct cut. A direct cut offers no simultaneous tones for comparison.

For a repeatable audit, run `audit_real_set_sequence` on a separate library
backup for each mode. Set `MIXLESS_SET_AUDIT_SIX=m` or `s` to prefer that
checkpoint on first preparation. Verify the stored identities, since existing
evidence takes precedence. For the last two rows use a fresh copy without
six-stem analyses and set `MIXLESS_SET_AUDIT_NATIVE_VOCALS=1` to use the
desktop's normal classifier. The fixture otherwise disables it for new
analyses. These results do not establish a general musical advantage.

### All ordered pairs in the matched set

To remove effects carried over from a previous song, a separate probe ran
`plan_next` on all 110 directed pairs with neutral offsets, no cues, harmonic
key shift, stem playback and no lookahead. It rotated the five modes, then
reversed that order. The same four-stem reference was used throughout.
The table uses system voice detection for six-stem analysis. Each row covers
the same pairs. A model name on the left denotes the outgoing deck.

| Mode | Exact | Compatible | Unconfirmed | Fallback | Continuity flags | Vocal flags | Independent curves |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Four | 44 | 36 | 30 | 5 | 3 | 0 | — |
| M → M | 32 | 35 | 43 | 1 | 15 | 0 | 11 |
| S → S | 28 | 46 | 36 | 2 | 18 | 1 | 16 |
| M → S | 29 | 41 | 40 | 2 | 13 | 3 | 18 |
| S → M | 25 | 44 | 41 | 3 | 19 | 1 | 16 |

The first three columns partition each row. Other columns can overlap.
Independent curves count plans where Keys or SFX differ from Other on
either deck. Continuity flags cover a late handoff with little overlap,
a short dry cut or a gap in the musical foreground. The vocal test marks
an incoming line with at least 150 ms exposed but less than a quarter
of its estimated phrase energy heard. These are prompts for review.
Neither a flag nor an unconfirmed key proves an audible defect.

Of the 44 exact results on four stems, 27, 26, 25 and 22 stayed exact
in the four six-stem rows respectively. Disabling system voice detection
changed 53, 57, 57 and 50 serialized plans but left the same pairs exact.
All 2,200 planning calls across both runs and both detector settings
succeeded. Each condition reproduced its plan digests on the second pass.

Two checks help separate the effect of planning from that of the controls.

- Applying the four-stem timings, pitch and envelopes to the six-stem
  evidence, with Keys and SFX following Other, gave 19, 23, 22 and 20
  exact matches. Vocal flags rose to 5, 7, 7 and 5, while continuity
  flags fell to three in each row.
- Keeping the actual six-stem plans and only tying Keys and SFX to Other
  changed none of the alignment categories or either kind of flag. These
  tests evaluated the analysis. They do not measure the difference in
  rendered transients, frequency balance or perceived sound.

With voice detection enabled, 72 selected plans had at least one flag.
Their existing shortlists contained 163 candidates in total. Six lists
offered a flag-free alternative at the same or higher priority. Only two
also avoided extra skipped peaks, greater tonal clash and a new fallback.
Neither met both remaining checks of no higher audible cost and a source
entry no more than 50 ms later. Without voice detection, the corresponding
counts were 70 lists, 161 candidates, seven, two and zero. These results
are confined to the existing search budget and these 11 songs. We kept
the same harmonic and vocal protections.

To repeat the comparison, use three `analyses.json` files from the
[desktop audit](#repeating-the-playlist-comparison). Use the same playlist
in the same order, with one entry per recording. Prepare it separately
on each checkpoint. The read-only test verifies the model identities,
versions, source durations, rates and track IDs before planning.

```sh
export MIXLESS_PAIRS_FOUR="$PWD/target/audit-four/analyses.json"
export MIXLESS_PAIRS_M="$PWD/target/audit-m/analyses.json"
export MIXLESS_PAIRS_S="$PWD/target/audit-s/analyses.json"
cargo test --locked --release -p mixless-mixplan --lib audit_six_stem_pairs \
  -- --ignored --nocapture --test-threads=1
```

Each `STEM_PAIR` record identifies the two zero-based positions and
the mode. Compare `actual`, `four_controls` and `linked` for the three
conditions above. The test reproduced the key and risk classifications
of all 550 records with each voice detector setting. It examines every
ordered pair, so doubling the track count roughly quadruples the work.

### Changing the preferred model with both checkpoints cached

A separate library copy alternated six M and five S analyses and their
automatic cues across the 11 songs. Both sets of audio were available for
every song. We ran the desktop sequence twice, first with M as the
preference for new work, then S. All ten transitions crossed between
checkpoints. Both runs used the same per-track checkpoint hashes and left
the analysis and cue records unchanged. The plans, performance moves and
digests of 22,691,327 stereo frames at 48 kHz matched. We repeated
both runs after the resampler change with the same results. This tests
a preference change on completed songs. Re-separating a song can change
its analysis and transition.

We then replayed nine overlapping three-song sequences on the same two
decks. Each used the following song for lookahead, wrapping to the
first song for the last sequence. Each run included two handoffs between
different checkpoints. Both model preferences produced identical plans,
checkpoint pairs, playback states and PCM digests for all 18 handoffs
(69,006,863 stereo frames per preference). All used six-stem automation.
The first handoff carried between −2 and +1 semitones into the second,
at rates from 0.99997 to 1.03640. Both arrivals were within 5.2 ms of
two seconds past the planned end after accounting for playback rate.

This comparison exposed a timing error in the offline test. It used
the exit of the outgoing song to calculate the lead-in, then added the
entire plan duration. In one sequence the extra 50.8 seconds let the
next song play to its end. We now measure the lead-in to the entrance.
The test still requires the correct incoming deck to be playing at
completion. A regression test covers the overlap at a non-unit rate.
No playback clock changed.

A separate recovery test loaded the same song on two decks, corrupted
the cached Keys file in a temporary directory and rebuilt it with the
other checkpoint. It ran M → S and then S → M with real native
separation. The stopped deck adopted the new recording immediately.
The playing deck kept its original lanes and could not arm automation
from the new measurement. After stopping, it loaded the matching
recording without another separation, preserving its dry source, frame,
manual cue, MIX and EQ values. A late result from the old checkpoint
could not replace the repaired audio. The engine also rejects a plan
staged against the previous buffer and postpones replacement during a
committed transition. A pending repair retains only a deck flag.

In a separate diagnostic build we changed available memory just as
the repair started. With 4.5 GiB available, M remained on the playing
deck and the job queued a switch to four. A forced-M test reported the
pending switch in 65 ms. This reproduces one way a headless repair can
wait indefinitely. It cannot identify the cause of the original timeout.

We tested both ways out of that state. Restoring memory and reselecting
six resumed the repair with M. Pausing instead applied four, which waited
for memory before preparing both decks. With 8 GiB available on a
simulated 16 GiB machine, S repaired the paused deck and the other deck
kept M until paused. All three cases preserved the dry source and frame.

## Bass and drum transitions

We held the control's song choices, source clocks, tempo, pitch, effects and
original envelopes fixed. We replayed the three transitions where the
six-stem refinements made a change. The first six-stem pass followed the
old Instruments envelope on Keys, Other and SFX. A second pass enabled
the local corrections. Each went through the full offline engine with its
normal compensation. Measurements used 400 ms Hann windows every 50 ms.

- On two transitions, the SFX control moved with percussion for part of the
  overlap. Across the 7.85 seconds where the control moved by more than
  0.03, the p90 absolute difference from four stems at 4–20 kHz fell from
  8.48 to 1.13 dB. Always following the drum fader yielded 1.79 dB.
  Over the full 49.9 seconds the always-linked high-band p90 was slightly
  lower (0.93 vs 1.01 dB), but the full-band p90 was higher (0.59 vs
  0.30 dB). This checks continuity with the existing drum control.
  It cannot tell cymbals from effects.
- In a third transition, the planner delayed the bass exchange. In a fixed
  3.45-second window around that exchange, time more than 6 dB below a
  local 20–200 Hz reference was 1.65 seconds for four stems, 1.95 seconds
  before refinement and zero after. The reference interpolated between
  the median levels on either side of the change in the first six-stem pass.

We also compared all 28 plans chosen by the six-stem planner before and
after allowing short, consecutive bass fades to move together. Only two
bass moves changed. On one transition a one-beat delay reduced the low
band dip from 6.18 to 0.25 dB. The dip compares the median within 250 ms
of handoff to the quieter median 350–750 ms to either side. On the other,
a six-beat delay raised the minimum from −69.04 to −29.49 dBFS around
the exchange. Neither change increased the output peak. All 26 other
renders matched. Both ramps remain disjoint. An intentional rhythm break
between different tempos still has a 13 dB low-band dip. No attempt was
made to layer those two incompatible rhythms.

### Isolating separation from musical choices

For the 11 matched songs we replayed all ten transitions on each of three
fixed sequences. The source clocks, pitch, effects and control curves stayed
fixed. The offline engine recalculated compensation for each input at 48 kHz
with a configured block size of 256 frames. The offline call requests
a continuous buffer, which the active automation engine splits into
32-frame steps. On four-stem plans, Other, Keys and SFX followed
Instruments together. Swapping the PCM under a plan is a diagnostic only.
Normal playback requires the separation that produced the evidence.

We measured stereo power in 400 ms Hann windows every 50 ms, centered
between the incoming start and the end of each transition. The table shows
the share of windows with a level difference over 3 dB. The larger band
power had to exceed −60 dBFS and reach 0.1% of the larger full-band power.

| Fixed sequence | PCM compared | Full band | 20–150 Hz | 4–20 kHz |
| --- | --- | ---: | ---: | ---: |
| Four | M vs four | 0 of 4,335 | 1.03% | 1.12% |
| Four | S vs four | 0.30% | 2.48% | 0.45% |
| Four | S vs M | 0.16% | 1.78% | 0.74% |
| M | S vs M | 0.12% | 1.87% | 0.76% |
| S | S vs M | 0.36% | 2.32% | 0.43% |

Two dips on the M sequence warranted a closer check. We used fourth-order
Butterworth bandpass filters and the same local handoff medians as above.
The seventh transition lost 21.90 dB of treble at the handoff. Setting
all stem levels to unity still gave 21.70 dB. In the ninth, M placed
low energy in SFX where S placed it in Bass. Both incoming controls were
closed there. Replacing M with S changed the dip from 6.05 to 6.06 dB.

Moving only the bass exchange by zero, one, two or three beats after the
deck handoff gave low-band dips of 19.30, 6.05, 4.64 and 4.64 dB. Across
the same 3.2 seconds, the low band spent 0.50, 0.25, 0.40 and 0.65 seconds
more than 6 dB below the quieter of the two 500 ms endpoint medians.
The chosen one-beat delay gave the shortest total time below this level.
Optimizing only the center of the dip would miss the later gap.

## Loading a prepared deck

We measured loading five cached FLAC lanes into one six-stem deck. Other
is derived from the original during playback. Three songs had 44.1 kHz
sources and three had 48 kHz sources. We alternated four loads per mode
per song, reserving the remaining worker slots to force the serial path,
then allowing spare workers. File checks and sample alignment ran in both.
The table excludes loading the original recording and preparing AutoMix.

| Source rate | Serial median | With spare workers | Total wall time saved |
| --- | ---: | ---: | ---: |
| 44.1 kHz | 1.092 s | 0.482 s | 56.7% |
| 48 kHz | 1.596 s | 1.002 s | 36.9% |

Across 24 loads per mode the total wall time fell from 32.55 to 17.85 s.
Process CPU time rose 1.2%. Extra threads borrow unused background CPU
capacity and never run in the audio callback. At 44.1 kHz up to two helpers
can join the loading thread. For upsampling only one can join and the last
lane waits for the previous four to finish. Downsampling stays serial.
All 28 six-stem output digests matched the serial decoder on the same plans.

### Preparing a transition under the live deadline

We also tested how often the host could calibrate the transition within
the ten seconds available for gain preparation in live playback. In an
instrumented copy we enabled that deadline on the offline engine, held
the outgoing playhead still until preparation finished and then rendered
at 48 kHz with a configured block size of 256 frames. The test used the same ten plans per mode
as the fixed-sequence comparison above. The runs were interleaved. All
30 transitions finished with finite, non-silent output.

Setup includes decoding both recordings, making their preview waveforms,
reading and aligning the stem caches and loading both decks. Preparation
then compiles an existing plan and renders the candidate mix to measure
and validate corrections. The two initial previews ran in sequence here.
The table gives wall-time medians. The total is the median of the ten
individual totals.

| Stage | Four | M | S |
| --- | ---: | ---: | ---: |
| Setup | 1.21 s | 1.92 s | 1.83 s |
| Preparation | 10.02 s | 9.26 s | 10.02 s |
| Setup and preparation | 11.09 s | 11.10 s | 11.66 s |
| Validated gain changes | 7/10 | 7/10 | 7/10 |
| Additional tone changes | 0/10 | 3/10 | 1/10 |

The guard checks time at intervals during preview. An optional tone
probe can exhaust its time and still leave an approved gain correction
in place. When no correction passes validation, the original plan plays.
Median plan durations differed (50.5, 54.1 and 31.9 seconds). These
measurements exclude separation and assume no intervening playback
or mixer changes. They are separate from the cost of choosing a plan.

Against the corresponding unlimited render, the full-band difference
exceeded 3 dB in 0 of 4,335 windows on four stems, 0 of 3,453 on M and
3 of 4,146 on S. In the 20–150 Hz band the counts were 0 of 4,280,
0 of 3,158 and 8 of 4,001. All of the larger S differences came from
one transition. The same windowing and level gates apply as above.

We then interleaved the serial and concurrent versions of the first two
previews for each M and S plan in the same test, for 40 more renders.
Both use the same source buffers, separate playback engines, the original
deadline and the same final validation. The concurrent version can spend
the saved time trying additional corrections. The app only borrows one
worker for a six-stem plan on a machine with at least 16 GiB of memory.
Busy workers, a smaller machine and four stems all use serial previews.

| Matched six-stem plans | Serial | With one spare worker |
| --- | ---: | ---: |
| Initial preview pair, median | 3.96 s | 2.02 s |
| Complete preparation, median | 9.82 s | 8.95 s |
| Sum of preparation times | 188.9 s | 173.8 s |
| Process user CPU time, including setup and playback | 281.9 s | 309.4 s |
| Peak process footprint | 1.65 GB | 1.64 GB |
| Validated gain changes on M | 7/10 | 9/10 |
| Validated gain changes on S | 7/10 | 9/10 |
| Additional tone changes on either checkpoint | 5/20 | 5/20 |

The peak of an individual process rose by as much as 92 MB on a matched
pair. Two preparations took longer by over 250 ms. One M plan lost an
optional tone adjustment and one S plan gained one. Both retained their
gain corrections. The parallel runs had the same counts of windows over
3 dB from the unlimited renders as the earlier serial runs. Scheduling
can change which optional probes finish before the deadline.

### Preparing while the outgoing deck advances

The next test cued deck A 10.25 seconds before each planned entry,
accounting for the outgoing rate. A host thread prepared the plan while
a second thread advanced the engine by 128 frames every 2.667 ms at
48 kHz. This used the offline engine's moving-playhead guard, which stops
further calibration with about a quarter second left. It does not test
the separate live wall-clock guard. After committing the plan, the
fixture finished each transition offline and checked the output.

The first attempt failed on trial 20 with S. A nonblocking lock probe
reported missing stems while playback was reading them. Both sources
were present. A deterministic test now holds each lock while reading
deck readiness. The engine publishes lane count and checkpoint together.
Preparation pins the original and separated buffers once. Publishing
a six-stem envelope requires both pairs to still match, even when the
track IDs and model are unchanged.

In the first full rerun all 30 transitions completed. None of the
110,747 blocks during preparation exceeded the 2.667 ms block duration.
The slowest block took 0.841 ms and the largest wake-up delay was
1.389 ms. The figures below use the median and worst of ten individual
p99 measurements for each mode. Margin is remaining playhead time at
publication, separate from host scheduling delays.

| Mode | Blocks | Median p99 | Worst p99 | Minimum margin |
| --- | ---: | ---: | ---: | ---: |
| Four | 37,531 | 0.119 ms | 0.242 ms | 237 ms |
| M | 36,094 | 0.130 ms | 0.201 ms | 237 ms |
| S | 37,122 | 0.133 ms | 0.325 ms | 234 ms |

A repeat after the keyboard fix ran during sustained CPU contention.
All 30 transitions completed with at least 226 ms of margin, but 33 of
112,626 callbacks exceeded the block duration. Four accounted for ten,
M for fifteen and S for eight. The slowest took 6.472 ms. Finishing
preparation on time does not guarantee uninterrupted audio.

After the resampler change, another 30 transitions finished with at
least 229 ms to spare. Of 112,618 blocks, 32 took longer than 2.667 ms
(six on four stems, six on M, twenty on S). Median p99 per mode was
0.270, 0.287 and 0.302 ms. One S run reached 77.622 ms and had a
29.657 ms p99 wake-up delay. The audio and scheduling measurements
both use elapsed time.

At lower host load a further 30 preparations completed with at least
234 ms of margin. Five of 111,279 blocks overran. Four stems had
three, S had two and M had none. The median p99 measurements were
0.177 ms for four stems, 0.192 ms for M and 0.172 ms for S. The
slowest single block took 28.878 ms on four stems.

### Releasing a completed plan

An ownership test found that a published gain adjustment kept a reference
to both full stem recordings after a switch back to four. A drum repeat
also held the entire incoming separation after copying its short hit.
A four-minute source at 44.1 kHz uses 423,360,000 bytes for the five
stereo f32 lanes alone. Both references matter on a smaller machine.

Gain previews now share the captured audio. Published plans retain only
weak identities and, for a drum repeat, the rendered hit. The desktop
reclaims detached buffers off the callback during a switch, before new
inference and during worker idle time. Both tests reproduced the extra
references before the change. Afterwards, the host released both sets
of lanes with the dry decks still loaded. The first callback after the
switch recorded no Rust heap operations. This verifies object lifetimes,
not when macOS reclaims each physical page.

We then compared two four-minute, 44.1 kHz stereo tone fixtures in the
same offline engine. Each deck had five populated f32 lanes. We played
through a calibrated transition, paused, switched to four stems, rendered
one more block and applied the same host cleanup in both versions. We
sampled the process for 2.2 seconds before attaching three new lanes per
deck. This excludes inference. The original stereo buffers stayed loaded.

An initial build reused the same executable in both arms. The ownership
check caught this and we discarded the run. With separate clean Cargo
targets, four fresh processes per version ran in ABBA and BAAB order.
All eight agreed on a checksum over the first five seconds and reported
the same 4.18 dB correction. The process numbers below are medians in
decimal MB, measured with malloc_zone_statistics and proc_pid_rusage.

| Measurement | Retained plan references | Weak plan identities |
| --- | ---: | ---: |
| In-use heap before cleanup | 1,209.3 | 1,209.3 |
| In-use heap after cleanup | 1,209.3 | 362.6 |
| Physical footprint 2.2 s after cleanup | 1,295.7 | 1,291.3 |
| In-use heap with four stems attached | 1,717.3 | 870.6 |
| Physical footprint with four stems attached | 1,804.0 | 1,291.3 |

The allocator could reuse the released memory. The process footprint
did not fall by 847 MB on detaching the lanes. The measured difference
after reattachment was about 513 MB. A separate diagnostic request for
allocator pressure relief returned zero in both versions. The app makes
no such request. These tests used the same 64 GiB Mac under normal
memory pressure.

## Rack drawing cost

An isolated release harness used GPUI test windows, a 250-row library,
two playing offline decks and aligned synthetic stems. In four rounds
we reversed the order of the two window sizes and six scenarios twice.
We timed 192 draws per case after warm-up, advancing audio before each
measurement. The 9,216 draws included 2,275 frames with a rack in motion.
Both sides followed their requested page independently.

| Median of the four p99 UI thread CPU times | 1440 × 900 | 1180 × 760 |
| --- | ---: | ---: |
| Four stems with FX visible | 3.31 ms | 2.87 ms |
| Six stems with FX visible | 3.27 ms | 2.80 ms |
| Both STEMS panels visible | 3.41 ms | 2.86 ms |
| One moving panel | 5.35 ms | 4.69 ms |
| Two moving panels | 5.89 ms | 5.36 ms |

These timings include polling, layout and paint. The last two rows use
only frames within the 180 ms transition. The largest elapsed draw time
was 7.26 ms. The test does not measure GPU presentation, on-screen frame
intervals or audio latency.

## Callback cost

The measurements below track successive builds. The
[final release tests](#final-release-tests) also include downsampling
from high source rates. These are offline elapsed-time measurements.

The initial release suite ran serially without another analysis, build
or render job. All eight budgets passed. The stress case uses two decks at 48 kHz
output, 128-frame blocks, independent pitch and rate, loops, reverb, recording
and simultaneous cue jumps every 64 blocks. Six-stem runs also adjust all 36
EQ values and all 12 levels. Each row uses 1,000 warm-up blocks and 4,000
measured blocks. The p99 limit remains half the 2.667 ms block duration.

| Input | p99 | Maximum |
| --- | ---: | ---: |
| Four stems at 48 kHz | 1.005 ms | 1.167 ms |
| Six stems at 44.1 kHz | 1.025 ms | 1.245 ms |
| Six stems at 48 kHz | 0.996 ms | 1.664 ms |

One additional test jumps both decks every 512 blocks to force cold EQ
page reads. The slowest jumps took 1.333 ms at 44.1 kHz and 1.375 ms at
48 kHz. The p99 figures were 0.185 ms and 0.172 ms respectively.

A separate paced offline integration test loaded two copies of a recording
with pitch shift, key lock and looping, while analyzing fresh audio. The
two-deck callback p99 was 0.234 ms for M over 8,051 blocks, 0.228 ms for S
over 2,570 blocks and 0.229 ms for four stems over 334 blocks. The jobs
finished at different times. These short runs do not rank the models.

An earlier run of the same three tests under fluctuating memory failed both
forced six-stem cases. M reached the second inference step but did not finish
it. S reported insufficient resources. Four stems passed. With more memory
available, the unchanged binary passed all three tests reported above.
These tests require a specific checkpoint and cannot pass by downgrading.

After the retry and runtime fixes, the same three tests passed on a new
release build. The two-deck callback p99 values were 0.419 ms for M
(4,415 blocks), 0.445 ms for S (1,441 blocks) and 0.456 ms for four stems
(241 blocks). These timings include scheduling variation. The shorter
four-stem run is especially sensitive to individual samples. A clean build
then passed all six model integration and recovery checks and all three
two-deck tests. The latter recorded 0.366 ms for M, 0.394 ms for S and
0.358 ms for four stems.

In a repair test we flipped a bit halfway through the cached
Keys file without changing the file size. The desktop reader rejected
the file, recovered the correct model, regenerated the cache and attached
all six lanes to deck B. Both checkpoints passed a further fresh load.
The two decks then played under new inference. The p99 times were
0.234 ms for M (7,506 blocks), 0.217 ms for S (2,619 blocks) and
0.250 ms for the four-stem control (382 blocks). After the change to
stem readiness, the same test still rejected and repaired both damaged
files. Two-deck p99 was 0.247 ms on M over 4,664 blocks, 0.263 ms on S
over 1,423 blocks and 0.298 ms on four stems over 205 blocks.

The build with both the ownership and keyboard fixes repeated the two
repairs and passed all three two-deck tests. With fresh inference, p99
was 0.435 ms on M (12,201 blocks), 0.434 ms on S (3,145 blocks) and
0.473 ms on four stems (567 blocks), against a 2.667 ms block duration.

With checkpoint recovery enabled, M and S passed this test at 0.451
and 0.487 ms. The four-stem run missed the half-block limit at
1.584 ms over 185 blocks. We alternated the preceding and current
four-stem binaries eight times each. All 16 runs passed, with median
p99 values of 0.525 and 0.530 ms. A repeat of the full three-model
test gave 0.434 ms on M, 0.388 ms on S and 0.500 ms on four stems.
The short runs have few samples in the tail.

With the final resampler the three tests passed. M and S both
repaired the damaged cache. During new inference the two-deck p99
values were 0.437 ms on M over 9,794 blocks, 0.431 ms on S over 3,214
blocks and 0.488 ms on four stems over 584 blocks.

With the memory checks enabled, one M repair exceeded the 600 s test
deadline and a four-stem render missed the initial full-block limit at
12.243 ms p99. S passed. That run did not record the active model or
memory pressure at failure. The forced-checkpoint test now reports a
downgrade immediately, since it has no UI loop to apply a pending switch.
It still fails if the selected checkpoint changes or the deadline expires.

We repeated all three tests at normal system pressure. The lowest
sampled available memory was 19.29 GiB. Both repairs passed. Initial
p99 was 0.192 ms for M, 0.189 ms for S and 0.205 ms for four. The
respective two-deck results were 0.452 ms (8,604 blocks), 0.426 ms
(2,902) and 0.416 ms (458). We did not establish the cause of the
previous four-stem delay.

The final release test binary also passed all three native tests under
normal pressure. The two-deck p99 during new inference was 0.310 ms for M
(8,638 blocks), 0.422 ms for S (1,159) and 0.417 ms for four stems (155).
Both six-stem tests repaired and reattached the damaged Keys lane.

The six-stem EQ uses zero-phase filters. For a fixed stretch input the mixer
forms two weighted sums before filtering them and caches the results by gain
and source page. Direct playback can change levels every sample and uses
individual filtered lanes. Tests compare both paths with an absolute tolerance
of 1e−6 at four sample rates, including source changes and page boundaries.

A separate instrumented copy used a paced 128-frame loop with a simultaneous
cue jump every 512 blocks to evict the prior EQ pages. The reference case
used twelve active stem EQs. The table reports the worst of eight dual jumps
at each rate. M and S were separating real songs on the same machine.

| Background job | 44.1 kHz input | 48 kHz input |
| --- | ---: | ---: |
| Idle | 1.358 ms | 1.357 ms |
| DeFormer-M | 1.557 ms | 1.492 ms |
| DeFormer-S | 1.578 ms | 1.468 ms |

The initial per-lane implementation had exceeded the full block duration
on all eight jumps at both input rates in one concurrent M run. The fixed
span implementation had no overruns in the runs above. The separate serial
budget suite includes the 512-block case because these jumps are too rare
to appear in the overall p99.

System scheduling remains a limit. A deliberate concurrent stress run of
the earlier implementation with no idle CPU failed six of seven budgets,
including the original four-stem case. In another run with M, frequent
simultaneous jumps exceeded the half-block margin in both modes. The
fixtures run offline on ordinary threads. The results do not guarantee
dropout-free playback at saturation.

We also interleaved all six permutations of the original four-stem test,
the candidate four-stem test and the candidate six-stem test with 48 kHz
input. Three repetitions gave 18 trials per implementation. No analysis
job ran during either comparison.

| Host conditions | Original four | Candidate four | Six |
| --- | ---: | ---: | ---: |
| Normal, median p99 | 0.989 ms | 0.998 ms | 1.004 ms |
| Normal, half-block passes | 18/18 | 18/18 | 18/18 |
| High load, median p99 | 1.226 ms | 1.221 ms | 1.246 ms |
| High load, half-block passes | 12/18 | 11/18 | 10/18 |

The slowest individual callback in these comparisons was 2.090 ms. A
separate full-suite run just after an actual memory-pressure event missed
the half-block gate in all three frequent-jump tests. The cold-cue test
passed. The original gate and timing workload are unchanged.

We also saw a miss in the existing cue test *without* stems. This test
restarts both time stretchers on every block. At 128 frames the p99 was
1.420 ms against the 1.333 ms margin. All eight tests passed from a clean
build, with 1.278 ms on this same test. We then alternated the original
and clean binaries in four ABBA sequences under other CPU load. The
original passed 4 of 8 and the candidate passed 2 of 8. Their median p99
values were 1.340 and 1.403 ms. A single pass cannot establish timing
equivalence under load.

All eight budgets passed again after the preview change. At 128 frames
the non-stem cue test took 1.287 ms at p99. With frequent jumps, four
stems took 1.198 ms, and six stems took 1.230 ms with 44.1 kHz input
and 1.212 ms with 48 kHz input. The slowest cold jump was 1.936 ms.

With the stem publication fix all eight budgets passed again. At 128
frames the cue test took 1.028 ms at p99. The frequent-jump p99 was
0.994 ms on four stems, 1.018 ms on six with 44.1 kHz input and
0.997 ms on six with 48 kHz input. The slowest cold jump was 1.428 ms.

### CPU contention

We repeated the release tests after the keyboard fix with other work
using most of this 18-core machine. Three of eight tests passed. The
192 kHz output test, the non-stem cue test and all three frequent-jump
tests missed their respective p99 limits. The infrequent-jump test
passed its median and p99 gates, but individual jumps reached 2.877 ms
against the full 2.667 ms block. In a subsequent ABBA sequence the
original release tests passed 2/5 and 1/5, and this branch passed 2/8
twice. The original suite has no six-stem tests.

We then interleaved the same three 48 kHz frequent-jump fixtures as
above in all six execution orders, three times each. The median host
load at process start was equivalent to 16.5 to 16.7 fully used cores.
Memory pressure was normal. No trial met the 1.333 ms p99 limit.

| Under sustained CPU load | Original four | Branch four | Six |
| --- | ---: | ---: | ---: |
| Median p99 | 1.631 ms | 1.609 ms | 1.722 ms |
| Trials exceeding the full block at least once | 13/18 | 16/18 | 15/18 |
| Slowest block | 42.579 ms | 23.015 ms | 57.344 ms |

These are elapsed times on offline test threads. The test cannot tell
how much of each delay the scheduler caused. Lower memory use or a
smaller separation model cannot guarantee that the mixer gets CPU time.

### Source rate conversion

The six-stem reader now mixes each 48-tap anti-aliasing window together.
For a level or EQ ramp it applies the individual lane corrections in
the original summation order. A fixed stretch input can reuse the sum
of both corrections. Its 64 cached pages hold 256, 512 or 1,024 frames
each, depending on source rate. The mixer allocates the full 512 KiB
of correction storage per deck before playback. The separate per-lane
pages for changing gains retain their original capacity. Direct playback
at unity reads the original file. Four stems and track edges still use
individual tap reads.

We instrumented two release builds of the branch before and after
this change. The same 12-second stereo fixtures played on both decks
with loops, reverb, recording and simultaneous jumps. Each run warmed
up for 1,000 blocks, then timed 4,000 blocks of 128 frames and hashed
the complete interleaved f32 output. The eight rate pairs below covered
four and six stems with and without key lock. We also moved Keys MIX
and the high drum EQ every four blocks on six stems and tested less
frequent jumps with key lock. We alternated builds over four rounds.
All 48 comparisons matched in every round. The 384 runs covered
196,608,000 stereo frames.

The table shows six stems with all twelve EQs active. Each time is
in milliseconds, before → after, using the median of four runs.
Frequent jumps occur every 64 blocks. The first two columns report
the p99 of all timed blocks. The last column reports the median of
the jump blocks themselves when jumping every 512 blocks. The output
deadline was 2.902 ms at 44.1 kHz and 2.667 ms at 48 kHz.

| Input → output in kHz | Moving controls, direct | Key lock and pitch | Less frequent jumps with pitch |
| --- | ---: | ---: | ---: |
| 44.1 → 44.1 | 0.237 → 0.229 | 1.410 → 1.567 | 1.801 → 1.791 |
| 44.1 → 48 | 0.317 → 0.265 | 1.549 → 1.598 | 1.954 → 1.910 |
| 48 → 48 | 0.246 → 0.241 | 1.563 → 1.607 | 1.917 → 1.945 |
| 48 → 44.1 | 1.418 → 0.337 | 2.903 → 2.084 | 3.026 → 2.382 |
| 88.2 → 44.1 | 1.374 → 0.404 | 3.275 → 1.987 | 3.375 → 2.478 |
| 96 → 48 | 1.447 → 0.409 | 3.408 → 1.985 | 3.686 → 2.620 |
| 192 → 44.1 | 1.865 → 0.680 | 5.007 → 2.089 | 4.878 → 3.193 |
| 192 → 48 | 1.914 → 0.670 | 5.093 → 2.050 | 5.631 → 3.320 |

Other work used a median of about 11 of the 18 logical CPUs at trial
start. Across the five downsampling cases each condition covered 80,000
blocks per build. For frequent jumps with pitch, full-block overruns
fell from 1,114 to 83, but neither build met the stricter half-block
p99 limit in those 20 trials. For the less frequent jumps, overruns
fell from 145 to 73. Dual 192 kHz jumps into uncached audio still
exceeded the block duration routinely. With moving controls and no
pitch shift, the new build met the half-block p99 limit in all 20
trials, yet the number of individual overruns increased from 7 to 15.
All 15 were in a single 192 → 48 kHz run. Equal-rate playback had no
consistent speedup. In one 44.1 kHz run with pitch, 54 blocks overran
and the slowest took 29.623 ms.

Another 64 runs used two rounds with neutral EQ, both with levels
changed and at unity. We compared against an intermediate version
without the unity read optimization. All 16 comparisons matched,
covering another 32,768,000 stereo frames. At unity, the 96 → 48 kHz
p99 with frequent jumps and pitch decreased from 2.712 to 1.385 ms.

A separate cache test caught a length check that rejected valid
high-rate recordings. Separation and playback each round the converted
frame count up. For example, 192,009 frames at 192 kHz yield 44,103
cached frames, then 192,014 frames at the original rate. For six stems,
a tail beyond the existing two-frame tolerance is trimmed only when both
conversions explain the exact stored and returned sample counts. The
test covers 96, 176.4 and 192 kHz and rejects an incompatible source
one frame shorter in each case. The four-stem tolerance is unchanged.

### Reusing input across filters and resampling windows

The final six-stem reader reuses the unfiltered overlap of adjacent
low-band pages when the source and EQ gains still match. Each deck
preallocates another 65,472 bytes for this. A flat crossover needs no
filter pass. The stretcher can read eight output frames together for
downsampling ratios from 1.05 to 5. With an integral cursor and an
exact ratio of 2 or 4 it can read 32. The filter, tap order and cursor
increments stay the same. Edges, reverse playback and the remaining
frames use the ordinary interpolator. The release test
`six_stems_downsample_callback_budget` covers 88.2, 96 and 192 kHz
input at 48 kHz output, with both cue frequencies.

We repeated the comparison against the preceding six-stem reader at
the same eight rate pairs. Thirteen configurations now include isolated
EQ changes, moving controls with pitch shift and neutral playback.
All 104 combinations matched sample for sample in each of four rounds
(832 runs, 425,984,000 stereo frames). Memory pressure was normal.
At trial start other work used a median of about 12 logical CPUs.

| Downsampling with pitch and key lock | Before | After |
| --- | ---: | ---: |
| Frequent jumps with all EQs, median p99 | 1.946 ms | 1.590 ms |
| Infrequent jumps with all EQs, median jump block | 2.575 ms | 1.960 ms |
| 96 → 48 kHz, infrequent jumps with all EQs | 2.465 ms | 1.772 ms |
| 192 → 48 kHz, infrequent jumps with all EQs | 2.884 ms | 2.240 ms |
| 192 → 44.1 kHz, infrequent jumps with all EQs | 3.205 ms | 2.558 ms |

The table uses medians of the per-run statistics. For the first row
only three of twenty new runs met the half-block p99 limit, up from
zero. For the second, all twenty met both that limit and the median
jump deadline, up from twelve. Across all eight rate pairs, moving
Keys MIX and drum high EQ with pitch reduced full-block overruns
from 175 to 20 in 256,000 blocks per build. Adjusting just the Keys
high, Bass low or Other high band reduced them from 82 to seven
in 384,000 blocks. Direct playback with stationary controls had
more overruns (15 to 31).

Across the six-stem cases 433 blocks exceeded their deadline before
the change and 113 after it, out of 1,408,000 blocks in each build.
The four-stem control had 988 and 1,010 respectively out of 256,000,
almost all with downsampling, frequent jumps and pitch. The slowest
six-stem block increased from 12.774 to 169.105 ms. This was a
44.1 → 48 kHz run. No jump in that run took over 1.708 ms.
During a preceding diagnostic one accelerated offline capture
stopped with a recorder queue or sample-rate error. The rate was
fixed. The same case completed on retry, and all 832 runs above
completed on the first attempt.

A second pair of builds measured elapsed time and Darwin thread CPU
time around each block at 44.1 → 48 and 192 → 44.1 kHz. The diagnostic
used 18 alternating rounds of five configurations. All 360 runs matched
their respective audio controls. At 192 → 44.1 kHz with pitch and all
EQs active, the median CPU time for infrequent dual jumps fell from
2.779 to 2.141 ms. The median CPU p99 with frequent jumps fell from
1.732 to 1.510 ms, still above the half-block margin of 1.451 ms.

| 576,000 six-stem blocks per build | Before | After |
| --- | ---: | ---: |
| Elapsed time over deadline | 123 | 42 |
| Thread CPU time over deadline | 111 | 6 |
| Slowest block, elapsed | 9.507 ms | 11.926 ms |
| CPU time of that same block | 0.322 ms | 0.311 ms |

The remaining 144,000 blocks per build used four stems. CPU time
exceeded the deadline on 547 and 578 of them, all at 192 → 44.1 kHz.
Some long delays in this probe occurred while the thread was off CPU.
The 169 ms event did not recur and its cause remains unknown.

### Final release tests

We added the three high-rate inputs to the serial release suite. The
p99 and dual-jump limits stayed unchanged. On the first two runs with
other CPU work in progress, three of nine tests passed. Both missed the
192 kHz output test, the non-stem cue test and all four frequent-jump
tests. Neither failure establishes the effect of a single change.
In a separate original → branch → branch → original run the pass counts
were 3/5, 6/9, 7/9 and 4/5. Both original runs failed the non-stem cue
test. The original suite has no six-stem cases.

At a lower load we alternated the original four-stem, branch four-stem
and six-stem frequent-jump cases at 48 kHz over all six execution orders
three times. All 18 trials per mode passed. The median p99 was 1.122,
1.158 and 1.173 ms, respectively. One six-stem trial still had a
3.207 ms block. Median host CPU use at trial start was equivalent to
roughly seven or eight of the 18 cores.

After two consecutive host samples below four cores, eight of nine
tests passed. The non-stem cue p99 was 1.344 ms against the 1.333 ms
margin. All stem fixtures completed without an overrun. For four
stems with frequent jumps, p99 was 0.994 ms. These were the
six-stem measurements with all twelve EQs active at 48 kHz output.

| Input | Frequent jumps, p99 | Infrequent jumps, median jump | Slowest block at either interval |
| --- | ---: | ---: | ---: |
| 44.1 kHz | 1.030 ms | 1.146 ms | 1.532 ms |
| 48 kHz | 0.999 ms | 1.130 ms | 1.162 ms |
| 88.2 kHz | 1.207 ms | 1.415 ms | 1.450 ms |
| 96 kHz | 1.052 ms | 1.278 ms | 1.294 ms |
| 192 kHz | 1.090 ms | 1.505 ms | 1.527 ms |

With two more host samples at 1.84 and 0.75 cores, the unchanged
release suite passed 9/9. We followed it with another original →
branch → branch → original sequence. All four runs passed (5/5,
9/9, 9/9, 5/5). The three branch runs had no stem fixture overruns
in 132,000 blocks. The 128-frame non-stem cue p99 ranged from 0.923
to 0.933 ms. For frequent jumps at 48 kHz the four-stem p99 ranged
from 0.979 to 0.987 ms and six from 1.000 to 1.004 ms. The largest
six-stem p99 was 1.213 ms at 88.2 kHz input. The slowest single
six-stem block took 1.563 ms at 192 kHz.

In another 54 interleaved 48 kHz trials at lower load all p99 checks
passed. The median p99 values were 0.980 ms for original four,
0.998 ms for branch four and 1.009 ms for six. A branch four-stem
trial still had a 19.502 ms block. The tests measure software timing
on this Mac. They cannot establish a dropout rate on a physical device.
