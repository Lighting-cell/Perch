# Perch

轻量的 Rust Windows 终端宿主 + AI CLI 会话看板。

Perch 是用 Rust 编写的终端宿主，支持独立 Win32 窗口和经典终端界面。它通过 Windows ConPTY 承载真实的 cmd 或 PowerShell 进程，并由 Perch 自己解析 VT/ANSI、维护屏幕网格和绘制界面；它不使用 Windows Terminal 作为渲染宿主。Perch 还通过进程树和会话文件显示 Claude Code、Codex、Qoder、Kimi 和 MiniMax Code 的状态。

> 当前版本 v1.3.6（Windows 11 x64）
> 终端交互键盘优先；支持 Perch 自定义鼠标模式（拖动选择/复制、右键粘贴、滚轮回滚）与 Windows 原生鼠标模式。

## 特性

- Rust 自研终端内核 + Windows ConPTY：Perch 自己解析 VT/ANSI 并绘制界面，ConPTY 仅承载真实的 `cmd.exe /K` / `powershell.exe -NoExit -Command` 进程，不模拟 shell，也不依赖 Windows Terminal 的界面
- 会话看板：Agent、状态、最近活动、运行时长；会话列表内容超出可见区域时显示纵向/横向滚动条
- 账户额度与上下文：
  - Codex 从全部近期 rollout 中读取最新 token_count/rate_limits（支持跨会话账户额度），Claude 优先最新侧车状态，各探针启动/刷新会向后读取最多 2 MiB 取最新用量记录；DeepSeek 自动余额查询 15 秒刷新
  - 顶部账户条跟随当前选中的会话，显示该会话的 Agent、模型、context 与对应账户额度
  - 新会话还没有账户快照时显示 `quota N/A`，不会整条消失
  - 每个会话显示 context 百分比与 used/limit tokens；没有 used 但有上限时显示 `ctx —/limit`
  - 会话列表第二行优先显示 Agent 子会话名称（Codex thread name / Qoder 与 Claude AI title / Kimi state title / mcode 首条提示），没有名称时回退到最近活动摘要或 cwd
- 本地会话归档：在安装目录生成 `chat/Session_<id>/sessionN/output.log`，按 Agent 启动/子会话切换自动分段保存完整终端输出；恢复会话时把历史输出回放到终端滚动缓冲，滚动缓冲默认提升到 10000 行
  - 自动从会话文件识别模型与 API 提供方：Codex 的 `model_provider`/`model`、Qoder 的 `runtime-config`、Claude 的 model
  - Codex 自动从本地 rollout JSONL 读取；Claude 通过 statusline 桥接读取额度
  - 检测到 `DEEPSEEK_API_KEY` 时自动启用 DeepSeek 余额查询，不需要手写 `[[quota_providers]]`
  - 任意厂商可通过通用状态文件协议接入
- 状态推断：
  - Claude Code：读取 `~/.claude/projects/` 的 JSONL
  - Codex：读取 `~/.codex/sessions/` 的 rollout JSONL
  - Qoder：读取 `~/.qoder/projects/` 或 `~/.qoder-cn/projects/` 的会话 JSONL
  - Kimi：读取 `~/.kimi-code/sessions/**/agents/main/wire.jsonl` 的模型、usage 与 turn 事件，`state.json` 提供标题
  - MiniMax Code（mcode）：读取 `messages.jsonl` 的 model/usage/标题，`llm-call.json` 的系统环境信息提供 cwd
  - 未知/未来的 CLI：不再用长驻进程做模糊兜底；只识别已知进程/cmdline 签名和配置的 `[[providers]]`
  - 识别为 Agent 后，context/额度来自 transcript、statusline、状态文件或 HTTP provider；没有数据源时显示 `ctx —` / `quota N/A`
- 键盘输入原样转发：方向键区分 application cursor，支持 Alt/Ctrl/F1–F12/粘贴
- 鼠标默认 Perch 自定义模式：拖动选择/复制、右键粘贴、滚轮回滚；滚轮队列绑定会话与屏幕模式，切换会话/打开弹窗/屏幕模式变化时丢弃过期项并按固定节奏消费，避免触控板突发滚动过快；支持截图后 `Alt+V`、文件拖入/粘贴
- 10000 行内层滚动缓冲（`scrollback_lines` 可配置）：`Shift+PgUp` / `Shift+PgDn`，输入自动回到底部
- 工作区：会话列表下方独立文件浏览面板，显示当前会话工作区目录与文件/子文件夹；每 1 秒自动刷新目录内容；单击选中条目并高亮显示，再次点击（或双击）文件夹在面板内进入/文件用系统默认程序打开（docx/pptx/xlsx/pdf/txt/图片等，不弹出资源管理器窗口）；支持鼠标滚轮与 `Shift+滚轮` 横向滚动；内容超出可见区域时显示纵向/横向滚动条；工作区文件或文件夹可直接拖入右侧终端粘贴路径；随选中会话/Agent cwd 实时更新
- 输入法光标锚点：终端隐藏光标或全屏 TUI 下仍把物理光标锚定到终端输入位置，中文输入法候选框跟随右侧终端输入区；焦点离开输入区时取消旧 composition，避免候选框漂移到会话区
- 右键“在 Perch 中打开”：通过经典 Shell 注册表项加入文件夹/空白处右键菜单（Windows 11 位于“显示更多选项”中）
- 右键“在 Perch 中打开”请求会尝试激活已有的 Windows Terminal 宿主窗口（仅作为兼容性集成，不参与 Perch 的终端渲染）
- 运行中的 Agent 显示初版“Perch Ripple”波纹动效（· ∘ ○ ◎ ◉ ◎ ○ ∘，约 160ms 一帧）
- Job Object 绑定 shell PID：清理会话或关闭 Perch 时终止整棵进程树
- 单实例：从不同目录右键“在 Perch 中打开”时复用现有窗口，并新增对应 cwd 的会话
- 软件图标：`perch.exe`、安装器、开始菜单/桌面快捷方式和右键菜单共用同一套图标
- 等待输入提醒：Agent 从运行转为等待输入时，会话列表显示黄色 `●` 标记，宿主窗口闪烁（无提示音）；选中终端查看后自动清除
- 会话恢复与最近目录：退出时保存当前会话列表与最近 10 个 cwd，下次启动自动恢复；启动时若 `sessions.json` 被占用，读取失败不会用空/新列表覆盖旧记录（解锁后读取并合并，持续占用时独立写入 `sessions.json.new`，下次启动合并）；新建会话可按 `↑/↓` 切换最近目录，列表按 `o` 一键打开最近目录；如果该目录最近运行过 Codex/Claude，会直接执行对应的 resume 命令进入子会话，自动恢复的 Agent 终端不会回放旧 Agent 画面到新 Shell
- 项目分组：左侧列表按 cwd 分组显示项目标题，`c` 折叠/展开当前会话所属项目
- 会话重命名与备注：列表按 `r` 重命名、按 `m` 添加备注，随会话一起持久化
- 终端搜索与整段复制：`Ctrl+F` 搜索回滚缓冲并高亮跳转，`Ctrl+Shift+A` 复制当前会话整段输出
- 主题与快捷键：`theme = "dark" / "high-contrast" / "light"`；核心快捷键可通过配置覆盖
- 历史统计：按 Agent/模型记录 token 明细（总量/输入/输出/缓存/峰值）、上下文和额度变化，同时记录历史工具调用（工具名、完整命令明细、模型与时间）以及 Shell 命令（Shell、cwd、会话名、命令），按 `s` 查看并支持滚动；长记录自动换行不截断，缺失项显示 `tokens —` / `ctx —` / `额度 —`
- 终端输入：Agent 会话中 `Shift+Enter` 发送 CSI-u 换行事件，普通 Shell 的 Enter 行为保持不变；探针同时识别 SSH、WSL、Docker、kubectl exec 和 PowerShell 远程会话并在列表中标注连接类型
- 更新检查：可选配置 `update_check` + `update_url`，后台检查新版本并在状态栏提示
- 自研 Rust 终端内核：`src/vt.rs` 提供 VT/ANSI 解析器、屏幕网格、宽字符、滚动缓冲、备用屏幕、鼠标协议模式；`src/conpty.rs` 直接调用 Windows `CreatePseudoConsole`/`ResizePseudoConsole`/`CreateProcessW` 启动 shell，不再依赖 `vt100` 与 `portable-pty`
- 轻量：静态 CRT、LTO、strip、无 async runtime、无 WebView

## 安装

从 GitHub Releases 下载：

```text
Perch-Setup-1.3.6-x64.exe
```

双击安装即可。安装器为 per-user，不要求管理员权限，默认安装到：

```text
%LOCALAPPDATA%\Programs\Perch
```

静默安装：

```powershell
Perch-Setup-1.3.6-x64.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
```

卸载：Windows 设置 → 应用 → Perch，或运行安装目录下的 `unins000.exe`。

安装器默认勾选 Explorer 集成：

- 右键文件夹，或文件夹空白处，选择“在 Perch 中打开”
- 如果 Perch 已经在运行：请求会发送给现有实例，在同一窗口里新增一个以该目录为 cwd 的会话，不新开 Perch 窗口
- 如果 Perch 没在运行：启动 Perch，并立即在该目录创建一个会话
- 右键菜单使用 GUI helper `perch-open.exe`，不会再额外闪一个控制台窗口
- Windows 11 中该经典右键项位于“显示更多选项”里
- 命令行等价形式：`perch.exe --cwd "D:\some\path"`

## 运行占用

Windows 11 上的 v1.3.6 独立窗口短时采样，只计 Perch 进程。

| 场景 | 工作集 | 私有内存 |
|---|---:|---:|
| 无会话，窗口打开 | 16.6 MiB | 3.5 MiB |
| 一个空闲 Shell，窗口最小化 | 17.2 MiB | 3.8 MiB |

Shell、OpenConsole 和 Agent 的资源另计。后台持续输出时，Perch 继续解析和归档。性能与兼容性结果见 [v1.3.6 版本报告](reports/v1.3.6.md)。

## 使用

从开始菜单打开 **Perch (Win32)**，或运行安装目录中的 `perch-window.exe`，可直接在独立窗口中使用 Perch。经典入口为 `perch.exe`。两个入口使用同一个用户数据目录和单实例锁，切换前请退出当前实例。

安装包内置 Microsoft OpenConsole 和 ConPTY。要使用 Windows 系统自带的 ConPTY，在启动 Perch 的环境中设置 `PERCH_SYSTEM_CONPTY=1`。直接运行源码构建的二进制时，把 `vendor/conpty` 目录复制到可执行文件旁即可使用内置版本。

| 按键 | 作用 |
|---|---|
| `↑` / `↓` / `j` / `k` | 会话列表中移动 |
| `Enter` | 进入选中会话的终端 |
| `Alt+1..9` | 直接切换到第 N 个会话并进入终端（列表/终端焦点都可用） |
| `n` 或无修饰的 `F2` | 新建会话（`Ctrl+F2`/`Alt+F2`/`Shift+F2` 转发给终端内程序） |
| `Tab`（新建对话框） | 切换 cmd / PowerShell |
| `F6` | 在会话列表与终端之间切换焦点 |
| `Shift+PgUp` / `Shift+PgDn` | 查看内层滚动缓冲 |
| 鼠标左键拖动 | 选择文本，松开后复制到剪贴板；状态栏显示字符数 |
| 鼠标右键（终端内） | 粘贴剪贴板：图片保存为临时 PNG 后粘贴路径，文件粘贴路径，文本粘贴文本 |
| 鼠标滚轮 | 终端区滚轮始终用于页面滚动：普通 shell 读取 Windows 系统“每次滚动行数”设置（`SPI_GETWHEELSCROLLLINES`，默认 3 行/格）并按 12ms 节流接受滚轮刻度；alternate screen/全屏 Agent TUI 发送 PageUp/PageDown 页面滚轮（约 30ms/步），Agent 鼠标上报不再吞掉滚轮；队列项绑定会话/屏幕模式，切换会话或打开弹窗时取消；工作区面板滚轮独立滚动文件列表 |
| `Ctrl+V` / `Alt+V` | 粘贴；`Alt+V` 优先尝试剪贴板图片（截图） |
| `Ctrl+Shift+C` | 复制当前选中文本 |
| `Ctrl+Shift+A`（终端） | 复制当前会话整段输出（回滚缓冲 + 可见屏幕） |
| `Ctrl+F`（终端） | 搜索回滚缓冲，Enter 下一个、Shift+Enter 上一个、Esc 关闭；匹配项高亮并跳转 |
| `↑` / `↓`（新建对话框） | 在最近目录列表中切换当前 cwd |
| `d`（列表） | 删除选中会话：终止进程并从列表移除 |
| `x`（列表） | 清理已退出会话 |
| `c`（列表） | 折叠/展开选中会话所属 cwd 项目 |
| `r`（列表） | 重命名选中会话 |
| `m`（列表） | 编辑选中会话备注 |
| `o`（列表） | 在最近一次使用的 cwd 中一键打开交互 shell |
| `s`（列表） | 打开/关闭 Agent 历史统计与工具调用面板；面板内 `↑/↓`、`PgUp/PgDn`、`Home/End` 滚动 |
| `q`（列表） | 退出 Perch |
| `Ctrl+C` | 原样转发给 shell，不会退出 Perch |

- 会话列表有编号；1–9 为青色，可直接用 `Alt+1..9` 快切，10 以后为灰色，仅支持方向键选择。
- 鼠标点击左侧会话列表即可把焦点切到列表并选中对应会话；点击右侧终端区域即切回终端焦点。
- 终端焦点下单击：普通 shell 会把光标移动到点击所在行对应列（同输入行）；支持鼠标上报的 Agent TUI（SGR/传统鼠标协议）会收到原始点击和拖拽事件，滚轮始终由 Perch 接管为页面滚动；拖动仍可选择复制。
- 等待输入统一使用黄色 `●` 指示符；提醒未查看时通过窗口闪烁和状态栏提示，不再显示 `!`。
- 中文输入法：终端焦点（包括 Agent 隐藏光标时）、新建会话输入框、搜索栏和重命名/备注栏都会把终端物理光标放到对应位置，避免 IME 候选框飘到左侧。
- 纯 shell（未进入 Agent）：状态为“空闲”，第二行显示 cwd，不显示 ctx 行/不播放动效；顶部条也显示 cwd 而不是 `ctx —`；在 shell 内 `cd` 后 cwd 会跟随 shell 进程实际目录更新。
- `ctx` 是 context 上下文窗口占用，例如 `ctx 5% · 22.4k/475k`；`ctx —` 表示没有 used/limit 数据。
- 进入 Agent 后先显示“等待输入”；用户在终端提交输入（Enter，或非 bracketed 粘贴中的换行）后立即切到“运行中”并播放 Perch Ripple；转录事件确认运行。转录完成事件到达后，若终端仍在输出，会保持“运行中”直到输出停止约 0.7 秒或最多约 2 秒后切回“等待输入”。若 5 秒内没有任何转录确认（例如空 Enter 或菜单里的 Enter），会自动回退“等待输入”，不会卡在运行中。
- Agent 退出回到 shell 后不再视为活跃 Agent：按 Enter 不会进入运行中，顶部条恢复 shell/cwd；列表保留最后一次子会话名。
- 同一个 shell 重新启动同类型 Agent 时会清空旧子会话名/上下文/额度，避免残留。
- 焦点所在面板使用青色边框，未聚焦面板为灰色边框。
- 终端获得焦点时，除 `F6`、`Alt+1..9`、`Shift+PgUp/PgDn`、`Ctrl+F`、`Ctrl+Shift+A`、粘贴/复制快捷键外，所有按键原样写入 PTY；↑/↓/←/→ 会转发给 shell 用于命令历史和光标移动；`Ctrl+Delete`、`Shift+F5` 等带修饰键的特殊键以 xterm 修饰参数编码，与无修饰按键可区分。
- 默认 `mouse_mode = "perch"`：由 Perch 接管鼠标选择和粘贴；终端焦点下方向键转发给 shell，上下切换命令历史，左右移动光标。想完全使用 Windows Terminal 原生鼠标时设置 `mouse_mode = "native"`。

## 提醒、会话恢复与检索

### 等待输入提醒

- 活跃 Agent 从“运行中”转为“等待输入”时：该会话列表指示符变为黄色 `●`，状态栏提示 `会话 #id 等待输入`
- 若当前不在该会话终端视图：宿主 Windows Terminal 窗口闪烁（`FlashWindowEx`），不播放系统提示音；通过右键菜单启动时也能正确找到宿主窗口
- 切到该会话终端或输入任意按键后黄色 `●` 恢复正常状态色
- 配置：`notify_waiting = false` 关闭提醒；`notify_flash = false` 可关闭窗口闪烁

### 会话恢复与最近目录

- 会话列表与最近 10 个 cwd 保存在 `%LOCALAPPDATA%\Perch\sessions.json`（含 shell、command、实际 cwd、重命名、备注、稳定 `chat_id` 归档映射）
- 完整终端会话归档保存在 `<安装目录>\chat\Session_<archive_id>\session<N>\output.log`（默认 `%LOCALAPPDATA%\Programs\Perch\chat\...`），按 Agent 启动/子会话切换分段
- 历史统计保存在 `%LOCALAPPDATA%\Perch\stats.json`，配置在 `%APPDATA%\Perch\config.toml`，日志在 `%LOCALAPPDATA%\Perch\perch.log`
- 启动时若 `restore_sessions = true`（默认），会重新打开上次未退出的会话（恢复 cwd/命令/名称/备注并把本地 chat 归档回放到滚动缓冲；不恢复 Agent 进程本身）；曾运行 Agent 的会话会启动干净 Shell，列表按 `o` 可对已保存的 Codex/Claude 子会话直接执行 resume
- 新建会话（`n`/`F2`）中命令可以留空直接打开交互 shell，按 `↑/↓` 在最近目录间切换
- 列表按 `o` 直接使用最近一次 cwd 一键打开会话；`--cwd` 打开的新目录也会进入最近目录
- 退出/删除/清理/重命名/`cd` 后会刷新会话存储；异常退出时保留上一次刷新结果

### 项目分组、重命名与备注

- 会话列表按实际 cwd 分组，组标题显示 `▾/▸ 路径 (会话数)`
- `c` 折叠/展开当前选中会话所属项目；列表至少保留一个展开的项目，`Alt+1..9` 切到折叠项目中的会话会自动展开
- `r` 重命名会话，`m` 编辑备注；重命名优先显示在列表第二行，备注以 `· 备注` 追加显示

### 终端搜索与复制

- `Ctrl+F` 对当前会话的回滚缓冲 + 可见屏幕做不区分大小写搜索（列表/终端焦点均可打开），输入时实时刷新快照并跳到第一个匹配
- 匹配位置按真实终端单元格列计算，中文等宽字符也能精确高亮；当前匹配亮黄加粗，其余匹配使用次高亮色
- `Enter`/`↓` 跳下一个，`Shift+Enter`/`↑` 跳上一个，`Esc` 关闭
- `Ctrl+Shift+A` 复制整段输出（自动去掉末尾空行）
- 搜索/编辑模式下 `Ctrl+V` 粘贴文本，不会写入内层终端

### 主题、快捷键、历史统计与更新

```toml
# %APPDATA%\Perch\config.toml
theme = "dark"            # dark | high-contrast | light
notify_waiting = true
notify_flash = true
restore_sessions = true

key_new_session = "n"
key_delete = "d"
key_cleanup = "x"
key_focus = "f6"
key_quit = "q"
key_collapse = "c"
key_rename = "r"
key_note = "m"
key_recent_open = "o"
key_stats = "s"
key_search = "ctrl+f"
key_copy_all = "ctrl+shift+a"

update_check = false
# update_url = "https://api.github.com/repos/<owner>/<repo>/releases/latest"
```

- 快捷键支持单字符、`ctrl+`/`alt+`/`shift+` 组合以及 `f1..f12`、`enter`、`esc`、`tab`、`up/down/left/right` 等名称
- 经典终端模式下字号由外部宿主控制（Windows Terminal 可使用 `Ctrl+=` / `Ctrl+-` / `Ctrl+0` 缩放）；独立 Win32 窗口由 Perch 自己计算网格和绘制，TUI 进程无法修改经典宿主字体大小
- 历史统计保存在 `%LOCALAPPDATA%\Perch\stats.json`：
  - 面板显示全部统计分组和全部工具调用记录（最多保留的 500 条），自动换行并用 `↑/↓` `PgUp/PgDn` `Home/End` 滚动到任意内容，不再限制只显示最近 50 条
  - 面板使用更宽的弹窗并自动换行，工具调用摘要完整显示；按真实终端宽度换行后可滚动
  - 按 Agent + 模型聚合最近 token 总量、输入/输出/缓存 token、峰值 token、context%、额度和采样次数；同一指纹不重复记录，变化最小间隔 5 秒
  - 工具调用历史记录 Agent、模型、会话名、工具名、调用摘要和时间（保留最近 500 条），来自 Codex/Claude/Qoder 等转录里的 tool/function_call 事件；同一调用摘要不重复记录，Agent 完成后同一调用可再次记录
- 设置 `update_check = true` 且配置 `update_url` 后，启动约 1.5 秒后请求 JSON（支持 `tag_name` / `version` / `latest_version`），若高于当前版本就在状态栏显示 `发现新版本 vX`；只做检查提示，不自动下载安装

## 账户额度与上下文百分比

所有本地 transcript 型 Agent（Codex / Qoder / Claude / Kimi / mcode）的 watcher 每秒轮询会话文件；进程探测每 2 秒刷新一次，只读取当前会话 shell 进程树的 cmdline/exe/cwd。

- Agent 识别后记录该 Agent 进程的真实 cwd 与进程启动时间，转录文件必须在该 Agent 启动时间之后产生或更新，避免新 Agent 挂到同目录旧会话而显示旧名称/旧上下文
- 为每个会话记录已挂载转录文件的所有权；同目录并发运行多个同类 Agent 时，各自绑定自己的文件，不会互相抢占或串会话
- 如果切换或恢复了子会话（旧文件被更新，或 Codex 通过底栏名称变化触发显式重挂载），会自动 reattach，清除旧的名称/指标后再读取新会话内容
- Codex / Qoder / Claude / mcode 都按 Agent 实际 cwd 筛选，不会误用其他目录的会话
- 额度按会话保存：切换会话、切换子会话或启动新的 Agent 实例时会清除该会话旧额度；网络 provider 余额作为全局账户数据按 provider 匹配

### Codex

自动读取 `~/.codex/sessions/**/rollout-*.jsonl`：

- 从 `session_meta.model_provider` 识别 API 提供方，从 `turn_context.model` 识别当前模型
- 从 `~/.codex/state_5.sqlite` 的 `threads` 表读取当前 rollout 对应的显式 thread `name`，显示在会话第二行
- 新建会话只有默认 `title`、没有 `name` 时，不把它当子会话名
- 使用 Windows 自带的 `winsqlite3.dll` 只读查询，不引入额外 SQLite 依赖
- 新 rollout 只有 `session_meta`、还没有 `token_count` 时，会先从同 cwd 最近的有效 Codex 快照补 context/token/quota（不复制旧 session_name，标题会带数据时间）；新目录没有旧 rollout 时再从其他 cwd 最近 Codex 快照补账户级 quota；新 token_count 写入后自动覆盖
- 从可见底栏解析 Codex 子会话名，但必须能在 `state_5.sqlite` 匹配到同 cwd 的命名 thread；可见底栏的 `context: x% (used/limit)` 仅在已知活跃 Agent 会话上解析
- 切换子会话导致底栏名称变化时，触发 watcher 重新 attach 最新 rollout
- 从 `token_count` 事件读取上下文与额度
- `context %` = `last_token_usage.input_tokens / model_context_window`
- 5h/7d 剩余额度来自 `rate_limits.primary/secondary`
- 显示重置倒计时与累计 token
- 如果当前会话还没有写入新的 `token_count`，会尝试用同一 Agent 启动后产生的最新有效快照；终端标题会显示 `updated Nh ago`，含义是“这条指标快照最后更新时间距现在多久”，不是运行时长
- 该时间会随 UI 刷新持续更新；watcher 每秒轮询会话文件，UI 每 500ms 重绘。只有 transcript/statusline 真正写入新数据时，context/token 数值才会变化
- 已过重置时间的限流窗口不再显示，避免展示过期额度
- 刚启动、尚未产生一次请求时，额度/上下文可能暂时为 `N/A`，产生 token_count 后自动出现

### Qoder

本地会话文件包含模型和对话状态，因此 Perch 可以显示 Qoder 的运行/等待状态、模型和上下文上限。  
每轮 used tokens 和 credits 余额仍不完整：

- 从 `runtime-config` 读取 `model` 与 `contextWindow`，例如显示 `ctx —/1M`
- 补充读取 Qoder `logs/sessions/<project>/<session>/segments/*.jsonl` 中 `turn.finished` 的 `input_tokens/output_tokens/cache_*`（非零时显示）；若网关返回全 0（如部分 DeepSeek 模型），历史面板显示 `tokens —`
- 从会话 JSONL 的 `ai-title` 记录读取 Qoder 子会话名称，显示在第二行
- 如果存在 `system/compact_boundary` 记录，会读取 `input_tokens` 与 `context_usage_ratio`，显示该压缩节点的 used/limit
- 没有压缩记录时不伪造百分比，`context` 百分比仍显示 `—`
- Qoder 订阅 credits 可在内嵌终端里打开 `/usage`，Perch 会读取可见屏幕中的 `Add-on Credits Used : x/y`，显示剩余 credits
- 这是受控屏幕解析，不会读取输入、不会触发命令；只有 `/usage` 页面可见时才更新
- 如果你的 Qoder 接的是 DeepSeek API，DeepSeek API 余额通过下面的自动检测或 `[[quota_providers]]` 单独展示

注意：`QoderCN Plan / Add-on Credits` 是 Qoder 订阅侧额度，和 DeepSeek API key 余额不是同一个账户。

### Claude Code

上下文百分比从会话文件里的 `message.usage` 计算。  
账户额度需要 Claude Code 的 statusline 桥接（Perch 不会自动修改你的 Claude 设置）：

安装后脚本路径：

```text
%LOCALAPPDATA%\Programs\Perch\scripts\claude-perch-statusline.ps1
```

在 `%USERPROFILE%\.claude\settings.json` 中加入（先备份原设置；如果已有 statusLine 请合并）：

```json
{
  "statusLine": {
    "type": "command",
    "command": "powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File \"C:\\Users\\<你>\\AppData\\Local\\Programs\\Perch\\scripts\\claude-perch-statusline.ps1\""
  }
}
```

脚本会把 statusline JSON 归一化写入：

```text
%LOCALAPPDATA%\Perch\agent-status\claude-<session-id>.json
```

同时输出一行正常的 Claude statusline 文本。桥接启用前，Claude 额度显示 `N/A`，上下文仍可用。

### Kimi Code

- 读取 `~/.kimi-code/sessions/**/state.json` 与对应 `agents/main/wire.jsonl`
- `state.json.cwd` 匹配 Agent 实际 cwd，`title` 作为子会话名
- 从 `wire.jsonl` 的 `usage.record` / `step.end` 读取 `inputOther + inputCacheRead + inputCacheCreation` 作为 context used，以及 output/total tokens
- 模型来自 `llm.request.model`，上下文上限按 `modelAlias` 从 `~/.kimi-code/config.toml` 的 `[models."<alias>"] max_context_size` 读取，缺省 256,000
- `turn.prompt` / `step.begin` / 非终态 `step.end` 视为运行中；`step.end finishReason=end_turn` 或 `turn.ended reason=completed` 回到等待输入
- 尚未写入新的 wire 记录时，新会话不会挂到旧 Kimi 会话

### MiniMax Code（mcode）

从本地会话目录读取：

```text
%USERPROFILE%\.minimax\v2\sessions\YYYY\MM\DD\<session>\messages.jsonl
```

- 读取 assistant message 的 `model` 和 `usage`
- context used = `input + cacheRead + cacheWrite`
- token 总量来自 `totalTokens`
- 上下文上限从 `~/.minimax/config.yaml` 的 `defaultModelContextWindow` 读取，默认 400,000
- assistant 的 `stopReason=end_turn/stop/completed` 会把状态切到“等待输入”
- 目前不显示 mcode 子会话标题

### 任意厂商：通用状态文件

任何 CLI / IDE 插件 / 包装脚本都可以写：

```text
%LOCALAPPDATA%\Perch\agent-status\<agent-pid>.json
```

示例见 `examples/agent-status.sample.json`，核心字段：

```json
{
  "agent_pid": 12345,
  "shell_pid": 67890,
  "provider": "any-cli",
  "api_provider": "Any API",
  "model": "any-model",
  "session_name": "my-session",
  "context": { "used": 86000, "limit": 200000 },
  "quota": [
    { "type": "window", "label": "5h", "used_percent": 78, "resets_at": 1797193697 },
    { "type": "balance", "remaining": 12.4, "currency": "USD" }
  ]
}
```

Perch 按 `agent_pid` → `shell_pid` 匹配会话。没有数据源的厂商显示 `ctx —` / `quota N/A`，不会伪造数值。

内置常见 AI CLI 进程名识别（包括 Qoder 的 exe / node cmdline 特征）；更多厂商可以配置，不需要改代码：

```toml
# %APPDATA%\Perch\config.toml
[[providers]]
label = "MyAgent"
process = ["myagent", "myagent.exe"]
```

匹配到后会显示为 `MyAgent`，状态先按进程存活/退出监测；写入通用状态文件后自动补齐额度与上下文。

即使没有内置 adapter 或配置，只要子进程持续运行超过 2 秒，Perch 也会用 exe/cmdline 生成一个小写转首字母的通用标签，而不是显示“未知”。这类兜底只有进程级状态，不代表已经识别出具体 Agent 语义。

### 网络额度 API 自动检测

支持配置式 HTTPS 额度提供方，使用 Windows 内置 WinHTTP，不引入额外 HTTP crate。

如果进程环境里有 `DEEPSEEK_API_KEY`，Perch 会自动启用 DeepSeek 余额查询，不需要写配置：

```powershell
$env:DEEPSEEK_API_KEY = "你的 key"
```

自动账户会显示为 `DeepSeek API`，和 QoderCN Plan 的 credits 分开。只有环境变量存在时才查询；Perch 不会读取 Qoder/Claude/Codex 自己保存的密钥。

自定义 provider 仍可写入 `%APPDATA%\Perch\config.toml`：

示例：

```toml
[[quota_providers]]
id = "deepseek"
label = "Qoder · DeepSeek"
url = "https://api.deepseek.com/user/balance"
auth_env = "DEEPSEEK_API_KEY"
auth_header = "Authorization"
auth_prefix = "Bearer "
interval_secs = 60
remaining = "/balance_infos/0/total_balance"
currency = "/balance_infos/0/currency"
```

使用前请设置环境变量：

```powershell
$env:DEEPSEEK_API_KEY = "你的 key"
```

- Perch 不会读取 Qoder 自己保存的密钥，也不会把 key 写入配置或日志
- 顶部账户条会显示该提供方的余额；可以配置多个 `[[quota_providers]]`
- `auth_env` 可省略，用于无认证的本地/公开接口
- 任何 agent + API 组合，只要 API 提供余额接口，都能用 JSON Pointer 映射接入
- 只提供账单/用量或不提供余额的订阅制 API，仍显示 `N/A`

已验证：

- 公开 GitHub rate_limit 接口（WinHTTP + JSON Pointer + 账户条链路）
- DeepSeek `/user/balance` 接口（环境变量 key 自动检测，返回 CNY 余额）
- Qoder `/usage` 屏幕解析（Add-on Credits remaining 显示到账户条）
- Codex `session_meta.model_provider` + `turn_context.model`
- Qoder `runtime-config.contextWindow`（1,000,000）

DeepSeek 实际 agent 使用的 key 需要你自行设置到环境变量；Qoder 订阅 credits 和 DeepSeek API 余额是两套账户。

## 工作原理

```text
perch-window.exe（独立 Win32 窗口）或 perch.exe（经典入口）
   ├─ ConPTY #1 → cmd.exe / powershell.exe → 你的 AI CLI
   ├─ ConPTY #2 → ...
   └─ watcher 线程：进程树倒推 + 会话 JSONL 增量 tail
```

- 用户命令不解析，作为单个参数交给 `cmd.exe /K` 或 `powershell.exe -Command`
- Agent 从 shell 子进程 PID 的后代中倒推，不依赖用户输入
- Agent 状态来自会话文件；无法识别时降级为进程存活监测
- 关闭 Perch 时 Job Object（`KILL_ON_JOB_CLOSE`）清理整棵进程树

## 验证状态

v1.3.6 通过格式检查、Clippy 和 274 项主程序测试、1 项 `perch-open` 测试。系统 ConPTY 与内置 OpenConsole 均已通过独立窗口冒烟测试，覆盖 Unicode 输入、窗口缩放、归档和关闭。ANSI 彩色输出和原行刷新在同轮对照中取得了较低的画面耗时，超长单行等场景仍有差距。详见 [实测报告](reports/v1.3.6.md)。

## 已知限制

- 仅 Windows 11 x64
- Windows 11 的经典右键菜单项位于“显示更多选项”子菜单中
- “等待输入提醒”使用宿主窗口闪烁 + 列表黄色 `●` 标记，不播放系统提示音，也不是独立托盘图标（经典入口与独立窗口均支持窗口闪烁）
- 会话恢复会重新启动 shell/命令，恢复 cwd/命令/重命名/备注；普通 Shell 会回放本地 chat 归档，曾运行 Agent 的会话会以干净 Shell 启动，避免旧 Agent 画面残留。列表按 `o` 可对已保存的 Codex/Claude 子会话直接执行 resume；临时不可用的 cwd 会话会保留在记录中等待下次恢复
- 运行中 Agent 正在执行的会话在重启后会变成新的 shell/命令实例
- 终端搜索高亮按字符列定位，宽字符（中文）行内高亮可能偏移 1 列左右；搜索基于打开时的回滚快照，之后新输出的内容需重新打开搜索
- 主题只改变 Perch UI 配色；经典入口的终端字体可在宿主终端设置
- 历史统计是观察到的最近快照（变化时采样，5 秒节流，最多 1000 条），不等同于账单级精确累计
- 自动更新检查需要手动配置 `update_url`，且只检查版本、不自动下载或安装
- 默认 Perch 鼠标模式下选择范围限于当前可见视口；`mouse_mode = "native"` 可切回原生鼠标
- 中文 IME 光标定位已改为真实终端光标，但真机输入法验收仍待完成
- Claude Code 等待权限确认时可能仍显示“运行中”
- Kimi 的模型/上下文/token 来自本地 wire.jsonl，没有额度数据源；MiniMax Code（mcode）从本地 messages.jsonl / llm-call.json 读取 model/context/token/cwd/标题
- 自动识别的是会话文件暴露的 model/API 提供方；模型名里的厂商不一定是计费商（例如 Qoder 里的 DeepSeek 模型仍由 QoderCN Plan 计费）
- 第二行优先显示子会话名称；没有名称时回退为最近活动摘要
- Codex 只显示真实命名 thread；数据库里 `name` 为空的新会话不显示子会话名，回退到活动摘要
- Codex resume 的新 rollout 可能暂时只有 `session_meta`；此时不回退到旧会话，等待本 Agent 启动后的有效快照；若长时间只有元数据，标题会带更新时间
- Qoder/Claude 未写入 `ai-title` 时回退到最近活动摘要
- Kimi 子会话名来自 `~/.kimi-code/sessions/**/state.json` 的 `title`，可能等于首条提示
- 可见底栏解析依赖当前终端画面；页面不可见时保留最后一次值
- 安装或卸载后若 Explorer 仍缓存旧右键菜单，重启资源管理器或重新登录即可刷新
- 单实例按 Windows 登录会话隔离；不同用户/会话不共享
- 右键请求会尝试激活 Windows Terminal 宿主窗口；前台切换受系统限制，失败时只 flash，且不能保证切到具体 tab
- 桌面图标依赖安装器刷新已有快捷方式并执行 `ie4uinit.exe -show`；若 Explorer 仍缓存旧图标，重启 Explorer 后刷新
- 如果 Perch 异常退出，超过 60 秒的旧请求会被忽略
- 顶部账户条只显示与当前会话匹配的账户；未获得数据的账户显示 `quota N/A`
- Qoder used tokens 只有 `compact_boundary` 节点可用，不是每轮实时值；没有压缩记录时 context 仍显示 `—`
- Qoder 订阅 credits 依赖 `/usage` 屏幕显示；未打开 `/usage` 时显示 `N/A`，且只在页面可见时更新
- Qoder 订阅 credits 与 DeepSeek API 余额是不同账户；自动检测只查询环境变量里有 key 的直连 API
- Claude 订阅额度需要配置 statusline 桥接；未启用时额度显示 `N/A`
- 未知模型的上下文上限可能不可得，显示 `ctx —`；Codex/statusline 会提供权威上限
- 账户额度来自本地快照或配置的 HTTPS provider，可能滞后；DeepSeek 等 API 需要你设置对应环境变量后才会拉取
- DeepSeek 在环境变量有 key 时自动查询；其他 API 若需要余额，仍要配置 `quota_provider` 或写入状态文件；没有余额接口的订阅只能显示 `N/A`
- Perch 不读取 Qoder 等工具自己保存的密钥，需要显式提供环境变量
- 网络额度 provider 的响应字段需要按 API 文档配置 JSON Pointer；未知格式会记录一次错误并重试
- 同一 cwd 下多个同类 Agent 会通过启动时间与转录归属尽量避免串会话；极短时间（同一秒）内同时启动且写入时序交叉时仍可能有一瞬归属不确定
- 同一运行中的 Agent 内新建一个全新会话文件时，如果文件创建时间晚于首次挂载时间，自动切换会被归属保护拦截；Codex 可通过底栏名称变化显式重挂载，其他 Agent 恢复旧子会话（更新已有文件）不受影响
- Codex 切换子会话时会尝试重新 attach 最新 rollout；若 Codex 没有新文件，仍可能停留旧 rollout
- `Alt+V` 会把剪贴板图片保存为临时 PNG 并粘贴其路径，是否被识别为图片取决于具体 Agent
- 经典入口的文件拖入依赖宿主终端转发，独立窗口处理 Win32 文件拖入
- 未做真实代码签名（需要证书和 signtool）；SmartScreen 可能提示未知发布者
- 截图/GIF 和真实多 Agent 端到端验收仍需在普通桌面手动完成；中文 IME 尚未真机验证
- 会话文件格式属于内部格式，解析按当前已知记录类型做启发式
- 关闭 `restore_sessions = false` 时不恢复上次会话列表；默认开启恢复
- 终端查询应答目前覆盖 DSR（`ESC[6n`）；其他 DA/OSC 查询遇到时再补
- 真实 Claude Code / Codex / Qoder / Kimi / MiniMax Code 会话的端到端验收待补

## 代码签名

当前仓库不包含签名证书，构建产物默认未签名。拥有证书时可运行：

```powershell
$env:PERCH_CERT_THUMBPRINT = "证书 SHA1 指纹"
powershell -NoProfile -File scripts\sign-release.ps1 -Path target\dist\Perch-Setup-1.3.6-x64.exe
```

需要 Windows SDK 的 `signtool.exe`。没有证书和 signtool 时无法完成真实代码签名。

## 从源码构建

要求：Rust stable、Windows 11、Inno Setup 6（仅打安装包时需要）。

```powershell
cargo test --workspace --locked
cargo build --release --locked
cargo xtask dist --version 1.3.6
```

产物：

```text
target\release\perch.exe
target\release\perch-window.exe
target\dist\Perch-Setup-1.3.6-x64.exe
target\dist\Perch-Setup-1.3.6-x64.exe.sha256
```

GitHub Actions：

- `ci.yml`：fmt、clippy、test
- `release.yml`：推送 `v*` tag 时构建安装包并上传 Release

## 发布记录

[v1.3.6 变更与原始测试数据](reports/v1.3.6.md)

## License

MIT。见 [LICENSE](LICENSE)。
