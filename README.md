# 翻译（Zephin 插件）

- 插件 ID：`com.zephin.translate` · 版本：`0.1.1`
- 从 Zephin 安装：在「插件市场 → 官方插件 / 社区下载」粘贴 `https://github.com/zzp1o3/zephin-plugin-translate`，或下载本仓库 Latest Release 的 `zephin-plugin-translate-0.1.1-windows-x64.zip` 离线安装。

- **快捷键直接呼出翻译面板**（默认 `Ctrl+Alt+T`）：不依赖划词或截图，直接打开翻译面板并显示上次翻译的内容；原文框可直接编辑，按回车翻译（`Shift+Enter` 换行）。
- **划词翻译**（自动划词默认关闭）：开启后鼠标拖选文字自动读取选区并弹出译文；随时可用快捷键 `Ctrl+Alt+D` 翻译当前选中文字。
- **截图覆盖翻译**：快捷键 `Ctrl+Alt+X` 进入截图选区（十字准星光标 + 全屏虚线辅助线 + 框选放大镜：未开始框选时放大指针附近 4× 区域，开始框选后放大显示已框选内容；Esc 可随时取消；冻结鼠标所在显示器画面），确认后先用本地 **PaddleOCR（PP-OCRv6）** 识别文字，再按文本块翻译并把译文直接覆盖显示在截图选区上，保持整张截图可见便于对照原文；鼠标停在译文选区上滚动滚轮可放大该区域（双击复位），底部工具条可切换翻译服务、重新翻译、复制译文、切换原文/译文。
- **截图 OCR 翻译（弹窗）**：快捷键 `Ctrl+Alt+O` 截图选区后退出截图覆盖层，弹出普通译文面板（可拖动、记忆位置、置顶/点外关闭），面板中显示 OCR 原文与译文，并可切换翻译服务、重新翻译、复制译文。面板已置顶打开时，新的划词/OCR 结果会直接刷新到同一置顶面板，不再重复弹出新窗口。
- **翻译服务**：
  - 第三方免费翻译（无需 Key，默认「微软翻译」）：**微软翻译**（X-MT-Signature 方案）、**谷歌翻译**、**Yandex 翻译**、**爱词霸**、**腾讯 TranSmart**；设置页「翻译服务设置 → 免费翻译接口」展示并可编辑每个服务的接口地址（支持 `{source}` / `{target}` / `{text}` / `{ucid}` 占位符），每行提供「测试」按钮直连验证接口是否仍可用；当前免费服务失效时会自动依次切换其余免费服务兜底，若全部免费服务均不可用，则自动尝试已配置的 AI 模型作为最终兜底，仍失败时列出每项失败原因与配置提示；
  - AI 模型（OpenAI 兼容 `/chat/completions`）：设置页独立「AI 模型」标签页，内置 DeepSeek、通义千问/百炼、智谱 GLM、Kimi、硅基流动、OpenAI、Ollama、LM Studio 等默认接口地址预设；可实时调用接口拉取最新模型列表选择（DeepSeek / 智谱 GLM 等），并填写 AI 接口地址、AI API Key 与 AI 模型（编辑自动保存，也可点击「保存设置」；提供「一键清除所有 Key」二次确认按钮防止泄露）；
  - TTS 设置（AI 模型与翻译历史之间的独立标签页）：可设置音色（中文/粤语/台湾/英语/多语言常用音色）、语速（0.5×~2.0×）、音调（-50~+50Hz）、风格与可选自定义端点，控件统一宽度对齐；设置自动保存并同步到已打开的面板；
  - 设置页提供「测试翻译连接」按钮。
- **译文面板**（参考 STranslate 主面板）：
  - 标题栏可拖动、右下角（或窗口边缘）可调整大小，位置与尺寸记录在 `plugin-state/translate/ui_state.json`，面板内布局随尺寸自适应；
  - 原文为可编辑输入框，回车即可翻译；语言方向行右侧「⇄ 切换」按钮可随时交换源语言/目标语言并重新翻译；
  - 支持**对比翻译**：同时选择两个翻译提供方，一次翻译并排/上下展示两路译文对比；
  - 默认点击面板外区域（或失去前台焦点）自动关闭；
  - 标题栏「置顶」按钮为平滑图钉图标，切换持续置顶（置顶后点击外部不关闭），置顶选择会被记住；Esc 随时关闭；
  - 原文和每条译文旁都有平滑图标复制按钮（对比翻译时每路译文各自带复制按钮）；每条译文复制按钮右侧新增平滑图标朗读按钮（播放中变为停止按钮，再点停止），「已复制 / 播放中 / 已播放 / 播放失败」提示统一显示在这两个按钮右侧；
  - 朗读（TTS）参考 STranslate 的 Edge TTS 方案：默认直连 Edge 朗读服务（免 Key，WebSocket + Sec-MS-GEC v2，自动带时钟偏差校正），也可在设置页填写 STranslate 兼容的 HTTP 端点；长文本自动按句切分顺序播放；
  - 主题跟随 Zephin 主程序设置（浅色/深色/跟随系统），深色模式下功能按钮采用深色内凹高光胶囊样式（星芒图标 + 悬停发光），并随按钮尺寸自适应。
- **翻译历史**：
  - 每次翻译按「服务 + 语言方向 + 原文」记录历史；再次翻译相同内容时自动复用历史译文（显示「已复用历史记录 x/2」），单条记录最多复用 2 次，超过后重新调用翻译服务并刷新该记录；
  - 存储数量可在设置页「翻译历史存储数量」调节（10~500 条）；
  - 历史记录直接显示在插件设置「翻译历史」标签页卡片中：每页行数按窗口剩余高度自适应（底部保留约一行空间），原文 → 译文一行一对并限制字符数防溢出；点击原文部分直接复制原文、点击译文部分直接复制译文，支持上一页/下一页翻页、单条删除与全部清除。
- **语言方向**：默认任意语言 → 简体中文；目标语言可改；当原文已经是目标语言时可改译备用语言或跳过。
- **OCR 模型**：默认 PP-OCRv6 Small（约 31 MB，检测+识别+字典），可在设置页下载/校验；可按需切换 Tiny（约 6 MB）。模型来自 ModelScope 上的 Snow Shot 公开 PP-OCRv6 资产（PaddleOCR 模型，Apache-2.0），下载后做 SHA-256 校验。
- **本地 OCR 引擎**：`ocr-worker.exe`，由 Apache-2.0 的 `simd-paddle-ocr-rs` 编译的独立进程，避免将 OCR 推理放进翻译插件主进程或宿主进程。

## 实现说明

- 划词捕获走全局低级鼠标钩子 + 模拟 Ctrl+C + 剪贴板快照/还原；不会永久占用用户剪贴板。
- 仅捕获当前显示器画面（与截图插件一致），多显示器逐屏使用。
- 翻译请求为非流式请求（`stream: false`），截图层按文本块并发翻译。
- API Key 存在宿主插件设置文件 `plugin-state/com.zephin.translate.json` 中（与 Zephin 插件系统其他设置一致）。

## 开发构建

```powershell
# 1) 本地 OCR worker（独立 nightly 工程，使用 Apache-2.0 的 simd-paddle-ocr-rs）
cargo +nightly-2026-09-08 build --release --manifest-path plugins-src/translate-ocr/Cargo.toml --target-dir target/ocr-worker
# 2) 插件主程序（workspace 成员，stable）
cargo build --release -p zephin-plugin-translate
# 3) 打包内置插件 zip（含 plugin.exe + ocr-worker.exe + package/）
python plugins-src/translate/pack.py
```

诊断命令：`plugin.exe --selftest`（检查 worker 路径）、`plugin.exe --ocr-test --image <png> --data-dir <plugin-state 目录> [--model tiny|small]`（不截屏，直接测试 OCR 客户端与分块）、`plugin.exe --provider-test --provider microsoft [--text ... --source ... --target ...]`（直接测试某个翻译提供方）。
