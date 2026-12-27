---
title: "唱盘、Cue 与效果器"
description: "使用双唱盘、控制分轨，掌握节拍网格。"
order: 4
image: /images/social.png
imageAlt: "mixless 双唱盘工作台"
imageWidth: 1200
imageHeight: 630
imageType: image/png
---

## 播放与同步

高亮的唱盘接收当前唱盘快捷键。**Tab** 切换 A/B，**Space** 播放或暂停选中唱盘。

<figure>
  <a href="/images/guide/deck.webp" data-sveltekit-reload><img src="/images/guide/deck.webp" width="1120" height="680" alt="A 盘的速度推子、转盘和 Hot Cue 按键" loading="lazy" decoding="async"></a>
  <figcaption>琥珀色边框表示当前选中了 A 盘。亮起的 1、2 号按键已保存 Cue 点。</figcaption>
</figure>

**SYNC** 让跟随唱盘对齐参考唱盘。界面区分 **MASTER**、正在捕获的 **SYNC …**、已锁定的 **SYNC**，以及 **GRID … / NO GRID**。分析期间也可以请求同步；两个网格准备好后会自动启用，再按一次取消。

手动拖动播放位置、反向播放或改变跟随唱盘的曲速会接管时间控制。载入另一首曲目会取消待执行的同步请求。

点击唱盘时间可在剩余时间和已播放时间之间切换。A/B 唱盘分别记忆选择，对应波形的时间显示同步切换

**KEY** 独立调整音高，不改变曲速。调性标记显示变调后的实际音调；关闭 **KEY LOCK** 时，也会计入曲速带来的音高变化。非整半音的偏移以音分显示

## Cue 点

每首曲目有八个持久保存的 Hot Cue。按空白 pad 保存当前位置，按已有 pad 会在按下时立即跳转，而不改变播放状态。右键删除；**G** 填入下一个空白位置，不会替换已有 Cue。

用 **Shift + Cue** 指定 AUTO、IN 或 OUT 角色，详见 [AutoMix](/docs/automix)。保存的 Cue 随曲目保留。

播放区的 **CUE** 是独立的临时点：第一次按下保存，之后按下立即返回，长按 400 毫秒清除。滚动波形中的 **T** 标记它的位置；换歌后清除。

## 循环与黑胶控制

**L** 开关循环，**[** 和 **]** 分别将长度减半或加倍，范围为 1/16 到 64 拍。拖动碟盘可执行 jog 操作。在 **General → Deck playback → Jog sensitivity** 中调节灵敏度，范围为 0.25× 到 4×，1× 时每转移动 1.8 秒。此设置作用于鼠标手势，MIDI jog 使用各自映射中的校准设置

点击或拖动外圈进度条可定位整首曲目，十二点方向为起点，顺时针前进。拖过开头或结尾会停在边界。定位保留当前播放或暂停状态，并接管 AutoMix 和同步控制

短按 Play 在松开时停止。长按 400 毫秒开始持续的黑胶减速，速度与音高一起下降，即使已打开 Key Lock 也是如此。松开后停止；到达曲尾时自然停止。再次按 Play 会按保存的曲速与调性设置继续。

## 波形

频谱颜色区分低频（红）、中低频（黄）、中高频（绿）和高频（蓝）。编号旗标表示 Hot Cue。资料库提供整首波形，唱盘显示更细致的播放视图。

拖动或滚动走带波形可前后移动播放位置。两种布局均支持鼠标滚轮，顶部布局也支持触控板横向滚动。滚轮沿用拖动的时间比例和内容移动方向

搓盘、走带拖拽、滚轮和进度环拖拽都会随移动发声。暂停时声音仅进入监听输出，不受通道推子影响，也不会改变 PFL 选择；播放时沿正常 Master 路由输出。松手保留原来的播放或暂停状态，滚轮停止后自动结束试听。暂停试听需要配置监听输出

MIDI 线框图的外圈对应 **Track position**，唱盘标题中的时间对应 **Elapsed / remaining time**，**Jog rotation** 仍是独立控件

在 General 设置中选择波形布局与显示方式。封面位于唱盘中心，缺少封面时使用默认唱盘图案。

## 分轨控制

默认的四轨混音器有两排旋钮，分别控制 **VOCAL**、**DRUMS**、**BASS** 和 **OTHER**。四轨共用同一个播放位置，旋钮全开时直接播放原曲。分轨在本地进行，播放期间也能继续。

<figure class="compact">
  <a href="/images/guide/stems.webp" data-sveltekit-reload><img src="/images/guide/stems.webp" width="188" height="188" alt="人声、鼓、贝斯和其他乐器的四个旋钮" loading="lazy" decoding="async"></a>
  <figcaption>图中仅保留了鼓声。</figcaption>
</figure>

没有分轨或仍在准备时，四个旋钮保持可见但置灰，调节、点击静音和 MIDI 输入均不生效。分轨可用于播放后自动启用；缓存缺少独立贝斯轨时，**BASS** 保持禁用。仍可在偏好设置中提前学习 MIDI 映射。

### 开发版的六轨混音器

前往 **Preferences → General → Library → Stem mixer**，选择 **6 stems**。两台 Deck 和 AutoMix 都停止后才会切换，已经载入的曲目保留当前位置。选回 **4 stems** 就能继续用原来的四个旋钮和四轨接歌方案。

<figure>
  <a href="/images/stem-rack.webp" data-sveltekit-reload><img src="/images/stem-rack-detail.webp" width="1420" height="136" alt="Deck A 的六个分轨混音旋钮和键盘轨三段 EQ" loading="lazy" decoding="async"></a>
  <figcaption>Deck A 调整键盘轨的 EQ 时，Deck B 仍可显示效果器。</figcaption>
</figure>

如果看不到效果器，先点工具栏的 **FX**。在任一 Deck 的效果器旁点 **STEMS**。切换面板时会保留混音参数和已开启的效果，按住才生效的效果则会松开。

- 上下拖动旋钮，在静音和原始音量之间调节。点轨道名静音，再点一次恢复，旋钮位置不变。
- 按下某轨的混音旋钮，同一排的 **HI**、**MID**、**LOW** 就会切到这一轨。每轨分别记住三段 EQ。按住 Shift 微调，双击旋钮复位。
- **KEYS** 合并钢琴和键盘，**SFX** 单独控制音效，**OTHER** 保留吉他等其余声音。有些歌的个别轨道可能很轻或无声。

六个混音旋钮全开，EQ 归零且没有静音时，Deck 直接使用原曲。看到 **ANALYSIS OFF** 时，可在 General 中打开 **Stem & note analysis**。分轨期间仍能手动播放原曲。详见[模型要求和离线使用](/docs/storage)。

## 效果器

每个唱盘有四个插入效果器槽位，共提供 70 种效果。点击槽位上的 **⋯** 打开分类目录、节拍时间和参数编辑器。回声、混响、滤波和节奏效果可用于塑造交接，同时注意用电平控制管理结果。

<figure>
  <a href="/images/guide/effects.webp" data-sveltekit-reload><img src="/images/guide/effects.webp" width="1380" height="136" alt="A 盘的 Echo、Flanger、Gate / Trans 和 Reverb 效果槽" loading="lazy" decoding="async"></a>
  <figcaption>每个效果槽都有独立的 MIX 旋钮和 HOLD 按钮。</figcaption>
</figure>

量化、Key Lock、vinyl/slip、滤波与 EQ 共振、FX 显示、交叉推子曲线和反向等设置保存在 General 中。增益和耳机预听详见[音频设置](/docs/audio)。


## Master 混音台

点击工具栏的 **MASTER** 打开主轨混音台。信号依次经过输入 GAIN、EQ、Compressor、Dynamics、Limiter 和输出 LEVEL。耳机 Cue 预听保持独立，录音接收处理后的主输出

- **Parametric EQ**：五段钟形参数均衡器，每段可调频率、增益和 Q。拖动曲线上的节点调节频率与增益，也可选中频段后使用旋钮。曲线显示实际数字滤波器的频响
- **Compressor**：阈值、压缩比、软拐点、启动时间、释放时间和补偿增益，配合输入输出曲线与实时增益衰减
- **Dynamics**：选择扩展器或噪声门，可调阈值、衰减范围、启动、保持和释放时间；扩展器还可调扩展比。噪声门采用 3 dB 关闭迟滞，减少阈值附近的反复开关
- **Limiter**：始终开启，可调输出上限和释放时间，显示输入输出峰值、输出 RMS，以及五秒电平与衰减历史。它采用立体声联动的零前瞻采样峰值限幅，不测量或限制采样点之间的 True Peak

EQ、Compressor 和 Dynamics 默认关闭，可独立启用。松开控件后保存处理器设置；双击旋钮恢复该参数默认值，**Reset processors** 恢复整条处理链。按 **Esc**、点击 **Close** 或面板外侧即可关闭，不中断播放
