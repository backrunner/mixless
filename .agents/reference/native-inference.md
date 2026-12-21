# Rust 原生分轨、音符与 AutoMix

2026-09-13 接入。代码入口：`crates/mixless-stems`、`crates/mixless-analyze/src/stems.rs`、`apps/desktop/src/analysis/deep.rs`。运行链路、预处理、推理编排、音符解码、缓存和打包均由 Rust 实现；不调用 Python/PyTorch/FFmpeg 子进程。

## 四轨和六轨

**Preferences → General → Library → Stem mixer** 默认保留四轨。旧设置、四轨 BS-RoFormer、四轨旋钮、分轨证据 v2 和 AutoMix 顺序版本 49 延续原有行为。选择六轨后，FX 区域的每侧都能独立切换 FX 和 STEMS。切换页面只改变可见控件。更换轨数会等两侧播放和 AutoMix 停止，保留原曲和播放位置，从对应缓存恢复分析。两侧的分轨 MIX 恢复全开，EQ 回到中性，静音解除。

- 四轨继续使用 `models/` 和原分轨目录。六轨只从各自的 `six/` 子目录读写，缓存键含模型身份。基础分析、自动提示点和提示点删除记录按布局分开。用户的手动提示点可以跨布局使用。六轨分析保存在 `track_analysis_six`，自动提示点保存在 `cues_six`，版本保存在 `cue_versions_six`。便携包仅导出所选布局。
- 六轨使用 Apple 芯片、macOS 14 及以上和可用的 Metal 运行时。选择时按四分钟估算，在实际下载和分轨前按曲长和当前可用内存复查。M 需要至少 10 个逻辑核、16 GiB 总内存和正常内存压力。S 需要至少 6 个逻辑核、8 GiB 总内存且压力未达到严重等级。M 和 S 分别预留 6 GiB 和 4.5 GiB，另计系统空间和整曲 PCM。以 16 GiB 内存、四分钟音频为例，M 需约 9.13 GiB 可用内存，S 需约 7.63 GiB。条件不足会从 M 退到 S，再退到四轨。已有的四轨缓存可直接使用。新分轨仍按四轨原有规则等待可用内存。下载、哈希和普通磁盘错误保留重试入口。
- 六轨分离时在每个推理窗口开始时记录进程物理内存，在分批计算之间复查。相对窗口起点，M 增长超过 3.5 GiB、S 超过 2.5 GiB 时先等待 Metal 完成已提交的工作并清理 MLX 空闲缓存。内存回落可在原窗口继续，持续过高则降级。另行监测系统内存压力。以上是调度保护，实际峰值仍可能超过估算。
- 回放按原采样率估算。M 和 S 每个 Deck 都需要五路立体声浮点缓冲，上限为物理内存的 1/12，最低 512 MiB，最高 1024 MiB。六轨超限且原四轨能播放时，在下载前请求回退。两者都装不下时，该曲保持原曲回放，其他歌曲继续使用当前模式。
- [Meta DeFormer](https://huggingface.co/facebook/DeFormer) 的权重采用 [CC BY-NC 4.0](https://creativecommons.org/licenses/by-nc/4.0/)。六轨只按需下载选中的权重。安装包中的四轨资产清单保持原样。开发用的 CPU 参考后端可显式开启。
- 六轨缓存播放时逐文件核对校验值。发现内容损坏，即使大小和时间长度仍然正确，也标记该缓存供后续复核。重新分析和导入可重建受损的副本，已恢复的文件仍可使用。
- 每个 44.1 kHz 立体声窗口长 4 秒，步长 2 秒，最后一窗覆盖曲尾。联合注意力保留 12 个声源，最后只解码鼓、贝斯、人声、钢琴、键盘、音效。钢琴与键盘相加。Other 以原曲减去其余五路得到。六路 MIX 全开且 EQ 中性时走原曲。每路独立的低、中、高 EQ 只在有调整时工作。MLX 按六行分批处理联合注意力，缓存上限为 512 MiB。桌面端使用半精度分轨。仅在 `benchmark-six` 中可设 `MIXLESS_BENCH_MLX_F32=1`，通过全精度 MLX 区分参考实现的误差和半精度误差。
- `mixless-stems/src/six` 按 50 ms 保存六路能量和三个频段的带符号交叉项。六轨 Planner 共享节拍、乐句和调性候选搜索，使用独立的分轨编排、验证、六路包络和顺序版本。它只在候选收敛后修正低音交接、与鼓同步的音效和有冲突的键盘。手动 EQ 不进入搜索空间。不同布局的证据不可混用。六轨模式下自动接歌会等待已请求的分轨分析，失败后仍可使用基础分析。手动上碟无需等待。

桌面端和独立推理工具在进程入口设置 `ORT_DISABLE_TELEMETRY=1`，应用包和 Cargo 测试也会在启动时设置。直接运行测试二进制或自行嵌入库时，应由调用方在启动前设置此变量。仅使用 ORT 的会话 API 无法阻止 1.29.0 在初始化时创建上传线程。

以下章节描述冻结的四轨路径。

## 默认行为

桌面设置的 **Stem & note analysis** 默认打开。选择列表和导入后的准备流程先提供基础 BPM/key/结构与波形，再将分轨送入独立的后台队列；基础分析和分轨并发数由机器的可用 CPU 并行度自动分配。手动上碟可以直接播放原曲。AutoMix 启动会等待已排队的分轨任务完成。新证据完成后刷新后续规划与列表预览，已经运行的过渡保持原计划。

列表在波形旁显示模型下载、分轨、音符分析进度。失败时保留基础分析和可播放状态，显示基础分析提示；右键 **Reanalyze** 可重试。关闭设置或退出应用会在块边界取消任务。文件内容发生变化或用户重新分析后，旧任务不能发布过时结果。

标准版在第一次使用时（或在 **Preferences → Storage** 手动触发）通过 `mixless-net`（遵循环境变量与 macOS 系统代理/PAC/SOCKS5，逐跳解析重定向）下载模型到应用数据目录的 `models/`，支持 HTTP Range 断点续传、瞬断重试与镜像回退（`hf-mirror.com`、`cdn.jsdelivr.net`），并可通过 `MIXLESS_MODEL_BASE_URL` 指定自定义镜像。模型下载在申请分轨内存与 CPU 配额前完成，不阻塞基础分析。内置模型版通过 `mixless-tools bundle --models DIR` 将相同的校验后权重装入 `Contents/Resources/models/`，运行时只读加载，不在 App 内写锁或产生第二份下载缓存。清理下载缓存不删除内置权重。`MIXLESS_MODEL_DIR` 显式覆盖仍优先，方便隔离验证。只发送公开模型下载请求，不上传音频。权重以固定版本 URL 和 SHA-256 校验，未完成/损坏的下载不能交给推理引擎。发行版既支持同时发布标准版与内置模型版，也支持通过 `bundle_models=false` / `MIXLESS_BUNDLE_MODELS=false` 仅发布不携带模型的标准版；DMG 校验同时覆盖推理运行时校验（`verify-inference-runtime`）、标准版模型获取执行（`--check-model-download`）与内置模型离线执行（`--check-bundled-models`）。

## 模型与音频

- 分轨：[BS-RoFormer 4stem ONNX](https://huggingface.co/silverdaw/bs-roformer-rhythm-onnx)，固定提交 `9fa8c3acdbd488b97309e4b78c9c605389cec777` 的单模型 FP16 权重图，float32 推理。源权重为 MSST v1.0.12 的 `model_bs_roformer_ep_17_sdr_9.6568`，四个输出均来自同一次推理，顺序为 drums/bass/other/vocals。Rust 在 44.1 kHz 双声道音频上执行 2048 点周期 Hann STFT，hop=441、center=true、reflect padding；图输入 `spec_real` 与 `spec_imag` 均为 `[1,2,1025,801]`，对应 8 秒分块；输出 `out_spec_real` 与 `out_spec_imag` 均为 `[1,4,2,1025,801]`。Rust iSTFT 使用窗口平方计数归一化，并做 50% 重叠、线性端点淡化与边界反射；按原长度裁剪。输出保留独立 bass；bass+other 合并为 instruments 供现有证据与音符接口使用。
- 音符：[Spotify Basic Pitch v0.4.0](https://github.com/spotify/basic-pitch/tree/v0.4.0)，固定 ONNX 模型，对 vocals 和 instruments 分别推理。输入经抗混叠重采样为 22.05 kHz 单声道；带重叠的模型窗口按真实样本位置解包，输出源时间下的音高、起止时间和置信度。事件解码为原生 Rust 实现，不声称与 Python 后处理逐事件相同。
- 推理：[ort 2.0.0-rc.13](https://docs.rs/ort/2.0.0-rc.13/ort/) 驱动 ONNX Runtime 1.29（支持时）或内置的 1.28。启动后统一检测可用 CPU 并行度，预留两个逻辑核的预算给播放和界面（后台预算至少为 1）；基础分析最多 8 路，分轨最多 2 路，每路模型默认 1–4 个推理线程。两类任务还共享进程级 CPU 配额，低核机器会交替执行；等待配额的分轨任务可取消。10 核机器默认是 4 路基础分析、2 路分轨、每路 2 个模型线程。此策略按机器核数分配，不是实时 CPU 占用率反馈调参。`MIXLESS_ORT_THREADS` 仍可手动覆盖模型线程数（1–16，可能超出自动预算），macOS 分轨工作线程设为 utility QoS。模型关闭等待忙轮询，避免空闲会话占用 CPU。macOS 构建保留静态运行库作为兜底，并在应用内附带新版 ORT/MLX；不依赖 Python 或系统动态库搜索路径。Rust 最低版本调整为 1.88。

### Apple Silicon MLX → CPU

macOS arm64 默认按 **MLX → CPU** 选择后端，每个模型独立处理。macOS 14+ 从 `Contents/Frameworks/` 延迟加载 ORT 1.29 与 MLX EP 0.29.6，Metal 内核放在 `Contents/Resources/inference-runtime/mlx.metallib` 并在注册插件前通过 mlx-c 设置路径；旧系统、库缺失或加载失败时使用内置 ORT 1.28 的 CPU。整个进程在创建第一个 ORT tensor/session 前固定 API，不在已有值之间切换运行时。

BS-RoFormer 和 Basic Pitch 优先运行原始 ONNX；MLX 支持的算子在 MLX 执行，未支持部分委派给 ORT CPU。每个模型 session 由固定 utility QoS 后台线程创建、运行、恢复和释放；输入 tensor 的所有权通过有界通道转移，后端重试保留实部与虚部两份输入，不复制整轨 PCM。

默认后端选择为 MLX → CPU。BS-RoFormer 的 CoreML 原生编译尝试占用超过 10 GiB，并以进程 SIGKILL 结束；因此默认降级不经过 CoreML，显式 `coreml` 请求也对该固定图快速降级到 CPU。Basic Pitch 固定图同样不支持 CoreML。MLX 加载/执行失败、输出缺失、形状异常或非有限值时，以相同输入重试 CPU；CPU 失败才报告分析错误。取消在等待和块边界传播，不触发降级；已进入的原生调用完成后才返回。Intel macOS 仍只播放已有缓存。

当前 BS-RoFormer 原生路径不产生 CoreML 编译缓存。旧 `stem-cache/.coreml/` 只属于历史后端，显式全部分轨缓存清理仍会移除它；不会写入 App 或 DMG。只读内置模型验证实际执行 BS-RoFormer 的两路频谱输入及 Basic Pitch 的合成输入；MLX/Metal 可能使用系统自身的缓存。

诊断可设 `MIXLESS_STEMS_BACKEND=auto|mlx|coreml|cpu`（默认 `auto`；`auto`/`mlx` 使用 MLX → CPU，`coreml` 对当前固定模型降级到 CPU，`cpu` 仅 CPU）。调用 `Inference::backends()` 并检查 ORT profile 才能确认实际使用的后端。`MIXLESS_ORT_PROFILE_DIR=DIR` 输出各会话的算子执行 profile；MLX/CoreML EP 归属并不能单独证明 CoreML 内部每个算子实际运行在 GPU。首次编译与重复推理须分开计时。

运行时原生文件由 `mixless-tools prepare-inference-runtime DIR` 在开发/打包阶段下载并双重验证 archive/file SHA-256；已安装的应用不下载可执行代码。`./dev.sh` 自动准备，CI 将同一文件装入标准版及内置模型版，并先签署 dylib 再签署 app。使用裸 Cargo 前可运行：

```sh
rtk proxy cargo run --locked -p mixless-tools -- prepare-inference-runtime target/inference-runtime
```

Cargo 程序从 target 祖先目录查找 `inference-runtime/VERSION`；打包 app 仅查自身 Frameworks。`MIXLESS_INFERENCE_RUNTIME_DIR=DIR` 为显式诊断覆盖，指向包含 dylib 的版本目录；指向空目录可验证静态运行时回退。

```sh
MIXLESS_STEMS_BACKEND=cpu MIXLESS_ORT_THREADS=4 cargo run --release --locked -p mixless-stems --example benchmark -- song.wav target/models target/bench-cpu 60 30 3
MIXLESS_STEMS_BACKEND=mlx MIXLESS_ORT_THREADS=4 MIXLESS_ORT_PROFILE_DIR=target/bench-mlx/profiles cargo run --release --locked -p mixless-stems --example benchmark -- song.wav target/models target/bench-mlx 60 30 3
MIXLESS_TEST_BUNDLED_MODELS="$PWD/target/models" cargo test --locked -p mixless-stems native_bs_roformer_provider_recovery_preserves_both_spectral_inputs -- --ignored --nocapture --test-threads=1
```

基准绕过已分轨音频缓存，记录加载、分轨、音符识别耗时和实际后端，保存四轨及合并 instruments 的 WAV 与音符 JSON，供逐样本比较。设置 `MIXLESS_BENCH_REFERENCE_DIR=CPU_OUTPUT_DIR` 可在每次推理后检查全部采样与 CPU 参考的最大误差，超过 `1e-3` 即失败。当前验证见 [BS-RoFormer 接入](../history/2026-10-19-bs-roformer.md)；历史性能与输出检查见 [CoreML 验证](../history/2026-09-22-coreml.md) 和 [MLX 接入](../history/2026-09-22-mlx-integration.md)。

分块采用 50% 重叠及权重归一化，首尾采样保持覆盖。四轨按相同源时间对齐，保存未单独归一化/裁剪的 float WAV。stem 之和不保证精确重构原曲，记录残差供评估；残差不是分轨音质评分。[实时声部路径](stem-playback.md) 将残差归入 Other，保持全开时与原曲一致。

## 缓存与资源

`stem-cache/<hash>/` 的键由原曲音频流和解码配置的内容 hash、完整模型组合 hash 和证据版本构成；四路 PCM 完整写入后再发布 JSON manifest。路径、文件名与容器标签不参与音频身份；完整文件 BLAKE3 仍用于源文件和曲库包校验。跨进程锁防止重复写入，损坏/不完整缓存不能标记为 Ready。缓存只通过显式清理或维护操作删除；写入前检查并保留 512 MiB 磁盘余量。当前单曲深度分析上限 20 分钟。

SQLite 的 `TrackAnalysis.stems` 保存完整的轻量证据，`ANALYSIS_VERSION=23`。已有旧分析在正常准备时刷新；重启复用 SQLite，不重新推理。分轨任务按 CPU 预算并行处理不同曲目，同一内容通过跨进程锁合并；清理缓存仍需要独占锁。已上碟与即将播放的曲目提升到队首（`deep::promote`），队列空闲约 30 秒后释放模型会话。分析使用内存和 CPU，首次整轨推理不是实时操作。

开发/隔离验收可指定 `MIXLESS_MODEL_DIR`；`MIXLESS_MODELS_OFFLINE=1` 禁止模型下载；应用数据仍可用 `MIXLESS_DATA_DIR` 隔离。这些环境变量不是用户必需的安装步骤。

## AutoMix 实际使用的证据

- 分离的人声 RMS、频段和活动区间补充逐 bar 的人声概率，并定位更短的人声空隙。
- 高置信音符跨越切点时保护正在发声的音符；有明确编曲变化且一个新音符恰好开始时，可在开始处交接。没有检测到音符时仍保留混合频谱检查。
- 对整个重叠窗口比较实际移调后的音符 Chroma 进行，持续不相容会降低普通叠混评分。
- 分离鼓的低频变化和声部频段用于低频冲突、EQ/filter 与人声渐退决策；不把音符模型当成新的拍网格。

分析和规划已接入默认 AutoMix，2026-09-14 继续接入了[三声部增益和实时混合](stem-playback.md)。分轨泄漏、复音乐器错音和调性歧义仍需标注集/试听评估；不会把模型估计称为真实乐谱。

## 验证与原生工具

```sh
cargo run --locked -p mixless-stems -- song.wav target/models target/stems
cargo run --locked -p mixless-analyze --example deep-audit -- analyses.json paths.json target/models target/stems enhanced.json
cargo run --locked -p mixless-analyze --example render-audit -- enhanced.json paths.json target/renders
MIXLESS_MODEL_DIR=target/models MIXLESS_STEM_TEST_AUDIO=sample.wav cargo test --locked -p mixless-desktop native_models_reach_default_preparation_sql_cache_and_planner -- --ignored --nocapture --test-threads=1
./dev.sh --build
cargo run --locked -p mixless-tools -- bundle
```

结果与试听文件见 [本轮验证记录](../history/2026-09-13-native-models.md)。原 Python 分析原型、依赖清单和 Python 打包脚本已删除；旧的 MLX 原型测量只保留在历史记录中。

2026-10-19 的候选模型、同测试集上游指标与接入边界见 [模型比较](stem-model-comparison.md)。
