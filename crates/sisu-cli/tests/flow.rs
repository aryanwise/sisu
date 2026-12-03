//! Exercise the installed command boundary, HTTP contract, and saved recovery state.
//! All provider responses come from a local fixture; no Ollama installation is needed.
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "sisu-cli-flow-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        Self(root.canonicalize().unwrap())
    }

    fn command(&self, endpoint: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sisu"));
        command
            .env_clear()
            .env("HOME", self.0.join("empty-home"))
            .env("XDG_CONFIG_HOME", self.0.join("empty-config"))
            .current_dir(&self.0)
            .args([
                "--json",
                "--model",
                "fixture-model",
                "--timeout",
                "3",
                "--endpoint",
                endpoint,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn session(&self) -> (PathBuf, Value) {
        let entries: Vec<_> = fs::read_dir(self.0.join(".sisu/sessions"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1, "one operation must use one session");
        let directory = entries[0].clone();
        let value = read_json(&directory.join("session.json"));
        (directory, value)
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn events(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .unwrap()
        .lines()
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("stdout must contain only JSON lines: {line:?}: {e}"))
        })
        .collect()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "status={:?}\nstdout={}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

struct Response {
    status: u16,
    body: String,
}

fn assistant(text: &str) -> Response {
    Response {
        status: 200,
        body: json!({"message":{"role":"assistant","content":text}, "done":true}).to_string(),
    }
}

fn stream(parts: &[&str]) -> Response {
    Response { status: 200, body: parts.iter().enumerate()
        .map(|(index, text)| json!({"message":{"role":"assistant","content":text},"done":index + 1 == parts.len()}).to_string() + "\n")
        .collect() }
}

#[derive(Debug)]
struct Request {
    path: String,
    body: Value,
}

struct Provider {
    endpoint: String,
    requests: JoinHandle<Vec<Request>>,
}

impl Provider {
    fn start(responses: Vec<Response>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let requests = thread::spawn(move || {
            let mut pending = Vec::new();
            responses
                .into_iter()
                .map(|response| {
                    let mut stream = accept_request(&listener, &mut pending);
                    let request = read_request(&mut stream);
                    write!(
                        stream,
                        "HTTP/1.1 {} Fixture\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        response.status,
                        response.body.len(),
                        response.body,
                    )
                    .unwrap();
                    request
                })
                .collect()
        });
        Self { endpoint, requests }
    }

    fn finish(self) -> Vec<Request> {
        self.requests.join().unwrap()
    }
}

fn accept_request(listener: &TcpListener, pending: &mut Vec<TcpStream>) -> TcpStream {
    use std::io::ErrorKind;

    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(true).unwrap();
                pending.push(stream);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {}
            Err(error) => panic!("mock accept failed: {error}"),
        }

        // The HTTP client can open a connection before choosing which one sends the request.
        let mut index = 0;
        while index < pending.len() {
            match pending[index].peek(&mut [0]) {
                Ok(0) => drop(pending.swap_remove(index)),
                Ok(_) => {
                    let stream = pending.swap_remove(index);
                    stream.set_nonblocking(false).unwrap();
                    return stream;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => index += 1,
                Err(error) if error.kind() == ErrorKind::ConnectionReset => {
                    drop(pending.swap_remove(index));
                }
                Err(error) => panic!("mock peek failed: {error}"),
            }
        }
        assert!(
            Instant::now() < deadline,
            "CLI never made expected provider request"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn read_request(stream: &mut TcpStream) -> Request {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut raw = Vec::new();
    let header_end = loop {
        let mut chunk = [0; 4096];
        let read = stream.read(&mut chunk).unwrap();
        assert!(read > 0, "request ended before headers");
        raw.extend_from_slice(&chunk[..read]);
        if let Some(end) = raw.windows(4).position(|part| part == b"\r\n\r\n") {
            break end + 4;
        }
        assert!(raw.len() < 64 * 1024, "mock request headers exceeded bound");
    };
    let headers = std::str::from_utf8(&raw[..header_end]).unwrap().to_string();
    let length: usize = headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap_or(0);
    assert!(length <= 1024 * 1024);
    while raw.len() < header_end + length {
        let mut chunk = [0; 4096];
        let read = stream.read(&mut chunk).unwrap();
        assert!(read > 0, "request body truncated");
        raw.extend_from_slice(&chunk[..read]);
    }
    Request {
        path: headers
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .into(),
        body: serde_json::from_slice(&raw[header_end..header_end + length]).unwrap(),
    }
}

#[test]
fn piped_streaming_chat_and_explicit_resume_preserve_history() {
    let workspace = Workspace::new();
    let provider = Provider::start(vec![stream(&["hello ", "world"]), stream(&["follow-up"])]);
    let _idle_connection = TcpStream::connect(provider.endpoint.trim_start_matches("http://"))
        .expect("open a connection without sending a request");
    let mut command = workspace.command(&provider.endpoint);
    let mut child = command
        .args(["chat", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Explain this code:\n    return 42\n")
        .unwrap();
    let first = child.wait_with_output().unwrap();
    assert_success(&first);
    let first_events = events(&first);
    assert!(
        first_events
            .iter()
            .any(|e| e["event"] == "delta" && e["text"] == "hello ")
    );
    assert!(
        first_events
            .iter()
            .any(|e| e["kind"] == "response" && e["data"] == "hello world")
    );
    let (directory, saved) = workspace.session();
    assert_eq!(saved["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        saved["messages"][0]["content"],
        "Explain this code:\n    return 42\n"
    );
    assert_eq!(saved["messages"][1]["role"], "assistant");
    let second = workspace
        .command(&provider.endpoint)
        .args([
            "--quiet",
            "--session",
            saved["id"].as_str().unwrap(),
            "chat",
            "What next?",
        ])
        .output()
        .unwrap();
    assert_success(&second);
    assert_eq!(
        events(&second),
        vec![json!({
            "event":"output", "kind":"response", "data":"follow-up"
        })],
        "quiet continuation must silently restore the session and emit only the response"
    );
    let requests = provider.finish();
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|r| r.path == "/api/chat" && r.body["stream"] == true)
    );
    assert_eq!(requests[1].body["messages"].as_array().unwrap().len(), 3);
    assert_eq!(requests[1].body["messages"][1]["content"], "hello world");
    assert_eq!(requests[1].body["messages"][2]["content"], "What next?");
    let continued = read_json(&directory.join("session.json"));
    assert_eq!(continued["messages"].as_array().unwrap().len(), 4);
    let journal = fs::read_to_string(directory.join("events.jsonl")).unwrap();
    assert!(
        journal
            .lines()
            .all(|line| serde_json::from_str::<Value>(line).is_ok())
    );
    assert!(!journal.contains("\u{1b}"));
}

fn valid_plan() -> Value {
    json!({"goal":"Build a CLI", "language":"rust", "check_command":"cargo check", "milestones":[
        {"id":"M1","title":"Build","description":"Create the program","depends_on":[],"done_when":["Compiles"]}
    ]})
}

#[cfg(unix)]
#[test]
fn build_uses_the_saved_plan_and_the_trusted_check_when_requested() {
    let workspace = Workspace::new();
    fs::write(
        workspace.0.join("fixture-check.sh"),
        r#"test -f src/value.rs || exit 1
printf 'check\n' >> check-count
"#,
    )
    .unwrap();
    let mut plan = valid_plan();
    plan["check_command"] = json!("/bin/sh -c 'touch model-command-ran'");
    plan["milestones"].as_array_mut().unwrap().push(json!({
        "id": "M2", "title": "Refine value", "description": "Expose the final value",
        "depends_on": ["M1"], "done_when": ["Value is updated"]
    }));
    let first =
        json!({"files": [{"path": "src/value.rs", "content": "pub const VALUE: u32 = 1;\n"}]})
            .to_string();
    let second =
        json!({"files": [{"path": "src/value.rs", "content": "pub const VALUE: u32 = 2;\n"}]})
            .to_string();
    let provider = Provider::start(vec![
        assistant(&plan.to_string()),
        stream(&[&first]),
        stream(&[&second]),
    ]);
    let goal = "Expose a value.\nKeep it public in src/value.rs.";
    let planning = workspace
        .command(&provider.endpoint)
        .args(["plan", goal])
        .output()
        .unwrap();
    assert_success(&planning);
    let (_, saved) = workspace.session();
    let output = workspace
        .command(&provider.endpoint)
        .args([
            "--session",
            saved["id"].as_str().unwrap(),
            "build",
            "--use-plan",
            "--command",
            "/bin/sh fixture-check.sh",
        ])
        .output()
        .unwrap();
    assert_success(&output);
    let records = events(&output);
    let report = records
        .iter()
        .find(|event| event["kind"] == "build")
        .unwrap();
    assert_eq!(report["data"]["completed"], json!(["M1", "M2"]));
    assert_eq!(report["data"]["final_check"]["success"], true);
    assert_eq!(
        fs::read_to_string(workspace.0.join("check-count")).unwrap(),
        "check\ncheck\n"
    );
    assert_eq!(
        fs::read_to_string(workspace.0.join("src/value.rs")).unwrap(),
        "pub const VALUE: u32 = 2;\n"
    );
    assert!(!workspace.0.join("model-command-ran").exists());

    let (_, saved) = workspace.session();
    assert_eq!(saved["mode"], "chat");
    assert_eq!(saved["last_status"], "built");
    assert_eq!(saved["plan_goal"], goal);
    assert_eq!(saved["plan"]["goal"], plan["goal"]);
    for milestone in saved["plan"]["milestones"].as_array().unwrap() {
        assert_eq!(milestone["status"], "Completed");
        assert_eq!(milestone["artifacts"], json!(["src/value.rs"]));
    }
    let requests = provider.finish();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body["stream"], false);
    for (request, milestone) in requests[1..].iter().zip(["M1", "M2"]) {
        assert_eq!(request.body["stream"], true);
        let task = request.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "user")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(task.contains(goal), "{task}");
        assert!(task.contains(&format!("Milestone {milestone}")), "{task}");
        if milestone == "M2" {
            assert!(task.contains("pub const VALUE: u32 = 1;"));
        }
    }
}

#[test]
fn build_uses_the_goal_directly_and_repairs_a_failed_check() {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("Skipping direct Build workflow because python3 is unavailable");
        return;
    }
    let parent = Workspace::new();
    let tools = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    let created = parent
        .command("http://127.0.0.1:1")
        .args(["create", "direct demo", "--template", "python"])
        .output()
        .unwrap();
    assert_success(&created);
    let workspace = Workspace(parent.0.join("direct demo").canonicalize().unwrap());
    let starter = fs::read(workspace.0.join("app.py")).unwrap();
    let test_path = workspace.0.join("tests/test_app.py");
    let tests = fs::read(&test_path).unwrap();

    let unrelated = valid_plan();
    fs::write(workspace.0.join("prior plan.json"), unrelated.to_string()).unwrap();
    let unused_provider = TcpListener::bind("127.0.0.1:0").unwrap();
    unused_provider.set_nonblocking(true).unwrap();
    let imported = workspace
        .command(&format!("http://{}", unused_provider.local_addr().unwrap()))
        .args(["plan", "load", "prior plan.json"])
        .output()
        .unwrap();
    assert_success(&imported);
    assert_eq!(
        unused_provider.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
    );
    let (_, before) = workspace.session();
    assert_eq!(before["plan"]["goal"], unrelated["goal"]);
    assert_eq!(before["plan"]["milestones"][0]["status"], "Pending");

    let goal = "Expose the starter greeting as a helper.\nKeep its existing punctuation.";
    let sibling = "def helper() -> str:\n    return 'starter greeting'";
    let broken = "def greet(name: str) -> str:\n    return f\"Hello, {name}.\"";
    let fixed = "def greet(name: str) -> str:\n    return f\"Hello, {name}!\"";
    let modified = format!("{sibling}\n\n\n{broken}\n");
    let repaired = format!("{sibling}\n\n\n{fixed}\n");
    let changes = json!({"files": [{"path": "app.py", "content": modified}]}).to_string();
    let patch = json!({
        "patches": [{"file": "app.py", "original_snippet": broken, "replacement_snippet": fixed}]
    })
    .to_string();
    let provider = Provider::start(vec![stream(&[&changes]), stream(&[&patch])]);
    let output = workspace
        .command(&provider.endpoint)
        .env("PATH", &tools)
        .args(["--session", before["id"].as_str().unwrap(), "build", goal])
        .output()
        .unwrap();
    assert_success(&output);

    let records = events(&output);
    assert!(records.iter().all(|event| event["kind"] != "plan"));
    let checks: Vec<_> = records
        .iter()
        .filter(|event| event["kind"] == "build_check")
        .map(|event| event["data"]["success"].clone())
        .collect();
    assert_eq!(checks, [json!(false), json!(true)]);
    let report = &records
        .iter()
        .find(|event| event["kind"] == "build")
        .unwrap()["data"];
    assert_eq!(report["completed"], json!([]));
    assert_eq!(report["final_check"]["success"], true);
    assert_eq!(
        report["final_check"]["command"],
        "python3 -m unittest discover -s tests"
    );
    assert_eq!(
        fs::read_to_string(workspace.0.join("app.py")).unwrap(),
        repaired
    );
    assert_eq!(fs::read(&test_path).unwrap(), tests);
    let (_, after) = workspace.session();
    assert_eq!(after["plan"], before["plan"]);
    assert_eq!(after["plan_goal"], before["plan_goal"]);
    assert_eq!(after["build"], before["build"]);
    assert_eq!(
        after["direct_build"]["changes"]["app.py"]["after"],
        repaired
    );

    let requests = provider.finish();
    assert_eq!(requests.len(), 2);
    let prompts: Vec<_> = requests
        .iter()
        .map(|request| {
            assert_eq!(request.body["stream"], true);
            request.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["role"] == "user")
                .and_then(|message| message["content"].as_str())
                .unwrap()
        })
        .collect();
    assert!(prompts[0].contains(goal), "{}", prompts[0]);
    assert!(prompts[1].contains(goal), "{}", prompts[1]);
    assert!(prompts[1].contains("Hello, Sisu."), "{}", prompts[1]);
    assert!(
        prompts[1].contains(&format!(
            "<broken_code file=\"app.py\" lines=\"5-6\">\n{broken}\n</broken_code>"
        )),
        "{}",
        prompts[1]
    );

    let restored = workspace
        .command("http://127.0.0.1:1")
        .args([
            "--session",
            before["id"].as_str().unwrap(),
            "restore",
            "--apply",
        ])
        .output()
        .unwrap();
    assert_success(&restored);
    assert_eq!(fs::read(workspace.0.join("app.py")).unwrap(), starter);
    assert_eq!(fs::read(test_path).unwrap(), tests);
    assert_eq!(workspace.session().1["plan"], before["plan"]);
}

#[cfg(unix)]
#[test]
fn build_prepares_python_dependencies_and_repairs_a_failed_check() {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("Skipping Python Build setup test because python3 is unavailable");
        return;
    }
    let parent = Workspace::new();
    let project_path = parent.0.join("python project");
    let tools = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    let created = parent
        .command("http://127.0.0.1:1")
        .env("PATH", &tools)
        .arg("create")
        .arg(&project_path)
        .args(["--template", "python"])
        .output()
        .unwrap();
    assert_success(&created);

    let wheels = parent.0.join("wheels");
    fs::create_dir(&wheels).unwrap();
    let wheel = Command::new("python3")
        .arg("-c")
        .arg(
            r#"
from pathlib import Path
from sys import argv
from zipfile import ZipFile

dist = "sisu_flow_fixture-2.1.dist-info"
files = {
    "sisu_flow_fixture.py": 'GREETING = "Hello"\n',
    f"{dist}/METADATA": "Metadata-Version: 2.1\nName: sisu-flow-fixture\nVersion: 2.1\n",
    f"{dist}/WHEEL": "Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
}
record = f"{dist}/RECORD"
files[record] = "".join(f"{name},,\n" for name in [*files, record])
with ZipFile(Path(argv[1]) / "sisu_flow_fixture-2.1-py3-none-any.whl", "w") as wheel:
    for name, content in files.items():
        wheel.writestr(name, content)
"#,
        )
        .arg(&wheels)
        .output()
        .unwrap();
    assert_success(&wheel);

    let project = Workspace(project_path.canonicalize().unwrap());
    // Both implementations have the same size, so also make their timestamps match.
    // Verification must ignore bytecode from an earlier check of different source.
    let test_path = project.0.join("tests/test_app.py");
    let test_source = fs::read_to_string(&test_path).unwrap();
    let app_import = "from app import greet";
    assert!(test_source.contains(app_import));
    let starter = fs::read(project.0.join("app.py")).unwrap();
    fs::write(
        &test_path,
        test_source.replacen(
            app_import,
            "from os import utime\n\nutime('app.py', (1_700_000_000, 1_700_000_000))\nfrom app import greet",
            1,
        ),
    )
    .unwrap();
    let requirement = "sisu-flow-fixture>=2,<3";
    let plan = json!({
        "goal": "Use the local greeting package",
        "language": "python",
        "check_command": "model-check-must-not-run",
        "dependencies": [requirement],
        "milestones": [{
            "id": "M1", "title": "Use the greeting package", "description": "Edit app.py",
            "depends_on": [], "done_when": ["The starter greeting test passes"]
        }]
    });
    let generate = |ending| {
        json!({
            "add_dependencies": [requirement],
            "files": [{"path": "app.py", "content": format!(
                "from sisu_flow_fixture import GREETING\n\ndef greet(name: str) -> str:\n    return f\"{{GREETING}}, {{name}}{ending}\"\n"
            )}]
        })
        .to_string()
    };
    let provider = Provider::start(vec![
        assistant(&plan.to_string()),
        stream(&[&generate('.')]),
        stream(&[&generate('!')]),
    ]);
    let planning = project
        .command(&provider.endpoint)
        .args(["plan", "Use the local greeting package"])
        .output()
        .unwrap();
    assert_success(&planning);
    let (_, saved) = project.session();
    let install_log = parent.0.join("pip.log");
    assert!(!project.0.join(".venv").exists());
    let output = project
        .command(&provider.endpoint)
        .env("PATH", &tools)
        .env("PIP_NO_INDEX", "1")
        .env("PIP_FIND_LINKS", &wheels)
        .env("PIP_LOG", &install_log)
        .env("PIP_NO_CACHE_DIR", "1")
        .args([
            "--session",
            saved["id"].as_str().unwrap(),
            "build",
            "--use-plan",
        ])
        .output()
        .unwrap();
    assert_success(&output);

    let records = events(&output);
    let checks: Vec<_> = records
        .iter()
        .filter(|event| event["kind"] == "build_check")
        .map(|event| event["data"]["success"].clone())
        .collect();
    assert_eq!(checks, [json!(false), json!(true)]);
    assert!(records.iter().any(|event| event["kind"] == "build_setup"));
    let repairs: Vec<_> = records
        .iter()
        .filter(|event| event["kind"] == "build_repair")
        .collect();
    assert_eq!(repairs.len(), 1);
    assert_eq!(repairs[0]["data"]["attempt"], 1);
    let report = records
        .iter()
        .find(|event| event["kind"] == "build")
        .unwrap();
    assert_eq!(report["data"]["completed"], json!(["M1"]));
    assert_eq!(
        report["data"]["final_check"]["command"],
        "python3 -m unittest discover -s tests"
    );
    assert!(project.0.join(".venv/pyvenv.cfg").is_file());
    let install_log = fs::read_to_string(&install_log).unwrap();
    assert_eq!(install_log.matches("Using pip ").count(), 1);
    assert_eq!(
        install_log
            .matches("Successfully installed sisu-flow-fixture-2.1")
            .count(),
        1,
        "the dependency should be installed once across generation and repair",
    );
    let requirements = fs::read_to_string(project.0.join("requirements-sisu.txt")).unwrap();
    assert!(requirements.lines().any(|line| {
        line.strip_prefix("sisu-flow-fixture")
            .is_some_and(|constraints| constraints.contains(">=2") && constraints.contains("<3"))
    }));
    assert!(
        fs::read_to_string(project.0.join("app.py"))
            .unwrap()
            .contains("return f\"{GREETING}, {name}!\"")
    );

    let (session, saved) = project.session();
    assert_eq!(saved["last_status"], "built");
    assert_eq!(saved["plan"]["milestones"][0]["attempts"], 2);
    assert_eq!(
        saved["plan"]["milestones"][0]["artifacts"],
        json!(["app.py"])
    );
    assert_eq!(
        saved["build"]["changes"]["requirements-sisu.txt"]["before"],
        Value::Null
    );
    assert_eq!(
        saved["build"]["changes"]["requirements-sisu.txt"]["after"],
        requirements
    );
    let requests = provider.finish();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body["stream"], false);
    assert!(
        requests[1..]
            .iter()
            .all(|request| request.body["stream"] == true)
    );
    let repair = requests[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(repair.contains("Hello, Sisu."), "{repair}");

    let restored = project
        .command("http://127.0.0.1:1")
        .arg("--session")
        .arg(session.file_name().unwrap())
        .args(["restore", "--apply"])
        .output()
        .unwrap();
    assert_success(&restored);
    assert_eq!(fs::read(project.0.join("app.py")).unwrap(), starter);
    assert!(!project.0.join("requirements-sisu.txt").exists());
    assert!(project.0.join(".venv/pyvenv.cfg").is_file());
}

#[cfg(unix)]
struct TemplateFlow<'a> {
    template: &'a str,
    tool: &'a str,
    check: &'a str,
    source: &'a str,
    original: &'a str,
    broken: &'a str,
    comment: &'a str,
}

#[cfg(unix)]
impl TemplateFlow<'_> {
    fn run(self) {
        if !Command::new(self.tool)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            eprintln!(
                "Skipping {} workflow because {} is unavailable",
                self.template, self.tool
            );
            return;
        }

        let parent = Workspace::new();
        let project_path = parent.0.join("demo project");
        let caller = |workspace: &Workspace, endpoint: &str| {
            let mut command = workspace.command(endpoint);
            if let Some(path) = std::env::var_os("PATH") {
                command.env("PATH", path);
            }
            if let Some(root) = std::env::var_os("RUSTUP_HOME") {
                command.env("RUSTUP_HOME", root);
            } else if let Some(home) = std::env::var_os("HOME") {
                let root = PathBuf::from(home).join(".rustup");
                if root.is_dir() {
                    command.env("RUSTUP_HOME", root);
                }
            }
            command
        };
        let offline = "http://127.0.0.1:1";
        let created = caller(&parent, offline)
            .arg("create")
            .arg(&project_path)
            .args(["--template", self.template])
            .output()
            .unwrap();
        assert_success(&created);
        let records = events(&created);
        let create = records
            .iter()
            .find(|event| event["kind"] == "create")
            .unwrap();
        assert_eq!(create["data"]["template"], self.template);
        assert_eq!(create["data"]["check_command"], self.check);
        let project = Workspace(project_path.canonicalize().unwrap());
        fs::write(
            project.0.join(".sisu/config.toml"),
            format!(
                "[runner]\ncheck_command = {:?}\n\n[build]\nmax_repair_attempts = 0\n",
                self.check,
            ),
        )
        .unwrap();
        let source_path = project.0.join(self.source);
        let notes_path = project.0.join("WORKFLOW.md");
        let starter = fs::read_to_string(&source_path).unwrap();
        assert!(starter.contains(self.original));

        let initial_check = caller(&project, offline).arg("check").output().unwrap();
        assert_success(&initial_check);
        assert!(events(&initial_check).iter().any(|event| {
            event["kind"] == "check"
                && event["data"]["command"] == self.check
                && event["data"]["success"] == true
        }));

        let plan = json!({
            "goal": "Check the reviewed workflow",
            "language": self.template,
            "check_command": "model-check-must-not-run",
            "milestones": [
                {"id":"M1", "title":"Write workflow notes", "description":"Add WORKFLOW.md", "depends_on":[], "done_when":["Notes exist"]},
                {"id":"M2", "title":"Keep greeting correct", "description":format!("Update {}", self.source), "depends_on":["M1"], "done_when":["The starter check passes"]}
            ]
        });
        let initial_files =
            json!({"files": [{"path": "WORKFLOW.md", "content": "# Workflow notes\n"}]})
                .to_string();
        let broken = starter.replacen(self.original, self.broken, 1);
        let fixed = format!("{starter}\n{} Checked after retry.\n", self.comment);
        let broken_files = json!({"files": [{"path": self.source, "content": broken}]}).to_string();
        let fixed_files = json!({"files": [{"path": self.source, "content": fixed}]}).to_string();
        let provider = Provider::start(vec![
            assistant(&plan.to_string()),
            stream(&[&initial_files]),
            stream(&[&broken_files]),
            stream(&[&fixed_files]),
        ]);
        let plan_output = caller(&project, &provider.endpoint)
            .args(["plan", "Check the reviewed workflow"])
            .output()
            .unwrap();
        assert_success(&plan_output);
        let (session_path, saved) = project.session();
        let id = saved["id"].as_str().unwrap();
        let run = |endpoint: &str, args: &[&str]| {
            caller(&project, endpoint)
                .args(["--session", id])
                .args(args)
                .output()
                .unwrap()
        };
        let preview = run(offline, &["run", "--preview"]);
        assert_success(&preview);
        let records = events(&preview);
        assert!(records.iter().any(|event| event["kind"] == "plan"
            && event["data"]["milestones"][1]["title"] == "Keep greeting correct"));
        assert!(records.iter().any(|event| event["kind"] == "run_preview"
            && event["data"].as_str().unwrap().contains(self.check)));
        assert!(!notes_path.exists());
        assert_eq!(fs::read_to_string(&source_path).unwrap(), starter);

        let failed = run(&provider.endpoint, &["run"]);
        let failed_events = events(&failed);
        assert_eq!(failed.status.code(), Some(1), "{failed_events:#?}");
        assert!(
            failed_events.iter().any(|event| {
                event["kind"] == "build_check" && event["data"]["success"] == false
            }),
            "{failed_events:#?}\nstderr={}",
            String::from_utf8_lossy(&failed.stderr),
        );
        assert_eq!(fs::read_to_string(&source_path).unwrap(), broken);
        assert_eq!(
            fs::read_to_string(&notes_path).unwrap(),
            "# Workflow notes\n"
        );
        let failed_state = read_json(&session_path.join("session.json"));
        assert_eq!(failed_state["plan"]["milestones"][0]["status"], "Completed");
        assert!(failed_state["plan"]["milestones"][1]["status"]["Failed"].is_string());
        assert_eq!(
            failed_state["plan"]["milestones"][1]["artifacts"],
            json!([self.source])
        );
        assert!(failed_state["build"]["checkpoint"].is_string());
        assert_eq!(
            failed_state["build"]["checks"][1]["result"]["success"],
            false
        );

        let retry = run(&provider.endpoint, &["retry"]);
        assert_success(&retry);
        assert_eq!(fs::read_to_string(&source_path).unwrap(), fixed);
        let recovered = read_json(&session_path.join("session.json"));
        assert_eq!(recovered["plan"]["milestones"][0]["attempts"], 1);
        assert_eq!(recovered["plan"]["milestones"][1]["attempts"], 2);
        assert_eq!(recovered["plan"]["milestones"][1]["status"], "Completed");
        assert_eq!(recovered["build"]["checks"][2]["result"]["success"], false);
        assert_eq!(recovered["build"]["checks"][3]["result"]["success"], true);

        let requests = provider.finish();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[0].body["stream"], false);
        for (request, milestone) in requests[1..].iter().zip(["M1", "M2", "M2"]) {
            assert_eq!(request.body["stream"], true);
            let task = request.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["role"] == "user")
                .unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(task.contains(&format!("Milestone {milestone}:")), "{task}");
        }

        let diff = run(offline, &["diff"]);
        assert_success(&diff);
        let records = events(&diff);
        let patch = &records
            .iter()
            .find(|event| event["kind"] == "diff")
            .unwrap()["data"];
        assert_eq!(patch[self.source]["before"], starter);
        assert_eq!(patch[self.source]["after"], fixed);
        assert_eq!(patch["WORKFLOW.md"]["before"], Value::Null);

        assert_success(&run(offline, &["restore"]));
        assert!(notes_path.exists());
        let user_edit = format!("{fixed}\n{} Independent edit.\n", self.comment);
        fs::write(&source_path, &user_edit).unwrap();
        let refused = run(offline, &["restore", "--apply"]);
        assert_eq!(refused.status.code(), Some(1));
        assert_eq!(fs::read_to_string(&source_path).unwrap(), user_edit);
        assert!(
            notes_path.exists(),
            "restore refused before removing generated files"
        );

        fs::write(&source_path, &fixed).unwrap();
        let user_file = project.0.join("local-notes.txt");
        fs::write(&user_file, "Outside the build changes\n").unwrap();
        assert_success(&run(offline, &["restore", "--apply"]));
        assert_eq!(fs::read_to_string(&source_path).unwrap(), starter);
        assert!(!notes_path.exists());
        assert!(user_file.is_file());
        assert_success(&caller(&project, offline).arg("check").output().unwrap());
    }
}

#[cfg(unix)]
#[test]
fn rust_template_review_run_retry_and_restore() {
    TemplateFlow {
        template: "rust",
        tool: "cargo",
        check: "cargo test --offline",
        source: "src/lib.rs",
        original: "Hello, {name}!",
        broken: "Goodbye, {name}!",
        comment: "//",
    }
    .run();
}

#[cfg(unix)]
#[test]
fn python_template_review_run_retry_and_restore() {
    TemplateFlow {
        template: "python",
        tool: "python3",
        check: "python3 -m unittest discover -s tests",
        source: "app.py",
        original: "Hello, {name}!",
        broken: "Goodbye, {name}!",
        comment: "#",
    }
    .run();
}

#[cfg(unix)]
#[test]
fn typescript_template_review_run_retry_and_restore() {
    TemplateFlow {
        template: "typescript",
        tool: "tsc",
        check: "tsc --noEmit",
        source: "src/index.ts",
        original: "`Hello, ${name}!`",
        broken: "name.length",
        comment: "//",
    }
    .run();
}

#[test]
fn invalid_replan_preserves_previous_plan_and_records_diagnostic() {
    let workspace = Workspace::new();
    let invalid = "{\"milestones\":\"bad\"}";
    let goal = "Create a CLI that reads its input from stdin.";
    let provider = Provider::start(vec![
        assistant(&valid_plan().to_string()),
        assistant(invalid),
    ]);
    let initial = workspace
        .command(&provider.endpoint)
        .args(["plan", goal])
        .output()
        .unwrap();
    assert_success(&initial);
    let (directory, saved) = workspace.session();
    assert_eq!(saved["plan"]["milestones"][0]["status"], "Pending");
    assert_eq!(saved["plan_goal"], goal);
    // Diagnostics must replace a path atomically instead of following a planted
    // symlink and overwriting a different file.
    #[cfg(unix)]
    let protected = Workspace::new();
    #[cfg(unix)]
    let protected_file = protected.0.join("keep.txt");
    #[cfg(unix)]
    {
        fs::write(&protected_file, "untouched diagnostic target").unwrap();
        std::os::unix::fs::symlink(&protected_file, directory.join("last-invalid-plan.txt"))
            .unwrap();
    }
    let failed = workspace
        .command(&provider.endpoint)
        .args([
            "--session",
            saved["id"].as_str().unwrap(),
            "plan",
            "Change the plan",
        ])
        .output()
        .unwrap();
    assert_eq!(failed.status.code(), Some(1));
    assert!(events(&failed).iter().any(|e| {
        e["event"] == "failed"
            && e["message"]
                .as_str()
                .unwrap()
                .contains("Invalid model plan")
    }));
    let after = read_json(&directory.join("session.json"));
    assert_eq!(after["plan"], saved["plan"]);
    assert_eq!(after["plan_goal"], goal);
    assert_eq!(after["last_status"], "failed");
    assert_eq!(
        fs::read_to_string(directory.join("last-invalid-plan.txt")).unwrap(),
        invalid
    );
    #[cfg(unix)]
    {
        assert_eq!(
            fs::read_to_string(&protected_file).unwrap(),
            "untouched diagnostic target"
        );
        assert!(
            !fs::symlink_metadata(directory.join("last-invalid-plan.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
    assert_eq!(
        after["messages"].as_array().unwrap().len(),
        3,
        "invalid assistant output must not become conversation history"
    );
    let requests = provider.finish();
    assert!(
        requests
            .iter()
            .all(|r| r.body["format"] == "json" && r.body["stream"] == false)
    );
    let validation = workspace
        .command("http://127.0.0.1:1")
        .args([
            "--session",
            saved["id"].as_str().unwrap(),
            "plan",
            "validate",
        ])
        .output()
        .unwrap();
    assert_success(&validation);
}

#[test]
fn run_without_saved_plan_has_no_workspace_or_provider_side_effects() {
    let workspace = Workspace::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let output = workspace
        .command(&format!("http://{}", listener.local_addr().unwrap()))
        .arg("run")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let output_events = events(&output);
    assert_eq!(output_events.len(), 1);
    assert_eq!(output_events[0]["event"], "failed");
    assert!(
        output_events[0]["message"]
            .as_str()
            .unwrap()
            .contains("No saved plan")
    );
    assert!(!workspace.0.join(".sisu").exists());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn provider_failure_exits_one_and_saves_recoverable_user_message() {
    let workspace = Workspace::new();
    let provider = Provider::start(vec![Response {
        status: 503,
        body: "provider busy".into(),
    }]);
    let output = workspace
        .command(&provider.endpoint)
        .args(["chat", "try this"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        events(&output)
            .iter()
            .any(|e| e["event"] == "failed" && e["message"].as_str().unwrap().contains("503"))
    );
    let (_, saved) = workspace.session();
    assert_eq!(saved["last_status"], "failed");
    assert_eq!(saved["messages"].as_array().unwrap().len(), 1);
    assert_eq!(saved["messages"][0]["role"], "user");
    assert_eq!(provider.finish().len(), 1);
}

#[cfg(unix)]
#[test]
fn sigint_cancels_active_request_and_retains_session() {
    let workspace = Workspace::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let mut child = workspace
        .command(&endpoint)
        .args(["chat", "slow request"])
        .spawn()
        .unwrap();
    // Wait for the real HTTP request, ensuring the operation has started and
    // Tokio's cancellation future has been polled, before delivering SIGINT.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    panic!("CLI never started cancellable HTTP request");
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    };
    let request = read_request(&mut stream);
    assert_eq!(request.path, "/api/chat");
    let killed = Command::new("/bin/kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert!(events(&output).iter().any(|e| e["event"] == "cancelled"));
    let (_, saved) = workspace.session();
    assert_eq!(saved["last_status"], "cancelled");
    assert_eq!(saved["messages"].as_array().unwrap().len(), 1);
    assert_eq!(saved["messages"][0]["content"], "slow request");
}

#[test]
fn json_argument_errors_exit_two_with_one_failed_record() {
    let workspace = Workspace::new();
    let output = workspace
        .command("http://127.0.0.1:1")
        .arg("--not-a-sisu-option")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let records = events(&output);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["event"], "failed");
    assert!(
        records[0]["message"]
            .as_str()
            .unwrap()
            .contains("--not-a-sisu-option")
    );
    assert!(
        output.stderr.is_empty(),
        "JSON parse errors belong in the stdout event stream"
    );
    assert!(!workspace.0.join(".sisu").exists());
}

#[cfg(unix)]
#[test]
fn resumed_session_rejects_symlink_event_journal_without_touching_target() {
    let workspace = Workspace::new();
    let protected = Workspace::new();
    let initial = workspace
        .command("http://127.0.0.1:1")
        .args(["mode", "project"])
        .output()
        .unwrap();
    assert_success(&initial);
    let (directory, saved) = workspace.session();
    let target = protected.0.join("keep.txt");
    fs::write(&target, "untouched journal target").unwrap();
    fs::remove_file(directory.join("events.jsonl")).unwrap();
    std::os::unix::fs::symlink(&target, directory.join("events.jsonl")).unwrap();
    let resumed = workspace
        .command("http://127.0.0.1:1")
        .args(["--session", saved["id"].as_str().unwrap(), "status"])
        .output()
        .unwrap();
    assert_eq!(resumed.status.code(), Some(1));
    let records = events(&resumed);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["event"], "failed");
    assert!(records[0]["message"].as_str().unwrap().contains("symlink"));
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "untouched journal target"
    );
}

#[test]
fn init_creates_workspace_files_and_check_reports_diagnostics() {
    let workspace = Workspace::new();
    let init = workspace
        .command("http://127.0.0.1:1")
        .arg("init")
        .output()
        .unwrap();
    assert_success(&init);
    let init_events = events(&init);
    assert!(init_events.iter().any(|e| e["kind"] == "init"));
    assert!(workspace.0.join("AGENTS.md").is_file());
    assert!(workspace.0.join(".sisu/milestones.md").is_file());
    assert!(workspace.0.join(".sisu/logs.jsonl").is_file());
    assert!(workspace.0.join(".sisu/config.toml").is_file());

    // Run `sisu check --command` on a passing command and verify JSON output.
    let path_env = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
    let check_ok = workspace
        .command("http://127.0.0.1:1")
        .env("PATH", &path_env)
        .args(["check", "--command", "sh -c 'exit 0'"])
        .output()
        .unwrap();
    assert_success(&check_ok);
    let ok_events = events(&check_ok);
    assert!(
        ok_events
            .iter()
            .any(|e| e["kind"] == "check" && e["data"]["success"] == true)
    );

    // Failing check returns exit code 1 with structured check payload.
    let check_fail = workspace
        .command("http://127.0.0.1:1")
        .env("PATH", &path_env)
        .args(["check", "--command", "sh -c 'exit 1'"])
        .output()
        .unwrap();
    assert_eq!(check_fail.status.code(), Some(1));
    let fail_events = events(&check_fail);
    assert!(
        fail_events
            .iter()
            .any(|e| e["kind"] == "check" && e["data"]["success"] == false)
    );
}

#[cfg(unix)]
#[test]
fn repair_uses_configured_ollama_and_verifies_ast_slice_patch() {
    let workspace = Workspace::new();
    let sibling = "fn untouched() -> i32 { 7 }";
    let original = "pub fn total() -> i32 {\n    missing_value()\n}";
    let replacement = "pub fn total() -> i32 {\n    42\n}";
    let source = workspace.0.join("src/lib.rs");
    fs::create_dir(workspace.0.join("src")).unwrap();
    fs::write(&source, format!("{sibling}\n{original}\n")).unwrap();
    fs::write(
        workspace.0.join("fixture-check.sh"),
        r#"while IFS= read -r line; do
    [ "$line" = '    42' ] && exit 0
done < src/lib.rs
printf '%s\n' 'error[E0425]: missing fixture value' ' --> src/lib.rs:3:5' >&2
exit 1
"#,
    )
    .unwrap();
    let patch = json!({
        "patches": [{
            "file": "src/lib.rs",
            "original_snippet": original,
            "replacement_snippet": replacement
        }]
    });
    let provider = Provider::start(vec![stream(&[&patch.to_string()])]);
    let output = workspace
        .command(&format!("{}/ollama/", provider.endpoint))
        .args([
            "--context-limit",
            "4096",
            "check",
            "--repair",
            "--command",
            "/bin/sh fixture-check.sh",
            "--max-attempts",
            "1",
        ])
        .output()
        .unwrap();
    assert_success(&output);

    let records = events(&output);
    let report = &records.iter().find(|e| e["kind"] == "repair").unwrap()["data"];
    assert_eq!(report["status"]["status"], "resolved");
    assert_eq!(report["attempts_run"], 1);
    assert_eq!(report["final_check"]["success"], true);
    assert_eq!(
        fs::read_to_string(source).unwrap(),
        format!("{sibling}\n{replacement}\n")
    );

    let requests = provider.finish();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.path, "/ollama/api/chat");
    assert_eq!(request.body["model"], "fixture-model");
    assert_eq!(request.body["stream"], true);
    assert_eq!(request.body["options"]["num_ctx"], 4096);
    let packet = request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .unwrap();
    assert!(packet.contains(&format!(
        "<broken_code file=\"src/lib.rs\" lines=\"2-4\">\n{original}\n</broken_code>"
    )));
}

#[test]
fn repair_uses_the_user_goal_without_planning() {
    if !Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("Skipping Python goal repair test because python3 is unavailable");
        return;
    }

    let workspace = Workspace::new();
    let source = workspace.0.join("slug.py");
    let sibling = "def greeting() -> str:\n    return 'Hello, Sisu!'";
    let original = "def slugify(text: str) -> str:\n    raise NotImplementedError('slug normalization is not implemented')";
    let replacement = r#"def slugify(text: str) -> str:
    return re.sub(r"[\s_]+", "-", text.lower()).strip("-")"#;
    let module = |body| format!("import re\n\n\n{sibling}\n\n\n{body}\n");
    fs::write(&source, module(original)).unwrap();
    fs::create_dir(workspace.0.join("tests")).unwrap();
    let test_path = workspace.0.join("tests/test_slug.py");
    let test_source = r#"from unittest import TestCase

from slug import slugify


class SlugTests(TestCase):
    def test_normalizes_user_input(self):
        for text, expected in (
            ("  API__Gateway  ", "api-gateway"),
            ("", ""),
            ("already-kebab", "already-kebab"),
        ):
            with self.subTest(text=text):
                self.assertEqual(slugify(text), expected)
"#;
    fs::write(&test_path, test_source).unwrap();

    let goal = "Collapse consecutive spaces and underscores to one hyphen.\nKeep the starter greeting helper unchanged.";
    let check = "python3 -m unittest discover -s tests";
    let patch = json!({
        "patches": [{
            "file": "slug.py",
            "original_snippet": original,
            "replacement_snippet": replacement
        }]
    });
    let provider = Provider::start(vec![stream(&[&patch.to_string()])]);
    let tools = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    let output = workspace
        .command(&provider.endpoint)
        .env("PATH", &tools)
        .args(["repair", "--command", check, goal])
        .output()
        .unwrap();
    assert_success(&output);

    let records = events(&output);
    let report = &records.iter().find(|e| e["kind"] == "repair").unwrap()["data"];
    assert_eq!(report["status"]["status"], "resolved");
    assert_eq!(report["attempts_run"], 1);
    assert_eq!(report["final_check"]["success"], true);
    assert_eq!(report["final_check"]["command"], check);
    assert!(report["milestone"].is_null());
    assert!(records.iter().all(|event| event["kind"] != "plan"));
    assert_eq!(fs::read_to_string(source).unwrap(), module(replacement));
    assert_eq!(fs::read_to_string(test_path).unwrap(), test_source);

    let requests = provider.finish();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.path, "/api/chat");
    assert_eq!(request.body["stream"], true);
    let packet = request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .unwrap();
    assert!(packet.contains(goal), "{packet}");
    assert!(
        packet.contains("file: slug.py:9\ncode: NotImplementedError"),
        "{packet}"
    );
    let slice = packet
        .split_once("<broken_code file=\"slug.py\" lines=\"8-9\">\n")
        .and_then(|(_, tail)| tail.split_once("\n</broken_code>"))
        .map(|(slice, _)| slice)
        .unwrap_or_else(|| panic!("missing slugify code slice: {packet}"));
    assert!(slice.contains(original), "{slice}");
    assert!(!slice.contains(sibling), "{slice}");

    let unused_provider = TcpListener::bind("127.0.0.1:0").unwrap();
    unused_provider.set_nonblocking(true).unwrap();
    let repeat = workspace
        .command(&format!("http://{}", unused_provider.local_addr().unwrap()))
        .env("PATH", &tools)
        .args(["repair", "--command", check, goal])
        .output()
        .unwrap();
    assert_success(&repeat);
    let repeat_records = events(&repeat);
    assert!(repeat_records.iter().any(|event| {
        event["kind"] == "repair"
            && event["data"]["status"]["status"] == "already_passing"
            && event["data"]["attempts_run"] == 0
    }));
    assert_eq!(
        unused_provider.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
    );
}
