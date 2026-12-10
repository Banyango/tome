//! The Bulb app a run's sessions open and stay in, against a stand-in for
//! Bulb's daemon whose sessions are scoped to an app, like the real one's.

mod common;

use common::{eventually, Env};
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// The app no window of which can place a terminal.
const NO_PLACEMENT: &str = "editor";

#[derive(Default)]
struct State {
    default_app: String,
    /// `(id, app)` of the open sessions.
    sessions: Vec<(String, String)>,
    opened: usize,
    /// `hello`'s arguments, in order.
    hellos: Vec<Value>,
    /// `(app, data)` typed into sessions.
    inputs: Vec<(String, String)>,
}

impl State {
    fn run(&mut self, app: &str, cmd: &str, args: &Value) -> Result<Value, String> {
        let own = |s: &(String, String)| s.1 == app && args["session"] == s.0.as_str();
        match cmd {
            "open" if app == NO_PLACEMENT => Err(format!("the app {app} has no placement handler")),
            "open" => {
                self.opened += 1;
                let id = format!("s{}", self.opened);
                self.sessions.push((id.clone(), app.to_owned()));
                Ok(json!({ "session": id }))
            }
            "session.list" => {
                let ours = self.sessions.iter().filter(|s| s.1 == app);
                Ok(ours.map(|s| json!({ "id": s.0, "title": s.0 })).collect())
            }
            "session.input" if self.sessions.iter().any(own) => {
                let data = args["data"].as_str().unwrap().to_owned();
                self.inputs.push((app.to_owned(), data));
                Ok(Value::Null)
            }
            "session.close" if self.sessions.iter().any(own) => {
                self.sessions.retain(|s| !own(s));
                Ok(Value::Null)
            }
            "notify" => Ok(Value::Null),
            _ => Err(format!("can't {cmd} {args} in {app}")),
        }
    }
}

/// One client message, or `None` once it closes.
fn read_message(s: &mut TcpStream) -> Option<Value> {
    let mut head = [0u8; 2];
    s.read_exact(&mut head).ok()?;
    if head[0] & 0x0F != 1 {
        return None;
    }
    let len = match head[1] & 0x7F {
        126 => {
            let mut b = [0u8; 2];
            s.read_exact(&mut b).ok()?;
            usize::from(u16::from_be_bytes(b))
        }
        n => usize::from(n),
    };
    let mut mask = [0u8; 4];
    s.read_exact(&mut mask).ok()?;
    let mut payload = vec![0u8; len];
    s.read_exact(&mut payload).ok()?;
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i % 4];
    }
    serde_json::from_slice(&payload).ok()
}

fn serve(mut s: TcpStream, state: &Mutex<State>) -> Option<()> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut byte).ok()?;
        head.push(byte[0]);
    }
    s.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
        .ok()?;
    let mut app = String::new();
    while let Some(m) = read_message(&mut s) {
        let mut state = state.lock().unwrap();
        let result = if m["cmd"] == "hello" {
            state.hellos.push(m["args"].clone());
            app = m["args"]["app"]
                .as_str()
                .unwrap_or(&state.default_app)
                .to_owned();
            Ok(json!({ "app": app }))
        } else {
            state.run(&app, m["cmd"].as_str()?, &m["args"])
        };
        let reply = match result {
            Ok(r) => json!({ "id": m["id"], "ok": true, "result": r }),
            Err(e) => json!({ "id": m["id"], "ok": false, "error": e }),
        }
        .to_string();
        let mut frame = vec![0x81, 126];
        frame.extend((reply.len() as u16).to_be_bytes());
        frame.extend(reply.as_bytes());
        s.write_all(&frame).ok()?;
    }
    Some(())
}

/// An env on a fake Bulb whose default app is `default_app`.
fn env(default_app: &str) -> (Env, Arc<Mutex<State>>) {
    let state = Arc::new(Mutex::new(State {
        default_app: default_app.into(),
        ..State::default()
    }));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut env = Env::new();
    // Not `env.backend`: anything but tmux there needs cmux to clean up.
    env.set_var("TOME_BACKEND", "bulb");
    let home = env.dir.path().join("bulb");
    fs::create_dir_all(&home).unwrap();
    let info = json!({
        "pid": std::process::id(),
        "port": listener.local_addr().unwrap().port(),
        "token": "t",
    });
    fs::write(home.join("daemon.json"), info.to_string()).unwrap();
    env.set_var("BULB_HOME", home.to_str().unwrap());
    // The tests may themselves run in a Bulb terminal.
    for key in ["BULB_SESSION", "BULB_PROJECT", "BULB_APP"] {
        env.set_var(key, "");
    }
    let shared = state.clone();
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let state = shared.clone();
            std::thread::spawn(move || serve(s, &state));
        }
    });
    let dir = env.project().join(".tome/workflows");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("build.md"),
        "---\nname: build\nmode: orchestrated\n---\n## Build\nGo.\n",
    )
    .unwrap();
    (env, state)
}

/// Start `build` from a Bulb terminal in `app`.
fn run_from(env: &Env, app: &str) -> (i32, Value) {
    let out = env
        .cmd(&["--json", "run", "build", "--detach"])
        .env("BULB_SESSION", "caller")
        .env("BULB_PROJECT", env.project())
        .env("BULB_APP", app)
        .output()
        .unwrap();
    let v = serde_json::from_slice(&out.stdout).unwrap();
    (out.status.code().unwrap(), v)
}

fn sessions(env: &Env) -> Vec<Value> {
    let (_, shown) = env.json(&["runs", "show", "1"]);
    shown["sessions"].as_array().unwrap().clone()
}

fn spawn_worker(env: &Env) {
    let out = env
        .cmd(&["--json", "worker", "spawn", "--name", "w1", "--", "true"])
        .env("TOME_RUN_ID", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_run_stays_in_its_callers_app_when_another_is_the_default() {
    let (env, bulb) = env(NO_PLACEMENT);
    env.start_daemon();
    let (code, v) = run_from(&env, "tome");
    assert_eq!(code, 0, "{v}");
    spawn_worker(&env);
    let apps: Vec<Value> = sessions(&env).iter().map(|s| s["socket"].clone()).collect();
    assert_eq!(apps, ["tome", "tome"]);

    bulb.lock().unwrap().default_app = "other".into();
    // Long enough for the monitor to look for the agents.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let (_, shown) = env.json(&["runs", "show", "1"]);
    assert_eq!(shown["run"]["status"], "running", "{shown}");

    // A worker finishing types a nudge into the orchestrator's session.
    let out = env
        .cmd(&["--json", "worker", "done"])
        .env("TOME_RUN_ID", "1")
        .env("TOME_WORKER_ID", "w1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    eventually("the orchestrator's nudge", || {
        let state = bulb.lock().unwrap();
        state
            .inputs
            .iter()
            .any(|(app, data)| app == "tome" && data.contains("worker w1 done"))
    });

    let (code, v) = env.json(&["run", "cancel", "1"]);
    assert_eq!(code, 0, "{v}");
    eventually("the run's sessions to close", || {
        bulb.lock().unwrap().sessions.is_empty()
    });
    let state = bulb.lock().unwrap();
    assert!(
        state.hellos.iter().all(|h| h["app"] == "tome"),
        "{:?}",
        state.hellos
    );
}

#[test]
fn a_run_without_a_caller_stays_in_the_default_app_it_opened_in() {
    let (env, bulb) = env("tome");
    env.start_daemon();
    let (code, v) = env.json(&["run", "build", "--detach"]);
    assert_eq!(code, 0, "{v}");
    assert!(bulb.lock().unwrap().hellos[0].get("app").is_none());
    assert_eq!(sessions(&env)[0]["socket"], "tome");

    bulb.lock().unwrap().default_app = NO_PLACEMENT.into();
    spawn_worker(&env);
    assert_eq!(sessions(&env)[1]["socket"], "tome");
}

#[test]
fn bulb_app_in_the_config_is_for_runs_without_a_caller() {
    let (env, _bulb) = env(NO_PLACEMENT);
    env.set_config(&format!("{}bulb: {{ app: tome }}\n", common::IDLE_CONFIG));
    env.start_daemon();
    let (code, v) = env.json(&["run", "build", "--detach"]);
    assert_eq!(code, 0, "{v}");
    let (code, v) = run_from(&env, "mine");
    assert_eq!(code, 0, "{v}");
    assert_eq!(sessions(&env)[0]["socket"], "tome");
    let (_, shown) = env.json(&["runs", "show", "2"]);
    assert_eq!(shown["sessions"][0]["socket"], "mine", "{shown}");
}
