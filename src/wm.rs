use std::fs;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

/// Title ct2mon gives its terminal window. Konsole titles windows after the
/// foreground program, so this is also what its caption shows. The window
/// belongs to the terminal emulator process, not to ct2mon, which is why the
/// launcher and the minimizer match the window by process ancestry first and
/// fall back to this title.
pub const TERMINAL_TITLE: &str = "ct2mon";

fn stdout_of(cmd: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run_ok(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

/// The running process plus its ancestors, nearest first. A terminal window is
/// owned by the terminal emulator, which is ct2mon's parent when the launcher
/// started it (or an ancestor when ct2mon runs from a shell).
pub fn process_ancestry() -> Vec<u32> {
    let mut chain = vec![std::process::id()];
    let mut current = std::process::id();
    for _ in 0..12 {
        let Ok(stat) = fs::read_to_string(format!("/proc/{current}/stat")) else {
            break;
        };
        let Some(close) = stat.rfind(')') else { break };
        // Fields after "(comm)": state ppid pgrp ...
        let ppid = stat[close + 1..]
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse::<u32>().ok());
        let Some(ppid) = ppid else { break };
        if ppid <= 1 || chain.contains(&ppid) {
            break;
        }
        chain.push(ppid);
        current = ppid;
    }
    chain
}

/// Reduce the ct2mon window to the taskbar, trying the available window-manager
/// routes in order. Returns false when none of them are usable here.
pub fn minimize_window() -> bool {
    // KDE (Wayland or X11): KWin's scripting D-Bus interface is the precise route
    // because it can match the window by process ancestry.
    if minimize_via_kwin() {
        return true;
    }

    // kdotool is an xdotool clone for KDE Plasma.
    if let Some(wid) = stdout_of("kdotool", &["search", "--name", TERMINAL_TITLE])
        .as_deref()
        .and_then(first_line)
    {
        if run_ok("kdotool", &["windowminimize", &wid]) {
            return true;
        }
    }

    // X11 sessions: xdotool talks to the window manager directly.
    if std::env::var_os("DISPLAY").is_some() {
        if let Some(wid) = stdout_of("xdotool", &["search", "--name", TERMINAL_TITLE])
            .as_deref()
            .and_then(first_line)
        {
            if run_ok("xdotool", &["windowminimize", &wid]) {
                return true;
            }
        }
    }

    false
}

/// KWin's scripting D-Bus interface also works on Wayland and needs no extra
/// packages. A loaded script only runs when asked, so it is loaded, run and
/// unloaded in one go.
fn minimize_via_kwin() -> bool {
    static SEQ: AtomicU64 = AtomicU64::new(0);

    if dbus_send(&[
        "--session",
        "--print-reply",
        "--dest=org.kde.KWin",
        "/",
        "org.freedesktop.DBus.Introspectable.Introspect",
    ])
    .is_none()
    {
        return false;
    }

    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let script_path = std::env::temp_dir().join(format!(
        "ct2mon-min-{}-{}.js",
        std::process::id(),
        seq
    ));
    let ancestry: Vec<String> = process_ancestry()
        .iter()
        .map(u32::to_string)
        .collect();
    let script = format!(
        "var pids = [{}];\n\
         var title = {};\n\
         var all = workspace.windowList();\n\
         var win = null;\n\
         for (var a = 0; a < pids.length && !win; a++) {{\n\
         \x20 for (var i = 0; i < all.length; i++) {{\n\
         \x20   if (all[i].pid === pids[a]) {{ win = all[i]; break; }}\n\
         \x20 }}\n\
         }}\n\
         if (!win) {{\n\
         \x20 var re = new RegExp(\"(^|: )\" + title + \"( —|$)\");\n\
         \x20 for (var j = 0; j < all.length; j++) {{\n\
         \x20   if (re.test(all[j].caption)) {{ win = all[j]; break; }}\n\
         \x20 }}\n\
         }}\n\
         if (win) {{ win.minimized = true; }}\n",
        ancestry.join(","),
        js_string(TERMINAL_TITLE)
    );
    if fs::write(&script_path, script).is_err() {
        return false;
    }
    let script_arg = format!("string:{}", script_path.to_string_lossy());
    let plugin = format!("ct2mon-min-{}-{}", std::process::id(), seq);

    let loaded = dbus_send(&[
        "--session",
        "--print-reply",
        "--dest=org.kde.KWin",
        "/Scripting",
        "org.kde.kwin.Scripting.loadScript",
        &script_arg,
        &format!("string:{plugin}"),
    ]);

    let id = loaded.as_deref().and_then(|text| {
        text.split_whitespace()
            .last()
            .and_then(|v| v.parse::<i64>().ok())
    });

    let mut done = false;
    if let Some(id) = id {
        if id >= 0 {
            done = run_ok(
                "dbus-send",
                &[
                    "--session",
                    "--print-reply",
                    "--dest=org.kde.KWin",
                    &format!("/Scripting/Script{id}"),
                    "org.kde.kwin.Script.run",
                ],
            );
        }
        let _ = run_ok(
            "dbus-send",
            &[
                "--session",
                "--print-reply",
                "--dest=org.kde.KWin",
                "/Scripting",
                "org.kde.kwin.Scripting.unloadScript",
                &format!("string:{plugin}"),
            ],
        );
    }
    let _ = fs::remove_file(&script_path);
    done
}

fn dbus_send(args: &[&str]) -> Option<String> {
    stdout_of("dbus-send", args)
}

/// Quote a string as a JavaScript string literal.
fn js_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}
