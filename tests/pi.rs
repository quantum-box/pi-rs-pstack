//! Real parent and child workbenches talking to a manually driven loopback
//! model. Leaving a child request unanswered proves the parent can progress.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use serde_json::{Value, json};

struct Request {
    body: Value,
    socket: TcpStream,
}

impl Request {
    fn last(&self) -> String {
        self.body["messages"].as_array().unwrap().last().unwrap()["content"].to_string()
    }

    fn has_tool(&self, name: &str) -> bool {
        self.body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == name))
    }

    fn answer(mut self, delta: Value, finish: &str) {
        let chunk = |delta: Value, reason: Value| {
            json!({
                "id":"test","object":"chat.completion.chunk","model":"parent",
                "choices":[{"index":0,"delta":delta,"finish_reason":reason}]
            })
        };
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            chunk(delta, Value::Null),
            chunk(json!({}), json!(finish))
        );
        write!(
            self.socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        ).unwrap();
    }

    fn say(self, text: &str) {
        self.answer(json!({"role":"assistant","content":text}), "stop");
    }

    fn call(self, name: &str, args: Value) {
        let n = self.body["messages"].as_array().unwrap().len();
        self.answer(
            json!({
                "role":"assistant",
                "tool_calls":[{"index":0,"id":format!("call_{n}"),"type":"function",
                               "function":{"name":name,"arguments":args.to_string()}}]
            }),
            "tool_calls",
        );
    }

    fn id(&self) -> String {
        let content = self.last();
        let (_, rest) = content
            .split_once("task_id: ")
            .unwrap_or_else(|| panic!("{content}"));
        let id = &rest[..36];
        assert!(uuid::Uuid::parse_str(id).is_ok());
        id.to_string()
    }
}

struct Case {
    pi: Child,
    address: SocketAddr,
    requests: Receiver<Request>,
    root: tempfile::TempDir,
}

impl Case {
    fn start(extra: &[&str]) -> Self {
        Self::configured(extra, false)
    }

    fn configured(extra: &[&str], from_settings: bool) -> Self {
        Self::prompt(extra, from_settings, "delegate")
    }

    fn prompt(extra: &[&str], from_settings: bool, prompt: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, requests) = channel();
        std::thread::spawn(move || {
            for connection in listener.incoming() {
                let Ok(mut socket) = connection else { return };
                socket
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if !matches!(reader.read_line(&mut line), Ok(n) if n > 0) {
                        return;
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                if length == 0 {
                    let _ = write!(
                        socket,
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    continue;
                }
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                let body = serde_json::from_slice(&bytes).unwrap();
                if tx.send(Request { body, socket }).is_err() {
                    break;
                }
            }
        });
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let agents = home.join("pstack/agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::create_dir_all(home.join("agents")).unwrap();
        std::fs::write(
            home.join("agents/worker.md"),
            "---\nname: worker\ndescription: Custom worker\nmodel: fake/other\ntools: [read, bash]\n---\nInspect the project.",
        ).unwrap();
        std::fs::write(
            agents.join("poteto-agent.md"),
            "---\nname: poteto-agent\ndescription: Test delegate\n---\nTest delegate instruction",
        )
        .unwrap();
        std::fs::write(
            agents.join("comment-sicko.md"),
            "---\nname: comment-sicko\ndescription: Test reviewer\n---\nTest reviewer instruction",
        )
        .unwrap();
        let skills = home.join("pstack/skills/poteto-mode");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(
            skills.join("SKILL.md"),
            "---\nname: poteto-mode\ndescription: Test pstack skill\n---\nTest mode",
        )
        .unwrap();
        let test_skill = home.join("pstack/skills/tdd");
        std::fs::create_dir_all(&test_skill).unwrap();
        std::fs::write(
            test_skill.join("SKILL.md"),
            "---\r\nname: tdd\r\ndescription: Check tests\r\ndisable-model-invocation: true\r\n---\r\nRegression workflow",
        ).unwrap();
        std::fs::write(home.join("models.json"), json!({"providers":{"fake":{
            "baseUrl":format!("http://{address}/v1"),"api":"openai-completions","apiKey":"fixture",
            "models":[{"id":"parent"},{"id":"other"}]
        }}}).to_string()).unwrap();
        let extensions: &[&str] = if from_settings {
            std::fs::write(
                home.join("settings.json"),
                json!({"packages":[env!("CARGO_BIN_EXE_pi-rs-pstack")]}).to_string(),
            )
            .unwrap();
            &[]
        } else {
            &[
                "--no-extensions",
                "--extension",
                env!("CARGO_BIN_EXE_pi-rs-pstack"),
            ]
        };
        let pi = Command::new(std::env::var_os("PSTACK_TEST_PI").unwrap_or_else(|| "pi".into()))
            .current_dir(root.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("PI_RS_HOME", &home)
            .env("HOME", &home)
            .env("PSTACK_HOME", home.join("pstack"))
            .args([
                "--provider",
                "fake",
                "--model",
                "parent",
                "--print",
                "--no-session",
                "--offline",
                "--no-trust",
                "--no-mcp",
            ])
            .args(extensions)
            .args(extra)
            .arg(prompt)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            pi,
            address,
            requests,
            root,
        }
    }

    fn next(&mut self) -> Request {
        self.requests
            .recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|err| {
                let mut errors = String::new();
                if self.pi.try_wait().unwrap().is_some() {
                    self.pi
                        .stderr
                        .take()
                        .unwrap()
                        .read_to_string(&mut errors)
                        .unwrap();
                }
                panic!("Missing model request: {err}. {errors}");
            })
    }

    fn finish(mut self) {
        for _ in 0..500 {
            if let Some(status) = self.pi.try_wait().unwrap() {
                let mut output = String::new();
                self.pi
                    .stdout
                    .take()
                    .unwrap()
                    .read_to_string(&mut output)
                    .unwrap();
                assert!(
                    status.success() && output.contains("all done"),
                    "{status} {output}"
                );
                return;
            }
            assert!(
                self.requests.try_recv().is_err(),
                "unexpected extra inference"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("Pi did not finish");
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = self.pi.kill();
        let _ = self.pi.wait();
        let _ = TcpStream::connect(self.address);
    }
}

fn pair(case: &mut Case) -> (Request, Request) {
    let first = case.next();
    let second = case.next();
    if first.has_tool("Task") {
        (first, second)
    } else {
        (second, first)
    }
}

#[test]
fn background_poll_join_and_resume_share_only_the_child_journal() {
    let mut case = Case::start(&[]);
    let start = case.next();
    assert!(start.has_tool("Await") && start.has_tool("Task"));
    assert!(
        start.body["messages"]
            .to_string()
            .contains("Test pstack skill")
    );
    start.call("Task", json!({
        "description":"Inspect project", "prompt":"inspect this", "subagent_type":"poteto-agent",
        "readonly":true, "model":"not-a-pi-model", "run_in_background":true
    }));
    let (parent, child) = pair(&mut case);
    let id = parent.id();
    assert!(parent.last().contains("status: running"));
    assert!(parent.last().contains("Inherited the parent model"));
    assert_eq!(child.body["model"], "parent");
    assert!(child.last().contains("inspect this"));
    let context = child.body["messages"].to_string();
    assert!(
        context.contains("Test delegate instruction") && context.contains("poteto-mode/SKILL.md")
    );
    assert!(child.has_tool("read"));
    for name in ["edit", "write", "bash", "Task", "Await"] {
        assert!(!child.has_tool(name), "unexpected child tool {name}");
    }

    parent.call("Await", json!({"task_ids":[id],"timeout_seconds":0}));
    let poll = case.next();
    assert!(poll.last().contains("status: running"));
    poll.call("Task", json!({"resume":id,"prompt":"too soon"}));
    let busy = case.next();
    assert!(busy.last().contains("still running"));
    busy.call("Await", json!({}));
    child.call(
        "write",
        json!({"path":"denied.txt","content":"must not be written"}),
    );
    let denied = case.next();
    assert!(
        denied.last().contains("not registered or advertised"),
        "{}",
        denied.last()
    );
    assert!(!case.root.path().join("denied.txt").exists());
    denied.say("inspection complete");
    let collected = case.next();
    assert_eq!(collected.id(), id);
    assert!(collected.last().contains("inspection complete"));
    collected.call("Await", json!({"task_ids":[id,id]}));
    let again = case.next();
    assert_eq!(again.last().matches("inspection complete").count(), 1);
    again.call(
        "Task",
        json!({"prompt":"continue inspection","resume":id,"readonly":false}),
    );
    let resumed = case.next();
    assert!(resumed.last().contains("continue inspection"));
    assert!(
        resumed.body["messages"]
            .to_string()
            .contains("inspection complete")
    );
    assert!(!resumed.has_tool("write") && !resumed.has_tool("bash"));
    resumed.say("follow-up report");
    let report = case.next();
    assert_eq!(report.id(), id);
    assert!(report.last().contains("follow-up report"));
    report.call("Await", json!({}));
    let none = case.next();
    assert!(none.last().contains("No outstanding tasks"));
    none.say("all done");
    case.finish();
}

#[test]
fn two_outstanding_tasks_can_finish_in_reverse_order() {
    let mut case = Case::start(&[]);
    case.next()
        .call("Task", json!({"prompt":"first", "run_in_background":true}));
    let (parent, first) = pair(&mut case);
    let first_id = parent.id();
    assert!(first.last().contains("first"));
    parent.call("Task",json!({"prompt":"second","model":"fake/other","subagent_type":"Comment Sicko","run_in_background":true}));
    let (parent, second) = pair(&mut case);
    let second_id = parent.id();
    assert_ne!(first_id, second_id);
    assert!(second.last().contains("second"));
    assert_eq!(second.body["model"], "other");
    assert!(!second.has_tool("write") && !second.has_tool("bash"));
    parent.call("Await", json!({"task_ids":[second_id]}));
    second.say("second reply");
    let only_second = case.next();
    assert_eq!(only_second.id(), second_id);
    assert!(only_second.last().contains("second reply"));
    only_second.call("Await", json!({"timeout_seconds":0.01}));
    let pending = case.next();
    assert_eq!(pending.id(), first_id);
    assert!(pending.last().contains("running") && !pending.last().contains("second reply"));
    pending.call("Await", json!({"task_ids":[first_id,second_id]}));
    first.say("first reply");
    let both = case.next();
    assert!(both.last().find("first reply").unwrap() < both.last().find("second reply").unwrap());
    both.say("all done");
    case.finish();
}

#[test]
fn forgotten_background_completion_reaches_parent_once_before_exit() {
    let mut case = Case::start(&[]);
    case.next().call(
        "Task",
        json!({"prompt":"left running","run_in_background":true}),
    );
    let (parent, child) = pair(&mut case);
    let id = parent.id();
    parent.say("parent's first answer");
    child.say("previously uncollected");
    let follow_up = case.next();
    assert_eq!(follow_up.id(), id);
    assert!(follow_up.last().contains("previously uncollected"));
    follow_up.say("all done");
    case.finish();
}

#[test]
fn invalid_job_or_directory_never_launches_a_child() {
    let mut case = Case::start(&[]);
    let start = case.next();

    start.call("Await", json!({"task_ids":[uuid::Uuid::nil()]}));
    let missing = case.next();
    assert!(missing.last().contains("Unknown task_id"));
    missing.call("Task", json!({"prompt":"escape","cwd":".."}));
    let escape = case.next();
    assert!(escape.last().contains("inside this workspace"));
    escape.call(
        "Task",
        json!({"prompt":"anything","subagent_type":"../wrong"}),
    );
    let wrong = case.next();
    assert!(wrong.last().contains("Unknown agent"));
    wrong.say("all done");
    case.finish();
}

#[test]
fn a_failed_worker_has_a_terminal_report_and_does_not_block_future_tasks() {
    let mut case = Case::start(&[]);
    case.next().call(
        "Task",
        json!({"prompt":"will fail","run_in_background":true}),
    );
    let (parent, mut child) = pair(&mut case);
    let id = parent.id();
    parent.call("Await", json!({"task_ids":[id]}));
    let body =
        json!({"error":{"message":"fixture rejected","type":"invalid_request_error"}}).to_string();
    write!(child.socket, "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    drop(child);
    let report = case.next();
    assert_eq!(report.id(), id);
    assert!(
        report.last().contains("status: failed"),
        "{}",
        report.last()
    );
    report.call("Task", json!({"prompt":"a fresh task"}));
    case.next().say("fresh result");
    let fresh = case.next();
    assert_ne!(fresh.id(), id);
    assert!(fresh.last().contains("fresh result"));
    fresh.say("all done");
    case.finish();
}

#[test]
fn child_tools_respect_the_parent_allowlist_and_agent_frontmatter() {
    let mut case = Case::start(&["--tools", "read,write,Task,Await"]);
    case.next().call(
        "Task",
        json!({"prompt":"do work", "subagent_type":"worker"}),
    );
    let worker = case.next();
    assert_eq!(worker.body["model"], "other");
    assert!(worker.has_tool("read"));
    assert!(!worker.has_tool("bash") && !worker.has_tool("write"));
    assert!(!worker.has_tool("Task") && !worker.has_tool("Await"));
    worker.say("checked");
    let report = case.next();
    assert!(report.last().contains("checked"));
    report.say("all done");
    case.finish();
}

#[test]
fn disabling_the_extension_removes_tools_and_its_skill_catalog() {
    let mut case = Case::configured(&["--disable-extension", "pstack"], true);
    let request = case.next();
    assert!(!request.has_tool("Task") && !request.has_tool("Await"));
    assert!(
        !request.body["messages"]
            .to_string()
            .contains("Test pstack skill")
    );
    request.say("all done");
    case.finish();
}

#[test]
fn a_profile_can_enable_pstack_without_recursively_delegating() {
    let mut case = Case::configured(&[], true);
    let start = case.next();
    assert!(start.has_tool("Task") && start.has_tool("Await"));
    start.call("Task", json!({"prompt":"inspect","readonly":true}));
    let child = case.next();
    assert!(!child.has_tool("Task") && !child.has_tool("Await"));
    child.say("checked");
    let report = case.next();
    assert!(report.last().contains("status: done"));
    report.say("all done");
    case.finish();
}

#[test]
fn normal_pi_can_invoke_the_command_with_an_implicit_or_named_skill() {
    for prompt in [
        "/pstack investigate the bug",
        "/pstack poteto-mode investigate the bug",
    ] {
        let mut case = Case::prompt(&[], true, prompt);
        let start = case.next();
        let input = start.last();
        assert!(
            input.contains("Test mode") && input.contains("investigate the bug"),
            "{input}"
        );
        start.say("all done");
        case.finish();
    }
}

#[test]
fn explicit_extension_resources_follow_the_native_pi_contract() {
    let mut case = Case::configured(&["--no-skills"], true);
    let start = case.next();
    assert!(
        start.body["messages"]
            .to_string()
            .contains("Test pstack skill")
    );
    start.say("all done");
    case.finish();
}

#[test]
fn no_extensions_skips_the_profile_package() {
    let mut case = Case::configured(&["--no-extensions"], true);
    let start = case.next();
    assert!(!start.has_tool("Task") && !start.has_tool("Await"));
    assert!(
        !start.body["messages"]
            .to_string()
            .contains("Test pstack skill")
    );
    start.say("all done");
    case.finish();
}

#[test]
fn explicit_pstack_skill_preserves_body_path_and_arguments() {
    let mut case = Case::prompt(&[], true, "/pstack tdd 障害の再現テスト");
    let start = case.next();
    let input = start.last();
    assert!(input.contains("skills/tdd/SKILL.md") && input.contains("Regression workflow"));
    assert!(input.contains("障害の再現テスト") && !input.contains("disable-model-invocation"));
    assert!(!input.contains("Test mode"));
    start.say("all done");
    case.finish();
}

#[test]
fn interrupted_host_cleans_up_a_running_child_and_its_socket() {
    let mut case = Case::configured(&[], true);
    case.next()
        .call("Task", json!({"prompt":"stop me","run_in_background":true}));
    let (parent, mut child) = pair(&mut case);
    let _id = parent.id();
    let pid = case.pi.id();
    let dir = std::path::PathBuf::from(format!("/tmp/pi-rs-pstack-{}", unsafe { libc::geteuid() }));
    let state = dir.join(format!("{pid}.json"));
    let meta: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    let socket = dir.join(meta["generation"].as_str().unwrap().replace('-', ""));
    assert!(socket.exists());
    case.pi.kill().unwrap();
    case.pi.wait().unwrap();
    child
        .socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let closed = child.socket.read(&mut [0u8; 1]);
    assert!(
        matches!(closed, Ok(0))
            || closed.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
    );
    for _ in 0..100 {
        if !state.exists() && !socket.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    panic!("orphaned session or socket after Pi exited");
}

#[test]
fn long_running_child_is_still_collectible_after_the_settlement_reminder() {
    let mut case = Case::configured(&[], true);
    case.next()
        .call("Task", json!({"prompt":"slow","run_in_background":true}));
    let (parent, child) = pair(&mut case);
    let id = parent.id();
    parent.say("early answer");
    let reminder = case.next();
    assert_eq!(id, reminder.id());
    assert!(reminder.last().contains("Call Await"));
    reminder.call("Await", json!({"task_ids":[id]}));
    child.say("slow reply");
    let result = case.next();
    assert!(result.last().contains("slow reply"));
    result.say("all done");
    case.finish();
}
