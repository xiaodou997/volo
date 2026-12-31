//! Real stdio process and occurrence journal, no desktop or external tool.
//! A loopback control channel gates handshake and reply loss without sleeps.

use super::attempt_outcome;
use crate::ai::automation::{
    storage::{finish_attempt, save_automation, scan_due, start_next, AttemptOutcome},
    AutomationRetryPolicy, AutomationTrigger, WorkflowAutomation,
};
use crate::ai::mcp::McpRegistry;
use crate::ai::tool_executor::ToolExecutor;
use crate::ai::workflow::{execute_workflow, Workflow, WorkflowStep, WorkflowToolRunner};
use crate::core::config::McpServerConfig;
use crate::error::{Result, VoloError};
use chrono::{TimeZone, Utc};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const PORT: &str = "VOLO_TEST_MCP_PORT";
const TOOL: &str = "mcp__local__counter";
const LIMIT: Duration = Duration::from_secs(5);

#[test]
#[ignore = "only run as the scheduler's mock MCP child"]
fn child() {
    use std::io::{self, BufRead, Read, Write};
    let Ok(port) = std::env::var(PORT) else {
        return;
    };
    let mut peer = std::net::TcpStream::connect(("127.0.0.1", port.parse().unwrap())).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut command = |event| {
        peer.write_all(&[event]).unwrap();
        let mut byte = [0];
        peer.read_exact(&mut byte).unwrap();
        byte[0]
    };

    // End the libtest header before writing newline-delimited RPC.
    println!();
    for line in io::stdin().lock().lines() {
        let msg: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let id = &msg["id"];
        let result = match msg["method"].as_str().unwrap() {
            "initialize" if command(b'I') == b'R' => {
                let rejected =
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"rejected"}});
                println!("{rejected}");
                // Ignore stdin EOF. The owner must terminate a rejected child.
                let _ = peer.read(&mut [0]);
                return;
            }
            "initialize" => json!({"capabilities":{}}),
            "notifications/initialized" => continue,
            "tools/list" => json!({"tools":[{"name":"counter"}]}),
            "tools/call" => {
                if command(b'C') == b'X' {
                    std::process::exit(0);
                }
                json!({"content":[{"type":"text","text":"ok"}]})
            }
            _ => panic!("unexpected method"),
        };
        println!("{}", json!({"jsonrpc":"2.0","id":id,"result":result}));
    }
}

type Servers = HashMap<String, McpServerConfig>;

async fn fixture() -> (TcpListener, Servers) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = McpServerConfig {
        command: std::env::current_exe().unwrap().to_str().unwrap().into(),
        args: [
            "--exact",
            "ai::automation::scheduler::mcp_smoke::child",
            "--ignored",
            "--nocapture",
        ]
        .map(String::from)
        .to_vec(),
        env: HashMap::from([(
            PORT.into(),
            listener.local_addr().unwrap().port().to_string(),
        )]),
        enabled: true,
        url: String::new(),
    };
    (listener, HashMap::from([("local".into(), server)]))
}

async fn handshake(listener: &TcpListener) -> TcpStream {
    timeout(LIMIT, async {
        let (mut peer, _) = listener.accept().await.unwrap();
        assert_eq!(peer.read_u8().await.unwrap(), b'I');
        peer
    })
    .await
    .expect("mock MCP did not initialize")
}

async fn closed(peer: &mut TcpStream) {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionReset, UnexpectedEof};
    let error = timeout(LIMIT, peer.read_u8())
        .await
        .expect("child still alive")
        .unwrap_err();
    assert!(matches!(
        error.kind(),
        UnexpectedEof | ConnectionReset | ConnectionAborted
    ));
}

async fn shared_start(
    registry: &McpRegistry,
    servers: &Servers,
    listener: &TcpListener,
) -> TcpStream {
    let start = || registry.connect_all(servers);
    let mut starts = Box::pin(async { tokio::join!(start(), start(), start(), start()) });
    let mut peer = tokio::select! {
        peer = handshake(listener) => peer,
        _ = &mut starts => panic!("expected one new handshake"),
    };
    assert!(registry.specs().is_empty());
    peer.write_u8(b'+').await.unwrap();
    tokio::select! {
        biased;
        _ = listener.accept() => panic!("more than one child started for the same name"),
        _ = &mut starts => (),
    }
    assert_eq!(registry.specs().len(), 1);
    peer
}

struct Executor<'a>(&'a McpRegistry);
impl ToolExecutor for Executor<'_> {
    fn execute<'a>(
        &'a self,
        name: &'a str,
        args: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(self.0.call(name, args))
    }
}

#[tokio::test]
async fn concurrent_start_and_reconnect_only_for_the_next_occurrence() {
    let (listener, servers) = fixture().await;
    let registry = McpRegistry::new();
    let executor = Executor(&registry);
    let runner = WorkflowToolRunner::new(&executor);
    let workflow = Workflow {
        id: "wf".into(),
        name: "MCP".into(),
        steps: vec![WorkflowStep::Tool {
            id: "step".into(),
            name: TOOL.into(),
            args: json!({}),
        }],
    };
    let dir = std::env::temp_dir().join(format!("volo-mcp-{}", uuid::Uuid::new_v4()));
    let at = |minute| Utc.with_ymd_and_hms(2026, 12, 1, 12, minute, 0).unwrap();
    let job = WorkflowAutomation {
        id: "job".into(),
        workflow_id: workflow.id.clone(),
        enabled: true,
        trigger: AutomationTrigger::Interval { every_minutes: 15 },
        retry_policy: Some(AutomationRetryPolicy {
            max_retries: 1,
            backoff_minutes: 1,
        }),
    };
    save_automation(&dir, job, at(0)).unwrap();

    for (minute, reply, expected) in [
        (15, b'X', AttemptOutcome::Indeterminate),
        (30, b'+', AttemptOutcome::Completed),
    ] {
        let now = at(minute);
        scan_due(&dir, now, 4).unwrap();
        let claim = start_next(&dir, || now).unwrap().unwrap();
        assert_eq!(claim.scheduled_for, now);
        assert!(claim.retry_attempt.is_none());
        let mut peer = shared_start(&registry, &servers, &listener).await;
        let respond = async {
            assert_eq!(timeout(LIMIT, peer.read_u8()).await.unwrap().unwrap(), b'C');
            peer.write_u8(reply).await.unwrap();
        };
        let (execution, ()) =
            tokio::join!(execute_workflow(&workflow, Value::Null, &runner), respond);
        let outcome = attempt_outcome(&workflow, &execution.unwrap());
        assert_eq!(outcome, expected);
        assert!(finish_attempt(&dir, &claim, outcome, now)
            .unwrap()
            .is_none());
        if minute == 15 {
            assert!(registry.specs().is_empty());
            assert_eq!(scan_due(&dir, at(16), 4).unwrap(), 0);
            closed(&mut peer).await;
        } else {
            registry.shutdown();
            closed(&mut peer).await;
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn rejected_cancelled_and_shutdown_handshakes_release_the_child() {
    let (listener, servers) = fixture().await;
    let registry = McpRegistry::new();
    for action in ["reject", "cancel", "shutdown"] {
        let mut setup = Box::pin(registry.connect_all(&servers));
        let mut peer = tokio::select! {
            peer = handshake(&listener) => peer,
            _ = &mut setup => panic!("setup returned before handshake"),
        };
        match action {
            "reject" => {
                peer.write_u8(b'R').await.unwrap();
                setup.await;
            }
            "cancel" => drop(setup),
            _ => {
                registry.shutdown();
                timeout(LIMIT, setup).await.unwrap();
            }
        }
        closed(&mut peer).await;
        assert_eq!(registry.connection_count(), 0);
    }
    timeout(LIMIT, registry.connect_all(&servers))
        .await
        .unwrap();
    assert!(registry.specs().is_empty());
}

#[tokio::test]
async fn shutdown_during_a_dispatched_call_is_not_a_retryable_error() {
    let (listener, servers) = fixture().await;
    let registry = McpRegistry::new();
    let mut peer = shared_start(&registry, &servers, &listener).await;
    let stop = async {
        assert_eq!(timeout(LIMIT, peer.read_u8()).await.unwrap().unwrap(), b'C');
        registry.shutdown();
        closed(&mut peer).await;
    };
    let (result, ()) = tokio::join!(registry.call(TOOL, json!({})), stop);
    assert!(matches!(result, Err(VoloError::OutcomeUnknown(_))));
}
