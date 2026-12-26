//! Hub identity: CallModule, ReportModuleHealth, and UnregisterModuleApi use the caller id.

#[cfg(unix)]
#[path = "common/ipc_harness.rs"]
mod ipc_harness;

use async_trait::async_trait;
use blvm_node::module::api::NodeApiImpl;
use blvm_node::module::api::hub::ModuleApiHub;
use blvm_node::module::api::node_api::with_current_module_id;
use blvm_node::module::inter_module::api::ModuleAPI;
use blvm_node::module::inter_module::registry::ModuleApiRegistry;
use blvm_node::module::inter_module::router::ModuleRouter;
use blvm_node::module::ipc::protocol::{MessageType, RequestMessage, RequestPayload};
use blvm_node::module::process::monitor::ModuleHealth;
use blvm_node::module::rpc::handler::ModuleRpcHandler;
use blvm_node::module::security::permissions::{Permission, PermissionSet};
use blvm_node::module::traits::ModuleError;
use blvm_node::rpc::errors::RpcError;
use blvm_node::rpc::server::RpcServer;
use blvm_node::storage::Storage;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

struct EchoHandler;

#[async_trait]
impl ModuleRpcHandler for EchoHandler {
    async fn handle(&self, params: Value) -> Result<Value, RpcError> {
        Ok(params)
    }
}

struct CallerApi {
    seen: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl ModuleAPI for CallerApi {
    async fn handle_request(
        &self,
        _method: &str,
        _params: &[u8],
        caller_module_id: &str,
    ) -> Result<Vec<u8>, ModuleError> {
        *self.seen.lock().unwrap() = Some(caller_module_id.to_string());
        Ok(caller_module_id.as_bytes().to_vec())
    }

    fn list_methods(&self) -> Vec<String> {
        vec!["whoami".to_string()]
    }

    fn api_version(&self) -> u32 {
        1
    }
}

#[tokio::test]
async fn hub_call_module_delivers_the_real_caller_id() {
    let dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(dir.path()).unwrap());
    let api_registry = Arc::new(ModuleApiRegistry::new());
    let router = Arc::new(ModuleRouter::new(Arc::clone(&api_registry)));
    let seen = Arc::new(Mutex::new(None));
    api_registry
        .register_api(
            "callee".to_string(),
            Arc::new(CallerApi {
                seen: Arc::clone(&seen),
            }),
        )
        .await
        .unwrap();
    let mut api = NodeApiImpl::new(storage);
    api.set_module_api_registry(api_registry, router);
    let mut hub = ModuleApiHub::new(Arc::new(api));

    let mut permissions = PermissionSet::new();
    permissions.add(Permission::CallModule);
    hub.register_module_permissions("caller-a".to_string(), permissions);

    let request = RequestMessage {
        correlation_id: 1,
        request_type: MessageType::CallModule,
        payload: RequestPayload::CallModule {
            target_module_id: Some("callee".to_string()),
            method: "whoami".to_string(),
            params: Vec::new(),
        },
    };
    let response = hub.handle_request("caller-a", request).await.unwrap();
    assert!(response.success, "{response:?}");
    assert_eq!(seen.lock().unwrap().as_deref(), Some("caller-a"));
}

#[tokio::test]
async fn hub_report_health_and_unregister_api_use_the_caller_id() {
    let dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(dir.path()).unwrap());
    let api_registry = Arc::new(ModuleApiRegistry::new());
    let router = Arc::new(ModuleRouter::new(Arc::clone(&api_registry)));
    let mut api = NodeApiImpl::new(storage);
    api.set_module_api_registry(Arc::clone(&api_registry), router);
    let mut hub = ModuleApiHub::new(Arc::new(api));

    let mut permissions = PermissionSet::new();
    permissions.add(Permission::ReportMetrics);
    permissions.add(Permission::RegisterModuleApi);
    hub.register_module_permissions("mod-a".to_string(), permissions);

    api_registry
        .register_api(
            "mod-a".to_string(),
            Arc::new(CallerApi {
                seen: Arc::new(Mutex::new(None)),
            }),
        )
        .await
        .unwrap();

    let health = RequestMessage {
        correlation_id: 1,
        request_type: MessageType::ReportModuleHealth,
        payload: RequestPayload::ReportModuleHealth {
            health: ModuleHealth::Healthy,
        },
    };
    let response = hub.handle_request("mod-a", health).await.unwrap();
    assert!(response.success, "{response:?}");

    let unregister = RequestMessage {
        correlation_id: 2,
        request_type: MessageType::UnregisterModuleApi,
        payload: RequestPayload::UnregisterModuleApi,
    };
    let response = hub.handle_request("mod-a", unregister).await.unwrap();
    assert!(response.success, "{response:?}");
    assert!(api_registry.get_api("mod-a").await.is_none());
}

#[tokio::test]
async fn hub_unregister_core_rpc_override_cannot_drop_another_modules_override() {
    let dir = TempDir::new().unwrap();
    let storage = Arc::new(Storage::new(dir.path()).unwrap());
    let rpc = Arc::new(RpcServer::new("127.0.0.1:0".parse().unwrap()));
    rpc.register_core_rpc_override(
        "analyzepsbt".into(),
        "alpha-id".into(),
        Arc::new(EchoHandler),
    )
    .await
    .unwrap();

    let mut api = NodeApiImpl::new(storage);
    api.set_rpc_server(Arc::clone(&rpc));
    let mut hub = ModuleApiHub::new(Arc::new(api));

    let mut permissions = PermissionSet::new();
    permissions.add(Permission::RegisterRpcEndpoint);
    hub.register_module_permissions("beta-id".to_string(), permissions);

    let request = RequestMessage {
        correlation_id: 1,
        request_type: MessageType::UnregisterCoreRpcOverride,
        payload: RequestPayload::UnregisterCoreRpcOverride {
            method: "analyzepsbt".to_string(),
        },
    };
    match hub.handle_request("beta-id", request).await {
        Ok(response) => assert!(!response.success, "{response:?}"),
        Err(err) => assert!(
            err.to_string().contains("alpha-id"),
            "unexpected unregister error: {err}"
        ),
    }
    match with_current_module_id(
        "probe".into(),
        rpc.unregister_core_rpc_override("analyzepsbt"),
    )
    .await
    {
        Err(err) if err.contains("alpha-id") => {}
        other => panic!("alpha should still own analyzepsbt: {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn ipc_call_module_bypass_delivers_the_real_caller_id() {
    use blvm_node::module::ipc::protocol::ResponsePayload;

    let dir = TempDir::new_in("/tmp").unwrap();
    let storage = Arc::new(Storage::new(dir.path().join("db")).unwrap());
    let api_registry = Arc::new(ModuleApiRegistry::new());
    let router = Arc::new(ModuleRouter::new(Arc::clone(&api_registry)));
    let seen = Arc::new(Mutex::new(None));
    api_registry
        .register_api(
            "callee".to_string(),
            Arc::new(CallerApi {
                seen: Arc::clone(&seen),
            }),
        )
        .await
        .unwrap();
    let mut api = NodeApiImpl::new(storage);
    api.set_module_api_registry(api_registry, router);
    let api = Arc::new(api);

    let hub = Arc::new(tokio::sync::Mutex::new(ModuleApiHub::new(Arc::clone(&api))));
    {
        let mut hub = hub.lock().await;
        let mut permissions = PermissionSet::new();
        permissions.add(Permission::CallModule);
        hub.register_module_permissions("caller-a".to_string(), permissions);
    }

    let (_sock_dir, socket_path) = ipc_harness::setup_ipc_socket();
    let hub_for_server = Arc::clone(&hub);
    let mut server_handle =
        ipc_harness::spawn_ipc_server_with(socket_path.clone(), api, move |server| {
            ipc_harness::issue_test_module(&server, "caller-a");
            server.with_api_hub(hub_for_server)
        });
    let mut client = ipc_harness::wait_bound_then_connect(&socket_path, &mut server_handle).await;

    let handshake = RequestMessage {
        correlation_id: client.next_correlation_id(),
        request_type: MessageType::Handshake,
        payload: RequestPayload::Handshake {
            module_id: "caller-a".to_string(),
            module_name: "caller-a".to_string(),
            version: "1.0.0".to_string(),
        },
    };
    let ack = client.request(handshake).await.unwrap();
    assert!(ack.success, "{ack:?}");

    let call = RequestMessage {
        correlation_id: client.next_correlation_id(),
        request_type: MessageType::CallModule,
        payload: RequestPayload::CallModule {
            target_module_id: Some("callee".to_string()),
            method: "whoami".to_string(),
            params: Vec::new(),
        },
    };
    let response = client.request(call).await.unwrap();
    assert!(response.success, "{response:?}");
    match response.payload {
        Some(ResponsePayload::ModuleApiResponse(bytes)) => {
            assert_eq!(bytes, b"caller-a");
        }
        other => panic!("expected ModuleApiResponse, got {other:?}"),
    }
    assert_eq!(seen.lock().unwrap().as_deref(), Some("caller-a"));
}
