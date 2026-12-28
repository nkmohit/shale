# Machine-written translation. It needs review by a native speaker.

## Shared

online = 在线
name-with-hint = { $name } ({ $hint })
new-chat = 新建对话
new-folder = 新建文件夹
rename = 重命名
appearance-dark = 深色
appearance-light = 浅色
reset = 重置

## Relative time

time-now = 刚刚
time-minutes = { $count } 分
time-hours = { $count } 小时
time-days = { $count } 天

## Workspace modes

mode-chat = 对话
mode-arena = 竞技场
mode-settings = 设置

## Title bar

titlebar-toggle-sidebar = 切换侧边栏
titlebar-mode-switcher = 工作区模式切换
titlebar-open-quick-ask = 打开快速提问
titlebar-quick-ask = 快速提问
titlebar-shortcuts = 键盘快捷键
titlebar-toggle-theme = 切换颜色主题
titlebar-toggle-theme-tip = 切换深色/浅色主题
titlebar-toggle-inspector = 切换检查器
titlebar-open-settings = 打开设置

## Sidebar

sidebar-collapsed = 侧边栏已折叠
sidebar-label = 对话侧边栏
sidebar-list = 对话
sidebar-new-chat = 新建对话
sidebar-search-all = 搜索所有对话
sidebar-arena-mode = 竞技场模式
sidebar-filter = 筛选对话
sidebar-this-month = 本月
sidebar-spend = 本月支出：{ $spent } / { $budget }（{ $percent }，{ $status }）
sidebar-spend-ok = 正常
sidebar-spend-warning = 接近上限
sidebar-spend-over = 超出预算
sidebar-pinned = 已置顶
sidebar-folders = 文件夹
sidebar-folders-label = 文件夹
sidebar-today = 今天
sidebar-yesterday = 昨天
sidebar-create-folder = 创建新文件夹
sidebar-folder-name = 新文件夹名称
sidebar-create-folder-confirm = 确认创建文件夹
sidebar-create-folder-cancel = 取消创建文件夹
sidebar-add-folder = 添加文件夹
sidebar-rename-folder = 重命名文件夹
sidebar-rename-folder-confirm = 确认重命名文件夹
sidebar-rename-folder-index = 重命名文件夹 { $name }
sidebar-delete-folder-index = 删除文件夹 { $name }
sidebar-rename-chat = 重命名对话
sidebar-rename-chat-save = 保存名称
sidebar-rename-chat-cancel = 取消重命名
sidebar-thread-actions = 对话操作 { $name }
sidebar-pin = 置顶
sidebar-unpin = 取消置顶
sidebar-fork = 复制对话
sidebar-open-window = 在新窗口中打开
sidebar-delete-chat = 删除对话
sidebar-delete-chat-name = 删除对话 { $name }
sidebar-delete-chat-tip = 删除对话 { $name } 及其所有分支
sidebar-unfile = 移出文件夹
sidebar-unfile-name = 移出文件夹 { $name }
sidebar-empty = 还没有对话
sidebar-empty-hint = 点击“新建对话”开始。你的对话会显示在这里。
sidebar-no-matches = 没有与“{ $query }”匹配的对话
sidebar-no-matches-hint = 此处仅筛选标题。要搜索消息内容，请在命令面板（Command Palette）中选择“Search chats”。
sidebar-clear-search = 清除搜索

## Input placeholders

placeholder-search = 搜索
placeholder-composer = 随便问点什么
placeholder-arena-composer = 将同一条提示词发送到竞技场的所有列…
placeholder-quick-ask = 向 Shale 提问…
placeholder-palette = 输入命令、模型、预设或主题…
placeholder-model-filter = 筛选模型或提供商…
placeholder-global-search = 搜索所有对话…
placeholder-find = 在对话中查找…
placeholder-folder-name = 文件夹名称…
placeholder-rename = 新标题…

## Empty state

empty-label = 新对话欢迎页
empty-title = 今天要做点什么？
empty-subtitle = 本地优先。支持任意模型。密钥保存在系统钥匙串中。
empty-import = 导入对话
empty-import-desc = ChatGPT、Claude、Cherry Studio、Chatbox 和 Open WebUI
empty-local = 连接本地模型
empty-local-online = { $count } 个本地运行时在线，可以开始对话
empty-local-ollama = 在 :11434 检测到 Ollama，可扫描更多运行时
empty-local-discover = 自动发现 Ollama、LM Studio、vLLM 和 llama.cpp
empty-local-online-hint = 在线
empty-arena = 启动四模型竞技场
empty-arena-desc = 并排比较 Claude、GPT、Gemini 和本地 Llama

## Settings navigation

settings-label = 设置工作区
settings-content = 设置内容
settings-nav-heading = 设置
settings-tab-general = 通用
settings-tab-providers = 提供商
settings-tab-mcp = MCP 服务器
settings-tab-appearance = 外观
settings-tab-presets = 预设
settings-tab-prompts = 提示词
settings-tab-keybindings = 键盘快捷键
settings-tab-usage = 用量与费用
settings-tab-data = 数据

## Settings: General

general-subtitle = 输入框发送方式、界面密度、字体大小和注重隐私的更新。
general-language = 语言
general-language-desc = 界面语言。尚未翻译的部分仍显示英文。
general-language-unreviewed = { $language }（未经母语者检查）
general-send = 发送快捷键
general-send-desc = 选择按 Enter 时立即发送还是换行。
general-send-with = { $shortcut } 发送
general-font-size = 界面字体大小
general-font-size-desc = 与“外观”中的界面缩放相同：标题栏、侧边栏、设置导航、消息、输入框和按钮（{ $increase } / { $decrease } / { $reset }）。
general-font-size-option = 字体大小 { $size }px
general-density = 紧凑行距
general-density-desc = 减小侧边栏对话、聊天消息和检查器面板的间距。
general-perf = 在标题栏显示实时性能
general-perf-desc = 在标题栏实时显示内存占用和帧率。
general-timestamps = 显示消息时间
general-timestamps-desc = 在每条消息的标题旁显示发送时间。
general-auto-title = 自动为新对话命名
general-auto-title-desc = 自动将第一条消息概括为简短的侧边栏标题。
general-auto-title-off = 关闭
general-auto-title-active = 当前模型
general-auto-title-fast = 快速辅助模型
general-response-wait = 等待模型服务器响应的时间
general-response-wait-desc = 如果服务器在此时间内没有开始响应，则停止请求。较慢的本地模型可能需要更长时间。响应开始后，如果 60 秒没有收到数据，仍会停止。
general-max-tool-rounds = 每轮最大工具调用回合数
general-max-tool-rounds-desc = 调用工具时每轮回复允许的最大模型回合数（{ $min }–{ $max }）。达到上限后，Shale 会暂停并允许你继续下一批回合。
general-max-tool-rounds-dec = 减少最大工具调用回合数
general-max-tool-rounds-inc = 增加最大工具调用回合数
general-max-tool-rounds-value = 最大工具调用回合数 { $count }
general-auto-context = 上下文上限处理
general-auto-context-desc = 选择对话超出模型上下文窗口时的处理方式。自动压缩还会在模型返回上下文超限错误时自动重试一次。
general-auto-context-off = 先询问
general-auto-context-compact = 自动压缩
general-auto-context-drop = 丢弃最早
general-auto-compact-threshold = 自动压缩阈值
general-auto-compact-threshold-desc = 当估算的上下文占用达到模型窗口的该比例时，开始摘要较早的对话轮次。
general-updates-label = 软件更新
general-updates = 更新
general-updates-local = 尚未检查更新
general-updates-local-desc = 没有后台遥测，也不会自动检查更新。
general-updates-check = 检查更新
general-updates-checking = 正在检查 GitHub 发布版本（SHA-256 校验）…
general-updates-current = 已是最新版本（Shale v{ $version } · 发布渠道经 SHA-256 校验）。
general-updates-found = 有可用更新：Shale v{ $version }（{ $tag }）。
general-updates-failed = 检查更新失败：{ $message }
general-updates-available = 有可用更新 { $tag }
general-updates-release = 版本 { $tag }
general-updates-startup = 启动时检查更新
general-updates-startup-desc = 默认关闭。开启后，除仅本地预设外，每次启动将检查一次已签名的 GitHub 发布版本。
general-updates-open-release = 打开发布页面
general-updates-installer = 安装包：{ $name }
general-updates-copy-sha256 = 复制 SHA-256
general-updates-download-verify = 下载并校验
general-updates-cancel-download = 取消
general-updates-downloading = 正在下载…
general-updates-downloading-bytes = 正在下载… { $received }
general-updates-downloading-progress = 正在下载… { $received } / { $total }
general-updates-verifying = 正在校验 SHA-256…
general-updates-verified = SHA-256 校验通过，已保存到 { $path }
general-updates-reveal-file = 显示文件
general-updates-download-cancelled = 已取消下载。
general-updates-download-failed = 下载失败：{ $message }

## Settings: Appearance

appearance-label = 外观和主题
appearance-subtitle = 主题、字号和对比度。
appearance-theme-tile = 主题 { $name }
appearance-builtin = 内置主题（{ $count }）
appearance-imported = 已导入的 ZED 主题
appearance-import = 导入 Zed 主题 JSON
appearance-import-desc = 粘贴任意标准 Zed 主题 JSON 文档，即可实时预览并应用。
appearance-import-input = Zed 主题 JSON
appearance-import-apply = 应用 Zed 主题
appearance-applied = 主题已应用
appearance-applied-body = 当前主题：{ $name }
appearance-invalid = 无效的 Zed 主题
appearance-typography-label = 排版与阅读
appearance-typography = 排版与阅读
appearance-typography-desc = 实时微调正文字号、代码块字号、行高和界面缩放。
appearance-prose = 正文字号（12–20 px）
appearance-prose-dec = 减小正文字号
appearance-prose-inc = 增大正文字号
appearance-prose-value = 正文字号 { $size }px
appearance-code = 代码字号（11–18 px）
appearance-code-dec = 减小代码字号
appearance-code-inc = 增大代码字号
appearance-code-value = 代码字号 { $size }px
appearance-line-height = 行高（{ $min }–{ $max }）
appearance-line-height-dec = 减小行高
appearance-line-height-inc = 增大行高
appearance-line-height-value = 行高 { $value }
appearance-zoom = 界面缩放（{ $increase } / { $decrease } / { $reset }）
appearance-zoom-out = 缩小
appearance-zoom-in = 放大
appearance-zoom-value = 界面缩放 { $percent }
appearance-zoom-reset = 重置缩放
appearance-preview-label = 实时排版预览
appearance-preview = 实时预览
appearance-preview-text = 原生桌面排版可在正文、标题和行内代码之间平滑缩放。
appearance-a11y-label = 无障碍设置
appearance-a11y = 无障碍
appearance-a11y-desc = 动态效果舒适度和醒目的键盘焦点指示。
appearance-motion = 减少动态效果
appearance-motion-desc = 关闭流式文本淡入、迷你图动画和面板弹性动画。
appearance-focus = 始终显示焦点框
appearance-focus-desc = 为键盘导航的控件绘制清晰的 2px 高对比度焦点轮廓。

## 快速提问历史

quick-ask-recent = 最近
quick-ask-recent-label = 最近的快速提问
quick-ask-undo = 撤销
quick-ask-dismissed = 已关闭：{ $prompt }
quick-ask-clear-history = 清空
quick-ask-remove-entry = 从最近记录中移除
quick-ask-promote-entry = 在完整对话中打开
quick-ask-status-stopped = 已停止
quick-ask-status-error = 错误
quick-ask-status-ended-early = 提前结束

## Schema upgrade guard

schema-updated-restart-banner = Shale 已更新，请重启以继续。

## 错误恢复

err-auth-missing = { $provider } 尚未设置 API 密钥。请在“设置 → 服务商”中添加。
err-auth-invalid = { $provider } 的 API 密钥无效。请在“设置 → 服务商”中更新。
err-rate-limited = { $provider } 已达到速率限制或配额上限。请稍后重试。
err-rate-limited-wait = { $provider } 已达到速率限制或配额上限。请在 { $seconds } 秒后重试。
err-context-too-long = 此对话对于 { $model } 过长。请压缩分支或切换模型。
err-model-not-found = { $provider } 无法提供 { $model }。请切换模型或检查服务商设置。
err-model-fallback = 此模型
err-unreachable-local = 无法连接到位于 { $url } 的 { $provider }。请确认它正在运行。
err-unreachable-local-ollama = 无法连接到位于 { $url } 的 { $provider }。请运行 `ollama serve` 后重试。
err-unreachable-remote = 无法连接到位于 { $url } 的 { $provider }。请检查网络连接后重试。
err-unreachable-generic = 无法连接到 { $provider }。请检查网络连接后重试。
err-content-filter = { $provider } 的内容过滤已拦截此请求。
err-overloaded = { $provider } 暂时负载过高。请稍后重试。
err-overloaded-wait = { $provider } 暂时负载过高。请在 { $seconds } 秒后重试。
err-provider-rejected = { $provider } 因错误中止了回复。请重试或查看详情。
err-interrupted = 连接在 { $provider } 完成回复前中断。请重试。
err-other = { $provider } 发生错误。
err-details-show = 详情
err-details-hide = 隐藏详情
err-action-open-settings = 打开服务商设置
err-action-add-api-key = 添加 API 密钥
err-action-retry = 重试
err-action-compact-branch = 压缩分支
err-action-switch-model = 切换模型
err-action-rescan-local = 重新扫描本地服务

## Global search

search-archived-exclude = 已归档
search-archived-include = + 已归档
search-archived-only = 仅已归档
search-archived-exclude-aria = 已隐藏归档聊天；激活以包含已归档聊天
search-archived-include-aria = 已包含归档聊天；激活以仅显示已归档聊天
search-archived-only-aria = 仅显示已归档聊天；激活以隐藏已归档聊天
search-badge-archived = 已归档
search-filter-tag-aria = 按标签 { $tag } 筛选
search-filter-folder-aria = 按文件夹 { $folder } 筛选

## Settings: Data maintenance

data-maintenance-title = 数据库维护
data-maintenance-desc = 压缩旧版数据库以回收磁盘空间，或在不丢失数据的前提下检查附件存储并清理未引用的 Blob。
data-maintenance-status-legacy-large = 旧版数据库 ({ $size }) 超过了 256 MiB 的自动压缩上限。手动压缩约需 { $required } 可用磁盘空间，且可随时取消。
data-maintenance-status-legacy = 可压缩旧版数据库 ({ $size }) 以启用自动空间回收 (约需 { $required } 可用磁盘空间)。
data-maintenance-status-ok = 数据库大小: { $size }。自动空间回收已启用。
data-maintenance-compact-btn = 压缩数据库
data-maintenance-compacting = 正在压缩数据库…
data-maintenance-cancel-btn = 取消
data-maintenance-gc-btn = 清理附件 Blob
data-maintenance-gc-running = 正在检查附件 Blob…
data-maintenance-compact-done = 已从 { $before } 压缩至 { $after }。
data-maintenance-compact-not-needed = 已启用自动空间回收 (回收了 { $pages } 个空闲页)。
data-maintenance-compact-no-space = 可用磁盘空间不足: 需要 { $required }，当前可用 { $available }。
data-maintenance-compact-no-space-unknown = 可用磁盘空间不足: 需要 { $required } (无法检测可用空间)。
data-maintenance-compact-cancelled = 压缩已取消，数据库未被修改。
data-maintenance-compact-failed = 压缩失败: { $reason }
data-maintenance-gc-clean = 附件存储状态一致 (共 { $blobs } 个 Blob)。
data-maintenance-gc-summary = 已清理 { $deleted } 个未引用 Blob ({ $reclaimed })，重建 { $rebuilt } 条链接，移除 { $stale } 条过期链接，发现 { $dangling } 条悬空引用。
data-maintenance-gc-summary-unreadable = 已清理 { $deleted } 个未引用 Blob ({ $reclaimed })，重建 { $rebuilt } 条链接，移除 { $stale } 条过期链接，发现 { $dangling } 条悬空引用，保留 { $unreadable } 条无法读取的消息记录。

## 屏幕阅读器播报

a11y-arena-blind-on = 盲测模式已开启
a11y-arena-blind-off = 盲测模式已关闭
a11y-arena-blind-revealed = 已显示模型名称
a11y-sidebar-selection-count = 已选择 { $count } 个对话
a11y-sidebar-selection-cleared = 已清除选择
a11y-sidebar-archived = 已归档 { $count } 个对话
a11y-sidebar-unarchived = 已取消归档 { $count } 个对话
a11y-sidebar-pinned = 已置顶 { $count } 个对话
a11y-sidebar-unpinned = 已取消置顶 { $count } 个对话
a11y-sidebar-moved-to-folder = 已将 { $count } 个对话移至文件夹 { $folder }
a11y-sidebar-unfiled = 已将 { $count } 个对话移出文件夹
a11y-sidebar-tag-added = 已添加标签 { $tag }
a11y-sidebar-tag-removed = 已移除标签 { $tag }
a11y-inspector-tab-overview = 检查器：概览
a11y-inspector-tab-message = 检查器：消息
a11y-inspector-tab-request = 检查器：请求
a11y-inspector-request-loading = 正在加载请求快照…
a11y-inspector-request-loaded = 请求快照已加载
a11y-inspector-request-unavailable = 未记录请求快照
a11y-keybinding-recording-global = 正在录制全局快捷键。请按键，或按 Escape 取消。
a11y-keybinding-recording-action = 正在为 { $action } 录制快捷键。请按键，或按 Escape 取消。
a11y-keybinding-recording-canceled = 已取消快捷键录制
a11y-keybinding-global-saved = 已保存全局快捷键：{ $shortcut }
a11y-keybinding-action-saved = 已保存 { $action } 的快捷键：{ $shortcut }
a11y-keybinding-action-reset = 已重置 { $action } 的快捷键
a11y-keybinding-all-reset = 已将所有快捷键重置为默认
a11y-keybinding-global-conflict = 全局快捷键冲突：{ $message }
a11y-keybinding-in-app-conflict = 应用内快捷键冲突：{ $message }
