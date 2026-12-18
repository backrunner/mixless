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

## Stem storage format

In **Preferences → General → Library → Stem storage**, choose how newly generated stems are stored:

<figure>
  <a href="/images/guide/compression.webp" data-sveltekit-reload><img src="/images/guide/compression.webp" width="750" height="260" alt="Stem storage set to No compression" loading="lazy" decoding="async"></a>
  <figcaption>The format applies to newly separated tracks. Existing stems keep their original format.</figcaption>
</figure>

| Choice | Format | Precision |
| --- | --- | --- |
| No compression (default) | 32-bit float WAV | Preserves the separator output. |
| Lossless | 24-bit FLAC, compression level 8 | Lossless encoding of 24-bit PCM. Converting the 32-bit float output to 24-bit PCM introduces a small rounding error. |
| Lossy | 320 kbps MP3 | Smaller files with lossy audio. |

All three retain stereo at 44.1 kHz. Peaks above full scale are scaled before compression and restored when loading to avoid clipping. MP3 delay and padding are removed on decode so every stem keeps the same sample positions and length.

Files are decoded to aligned float audio before they reach the playback engine. Cue points, loops, tempo, pitch and FX use that shared audio path. At unity stem gains, playback uses the original track. Lossy stems can leave audible artifacts when isolated or subtracted; WAV is the default for preserving the separated audio. Note and musical-structure analysis uses the original separated floats before compression.

Changing the setting keeps existing caches and does not interrupt playback. To regenerate them in the new format, clear the relevant stem cache in **Preferences → Storage** and run analysis again. Library packages preserve each cache's format; compressed stems require a version of mixless with compressed-cache support on the receiving Mac. Imported stems can also play on Intel Macs without running separation.

## Clear derived data

Open **Preferences → Storage** to inspect stem, analysis, waveform, artwork, and model caches, along with database and downloaded audio usage. Clear caches by category or scope supported cleanup to a playlist.

<figure>
  <a href="/images/guide/models.webp" data-sveltekit-reload><img src="/images/guide/models.webp" width="1560" height="722" alt="Cached data with a Download button beside Analysis models" loading="lazy" decoding="async"></a>
  <figcaption>Before going offline, use Download next to Analysis models in the standard edition.</figcaption>
</figure>

Caches are not evicted automatically. Clearing derived caches does not remove source audio, playlists, or cue points. Analysis or downloaded models may need to be prepared again afterward. The model cache entry counts downloaded copies only; clearing it leaves models included in the app intact.

## Prepare for offline use

For a new Mac that will stay offline, transfer the installer with models and your local audio files to it. On Apple Silicon, you can then install, import music and run new stem analyses without downloading models. With the standard installer, download models from **Preferences → Storage** (or run one stem analysis) before disconnecting. Both variants use the same library, and automatic updates preserve the installed variant. Local playback and prepared analysis do not need a cloud service. Spotify metadata, missing artwork, optional audio acquisition, and update checks require their respective network services.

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
