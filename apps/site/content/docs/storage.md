---
title: "Storage & offline use"
description: "Understand your local library, models, and regenerable caches."
order: 8
image: /images/social.png
imageAlt: "mixless dual-deck workspace"
imageWidth: 1200
imageHeight: 630
imageType: image/png
---

## What is stored locally

Your library database stores track metadata, analysis, cue points, and playlist order. Preferences and MIDI mappings live beside it. Audio, artwork, stem data, and model artifacts remain on your disk.

mixless does not upload audio for inference. The standard installer downloads verified BS-RoFormer 4stem and Basic Pitch ONNX models on first use. The <a href="https://mixless.alkinum.com/download?variant=bundled" data-sveltekit-reload>installer with models</a> includes those same models and loads them directly from the app, without a model download or a second cached copy. Stem and note inference runs locally on Apple Silicon without Python or a cloud model API; Intel Macs do not support this inference.

## Six stems in the development build

The default **4 stems** setting uses BS-RoFormer. Choose **6 stems** under **Preferences → General → Library → Stem mixer** for [Meta DeFormer](https://huggingface.co/facebook/DeFormer). The weights are licensed for **noncommercial use** under [CC BY-NC 4.0](https://creativecommons.org/licenses/by-nc/4.0/). Both installers download the selected DeFormer model separately. The app verifies the file before loading it.

<figure>
  <a href="/images/stem-mixer.webp" data-sveltekit-reload><img src="/images/stem-mixer.webp" width="1808" height="192" alt="Stem mixer with 6 stems selected and DeFormer-M available" loading="lazy" decoding="async"></a>
  <figcaption>The model shown here applies to new separations. Finished tracks keep their stems.</figcaption>
</figure>

Six stems require Apple Silicon, Metal and macOS 14 or later. Before downloading a model, mixless checks how much memory is available for the current song.

- Six stems default to DeFormer-S (184 MB), which needs at least 6 logical CPU cores and 8 GiB of memory. DeFormer-M (610 MB) can be selected in **Preferences → General → Library** on Macs with at least 10 logical cores and 16 GiB of memory. If memory runs low during separation, mixless can retry the song with S. An optional **Fast separation** toggle uses INT8 acceleration on supported Apple Silicon for faster processing with reduced precision.
- If neither model fits, mixless switches to four stems once both decks and AutoMix stop. Long recordings at high sample rates can exceed the playback limit for both mixers. These songs play in the original stereo without changing the mixer for other songs.
- After freeing up memory, select **6 stems** again to retry. A failed download can be retried in **Preferences → Storage**.
- Prepare the selected model and music before going offline. The bundled installer includes the four-stem model and Basic Pitch. DeFormer needs a separate download.

Prepare a six-stem playlist before a set. Separating a song for the first time can take several times its playing time. AutoMix waits for the requested analyses to finish. You can still load a deck manually and play the original audio while separation runs.

Storage shows the stem audio, models and analysis for the active mixer. Clear one mode’s caches without losing the other mode’s separation or plans. Each mode keeps its own generated cues. Manual cues, original audio, artwork and waveform data belong to the song. Six-stem caches store five separate signals. The remaining instruments are rebuilt from the original during playback.

## Stem storage format

In **Preferences → General → Library → Stem storage**, choose how newly generated stems are stored:

<figure>
  <a href="/images/guide/compression.webp" data-sveltekit-reload><img src="/images/guide/compression.webp" width="750" height="260" alt="Stem storage set to No compression" loading="lazy" decoding="async"></a>
  <figcaption>The format applies to newly separated tracks. Existing stems keep their original format.</figcaption>
</figure>

| Choice | Format | Precision |
| --- | --- | --- |
| QuaAudio (default) | 24-bit lossless solid archive (`stems.qaab`) | Packs all stems of a track into one lossless 24-bit archive with parallel decode. Converting 32-bit float separator output to 24-bit PCM introduces a tiny rounding error. |
| FLAC | 24-bit FLAC, compression level 8 | Separate lossless 24-bit FLAC files per stem with the same 24-bit rounding floor. |
| WAV | 32-bit float WAV | Separate uncompressed float files preserving the separator output bit-for-bit. |
| MP3 | 320 kbps MP3 | Smaller files with lossy audio. |

All four retain stereo at 44.1 kHz. Peaks above full scale are scaled before compression and restored when loading to avoid clipping. MP3 delay and padding are removed on decode so every stem keeps the same sample positions and length.

Files are decoded to aligned float audio before they reach the playback engine. Cue points, loops, tempo, pitch and FX use that shared audio path. At unity stem gains, playback uses the original track. Lossy MP3 stems can leave audible artifacts when isolated or subtracted; QuaAudio is the default for lossless storage with smaller files and fast parallel loading. Note and musical-structure analysis uses the original separated floats before compression.

Changing the setting keeps existing caches and does not interrupt playback. To regenerate them in the new format, clear the relevant stem cache in **Preferences → Storage** and run analysis again. Library packages preserve each cache's format; compressed stems require a version of mixless with compressed-cache support on the receiving Mac. Intel Macs can play imported four-stem caches.

## Clear derived data

Open **Preferences → Storage** to inspect stem, analysis, waveform, artwork, and model caches, along with database and downloaded audio usage. Clear caches by category or scope supported cleanup to a playlist.

<figure>
  <a href="/images/guide/models.webp" data-sveltekit-reload><img src="/images/guide/models.webp" width="1560" height="722" alt="Cached data with a Download button beside Analysis models" loading="lazy" decoding="async"></a>
  <figcaption>Before going offline, use Download next to Analysis models in the standard edition.</figcaption>
</figure>

Caches are not evicted automatically. Clearing derived caches keeps source audio, playlists and manual cues. Clearing analysis removes the automatic cues for that mode. Analysis or downloaded models may need to be prepared again afterward. The model cache counts downloaded copies only. Models included in the app stay in place.

## Prepare for offline use

For four stems on a new Mac that will stay offline, transfer the installer with models and your local audio files to it. On Apple Silicon, you can then install, import music and run new stem analyses without downloading models. With the standard installer, download models from **Preferences → Storage** (or run one stem analysis) before disconnecting. Both variants use the same library, and automatic updates preserve the installed variant. Local playback and prepared analysis do not need a cloud service. Spotify metadata, missing artwork, optional audio acquisition, and update checks require their respective network services.

## Opening data with an older version

mixless checks the app, library, analysis, waveform, Best order and model versions before starting playback or background analysis. If it finds newer or incompatible data, it recommends the latest version and asks before replacing anything. **Quit**, Return and Escape keep the existing data.

Choose **Continue and replace data** to back up the database and affected files in `downgrade-backups` inside the app data folder, then regenerate incompatible results with the current version. Source audio, playlists and manual cues are retained. Preferences that this version cannot read are reset while compatible choices are kept. If the library cannot be converted without losing known user records, startup stops and leaves the original library in place. Close all copies of mixless before restoring a backup.

These checks apply to versions that include this protection. Previously published older apps and installers keep their original behavior.

## Remove application data

Uninstalling mixless does not automatically remove its application support directory. Back up the library and any downloaded audio you want to keep before removing that directory. The Storage preferences provide controls for inspecting local data locations.

See the [privacy page](/privacy) for a complete explanation of network activity.

## Download names and audio tags

In Preferences, choose **Artist - Title**, **Title**, or **Recording ID** for new downloads. Readable names include the recording ID to distinguish versions with the same name. Existing files keep their names.

mixless writes known title, artist, album, ISRC, BPM and musical key to supported audio files. It preserves unrelated tags and verifies that the encoded audio is unchanged before replacing the file. Read-only or unsupported files retain their library metadata.

Stem caches use a hash of the encoded audio and decoder configuration, together with the model identity. Renaming, moving or editing tags reuses the same stems; changing the audio or the model requires new stems. Full-file hashes continue to verify source files and packages.

BS-RoFormer 4stem uses one model to predict drums, bass, other instruments and vocals together. Rust handles chunking, spectral transforms and caching on background workers. Inference uses MLX with CPU fallback. Unity playback uses the original audio; stem adjustments share one playback clock, with the separation residual included in Other.
