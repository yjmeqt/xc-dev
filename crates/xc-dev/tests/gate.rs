use assert_cmd::cargo::CommandCargoExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::tempdir;

fn gate(dir: &Path, slots: &str, cmd: &[&str]) -> Command {
    let mut c = Command::cargo_bin("xc-dev").unwrap();
    c.env("XC_BUILD_GATE_DIR", dir)
        .env("XC_BUILD_SLOTS", slots)
        .env_remove("XC_BUILD_GATE")
        .arg(":gate")
        .args(cmd);
    c
}

fn spawn_holder(dir: &Path, slots: &str, cmd: &[&str]) -> Child {
    let child = gate(dir, slots, cmd).stderr(Stdio::null()).spawn().unwrap();
    // Let it take its locks before the next command starts.
    std::thread::sleep(Duration::from_millis(300));
    child
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn passes_through_exit_code() {
    let tmp = tempdir().unwrap();
    let o = gate(tmp.path(), "2", &["sh", "-c", "exit 7"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(7));
}

#[test]
fn bypass_runs_ungated() {
    let tmp = tempdir().unwrap();
    let mut holder = spawn_holder(tmp.path(), "1", &["sleep", "3"]);
    let started = Instant::now();
    let o = gate(tmp.path(), "1", &["sh", "-c", "exit 3"])
        .env("XC_BUILD_GATE", "0")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(3));
    assert!(started.elapsed() < Duration::from_secs(2));
    holder.kill().ok();
    holder.wait().ok();
}

#[test]
fn queues_when_all_slots_busy() {
    let tmp = tempdir().unwrap();
    let mut holder = spawn_holder(tmp.path(), "1", &["sleep", "2"]);
    let started = Instant::now();
    let o = gate(tmp.path(), "1", &["true"]).output().unwrap();
    assert!(o.status.success());
    assert!(started.elapsed() >= Duration::from_millis(1200));
    let err = stderr(&o);
    assert!(
        err.contains("note: xc-dev gate: all 1 build slots busy"),
        "{err}"
    );
    assert!(err.contains("got build slot 0"), "{err}");
    holder.wait().unwrap();
}

#[test]
fn same_derived_data_runs_one_at_a_time() {
    let tmp = tempdir().unwrap();
    let dd = tmp.path().join("wt/.xc-dev/DerivedData");
    let dd = dd.to_str().unwrap();
    let mut holder = spawn_holder(
        tmp.path(),
        "4",
        &["sh", "-c", "sleep 2", "x", "-derivedDataPath", dd],
    );
    let started = Instant::now();
    let o = gate(
        tmp.path(),
        "4",
        &["sh", "-c", "true", "x", "-derivedDataPath", dd],
    )
    .output()
    .unwrap();
    assert!(o.status.success());
    assert!(started.elapsed() >= Duration::from_millis(1200));
    assert!(stderr(&o).contains("another build is using this DerivedData"));
    holder.wait().unwrap();
}

#[test]
fn different_derived_data_runs_in_parallel() {
    let tmp = tempdir().unwrap();
    let a = tmp.path().join("a/DerivedData");
    let b = tmp.path().join("b/DerivedData");
    let mut holder = spawn_holder(
        tmp.path(),
        "2",
        &[
            "sh",
            "-c",
            "sleep 3",
            "x",
            "-derivedDataPath",
            a.to_str().unwrap(),
        ],
    );
    let started = Instant::now();
    let o = gate(
        tmp.path(),
        "2",
        &[
            "sh",
            "-c",
            "true",
            "x",
            "-derivedDataPath",
            b.to_str().unwrap(),
        ],
    )
    .output()
    .unwrap();
    assert!(o.status.success());
    assert!(started.elapsed() < Duration::from_secs(2));
    holder.kill().ok();
    holder.wait().ok();
}

#[test]
fn forwards_sigterm_to_the_command() {
    let tmp = tempdir().unwrap();
    let mut child = gate(tmp.path(), "1", &["sleep", "30"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    // SAFETY: signalling our own child.
    unsafe {
        libc_kill(child.id() as i32, 15);
    }
    let started = Instant::now();
    let status = child.wait().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(status.code(), Some(128 + 15));
    // The slot is free again.
    let o = gate(tmp.path(), "1", &["true"]).output().unwrap();
    assert!(!stderr(&o).contains("busy"));
}

#[test]
fn gate_var_renders_this_binary() {
    let tmp = tempdir().unwrap();
    let dotdir = tmp.path().join(".xc-dev");
    std::fs::create_dir_all(&dotdir).unwrap();
    std::fs::write(
        dotdir.join("project.toml"),
        "schema_version = 1\n[project]\npath = \"X.xcworkspace\"\nscheme = \"X\"\nconfiguration = \"Debug\"\n[project.configurations.Debug]\nbundle_id = \"com.x\"\nproduct_name = \"X\"\n",
    )
    .unwrap();
    std::fs::write(dotdir.join("simulator.toml"), "schema_version = 1\n").unwrap();
    std::fs::write(
        dotdir.join("tasks.toml"),
        "[tasks.t]\ncmd = \"{{gate}} sh -c 'exit 5'\"\n",
    )
    .unwrap();
    let o = Command::cargo_bin("xc-dev")
        .unwrap()
        .current_dir(tmp.path())
        .env("XC_BUILD_GATE_DIR", tmp.path().join("locks"))
        .args([":get", "gate"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&o.stdout)
        .trim()
        .ends_with(" :gate"));
    let o = Command::cargo_bin("xc-dev")
        .unwrap()
        .current_dir(tmp.path())
        .env("XC_BUILD_GATE_DIR", tmp.path().join("locks"))
        .arg("t")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(5));
}

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}
