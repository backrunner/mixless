---
title: "存储与离线使用"
description: "了解本地资料库、模型和可重新生成的缓存。"
order: 8
image: /images/social.png
imageAlt: "mixless 双唱盘工作台"
imageWidth: 1200
imageHeight: 630
imageType: image/png
---

## 保存在本地的数据

资料库数据库保存曲目元数据、分析结果、Cue 点和歌单顺序，偏好设置与 MIDI 映射保存在旁边。音频、封面、分轨与模型文件保留在磁盘上。

mixless 不上传音频进行推理。标准版在首次使用时下载经过校验的 BS-RoFormer 4stem 和 Basic Pitch ONNX 模型。<a href="https://mixless.alkinum.com/download?variant=bundled" data-sveltekit-reload>内置模型版</a>携带相同模型，直接从应用中读取，无须下载，也不产生第二份模型缓存。分轨与音符推理在 Apple Silicon 上本地运行，不需要 Python 或云模型 API；Intel Mac 暂不支持这项推理。

## 开发版的六轨模型

默认的 **4 stems** 使用 BS-RoFormer。在 **Preferences → General → Library → Stem mixer** 中选择 **6 stems** 后，应用会使用 [Meta DeFormer](https://huggingface.co/facebook/DeFormer)。模型权重采用 [CC BY-NC 4.0](https://creativecommons.org/licenses/by-nc/4.0/deed.zh-hans) 许可，**仅限非商业用途**。两种安装包都需要单独下载选中的 DeFormer 模型，应用在加载前校验文件。

<figure>
  <a href="/images/stem-mixer.webp" data-sveltekit-reload><img src="/images/stem-mixer.webp" width="1808" height="192" alt="Stem mixer 已选中 6 stems，新分轨使用 DeFormer-M" loading="lazy" decoding="async"></a>
  <figcaption>这里显示的是新分轨使用的模型。已处理的歌曲仍沿用原有分轨。</figcaption>
</figure>

六轨需要配备 Apple 芯片、支持 Metal 且运行 macOS 14 或更新版本的 Mac。下载模型前，mixless 会检查当前可用内存是否足够处理这首歌。

- 六轨默认使用 DeFormer-S（184 MB），需要至少 6 个逻辑核心和 8 GiB 内存。可在 **Preferences → General → Library** 中手动切换至 DeFormer-M（610 MB，需要至少 10 个逻辑核心和 16 GiB 内存）；分轨时内存紧张，mixless 可以改用 S 重新分析这首歌。同时提供可选的 **Fast separation** 开关，在支持的 Apple Silicon 上启用 INT8 加速以换取更快速度（分离精度略有降低）。
- 两个模型都无法运行时，mixless 会等两侧 Deck 和 AutoMix 停止后切回四轨。长时间、高采样率的录音可能超出两套混音器的回放上限，此时该曲直接播放立体声原曲，其他歌曲的混音模式保持不变。
- 释放内存后可以再次点 **6 stems** 重试。下载失败时，可在 **Preferences → Storage** 中重新下载。
- 离线使用前请先准备好模型和歌曲。内置模型版包含四轨模型和 Basic Pitch，DeFormer 需要另外下载。

建议在演出前准备好六轨歌单。首次分轨的耗时可能是歌曲时长的数倍。AutoMix 会等待已请求的分析完成。期间仍可手动上碟，播放立体声原曲。

Storage 显示当前模式的分轨音频、模型和分析。清理其中一套时会保留另一套的分轨和接歌数据。两边各自保存自动 Cue，歌曲原文件、手动 Cue、封面和波形共用。六轨模式只保存五路独立音频，回放时从原曲减去这五路得到余下的伴奏。

## 分轨存储格式

在 **Preferences → General → Library → Stem storage** 中，选择新生成分轨的存储方式：

<figure>
  <a href="/images/guide/compression.webp" data-sveltekit-reload><img src="/images/guide/compression.webp" width="750" height="260" alt="Stem storage 的三种存储选项，当前为不压缩" loading="lazy" decoding="async"></a>
  <figcaption>格式只影响新生成的分轨，已缓存的分轨保留原格式。</figcaption>
</figure>

| 选项 | 格式 | 精度 |
| --- | --- | --- |
| QuaAudio（默认） | 24 位无损固实归档（`stems.qaab`） | 将单曲全部分轨打包为单个无损 24 位固实文件并支持并行解码。原始 32 位浮点转为 24 位 PCM 时会产生极小的舍入误差。 |
| FLAC | 24 位 FLAC，压缩级别 8 | 按分轨保存为独立的 24 位无损 FLAC 文件，舍入精度与 QuaAudio 一致。 |
| WAV | 32 位浮点 WAV | 按分轨保存为未压缩的浮点文件，逐比特保留分离模型输出。 |
| MP3 | 320 kbps MP3 | 文件更小，音频有损。 |

四种格式都保留 44.1 kHz 双声道。超过满刻度的峰值在压缩前缩放，加载时恢复，避免削波。MP3 解码时会移除编码延迟和尾部填充，让分轨保留相同的样本位置和长度。

分轨在进入播放引擎前，先解码为对齐的浮点音频。Cue、循环、变速、变调和 FX 共用这条音频处理路径。所有分轨增益为原始值时，播放直接使用原曲。有损 MP3 分轨在单独播放或相减消音时可能留下可听伪影；默认使用 QuaAudio 以在无损前提下显著降低磁盘占用并保持快速并行加载。音符与音乐结构分析在压缩之前使用原始分离浮点数据。

修改选项保留已有缓存，不打断播放。如需按新格式重新生成，可在 **Preferences → Storage** 清理相应分轨缓存后重新分析。资料库包保留各缓存的格式；接收端需使用支持压缩分轨的 mixless 版本。Intel Mac 可以播放导入的四轨缓存。

## 清理派生数据

打开 **Preferences → Storage**，查看分轨、分析、波形、封面、模型缓存，以及数据库和下载音频的占用。可以按类别清理缓存，或在支持的清理项中限定到一个歌单。

<figure>
  <a href="/images/guide/models.webp" data-sveltekit-reload><img src="/images/guide/models.webp" width="1560" height="722" alt="缓存列表及 Analysis models 右侧的 Download 按钮" loading="lazy" decoding="async"></a>
  <figcaption>使用标准版时，断网前可点击 Analysis models 右侧的 Download 下载模型。</figcaption>
</figure>

缓存不会自动淘汰。清理派生缓存会保留源音频、歌单和手动 Cue。清理分析会移除当前模式的自动 Cue，之后可能需要重新分析或下载模型。模型缓存只统计已下载的副本。清理缓存会保留应用内置的模型。

## 为离线使用做准备

如需在新 Mac 上离线使用四轨分析，将内置模型安装包和本地音频文件传入即可。在 Apple Silicon 上，可以离线安装、导入歌曲并进行新的分轨分析，无须先下载模型。标准版则可在断网前通过 **Preferences → Storage** 手动下载模型（或先完成一次分轨分析）。两种版本共用资料库，自动更新会保持已安装的版本类型。本地播放和已准备的分析不依赖云服务。Spotify 元数据、缺失封面、可选音频获取和更新检查需要各自的网络服务。

## 用旧版打开数据

mixless 会在启动播放和后台分析前检查应用、资料库、分析、波形、Best 排序与模型版本。发现新版或不兼容数据时，会先建议使用最新版，并在替换前要求确认。选择 **Quit**、按回车或 Escape 都会退出并保留现有数据。

选择 **Continue and replace data** 后，数据库与受影响的文件会先备份到应用数据目录下的 `downgrade-backups`，再由当前版本重新生成不兼容的结果。源音频、歌单和手动 Cue 会保留；旧版无法读取的偏好项会重置，兼容选项继续保留。如果无法在保留已知用户记录的前提下转换资料库，应用会停止启动并保留原库。恢复备份前请关闭所有 mixless 实例。

这套检查从包含该保护的版本开始生效；已经发布的旧版应用和安装包仍按原有逻辑运行。

## 删除应用数据

卸载 mixless 不会自动删除应用支持目录。移除该目录前，请备份需要保留的资料库和下载音频。Storage 设置提供查看本地数据位置的入口。

完整网络行为见[隐私说明](/privacy)。

## 下载命名与音频标签

在偏好设置中，为新下载选择 **Artist - Title（艺人 - 曲名）**、**Title（曲名）** 或 **Recording ID（录音 ID）**。可读文件名会附带录音 ID，以区分同名版本。已有文件保持原名。

mixless 会将已知的曲名、艺人、专辑、ISRC、BPM 和调性写入支持的音频文件。回写会保留其他标签，并在替换文件前验证音频流没有改变。只读或不支持的文件仍在曲库中保留这些元数据。

stems 缓存使用音频流和解码配置的内容 hash，并包含模型身份。改名、移动文件或编辑标签可以复用 stems；音频或模型变化时重新生成。源文件与曲库包仍使用完整文件 hash 校验。

BS-RoFormer 4stem 使用一个模型同时生成鼓、贝斯、其他乐器和人声四轨。音频分块、频谱转换与缓存由 Rust 在后台处理，推理默认使用 MLX，失败时降级到 CPU。全开时直接播放原曲；声部调整使用同一播放时钟，分离残差归入 Other。
