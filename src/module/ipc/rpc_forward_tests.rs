use super::*;
use crate::module::ipc::client::ModuleIpcClient;
use crate::module::ipc::protocol::MessageType;
use crate::module::rpc::handler::ModuleRpcHandler;
use crate::module::rpc::ipc_handler::IpcRpcHandler;
use crate::rpc::errors::RpcError;
use serde_json::{Value, json};
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

struct Server {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    ipc: ModuleIpcHandle,
    task: tokio::task::JoinHandle<Result<(), ModuleError>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn start() -> Server {
    let dir = tempfile::TempDir::new_in("/tmp").unwrap();
    let socket = dir.path().join("s.sock");
    let storage = Arc::new(crate::storage::Storage::new(dir.path()).unwrap());
    let api = Arc::new(crate::module::api::node_api::NodeApiImpl::new(storage));
    let server = ModuleIpcServer::new(&socket);
    let ipc = server.handle();
    let task = tokio::spawn(async move { server.start(api).await });
    tokio::time::timeout(WAIT, async {
        while !socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    Server {
        _dir: dir,
        socket,
        ipc,
        task,
    }
}

async fn connect(server: &Server, name: &str) -> (String, ModuleIpcClient) {
    let id = format!("{name}_{}", "ab".repeat(16));
    server.ipc.issue_module_id(&id);
    server.ipc.record_module_pid(&id, std::process::id());
    // Channel removal happens before the session claim is released. Retry
    // handshake until that claim is gone.
    let mut client = tokio::time::timeout(WAIT, async {
        loop {
            let mut client = ModuleIpcClient::connect(&server.socket).await.unwrap();
            let correlation_id = client.next_correlation_id();
            match client
                .request(RequestMessage {
                    correlation_id,
                    request_type: MessageType::Handshake,
                    payload: RequestPayload::Handshake {
                        module_id: id.clone(),
                        module_name: name.to_string(),
                        version: "0.0.0".to_string(),
                    },
                })
                .await
            {
                Ok(response) if response.success => return client,
                Ok(response)
                    if response.error.as_deref()
                        == Some("module already has an active IPC session") =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok(response) => panic!("{:?}", response.error),
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(WAIT, async {
        while server.ipc.get_rpc_channel(&id).await.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    (id, client)
}

async fn handler(server: &Server, id: &str, method: &str) -> Arc<IpcRpcHandler> {
    let channel = server.ipc.get_rpc_channel(id).await.unwrap();
    Arc::new(IpcRpcHandler::new(id.into(), method.into(), channel))
}

type Call = tokio::task::JoinHandle<Result<Value, RpcError>>;

fn call(handler: &Arc<IpcRpcHandler>) -> Call {
    let handler = Arc::clone(handler);
    tokio::spawn(async move { handler.handle(json!(["arg", 7, {"k": null}])).await })
}

async fn outcome(call: Call) -> Result<Value, RpcError> {
    tokio::time::timeout(WAIT, call).await.unwrap().unwrap()
}

async fn receive(client: &mut ModuleIpcClient) -> InvocationMessage {
    let message = tokio::time::timeout(WAIT, client.receive_message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match message {
        ModuleMessage::Invocation(invocation) => invocation,
        other => panic!("expected an invocation, got {other:?}"),
    }
}

async fn reply(client: &mut ModuleIpcClient, correlation_id: u64, value: Value) {
    client
        .send_invocation_result(InvocationResultMessage {
            correlation_id,
            success: true,
            payload: Some(InvocationResultPayload::Rpc(value)),
            error: None,
        })
        .await
        .unwrap();
}

#[test]
fn rpc_json_survives_the_wire_encoding() {
    let value = json!({"a": [1, -2.5, "x", true, null]});
    let message = ModuleMessage::Invocation(InvocationMessage {
        correlation_id: 1,
        invocation_type: InvocationType::Rpc {
            method: "m".into(),
            params: value.clone(),
        },
    });
    let bytes = bincode::serialize(&message).unwrap();
    match crate::module::ipc::deserialize_module_ipc(&bytes).unwrap() {
        ModuleMessage::Invocation(InvocationMessage {
            invocation_type: InvocationType::Rpc { params, .. },
            ..
        }) => assert_eq!(params, value),
        other => panic!("unexpected {other:?}"),
    }

    let payload = InvocationResultPayload::Rpc(value.clone());
    let bytes = bincode::serialize(&payload).unwrap();
    match crate::module::ipc::deserialize_module_ipc(&bytes).unwrap() {
        InvocationResultPayload::Rpc(decoded) => assert_eq!(decoded, value),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(
        serde_json::to_value(&payload).unwrap(),
        json!({"Rpc": value})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_calls_each_get_their_own_reply() {
    let server = start().await;
    let (id, mut client) = connect(&server, "rpcfwd").await;
    let (_, mut other) = connect(&server, "rpcother").await;
    let first = call(&handler(&server, &id, "first").await);
    let second = call(&handler(&server, &id, "second").await);
    let cli = {
        let (ipc, id) = (server.ipc.clone(), id.clone());
        tokio::spawn(async move {
            let invocation = InvocationType::Cli {
                subcommand: "cli".into(),
                args: Vec::new(),
            };
            ipc.invoke_hosted(&id, invocation, WAIT).await
        })
    };

    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(receive(&mut client).await);
    }
    let ids: HashSet<u64> = seen.iter().map(|i| i.correlation_id).collect();
    assert_eq!(ids.len(), 3);

    for invocation in &seen {
        reply(&mut other, invocation.correlation_id, json!("forged")).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    for invocation in seen.into_iter().rev() {
        let name = match invocation.invocation_type {
            InvocationType::Rpc { method, params } => {
                assert_eq!(params, json!(["arg", 7, {"k": null}]));
                method
            }
            InvocationType::Cli { subcommand, .. } => subcommand,
            other => panic!("unexpected {other:?}"),
        };
        reply(&mut client, invocation.correlation_id, json!(name)).await;
    }
    assert_eq!(outcome(first).await.unwrap(), json!("first"));
    assert_eq!(outcome(second).await.unwrap(), json!("second"));
    let cli = cli.await.unwrap().unwrap();
    assert!(matches!(cli.payload, Some(InvocationResultPayload::Rpc(v)) if v == json!("cli")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_reply_does_not_answer_the_next_call() {
    let server = start().await;
    let (id, mut client) = connect(&server, "rpclate").await;
    let handler = handler(&server, &id, "m").await;
    let abandoned = call(&handler);
    let old = receive(&mut client).await;
    abandoned.abort();
    let _ = abandoned.await;

    let next = call(&handler);
    let new = receive(&mut client).await;
    reply(&mut client, old.correlation_id, json!("old")).await;
    reply(&mut client, new.correlation_id, json!("new")).await;
    assert_eq!(outcome(next).await.unwrap(), json!("new"));
}

#[tokio::test(flavor = "multi_thread")]
async fn disconnect_and_shutdown_fail_waiting_calls() {
    let server = start().await;
    let (id, mut client) = connect(&server, "rpcgone").await;
    let gone = handler(&server, &id, "m").await;
    let waiting = call(&gone);
    receive(&mut client).await;
    drop(client);
    let error = outcome(waiting).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("Module disconnected"),
        "{error:?}"
    );
    assert!(outcome(call(&gone)).await.is_err());

    let (id, mut client) = connect(&server, "rpcstop").await;
    let waiting = call(&handler(&server, &id, "m").await);
    receive(&mut client).await;
    server.task.abort();
    let error = outcome(waiting).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("Module disconnected"),
        "{error:?}"
    );
}

#[tokio::test]
async fn the_forwarder_forgets_abandoned_calls() {
    let (requests, rx) = mpsc::unbounded_channel();
    let (outgoing, mut sent) = mpsc::unbounded_channel();
    let forwarder = RpcForwarder::spawn(rx, outgoing, Arc::new(AtomicU64::new(10)));

    let (tx, abandoned) = mpsc::unbounded_channel();
    requests.send((0, "m".into(), Value::Null, tx)).unwrap();
    sent.recv().await.unwrap();
    drop(abandoned);

    let (tx, mut live) = mpsc::unbounded_channel();
    requests.send((0, "m".into(), Value::Null, tx)).unwrap();
    sent.recv().await.unwrap();
    let ids: Vec<u64> = lock_pending_rpc(&forwarder.pending)
        .waiting
        .keys()
        .copied()
        .collect();
    assert_eq!(ids, vec![11]);

    drop(forwarder);
    assert!(live.recv().await.is_none());
}

#[test]
fn every_json_shape_round_trips_in_both_encodings() {
    for value in [
        Value::Null,
        json!([]),
        json!({}),
        json!("quote \" and \u{1F600}\n"),
        json!(u64::MAX),
        json!(i64::MIN),
        json!(0.1),
    ] {
        let invocation = InvocationType::Rpc {
            method: "m".into(),
            params: value.clone(),
        };
        let wire = bincode::serialize(&invocation).unwrap();
        let text = serde_json::to_value(&invocation).unwrap();
        assert_eq!(text["Rpc"]["params"], value);
        for decoded in [
            crate::module::ipc::deserialize_module_ipc::<InvocationType>(&wire).unwrap(),
            serde_json::from_value(text).unwrap(),
        ] {
            assert!(matches!(decoded, InvocationType::Rpc { params, .. } if params == value));
        }
        let payload = InvocationResultPayload::Rpc(value.clone());
        let wire = bincode::serialize(&payload).unwrap();
        let text = serde_json::to_string(&payload).unwrap();
        for decoded in [
            crate::module::ipc::deserialize_module_ipc::<InvocationResultPayload>(&wire).unwrap(),
            serde_json::from_str(&text).unwrap(),
        ] {
            assert!(matches!(decoded, InvocationResultPayload::Rpc(v) if v == value));
        }
    }
}

#[test]
fn malformed_json_text_is_a_decode_error() {
    let wire = bincode::serialize(&(1u32, "m", "{not json")).unwrap();
    assert!(crate::module::ipc::deserialize_module_ipc::<InvocationType>(&wire).is_err());
    let wire = bincode::serialize(&(1u32, "{not json")).unwrap();
    assert!(crate::module::ipc::deserialize_module_ipc::<InvocationResultPayload>(&wire).is_err());
}

#[test]
fn other_invocations_keep_their_encoding() {
    let cli = InvocationType::Cli {
        subcommand: "c".into(),
        args: vec!["a".into()],
    };
    assert_eq!(
        bincode::serialize(&cli).unwrap(),
        bincode::serialize(&(0u32, "c", vec!["a"])).unwrap()
    );
    assert_eq!(
        bincode::serialize(&InvocationResultPayload::ModuleApi(vec![7])).unwrap(),
        bincode::serialize(&(2u32, vec![7u8])).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_and_malformed_replies_become_errors() {
    let server = start().await;
    let (id, mut client) = connect(&server, "rpcerr").await;
    let handler = handler(&server, &id, "m").await;
    for (success, payload, error, expected) in [
        (false, None, Some("boom"), "boom"),
        (false, None, None, "Unknown error"),
        (true, None, None, "No RPC payload"),
        (
            true,
            Some(InvocationResultPayload::ModuleApi(vec![1])),
            None,
            "Wrong payload type",
        ),
    ] {
        let pending = call(&handler);
        let invocation = receive(&mut client).await;
        client
            .send_invocation_result(InvocationResultMessage {
                correlation_id: invocation.correlation_id,
                success,
                payload,
                error: error.map(str::to_string),
            })
            .await
            .unwrap();
        assert_eq!(outcome(pending).await.unwrap_err().message, expected);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reconnected_module_gets_a_fresh_channel() {
    let server = start().await;
    let (id, client) = connect(&server, "rpcagain").await;
    let old = handler(&server, &id, "m").await;
    drop(client);
    tokio::time::timeout(WAIT, async {
        while server.ipc.get_rpc_channel(&id).await.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let (_, mut client) = connect(&server, "rpcagain").await;
    assert!(outcome(call(&old)).await.is_err());
    let pending = call(&handler(&server, &id, "m").await);
    let invocation = receive(&mut client).await;
    reply(&mut client, invocation.correlation_id, json!("again")).await;
    assert_eq!(outcome(pending).await.unwrap(), json!("again"));
}

#[tokio::test(flavor = "multi_thread")]
async fn invoke_rpc_shares_ids_with_forwarded_calls() {
    let dir = tempfile::TempDir::new_in("/tmp").unwrap();
    let socket = dir.path().join("s.sock");
    let storage = Arc::new(crate::storage::Storage::new(dir.path()).unwrap());
    let api = Arc::new(crate::module::api::node_api::NodeApiImpl::new(storage));
    let ipc_server = Arc::new(ModuleIpcServer::new(&socket));
    let running = Arc::clone(&ipc_server);
    let task = tokio::spawn(async move { running.start(api).await });
    while !socket.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let server = Server {
        _dir: dir,
        socket,
        ipc: ipc_server.handle(),
        task,
    };
    let (id, mut client) = connect(&server, "rpcboth").await;
    server
        .ipc
        .register_cli_spec(
            id.clone(),
            CliSpec {
                version: 1,
                name: "rpcboth".into(),
                about: None,
                subcommands: Vec::new(),
            },
        )
        .await;

    let forwarded = call(&handler(&server, &id, "forwarded").await);
    let first = receive(&mut client).await;
    let direct = {
        let ipc_server = Arc::clone(&ipc_server);
        tokio::spawn(async move { ipc_server.invoke_rpc("rpcboth", "direct", json!([1])).await })
    };
    let second = receive(&mut client).await;
    assert_ne!(first.correlation_id, second.correlation_id);
    reply(&mut client, second.correlation_id, json!("direct")).await;
    reply(&mut client, first.correlation_id, json!("forwarded")).await;
    assert_eq!(direct.await.unwrap().unwrap(), json!("direct"));
    assert_eq!(outcome(forwarded).await.unwrap(), json!("forwarded"));
}

#[tokio::test]
async fn the_forwarder_assigns_ids_and_stops_on_a_closed_link() {
    let (requests, rx) = mpsc::unbounded_channel();
    let (outgoing, mut sent) = mpsc::unbounded_channel();
    let forwarder = RpcForwarder::spawn(rx, outgoing, Arc::new(AtomicU64::new(10)));
    let mut replies = Vec::new();
    for expected in [10, 11] {
        let (tx, rx) = mpsc::unbounded_channel();
        replies.push(rx);
        requests.send((1, "m".into(), Value::Null, tx)).unwrap();
        let bytes = sent.recv().await.unwrap();
        let ModuleMessage::Invocation(invocation) =
            crate::module::ipc::deserialize_module_ipc(&bytes).unwrap()
        else {
            panic!("expected an invocation");
        };
        assert_eq!(invocation.correlation_id, expected);
    }
    assert!(forwarder.take(1).is_none());
    assert!(forwarder.take(10).is_some());
    assert!(forwarder.take(10).is_none());

    drop(sent);
    let (tx, mut rx) = mpsc::unbounded_channel();
    requests.send((1, "m".into(), Value::Null, tx)).unwrap();
    assert!(
        tokio::time::timeout(WAIT, rx.recv())
            .await
            .unwrap()
            .is_none()
    );
    assert!(forwarder.take(12).is_none());
    assert!(requests.is_closed());
}

#[tokio::test]
async fn closing_the_forwarder_twice_is_harmless() {
    let (requests, rx) = mpsc::unbounded_channel();
    let (outgoing, mut sent) = mpsc::unbounded_channel();
    let forwarder = RpcForwarder::spawn(rx, outgoing, Arc::new(AtomicU64::new(1)));
    let (tx, mut reply) = mpsc::unbounded_channel();
    requests.send((0, "m".into(), Value::Null, tx)).unwrap();
    sent.recv().await.unwrap();
    forwarder.close();
    forwarder.close();
    assert!(reply.recv().await.is_none());
    assert!(forwarder.take(1).is_none());
    tokio::time::timeout(WAIT, requests.closed()).await.unwrap();
}
