# Machine-written translation. It needs review by a native speaker.

## Shared

online = オンライン
name-with-hint = { $name } ({ $hint })
new-chat = 新しいチャット
new-folder = 新しいフォルダー
rename = 名前を変更
appearance-dark = ダーク
appearance-light = ライト
reset = リセット

## Relative time

time-now = 今
time-minutes = { $count }分
time-hours = { $count }時間
time-days = { $count }日

## Workspace modes

mode-chat = チャット
mode-arena = アリーナ
mode-settings = 設定

## Title bar

titlebar-toggle-sidebar = サイドバーの表示切り替え
titlebar-mode-switcher = ワークスペースモードの切り替え
titlebar-open-quick-ask = クイック質問を開く
titlebar-quick-ask = クイック質問
titlebar-shortcuts = キーボードショートカット
titlebar-toggle-theme = カラーテーマを切り替え
titlebar-toggle-theme-tip = ダーク/ライトテーマを切り替え
titlebar-toggle-inspector = インスペクターの表示切り替え
titlebar-open-settings = 設定を開く

## Sidebar

sidebar-collapsed = 折りたたまれたサイドバー
sidebar-label = チャットサイドバー
sidebar-list = チャット
sidebar-new-chat = 新しいチャット
sidebar-search-all = すべてのチャットを検索
sidebar-arena-mode = アリーナモード
sidebar-filter = チャットを絞り込む
sidebar-this-month = 今月
sidebar-spend = 今月の支出: { $spent } / { $budget }（{ $percent }、{ $status }）
sidebar-spend-ok = 正常
sidebar-spend-warning = 警告
sidebar-spend-over = 予算超過
sidebar-pinned = ピン留め
sidebar-folders = フォルダー
sidebar-folders-label = フォルダー
sidebar-today = 今日
sidebar-yesterday = 昨日
sidebar-create-folder = 新しいフォルダーを作成
sidebar-folder-name = 新しいフォルダーの名前
sidebar-create-folder-confirm = フォルダーの作成を確定
sidebar-create-folder-cancel = フォルダーの作成をキャンセル
sidebar-add-folder = フォルダーを追加
sidebar-rename-folder = フォルダー名を変更
sidebar-rename-folder-confirm = フォルダー名の変更を確定
sidebar-rename-folder-index = フォルダー { $name } の名前を変更
sidebar-delete-folder-index = フォルダー { $name } を削除
sidebar-rename-chat = チャットの名前を変更
sidebar-rename-chat-save = 名前を保存
sidebar-rename-chat-cancel = 名前の変更をキャンセル
sidebar-thread-actions = チャット { $name } の操作
sidebar-pin = ピン留め
sidebar-unpin = ピン留めを外す
sidebar-fork = チャットを複製
sidebar-open-window = 新しいウィンドウで開く
sidebar-delete-chat = チャットを削除
sidebar-delete-chat-name = チャット { $name } を削除
sidebar-delete-chat-tip = チャット { $name } とその分岐をすべて削除
sidebar-unfile = フォルダーから出す
sidebar-unfile-name = フォルダー { $name } から出す
sidebar-empty = チャットはまだありません
sidebar-empty-hint = 「新しいチャット」から始めてください。チャットはここに表示されます。
sidebar-no-matches = 「{ $query }」に一致するチャットはありません
sidebar-no-matches-hint = この欄はタイトルを絞り込みます。メッセージの本文を検索するには、コマンドパレット（Command Palette）で「Search chats」を選びます。
sidebar-clear-search = 検索をクリア

## Input placeholders

placeholder-search = 検索
placeholder-composer = 何でも聞いてください
placeholder-arena-composer = 1つのプロンプトをアリーナの全列に送信…
placeholder-quick-ask = Shale に質問…
placeholder-palette = コマンド、モデル、プリセット、テーマを入力…
placeholder-model-filter = モデルまたはプロバイダーを絞り込む…
placeholder-global-search = すべてのチャットを検索…
placeholder-find = チャット内を検索…
placeholder-folder-name = フォルダー名…
placeholder-rename = 新しいタイトル…

## Empty state

empty-label = 新しいチャットのスタート画面
empty-title = 何を作りましょうか？
empty-subtitle = ローカルファースト。どのモデルでも。キーは OS のキーチェーンに保存されます。
empty-import = チャットをインポート
empty-import-desc = ChatGPT、Claude、Cherry Studio、Chatbox、Open WebUI
empty-local = ローカルモデルに接続
empty-local-online = { $count } 件のローカルランタイムがオンラインです。すぐにチャットできます
empty-local-ollama = :11434 で Ollama を検出しました。ほかのランタイムもスキャンできます
empty-local-discover = Ollama、LM Studio、vLLM、llama.cpp を自動検出
empty-local-online-hint = オンライン
empty-arena = 4モデルのアリーナを開始
empty-arena-desc = Claude、GPT、Gemini、ローカルの Llama を並べて比較

## Settings navigation

settings-label = 設定ワークスペース
settings-content = 設定の内容
settings-nav-heading = 設定
settings-tab-general = 一般
settings-tab-providers = プロバイダー
settings-tab-mcp = MCP サーバー
settings-tab-appearance = 外観
settings-tab-presets = プリセット
settings-tab-prompts = プロンプト
settings-tab-keybindings = ショートカット
settings-tab-usage = 使用量と費用
settings-tab-data = データ

## Settings: General

general-subtitle = 入力欄の送信方法、表示密度、文字サイズ、プライバシーに配慮した更新。
general-language = 言語
general-language-desc = 画面の表示言語です。未翻訳の部分は英語で表示されます。
general-language-unreviewed = { $language }（ネイティブ話者による確認なし）
general-send = 送信ショートカット
general-send-desc = Enter キーですぐに送信するか、改行するかを選びます。
general-send-with = { $shortcut } で送信
general-font-size = 画面の文字サイズ
general-font-size-desc = 「外観」の拡大率と同じ設定です。タイトルバー、サイドバー、設定のナビゲーション、メッセージ、入力欄、ボタンに適用されます（{ $increase } / { $decrease } / { $reset }）。
general-font-size-option = 文字サイズ { $size }px
general-density = 行間を詰める
general-density-desc = サイドバー、チャット、インスペクターの余白を狭くします。
general-perf = タイトルバーに動作状況を表示
general-perf-desc = メモリ使用量とフレームレートをタイトルバーにリアルタイムで表示します。
general-timestamps = メッセージの時刻を表示
general-timestamps-desc = 各メッセージの見出しの横に送信時刻を表示します。
general-auto-title = 新しいチャットに自動で題名を付ける
general-auto-title-desc = 最初のメッセージを要約し、サイドバー用の短い題名にします。
general-auto-title-off = オフ
general-auto-title-active = 使用中のモデル
general-auto-title-fast = 高速な補助モデル
general-response-wait = モデルサーバーの応答を待つ時間
general-response-wait-desc = この時間内にサーバーが応答を開始しない場合、リクエストを停止します。低速なローカルモデルでは、より長い時間が必要なことがあります。応答の開始後は、これまでどおりデータが 60 秒間届かないと停止します。
general-max-tool-rounds = 1ターンあたりの最大ツールラウンド数
general-max-tool-rounds-desc = ツール呼び出し時の1ターンあたりの最大プロバイダーラウンド数（{ $min }–{ $max }）。上限に達すると Shale は一時停止し、追加のラウンドで続行できます。
general-max-tool-rounds-dec = 最大ツールラウンド数を減らす
general-max-tool-rounds-inc = 最大ツールラウンド数を増やす
general-max-tool-rounds-value = 最大ツールラウンド数 { $count }
general-auto-context = コンテキスト上限の処理
general-auto-context-desc = チャットがモデルのコンテキスト上限を超えたときの動作を選びます。自動圧縮を有効にすると、プロバイダーがコンテキスト長超過エラーを返したときにも1回だけ再試行します。
general-auto-context-off = 先に確認
general-auto-context-compact = 自動圧縮
general-auto-context-drop = 古い履歴を除外
general-auto-compact-threshold = 自動圧縮のしきい値
general-auto-compact-threshold-desc = 推定コンテキスト使用率がモデル上限のこの割合に達したとき、前のやり取りの要約を開始します。
general-updates-label = ソフトウェアの更新
general-updates = 更新
general-updates-local = 更新の確認はまだ行っていません
general-updates-local-desc = バックグラウンドのテレメトリも、更新の自動確認も行いません。
general-updates-check = 更新を確認
general-updates-checking = GitHub のリリースを確認しています（SHA-256 検証済み）…
general-updates-current = 最新の状態です（Shale v{ $version } · SHA-256 検証済みのリリースチャネル）。
general-updates-found = 更新があります: Shale v{ $version }（{ $tag }）。
general-updates-failed = 更新の確認に失敗しました: { $message }
general-updates-available = 更新があります { $tag }
general-updates-release = リリース { $tag }
general-updates-startup = 起動時に更新を確認
general-updates-startup-desc = 既定ではオフです。有効にすると、ローカル専用プリセット使用時を除き起動時に一度だけ署名済み GitHub リリースを確認します。
general-updates-open-release = リリースページを開く
general-updates-installer = インストーラー: { $name }
general-updates-copy-sha256 = SHA-256 をコピー
general-updates-download-verify = ダウンロードして検証
general-updates-cancel-download = キャンセル
general-updates-downloading = ダウンロード中…
general-updates-downloading-bytes = ダウンロード中… { $received }
general-updates-downloading-progress = ダウンロード中… { $received } / { $total }
general-updates-verifying = SHA-256 を検証中…
general-updates-verified = SHA-256 を検証して保存しました: { $path }
general-updates-reveal-file = ファイルを表示
general-updates-download-cancelled = ダウンロードをキャンセルしました。
general-updates-download-failed = ダウンロードに失敗しました: { $message }

## Settings: Appearance

appearance-label = 外観とテーマ
appearance-subtitle = テーマ、文字サイズ、コントラスト。
appearance-theme-tile = テーマ { $name }
appearance-builtin = 内蔵テーマ（{ $count }）
appearance-imported = 読み込んだ ZED テーマ
appearance-import = Zed テーマ JSON を読み込む
appearance-import-desc = 標準的な Zed テーマ JSON を貼り付けると、その場でプレビューして適用できます。
appearance-import-input = Zed テーマ JSON
appearance-import-apply = Zed テーマを適用
appearance-applied = テーマを適用しました
appearance-applied-body = 使用中のテーマ: { $name }
appearance-invalid = 無効な Zed テーマ
appearance-typography-label = 文字組みと読みやすさ
appearance-typography = 文字組みと読みやすさ
appearance-typography-desc = 本文とコードの文字サイズ、行の高さ、画面の拡大率をその場で調整します。
appearance-prose = 本文の文字サイズ（12–20 px）
appearance-prose-dec = 本文の文字サイズを小さくする
appearance-prose-inc = 本文の文字サイズを大きくする
appearance-prose-value = 本文の文字サイズ { $size }px
appearance-code = コードの文字サイズ（11–18 px）
appearance-code-dec = コードの文字サイズを小さくする
appearance-code-inc = コードの文字サイズを大きくする
appearance-code-value = コードの文字サイズ { $size }px
appearance-line-height = 行の高さ（{ $min }–{ $max }）
appearance-line-height-dec = 行の高さを小さくする
appearance-line-height-inc = 行の高さを大きくする
appearance-line-height-value = 行の高さ { $value }
appearance-zoom = 画面の拡大率（{ $increase } / { $decrease } / { $reset }）
appearance-zoom-out = 縮小
appearance-zoom-in = 拡大
appearance-zoom-value = 画面の拡大率 { $percent }
appearance-zoom-reset = 拡大率をリセット
appearance-preview-label = 文字組みのライブプレビュー
appearance-preview = ライブプレビュー
appearance-preview-text = 本文、見出し、行内コードの文字が、ネイティブ表示でなめらかに拡大縮小します。
appearance-a11y-label = アクセシビリティ設定
appearance-a11y = アクセシビリティ
appearance-a11y-desc = 動きの軽減と、見やすいキーボードフォーカス表示。
appearance-motion = 動きを減らす
appearance-motion-desc = ストリーミング文字のフェード、スパークライン、パネルのばねアニメーションを無効にします。
appearance-focus = フォーカス枠を常に表示
appearance-focus-desc = キーボードで操作するコントロールに、くっきりした 2px の高コントラスト枠を表示します。

## クイック質問の履歴

quick-ask-recent = 最近
quick-ask-recent-label = 最近のクイック質問
quick-ask-undo = 元に戻す
quick-ask-dismissed = 閉じました: { $prompt }
quick-ask-clear-history = 消去
quick-ask-remove-entry = 履歴から削除
quick-ask-promote-entry = チャット全体で開く
quick-ask-status-stopped = 停止
quick-ask-status-error = エラー
quick-ask-status-ended-early = 途中終了

## Schema upgrade guard

schema-updated-restart-banner = Shale が更新されました。続行するには再起動してください。

## エラー復旧

err-auth-missing = { $provider } の API キーが設定されていません。「設定 → プロバイダー」で追加してください。
err-auth-invalid = { $provider } の API キーが無効です。「設定 → プロバイダー」で更新してください。
err-rate-limited = { $provider } のレート制限またはクォータに達しました。しばらくしてから再試行してください。
err-rate-limited-wait = { $provider } のレート制限またはクォータに達しました。{ $seconds } 秒後に再試行してください。
err-context-too-long = このチャットは { $model } には長すぎます。ブランチを圧縮するか、モデルを切り替えてください。
err-model-not-found = { $model } は { $provider } で利用できません。モデルを切り替えるか、プロバイダー設定を確認してください。
err-model-fallback = このモデル
err-unreachable-local = { $url } の { $provider } に接続できません。起動していることを確認してください。
err-unreachable-local-ollama = { $url } の { $provider } に接続できません。`ollama serve` を実行して再試行してください。
err-unreachable-remote = { $url } の { $provider } に接続できません。接続を確認して再試行してください。
err-unreachable-generic = { $provider } に接続できません。接続を確認して再試行してください。
err-content-filter = { $provider } のコンテンツフィルターによってこのリクエストがブロックされました。
err-overloaded = { $provider } は一時的に混雑しています。しばらくしてから再試行してください。
err-overloaded-wait = { $provider } は一時的に混雑しています。{ $seconds } 秒後に再試行してください。
err-provider-rejected = { $provider } はエラーで返信を終了しました。再試行するか詳細を確認してください。
err-interrupted = { $provider } の返信完了前に接続が切断されました。再試行してください。
err-other = { $provider } で問題が発生しました。
err-details-show = 詳細
err-details-hide = 詳細を隠す
err-action-open-settings = プロバイダー設定を開く
err-action-add-api-key = API キーを追加
err-action-retry = 再試行
err-action-compact-branch = ブランチを圧縮
err-action-switch-model = モデルを切り替え
err-action-rescan-local = ローカルサーバーを再スキャン

## Global search

search-archived-exclude = アーカイブ
search-archived-include = + アーカイブ
search-archived-only = アーカイブのみ
search-archived-exclude-aria = アーカイブ済みチャットを非表示中。アーカイブ済みチャットを含めるには有効化
search-archived-include-aria = アーカイブ済みチャットを表示中。アーカイブ済みチャットのみにするには有効化
search-archived-only-aria = アーカイブ済みチャットのみ表示中。アーカイブ済みチャットを隠すには有効化
search-badge-archived = アーカイブ
search-filter-tag-aria = タグ { $tag } で絞り込む
search-filter-folder-aria = フォルダ { $folder } で絞り込む

## Settings: Data maintenance

data-maintenance-title = データベース保守
data-maintenance-desc = 旧形式のデータベースを圧縮して空き容量を回収したり、データを失わずに添付ストレージを検査して未参照の BLOB を削除します。
data-maintenance-status-legacy-large = 旧形式のデータベース ({ $size }) は自動圧縮の上限 256 MiB を超えています。手動圧縮には約 { $required } の空き容量が必要で、途中でキャンセルできます。
data-maintenance-status-legacy = 旧形式のデータベース ({ $size }) を圧縮して自動容量回収を有効にできます (空き容量が約 { $required } 必要です)。
data-maintenance-status-ok = データベースサイズ: { $size }。自動容量回収が有効です。
data-maintenance-compact-btn = データベースを圧縮
data-maintenance-compacting = データベースを圧縮中…
data-maintenance-cancel-btn = キャンセル
data-maintenance-gc-btn = 添付 BLOB を整理
data-maintenance-gc-running = 添付 BLOB を検査中…
data-maintenance-compact-done = { $before } から { $after } に圧縮しました。
data-maintenance-compact-not-needed = 自動容量回収はすでに有効です (空きページ { $pages } 件を回収)。
data-maintenance-compact-no-space = 空き容量が不足しています: 必要 { $required }、利用可能 { $available }。
data-maintenance-compact-no-space-unknown = 空き容量が不足しています: 必要 { $required } (空き容量を確認できませんでした)。
data-maintenance-compact-cancelled = 圧縮をキャンセルしました。データベースは変更されていません。
data-maintenance-compact-failed = 圧縮に失敗しました: { $reason }
data-maintenance-gc-clean = 添付ストレージは正常です ({ $blobs } 個の BLOB)。
data-maintenance-gc-summary = 未使用 BLOB { $deleted } 件 ({ $reclaimed }) を削除、リンク { $rebuilt } 件を再構築、古いリンク { $stale } 件を削除、未解決参照 { $dangling } 件。
data-maintenance-gc-summary-unreadable = 未使用 BLOB { $deleted } 件 ({ $reclaimed }) を削除、リンク { $rebuilt } 件を再構築、古いリンク { $stale } 件を削除、未解決参照 { $dangling } 件、読み取り不能なメッセージ行 { $unreadable } 件を保持。

## スクリーンリーダー読み上げ

a11y-arena-blind-on = ブラインドモードオン
a11y-arena-blind-off = ブラインドモードオフ
a11y-arena-blind-revealed = モデル名を表示しました
a11y-sidebar-selection-count = { $count } 件のチャットを選択中
a11y-sidebar-selection-cleared = 選択を解除しました
a11y-sidebar-archived = { $count } 件のチャットをアーカイブしました
a11y-sidebar-unarchived = { $count } 件のチャットのアーカイブを解除しました
a11y-sidebar-pinned = { $count } 件のチャットをピン留めしました
a11y-sidebar-unpinned = { $count } 件のチャットのピン留めを外しました
a11y-sidebar-moved-to-folder = { $count } 件のチャットをフォルダー { $folder } に移動しました
a11y-sidebar-unfiled = { $count } 件のチャットをフォルダーから出しました
a11y-sidebar-tag-added = タグ { $tag } を追加しました
a11y-sidebar-tag-removed = タグ { $tag } を削除しました
a11y-inspector-tab-overview = インスペクター: 概要
a11y-inspector-tab-message = インスペクター: メッセージ
a11y-inspector-tab-request = インスペクター: リクエスト
a11y-inspector-request-loading = リクエストスナップショットを読み込み中…
a11y-inspector-request-loaded = リクエストスナップショットを読み込みました
a11y-inspector-request-unavailable = 記録されたリクエストスナップショットはありません
a11y-keybinding-recording-global = グローバルショートカットを記録中。キーを押すか、Escape でキャンセルします。
a11y-keybinding-recording-action = { $action } のショートカットを記録中。キーを押すか、Escape でキャンセルします。
a11y-keybinding-recording-canceled = ショートカットの記録をキャンセルしました
a11y-keybinding-global-saved = グローバルショートカットを保存しました: { $shortcut }
a11y-keybinding-action-saved = { $action } のショートカットを保存しました: { $shortcut }
a11y-keybinding-action-reset = { $action } のショートカットをリセットしました
a11y-keybinding-all-reset = すべてのショートカットを既定値にリセットしました
a11y-keybinding-global-conflict = グローバルショートカットの競合: { $message }
a11y-keybinding-in-app-conflict = アプリ内ショートカットの競合: { $message }
