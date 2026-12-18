---
title: "Your first mix"
description: "Install mixless, bring in your music, and start a continuous set."
order: 1
image: /images/social.png
imageAlt: "mixless dual-deck workspace"
imageWidth: 1200
imageHeight: 630
imageType: image/png
---

mixless is a native DJ workspace for macOS. You can mix by hand, let AutoMix handle the transitions, or move between the two.

<figure>
  <a href="/images/workspace-full.webp" data-sveltekit-reload><img src="/images/workspace.webp" width="1680" height="1051" alt="The Night Shift playlist, decks A and B, and the central mixer" loading="lazy" decoding="async"></a>
  <figcaption>Choose tracks at the bottom. The waveforms at the top follow the two decks.</figcaption>
</figure>

## Install

<a href="https://mixless.alkinum.com/download" data-sveltekit-reload>Download mixless</a> for **macOS 12 or later** on Apple Silicon or Intel. Open the DMG and move **mixless** into **Applications**.

The download defaults to the latest stable release, or the latest beta if no stable release is available. [Other downloads](https://mixless.alkinum.com/#downloads) include the installer with models and any newer beta.

<a href="https://mixless.alkinum.com/download?asset=checksum" data-sveltekit-reload>SHA-256 checksums</a> are available for the recommended release. For other versions and their source code, see [GitHub Releases](https://github.com/backrunner/mixless/releases).

To build from source, follow the [development guide](/docs/development).

## Bring in a few tracks

Click **+** beside **LIBRARY**, then **Choose files…** or **Choose folder…**. Folders include subfolders; importing the same path again does not duplicate the track. Each folder gets its own playlist.

<figure class="compact">
  <a href="/images/guide/import.webp" data-sveltekit-reload><img src="/images/guide/import.webp" width="572" height="180" alt="Import music button next to Library" loading="lazy" decoding="async"></a>
  <figcaption>The + button opens Import music.</figcaption>
</figure>

Rows appear while importing, before analysis is finished. Waveforms, tempo, key, and musical structure are prepared in the background. On Apple Silicon, native stem and note analysis uses verified models included in the installer with models, or downloaded on first use by the standard installer. Your audio is processed on your Mac.

## Check your output

Open **mixless → Preferences…** (or **Settings…**) with **Cmd+,**. In **Audio I/O**, choose your master output and apply it. Start with a comfortable listening level. A separate headphone output is optional; see [audio setup](/docs/audio).

## Start the set

1. Select the playlist you want to play.
2. With **AUTO** off, use the button beside it to preview **Best order**. Wait for the list to update. To set the order yourself, choose **Playlist order** and drag rows.
3. Press **AUTO**. With empty decks, mixless loads and starts the first playable track.
4. Use sequence or shuffle for the following tracks. AutoMix repeats the playlist.

Or drag a track onto deck A or B and press Play to mix manually. Audio becomes playable after decoding and waveform preparation; beat and key analysis can arrive afterward.

## Make it your own

Set hot cues, choose IN and OUT cue roles, adjust EQ, or move a fader while AutoMix runs. A manual edit takes control of that automation lane. Loading a track manually takes over from AutoMix.

Continue with [AutoMix](/docs/automix), [decks and effects](/docs/decks), or the [keyboard reference](/docs/shortcuts).

## Updates

Release builds check their own stable or beta channel at launch. You can also choose **mixless → Check for Updates…**. After an update is installed, restart when the app asks. Development builds skip automatic updates.
