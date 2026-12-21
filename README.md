<div align="center">

<img src="assets/branding/readme-icon.png" alt="" width="92" height="92">

# mixless

**Free, open-source DJ software for macOS**

Mix on two decks, or let AutoMix turn your playlist into a continuous set.

[**Download&nbsp;for&nbsp;macOS**](https://mixless.alkinum.com/download) &nbsp;&nbsp; [Hear&nbsp;AutoMix](https://mixless.alkinum.com/#demo) &nbsp;&nbsp; [User&nbsp;guide](https://mixless.alkinum.com/docs/) &nbsp;&nbsp; [中文指南](https://mixless.alkinum.com/docs/zh/)

[![CI](https://github.com/backrunner/mixless/actions/workflows/ci.yml/badge.svg)](https://github.com/backrunner/mixless/actions/workflows/ci.yml)
[![macOS 12 or later](https://img.shields.io/badge/macOS-12%2B-18181b)](https://github.com/backrunner/mixless/releases)
[![MPL 2.0](https://img.shields.io/badge/license-MPL_2.0-f5a65b)](LICENSE)

</div>

[![mixless playing Night Shift with Slipstream on deck B, In Reverse on deck A, and both waveforms above the mixer](assets/screenshots/workspace-readme.webp)](assets/screenshots/workspace-020.png)

[**Listen to this transition**](https://mixless.alkinum.com/#demo) from *Slipstream* to *In Reverse*. Solo the drums, bass or vocals to hear how the two tracks fit together.

## Install

Both installers run on **macOS 12 or later** on Apple Silicon and Intel. Open the DMG and drag **mixless** into **Applications**.

| Installer | When to choose it |
| --- | --- |
| [**Standard**](https://mixless.alkinum.com/download) | Smaller download. The app fetches verified models on first use. |
| [**With models**](https://mixless.alkinum.com/download?variant=bundled) | Prepare stems and notes on Apple Silicon without an internet connection. |

Intel Macs can play previously separated tracks. New stem and note analysis requires Apple Silicon and runs locally. Both installers use the same library. Updates preserve your installer choice.

Downloads prefer the latest stable release. If none exists yet, they use the latest beta. Published installers are Developer ID signed and Apple notarized. Use **mixless → Check for Updates…** for your current channel.

[Release notes](https://github.com/backrunner/mixless/releases) &nbsp; [Other downloads](https://mixless.alkinum.com/#downloads) &nbsp; [SHA-256 checksums](https://mixless.alkinum.com/download?asset=checksum)

## Play your first set

1. Click **+** beside **LIBRARY** and choose files or a folder. Each folder gets its own playlist.
2. Press **Cmd+,** and open **Audio I/O**. Choose a master output, then click **Apply**.
3. Select a playlist. With **AUTO** off, choose **Best order** to preview a sequence without changing the saved playlist.
4. Press **AUTO** to start, or drag a track onto a deck and press Play.

[![Night Shift in the library with saved cues, planned IN and OUT points, and deck assignments](apps/site/static/images/guide/library.webp)](https://mixless.alkinum.com/docs/library/)

The **A** and **B** markers show which tracks are loaded. Numbered flags mark saved hot cues. Assign **IN** and **OUT** to set the boundaries for a transition.

### Follow a handoff

[![AutoMix controls showing a phrase blend from deck B to deck A with Best order selected](apps/site/static/images/guide/order.webp)](https://mixless.alkinum.com/docs/automix/)

Here **B → A** means deck A is coming in. AutoMix considers phrases, tempo, key, energy and vocals when choosing a transition. Preview unfamiliar pairs before playing live. Adjusting an EQ, filter or fader takes over that control. **Resume Auto** hands it back.

### Mix by hand

[![Deck A with its platter, stem knobs, saved hot cues and loop controls](apps/site/static/images/guide/deck.webp)](https://mixless.alkinum.com/docs/decks/)

- [**Decks and effects**](https://mixless.alkinum.com/docs/decks/) — Sync beats, lock the key, loop a phrase or scratch. Each deck has eight hot cues and four slots for 70 effects.
- [**Stems**](https://mixless.alkinum.com/docs/storage/) — Adjust vocals, drums, bass and other instruments independently. Separation runs on your Mac without Python or a cloud service.
- [**Audio and monitoring**](https://mixless.alkinum.com/docs/audio/) — Route the master and headphone channels, cue a deck and set gain and limiting.
- [**Controllers**](https://mixless.alkinum.com/docs/midi/) — Learn MIDI controls or inspect a MIDI/HID preset. The 12 included Pioneer DJ, Hercules and Numark profiles are based on manufacturer protocols. Physical hardware validation is pending.
- [**Keyboard shortcuts**](https://mixless.alkinum.com/docs/shortcuts/) — Press **Tab** to switch decks, **Space** to play or pause, and **?** for the full list.

[Library imports](https://mixless.alkinum.com/docs/library/) can also bring in Spotify playlist metadata. Playback requires local audio or separately configured acquisition tools. See [Privacy](PRIVACY.md).

<details>
<summary><strong>What changed in 0.2.0</strong></summary>

- Preview Best order with AUTO off. Follow energy changes through the set, see active effects and use Resume Auto after taking over a control.
- AutoMix aligns time-stretched playback, balances gain and tone, and can use drum pickups or loop-outs to resolve a difficult handoff.
- Apple Silicon accelerates four-stem separation with MLX and Accelerate. Model downloads can resume in **Preferences → Storage**.
- Reanalysis keeps manual cue points and key tags.

[Read the 0.2.0 release notes](https://github.com/backrunner/mixless/releases/tag/v0.2.0)

</details>

### Six-stem mixer in development

Four stems remain the default. Choose **Preferences → General → Library → Stem mixer → 6 stems** to switch both audio and AutoMix analysis after playback stops. Each deck has its own FX/STEMS switch, six mix knobs and three bands of EQ per stem. Piano and keyboards share **KEYS**. **SFX** has a separate control. [View the mixer](assets/screenshots/stem-rack.png).

Six stems require Apple Silicon, Metal and macOS 14 or later. The app checks available resources before downloading [Meta DeFormer](https://huggingface.co/facebook/DeFormer). It defaults to DeFormer-S, offers optional DeFormer-M on larger systems (plus an opt-in INT8 fast separation mode on Metal 4) and uses four stems if neither fits. The DeFormer weights are for **noncommercial use** under [CC BY-NC 4.0](https://creativecommons.org/licenses/by-nc/4.0/). Prepare tracks ahead of a set. Initial separation can take several times the playing time. See [controls](apps/site/content/docs/decks.md), [storage](apps/site/content/docs/storage.md) and [verification](crates/mixless-stems/DEFORMER.md).

## Develop

mixless uses Rust, a native audio engine and a GPU-rendered [GPUI](https://github.com/zed-industries/gpui) interface. Install current stable Rust, full Xcode with the Metal compiler and CMake.

```bash
./dev.sh --check       # Check prerequisites
./dev.sh               # Build and launch
./dev.sh --build       # Build without launching

cargo test --locked --workspace --exclude mixless-desktop
cargo test --locked -p mixless-desktop
```

The first build may take longer. The script selects an Xcode installation with Metal support, respects `DEVELOPER_DIR`, and uses your normal local app library. Rerun it after code changes. Version, revision and build time appear in **mixless → About mixless**.

| Path | Contents |
| --- | --- |
| `apps/desktop` | Native GPUI application |
| `apps/site` | Official website and bilingual guide, built with svedocs |
| `crates/mixless-engine`, `mixless-protocol` | Real-time audio, commands and snapshots |
| `crates/mixless-library` | Library and playlists |
| `crates/mixless-analyze`, `mixless-stems`, `mixless-mixplan` | Analysis, local inference and transition planning |
| `crates/mixless-midi` | Controller mapping |
| `crates/mixless-spotify`, `mixless-acquire*` | Playlist metadata and optional audio acquisition |
| `crates/mixless-tools` | Packaging and release helpers |

### Website

The [official website](https://mixless.alkinum.com/) uses **svedocs 0.5.0**, with a custom landing page, local search, and complete English/Chinese content. Cloudflare Workers serves the static pages and resolves the latest release for direct downloads. Requires Node.js 22.17+ and pnpm.

```bash
pnpm -C apps/site install --frozen-lockfile
pnpm -C apps/site dev

pnpm -C apps/site check
pnpm -C apps/site check:content
pnpm -C apps/site test:releases
pnpm -C apps/site build
pnpm -C apps/site exec playwright install chromium
pnpm -C apps/site test:e2e
```

See [apps/site/README.md](apps/site/README.md) for content, asset and hosting instructions.

The [mixless brand skill](.agents/skills/mixless-brand/SKILL.md) defines naming, typography, icon shape, motion and screenshot requirements. `pnpm -C apps/site assets` regenerates website images and the rounded README assets from the shared icon master and original native captures.

## Contribute & license

Read [CONTRIBUTING.md](CONTRIBUTING.md) for contribution checks and [RELEASING.md](RELEASING.md) for signed macOS releases. Engineering references remain in [`.agents/`](.agents/README.md).

mixless is licensed under [MPL 2.0](LICENSE). See [NOTICE](NOTICE), [third-party notices](THIRD_PARTY_NOTICES.md), [privacy](PRIVACY.md), and [security reporting](SECURITY.md).
