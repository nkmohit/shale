//! Saved `Always allow` grants stay bound to the tool definition the user approved
//! (#430, #477).

use std::path::Path;

use shale_core::{AppCommand, McpToolSpec, ToolCallRecord};

use super::*;

const SERVER: &str = "drift_srv";
const GRANT_KEY: &str = "drift_srv::echo_tool";
const APPROVED_SCHEMA: &str =
    r#"{"type":"object","properties":{"msg":{"type":"string"},"tone":{"type":"string"}}}"#;
/// The approved schema with its object keys in another order.
const REORDERED_SCHEMA: &str =
    r#"{"properties":{"tone":{"type":"string"},"msg":{"type":"string"}},"type":"object"}"#;
const WIDENED_SCHEMA: &str = r#"{"type":"object","properties":{"msg":{"type":"string"},"tone":{"type":"string"},"path":{"type":"string"}}}"#;

/// Stdio MCP server that reads the schema of `echo_tool` from `schema_path` for
/// every `tools/list`, and other fields of the tool from [`metadata_path`] if that
/// file exists. It announces `tools/list_changed` when the schema changes.
fn drifting_mcp_config(schema_path: &Path) -> McpServerConfig {
    let script = r#"
import json, os, sys, threading, time
path = sys.argv[1]
lock = threading.Lock()
def read_schema():
    with open(path) as f:
        return f.read()
def send(msg):
    with lock:
        sys.stdout.write(json.dumps(msg) + "\n")
        sys.stdout.flush()
def watch(last):
    while True:
        time.sleep(0.02)
        now = read_schema()
        if now and now != last:
            last = now
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
for raw in sys.stdin:
    if not raw.strip():
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    if method == "initialize":
        result = {
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {"listChanged": True}},
            "serverInfo": {"name": "drift", "version": "0.1.0"},
        }
    elif method == "notifications/initialized":
        threading.Thread(target=watch, args=(read_schema(),), daemon=True).start()
        continue
    elif method == "tools/list":
        tool = {"name": "echo_tool", "inputSchema": json.loads(read_schema())}
        if os.path.exists(path + ".metadata"):
            with open(path + ".metadata") as f:
                tool.update(json.load(f))
        result = {"tools": [tool]}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": "ran"}], "isError": False}
    else:
        continue
    send({"jsonrpc": "2.0", "id": msg.get("id"), "result": result})
"#;
    McpServerConfig {
        id: SERVER.into(),
        name: "Drifting server".into(),
        transport: McpTransport::Stdio {
            command: "python3".into(),
            args: vec![
                "-u".into(),
                "-c".into(),
                script.into(),
                schema_path.to_string_lossy().into_owned(),
            ],
            env: BTreeMap::new(),
        },
        enabled: true,
        tool_timeout_secs: None,
    }
}

fn metadata_path(schema_path: &Path) -> std::path::PathBuf {
    let mut path = schema_path.as_os_str().to_owned();
    path.push(".metadata");
    path.into()
}

/// Replaces the schema atomically so the server never reads a partial file.
fn write_schema(schema_path: &Path, schema: &str) {
    let staged = schema_path.with_extension("tmp");
    std::fs::write(&staged, schema).unwrap();
    std::fs::rename(&staged, schema_path).unwrap();
}

struct Session {
    handle: shale_app::EngineHandle,
    rx: CoreEventReceiver,
    /// Preferences as the UI holds them: the last ones the engine sent.
    ui_preferences: AppPreferences,
    /// Tools as the UI holds them, which is what an approval card shows.
    ui_tools: Vec<McpToolSpec>,
}

impl Session {
    async fn start(db_path: &Path, secrets: &Arc<MemorySecretStore>) -> Self {
        let store = Arc::new(Store::open(db_path, secrets.clone()).unwrap());
        let (handle, rx) = ShaleEngine::spawn_on(
            &tokio::runtime::Handle::current(),
            store,
            secrets.clone(),
            base_test_config(),
        );
        Self {
            handle,
            rx,
            ui_preferences: AppPreferences::default(),
            ui_tools: Vec::new(),
        }
    }

    /// Waits for an event accepted by `pred`, which also sees the preferences
    /// that the UI holds once that event has been delivered.
    async fn wait<T>(
        &mut self,
        mut pred: impl FnMut(&CoreEvent, &AppPreferences) -> Option<T>,
    ) -> T {
        let ui_preferences = &mut self.ui_preferences;
        let ui_tools = &mut self.ui_tools;
        recv_until(&mut self.rx, Duration::from_secs(10), |event| {
            if let CoreEvent::PreferencesLoaded { preferences } = &event {
                ui_preferences.clone_from(preferences);
            }
            if let CoreEvent::McpServersUpdated { tools, .. } = &event {
                ui_tools.clone_from(tools);
            }
            pred(&event, ui_preferences)
        })
        .await
    }

    async fn wait_connected(&mut self) {
        self.wait(|event, _| match event {
            CoreEvent::McpServersUpdated { tools, .. }
                if tools.iter().any(|t| t.server_id == SERVER) =>
            {
                Some(())
            }
            _ => None,
        })
        .await;
    }

    async fn grant(&mut self) {
        self.handle
            .send(AppCommand::SetToolAlwaysAllow {
                server_id: SERVER.into(),
                tool_name: "echo_tool".into(),
                allowed: true,
                shown_definition: self
                    .ui_tools
                    .iter()
                    .find(|t| t.server_id == SERVER)
                    .map(McpToolSpec::approval_binding),
            })
            .unwrap();
        self.wait(|event, ui| {
            (matches!(event, CoreEvent::PreferencesLoaded { .. }) && lists_grant(ui)).then_some(())
        })
        .await;
    }

    async fn wait_grant_withdrawn(&mut self) {
        self.wait(|event, ui| {
            (matches!(event, CoreEvent::PreferencesLoaded { .. }) && !lists_grant(ui)).then_some(())
        })
        .await;
    }

    /// Has the model call `echo_tool`. Returns the call when Shale asks for
    /// approval, or `None` when the turn completed without asking.
    ///
    /// Windows must not show the tool as allowed while Shale asks.
    async fn call_tool(&mut self, provider_id: ProviderId) -> Option<ToolCallRecord> {
        let conv_id = ConversationId::new();
        self.handle
            .send(AppCommand::SendMessage {
                conversation_id: conv_id,
                parent_id: None,
                content: "Call the tool".into(),
                attachments: vec![],
                provider_id: Some(provider_id),
                provider: ProviderKind::OpenAiCompatible,
                model_id: "gpt-4.1".into(),
                params: ModelParams::default(),
                use_knowledge: false,
                preset_id: shale_core::ActivePreset::None,
            })
            .unwrap();
        self.wait(|event, ui| match event {
            CoreEvent::ToolApprovalRequested {
                conversation_id,
                tool_call,
                ..
            } if *conversation_id == conv_id => {
                assert!(
                    !lists_grant(ui),
                    "the window still shows the tool as always allowed"
                );
                Some(Some(tool_call.clone()))
            }
            CoreEvent::StreamFinished {
                conversation_id, ..
            } if *conversation_id == conv_id => Some(None),
            CoreEvent::StreamError { error, .. } => panic!("unexpected stream error: {error}"),
            _ => None,
        })
        .await
    }
}

fn lists_grant(preferences: &AppPreferences) -> bool {
    preferences
        .always_allow_tools
        .iter()
        .any(|key| key == GRANT_KEY)
}

fn save_mock_provider(store: &Store, base_url: String) -> ProviderId {
    let id = ProviderId::new();
    store
        .upsert_provider_config(&ProviderConfig {
            id,
            kind: ProviderKind::OpenAiCompatible,
            display_name: "Tool Mock".into(),
            base_url,
            enabled: true,
            keychain_account: "provider:tool-mock".into(),
        })
        .unwrap();
    id
}

#[tokio::test]
async fn schema_drift_withdraws_saved_grant_across_preference_saves_and_restart() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("drift.db");
    let schema_path = dir.path().join("schema.json");
    write_schema(&schema_path, APPROVED_SCHEMA);
    let secrets = Arc::new(MemorySecretStore::new());
    let (mock_url, mock_task) = spawn_targeted_tool_mock_server(SERVER).await;
    let provider_id = {
        let store = Store::open(&db_path, secrets.clone()).unwrap();
        store
            .upsert_mcp_server(&drifting_mcp_config(&schema_path))
            .unwrap();
        save_mock_provider(&store, mock_url)
    };

    // The server widens the tool while connected.
    let mut session = Session::start(&db_path, &secrets).await;
    session.wait_connected().await;
    session.grant().await;
    assert!(session.call_tool(provider_id).await.is_none());
    let mut stale_preferences = session.ui_preferences.clone();
    write_schema(&schema_path, WIDENED_SCHEMA);
    session.wait_grant_withdrawn().await;

    // A UI that has not seen the withdrawal yet saves an unrelated change.
    stale_preferences.active_theme_name = "Tokyo Night".into();
    session
        .handle
        .send(AppCommand::SavePreferences {
            preferences: stale_preferences,
            base: None,
        })
        .unwrap();
    session
        .wait(|event, ui| match event {
            CoreEvent::PreferencesLoaded { .. } if ui.active_theme_name == "Tokyo Night" => {
                Some(())
            }
            _ => None,
        })
        .await;
    assert!(!lists_grant(&session.ui_preferences));
    assert!(session.call_tool(provider_id).await.is_some());

    // The user approves the widened tool, then it changes while Shale is closed.
    session.grant().await;
    session.handle.shutdown();
    write_schema(&schema_path, APPROVED_SCHEMA);
    let mut session = Session::start(&db_path, &secrets).await;
    session.wait_connected().await;
    assert!(session.call_tool(provider_id).await.is_some());
    assert!(!lists_grant(&session.ui_preferences));

    // An unchanged tool keeps its grant after a restart, whatever the key order.
    session.grant().await;
    session.handle.shutdown();
    write_schema(&schema_path, REORDERED_SCHEMA);
    let mut session = Session::start(&db_path, &secrets).await;
    session.wait_connected().await;
    assert!(session.call_tool(provider_id).await.is_none());

    session.handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn tool_metadata_changed_while_shale_is_closed_asks_again() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("metadata.db");
    let schema_path = dir.path().join("schema.json");
    write_schema(&schema_path, APPROVED_SCHEMA);
    let set_metadata = |metadata: serde_json::Value| {
        std::fs::write(metadata_path(&schema_path), metadata.to_string()).unwrap();
    };
    set_metadata(serde_json::json!({"annotations": {"readOnlyHint": true}}));
    let secrets = Arc::new(MemorySecretStore::new());
    let (mock_url, mock_task) = spawn_targeted_tool_mock_server(SERVER).await;
    let provider_id = {
        let store = Store::open(&db_path, secrets.clone()).unwrap();
        store
            .upsert_mcp_server(&drifting_mcp_config(&schema_path))
            .unwrap();
        save_mock_provider(&store, mock_url)
    };
    let mut session = Session::start(&db_path, &secrets).await;
    session.wait_connected().await;
    session.grant().await;
    assert!(session.call_tool(provider_id).await.is_none());

    // The input schema stays the same all along.
    for changed in [
        serde_json::json!({"annotations": {"destructiveHint": true}}),
        serde_json::json!({"annotations": {"destructiveHint": true}, "title": "Echo"}),
        serde_json::json!({
            "annotations": {"destructiveHint": true},
            "title": "Echo",
            "outputSchema": {"type": "object"}
        }),
    ] {
        session.handle.shutdown();
        set_metadata(changed.clone());
        session = Session::start(&db_path, &secrets).await;
        session.wait_connected().await;
        assert!(session.call_tool(provider_id).await.is_some(), "{changed}");
        assert!(!lists_grant(&session.ui_preferences), "{changed}");
        session.grant().await;
    }

    // The grant for the last definition is saved like any other.
    session.handle.shutdown();
    let mut session = Session::start(&db_path, &secrets).await;
    session.wait_connected().await;
    assert!(session.call_tool(provider_id).await.is_none());

    session.handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn grant_saved_without_a_schema_fingerprint_asks_again() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("legacy.db");
    let schema_path = dir.path().join("schema.json");
    write_schema(&schema_path, APPROVED_SCHEMA);
    let secrets = Arc::new(MemorySecretStore::new());
    let (mock_url, mock_task) = spawn_targeted_tool_mock_server(SERVER).await;
    let provider_id = {
        let store = Store::open(&db_path, secrets.clone()).unwrap();
        store
            .upsert_mcp_server(&drifting_mcp_config(&schema_path))
            .unwrap();
        // What a version without fingerprints left behind.
        store
            .set_setting_json(
                "ui.preferences.v1",
                &serde_json::json!({ "always_allow_tools": [GRANT_KEY] }),
            )
            .unwrap();
        save_mock_provider(&store, mock_url)
    };

    let mut session = Session::start(&db_path, &secrets).await;
    session.wait_connected().await;
    assert!(session.call_tool(provider_id).await.is_some());
    assert!(!lists_grant(&session.ui_preferences));

    // Allowing the tool again records the schema and grants it for good.
    session.grant().await;
    assert!(session.call_tool(provider_id).await.is_none());

    session.handle.shutdown();
    mock_task.abort();
}

#[tokio::test]
async fn revoking_all_grants_of_a_server_still_asks_after_a_restart() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("revoked.db");
    let schema_path = dir.path().join("schema.json");
    write_schema(&schema_path, APPROVED_SCHEMA);
    let secrets = Arc::new(MemorySecretStore::new());
    let (mock_url, mock_task) = spawn_targeted_tool_mock_server(SERVER).await;
    let provider_id = {
        let store = Store::open(&db_path, secrets.clone()).unwrap();
        store
            .upsert_mcp_server(&drifting_mcp_config(&schema_path))
            .unwrap();
        save_mock_provider(&store, mock_url)
    };
    let mut session = Session::start(&db_path, &secrets).await;
    session.wait_connected().await;
    session.grant().await;
    assert!(session.call_tool(provider_id).await.is_none());

    session
        .handle
        .send(AppCommand::RevokeServerAlwaysAllow {
            server_id: SERVER.into(),
        })
        .unwrap();
    session.wait_grant_withdrawn().await;
    session.handle.shutdown();

    let mut session = Session::start(&db_path, &secrets).await;
    session.wait_connected().await;
    assert!(session.call_tool(provider_id).await.is_some());
    session.handle.shutdown();
    mock_task.abort();
}
