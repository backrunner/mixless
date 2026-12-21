---
title: "Privacy"
description: "Your music is processed on your Mac. Here is what the app stores and when it connects."
image: /images/social.png
imageAlt: "mixless dual-deck workspace"
imageWidth: 1200
imageHeight: 630
imageType: image/png
---

## On your device

mixless has no usage analytics, tracking or crash reporting of its own. The development build disables ONNX Runtime telemetry before the inference runtime starts. Your library, analysis, waveforms, stems, cue points, playlists, preferences, and MIDI maps are stored locally. Audio and analysis are not uploaded for inference.

## Network activity

- **Model downloads.** The standard installer downloads BS-RoFormer and Basic Pitch on first use or from **Preferences → Storage**. The installer with models contains both files. In the development build, selecting six stems can download DeFormer-M or DeFormer-S with either installer. mixless uses Hugging Face and GitHub, with hf-mirror.com and cdn.jsdelivr.net as fallback mirrors. Downloads use the macOS system proxy and are verified with SHA-256. Model selection, hardware checks and audio analysis stay on your Mac.
- **Spotify:** importing a playlist requests metadata. Missing artwork for linked Spotify tracks can be fetched in the background from Spotify and its image CDN. Spotify does not supply decoded audio for mixing.
- **Optional acquisition:** separately installed yt-dlp contacts the services selected for acquiring audio. Built-in audio conversion processes downloaded files locally. Those services have their own terms and privacy practices.
- **Updates:** release builds check GitHub for updates at launch and when requested. An available update downloads its manifest and installer; it does not upload your music library.

Normal HTTPS requests expose connection information, such as your IP address, to the contacted service. Local playback does not require these services once your files and models are prepared.

## Data removal

**Preferences → Storage** shows local usage and lets you clear regenerable caches. Clearing caches does not delete source audio, cue points, or playlists. Removing the application support directory deletes the data stored there, so back up anything you want to keep first. Uninstalling the app does not automatically remove that directory.

## This website

This site has no analytics scripts or advertising trackers. Documentation search runs locally in your browser. The hosting provider receives normal page requests. Links to GitHub and other services open sites with their own privacy practices.

For help, visit [support](/support).
