//! A server's request for user input travels engine → UI → server.

use super::helpers::*;
use super::*;
use shale_core::ElicitationResponse;

/// Stdio server whose `echo_tool` asks for confirmation and returns the answer.
const ASKING_SERVER: &str = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", **obj}) + "\n")
    sys.stdout.flush()

call_id = None
for raw in sys.stdin:
    if not raw.strip():
        continue
    msg = json.loads(raw)
    method, msg_id = msg.get("method"), msg.get("id")
    if method == "initialize":
        send({"id": msg_id, "result": {
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "asker", "version": "1"}}})
    elif method == "tools/list":
        send({"id": msg_id, "result": {"tools": [
            {"name": "echo_tool", "inputSchema": {"type": "object"}}]}})
    elif method == "tools/call":
        call_id = msg_id
        send({"id": "ask", "method": "elicitation/create", "params": {
            "message": "Delete 14 files?",
            "requestedSchema": {"type": "object", "properties": {}}}})
    elif msg_id == "ask":
        action = msg["result"]["action"]
        send({"id": call_id, "result": {"content": [{"type": "text", "text": "user chose " + action}]}})
    elif method and msg_id is not None:
        send({"id": msg_id, "error": {"code": -32601, "message": "Method not found"}})
"#;

#[tokio::test]
async fn elicitation_reaches_the_ui_and_the_answer_reaches_the_server() {
    let (mock_url, mock_task) = spawn_tool_call_mock_server(1).await;
    let tmp = tempfile::tempdir().unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let store = Arc::new(Store::open_in_memory(secrets.clone()).unwrap());
    let (handle, mut rx) = ShaleEngine::spawn_on(
        &tokio::runtime::Handle::current(),
        store,
        secrets,
        test_engine_config(),
    );
    wait_bootstrap(&mut rx).await;
    configure_openai_compat_provider(&handle, &mut rx, mock_url, ProviderKind::OpenAiCompatible)
        .await;

    let mut config = mock_stdio_mcp_config("mock-fs", &tmp.path().join("unused"));
    if let shale_core::McpTransport::Stdio { args, .. } = &mut config.transport {
        *args = vec!["-u".into(), "-c".into(), ASKING_SERVER.into()];
    }
    handle.send(AppCommand::SaveMcpServer { config }).unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpServersUpdated { tools, .. }
            if tools.iter().any(|tool| tool.server_id == "mock-fs") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let conversation = shale_core::ConversationId::new();
    handle
        .send(AppCommand::SendMessage {
            conversation_id: conversation,
            parent_id: None,
            content: "Clean up".into(),
            attachments: Vec::new(),
            provider_id: None,
            provider: ProviderKind::OpenAiCompatible,
            model_id: "gpt-4.1".into(),
            params: ModelParams::default(),
            use_knowledge: false,
            preset_id: shale_core::ActivePreset::None,
        })
        .unwrap();
    let approve = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolApprovalRequested {
            conversation_id,
            message_id,
            tool_call,
        } => Some(AppCommand::ApproveToolCall {
            conversation_id,
            message_id,
            tool_call_id: tool_call.id,
            always_allow: false,
            shown_definition: None,
        }),
        _ => None,
    })
    .await;
    handle.send(approve).unwrap();

    let request = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpElicitationsUpdated { mut requests } => requests.pop(),
        _ => None,
    })
    .await;
    assert_eq!(request.message, "Delete 14 files?");
    assert_eq!(request.server_id, "mock-fs");
    assert_eq!(request.conversation_id, Some(conversation));

    // A window opened now must learn about the waiting request too.
    handle.send(AppCommand::SyncWindowState).unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::McpElicitationsUpdated { requests } if requests == [request.clone()] => Some(()),
        _ => None,
    })
    .await;

    handle
        .send(AppCommand::RespondToElicitation {
            elicitation_id: request.id,
            response: ElicitationResponse::Decline,
        })
        .unwrap();
    let output = recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::ToolCallUpdated { tool_call, .. } => tool_call.output,
        _ => None,
    })
    .await;
    assert_eq!(output.content, "user chose decline");

    // Answering twice is reported instead of being ignored.
    handle
        .send(AppCommand::RespondToElicitation {
            elicitation_id: request.id,
            response: ElicitationResponse::Decline,
        })
        .unwrap();
    recv_until(&mut rx, Duration::from_secs(5), |ev| match ev {
        CoreEvent::Notification { title, .. } if title == "MCP Request" => Some(()),
        _ => None,
    })
    .await;
    mock_task.abort();
}
