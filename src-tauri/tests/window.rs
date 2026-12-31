//! Starts the real app with a real window and has `window.js` click through it. This is
//! what checks that the page, the content policy, the permissions and the commands fit
//! together. Run it with `cargo test --test window`.
//!
//! To have it do something else, put the path of another script in `CRATE_TEST_SCRIPT`.
//! That one does get access to the internet.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Command;
use std::time::{Duration, Instant};

use tauri::Manager;
use tauri::webview::Cookie;

/// Plenty, also for the slow computers this runs on at GitHub. If all goes well, it is over
/// in ten seconds.
const PATIENCE: Duration = Duration::from_secs(120);

fn main() {
    if std::env::var_os("CRATE_DATA_DIR").is_some() {
        return app();
    }
    // The app itself runs in a second process with a data folder of its own.
    let dir = tempfile::tempdir().unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env("CRATE_DATA_DIR", dir.path().join("app"))
        .env("CRATE_KEYSTORE", "file")
        .env("CRATE_TEST_MUSIC", dir.path().join("music"));
    if std::env::var_os("CRATE_TEST_SCRIPT").is_none() {
        // No way out to the internet, so nothing depends on what is on the other side.
        command.envs(["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"].map(|name| (name, "http://127.0.0.1:9")));
        command.env("CRATE_SIGN_IN_PAGE", "about:blank");
    }
    let mut child = command.spawn().unwrap();
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if began.elapsed() > PATIENCE {
            child.kill().unwrap();
            panic!("the app did not finish in time");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "the window test failed ({status})");
    let work = dir.path().join("app").join("cache").join("work");
    let left = std::fs::read_dir(work).map_or(0, Iterator::count);
    assert_eq!(left, 0, "temporary files are left behind");
    println!("window test passed in {:.1} s", began.elapsed().as_secs_f64());
}

fn app() {
    let began = Instant::now();
    let app = crate_desktop::build().unwrap();
    let handle = app.handle().clone();
    std::thread::spawn(move || {
        let result = drive(&handle, began);
        println!("{}", result.as_deref().unwrap_or_else(|problem| problem));
        handle.exit(i32::from(result.is_err()));
    });
    crate_desktop::run(app);
}

/// Plays the part of the user and the site: the script has Crate open its sign-in window,
/// and here that window gets what the site would put there.
fn sign_in_to_deezer(app: &tauri::AppHandle, began: Instant) -> Result<(), String> {
    let window = loop {
        if let Some(window) = app.get_webview_window("signin-deezer") {
            break window;
        }
        if began.elapsed() > PATIENCE / 2 {
            // The script tells what went wrong.
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let cookie = Cookie::build(("arl", "secret")).domain(".deezer.com").path("/").secure(true).http_only(true);
    window.set_cookie(cookie.build()).map_err(|err| err.to_string())
}

fn drive(app: &tauri::AppHandle, began: Instant) -> Result<String, String> {
    let ask = |script: &str| -> Option<String> {
        let window = app.get_webview_window("main")?;
        let (tx, rx) = std::sync::mpsc::channel();
        window.eval_with_callback(script, move |answer| drop(tx.send(answer))).ok()?;
        rx.recv_timeout(Duration::from_secs(5)).ok()
    };
    let wait_for = |script: &str| {
        while began.elapsed() < PATIENCE - Duration::from_secs(5) {
            match ask(script) {
                Some(answer) if !matches!(answer.as_str(), "" | "null" | "false" | "undefined") => return Some(answer),
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        None
    };
    wait_for("document.querySelector('#version')?.textContent?.startsWith('v') ?? false")
        .ok_or("the page did not connect to the engine")?;
    let ready = began.elapsed();
    let music = serde_json::to_string(&std::env::var("CRATE_TEST_MUSIC").unwrap()).unwrap();
    let script = match std::env::var_os("CRATE_TEST_SCRIPT") {
        Some(path) => std::fs::read_to_string(path).unwrap(),
        None => include_str!("window.js").into(),
    };
    ask(&format!("window.testMusic = {music};\n{script}"));
    if std::env::var_os("CRATE_TEST_SCRIPT").is_none() {
        sign_in_to_deezer(app, began)?;
    }
    // A string inside a string: once from the page, once from the web view.
    let answer = wait_for("window.testOutcome ?? false").ok_or_else(|| {
        format!(
            "the script did not finish; the last thing it did: {}",
            ask("window.testStep.join('\\n')").unwrap_or_default()
        )
    })?;
    let text: String = serde_json::from_str(&answer).map_err(|_| answer.clone())?;
    let failures: Vec<String> = serde_json::from_str(&text).map_err(|_| text.clone())?;
    if failures.is_empty() {
        let slow = ask("window.testStep.slice(0, -1).join(', ')").unwrap_or_default();
        Ok(format!("connected and drawn after {} ms; what took long: {slow}", ready.as_millis()))
    } else {
        Err(format!("FAILED:\n  {}", failures.join("\n  ")))
    }
}
