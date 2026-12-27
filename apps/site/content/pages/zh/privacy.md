---
title: "隐私说明"
description: "音乐在你的 Mac 上处理。这里说明应用保存哪些数据，以及何时访问网络。"
image: /images/social.png
imageAlt: "mixless 双唱盘工作台"
imageWidth: 1200
imageHeight: 630
imageType: image/png
---

## 设备上的数据

mixless 本身不收集使用统计、不跟踪用户，也不上报崩溃。开发版会在推理引擎启动前关闭 ONNX Runtime 的遥测。资料库、分析、波形、分轨、Cue、歌单、偏好设置和 MIDI 映射均保存在本地，不会上传音频或分析结果进行推理。

## 网络访问

- **模型下载**　标准版首次分析或在 **Preferences → Storage** 中手动下载时会获取 BS-RoFormer 和 Basic Pitch。内置模型版包含这两项。开发版选用六轨后，两种安装包都可能额外下载 DeFormer-M 或 DeFormer-S。下载来源为 Hugging Face 和 GitHub，备用镜像为 hf-mirror.com 和 cdn.jsdelivr.net。应用遵循 macOS 系统代理设置，使用 SHA-256 校验下载文件。硬件检测、模型选择和音频分析都在本机完成。
- **Spotify：**导入歌单会请求元数据；已关联 Spotify 曲目的缺失封面可在后台从 Spotify 及其图片 CDN 获取。Spotify 不提供用于混音的解码音频。
- **可选音频获取：**另行安装的 yt-dlp 会联系你选择的音频来源服务；内置音频转换在本机处理下载的文件。这些服务适用各自的条款与隐私政策。
- **更新：**发行版在启动和手动检查时联系 GitHub。可用更新会下载清单和安装包，不会上传你的音乐资料库。

普通 HTTPS 请求会向所联系的服务提供 IP 地址等连接信息。文件和模型准备好后，本地播放不依赖这些服务。

## 数据删除

**Preferences → Storage** 显示本地占用，并支持清理可重新生成的缓存。清缓存不删除源音频、Cue 或歌单。删除应用支持目录会删除其中保存的数据，请先备份需要的内容。卸载应用不会自动移除该目录。

## 本网站

网站没有统计脚本或广告跟踪器，文档搜索在你的浏览器本地运行。托管服务会收到正常的页面请求。GitHub 等外部链接指向的网站适用其各自的隐私政策。

需要帮助时，请访问[支持页面](/support)。
