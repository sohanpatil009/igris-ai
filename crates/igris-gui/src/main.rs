use dioxus::prelude::*;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn cli_exe() -> PathBuf {
    if let Ok(mut p) = std::env::current_exe() {
        p.pop();
        let candidate = p.join("igris-ai.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("target/release/igris-ai.exe")
}

fn main() {
    let window = dioxus::desktop::WindowBuilder::new()
        .with_title("IGRIS - Shadow Knight")
        .with_inner_size(dioxus::desktop::LogicalSize::new(900.0, 640.0));
    let cfg = dioxus::desktop::Config::default().with_window(window);
    dioxus::LaunchBuilder::new().with_cfg(cfg).launch(App);
}

#[component]
fn App() -> Element {
    let mut model = use_signal(|| "lfm3".to_string());
    let mut device = use_signal(|| String::new());
    let mut draft = use_signal(|| String::new());
    let mut transcript = use_signal(|| {
        vec![(
            "IGRIS".to_string(),
            "I am IGRIS, your loyal shadow knight. I stand ready. What do you need?".to_string(),
        )]
    });
    let mut voice_pid = use_signal(|| None::<u32>);
    let mut busy = use_signal(|| false);
    let mut status = use_signal(|| "Ready".to_string());

    let mut send = move |_| {
        let text = draft();
        if text.trim().is_empty() {
            return;
        }
        draft.set(String::new());
        transcript.write().push(("You".to_string(), text.clone()));
        busy.set(true);
        status.set("Thinking...".to_string());
        spawn(async move {
            let mut cmd = Command::new(cli_exe());
            cmd.arg("chat").arg(&text).env("MOON_LLM_MODEL", model());
            let d = device();
            if !d.trim().is_empty() {
                cmd.env("MOON_INPUT_DEVICE", d);
            }
            let result = cmd.output();
            let answer = match result {
                Ok(o) => {
                    let s = String::from_utf8_lossy(&o.stdout).to_string();
                    s.lines()
                        .filter(|l| !l.starts_with("  ") && !l.starts_with("executing:"))
                        .collect::<Vec<_>>()
                        .join("\n")
                        .trim()
                        .to_string()
                }
                Err(e) => format!("Tool call failed: {e}"),
            };
            transcript.write().push(("IGRIS".to_string(), answer));
            busy.set(false);
            status.set("Ready".to_string());
        });
    };

    let toggle_voice = move |_| {
        if let Some(pid) = voice_pid() {
            let _ = Command::new("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .output();
            voice_pid.set(None);
            status.set("Voice mode stopped".to_string());
        } else {
            let mut cmd = Command::new(cli_exe());
            cmd.args(["assist", "--hotkey"])
                .env("MOON_LLM_MODEL", model())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let d = device();
            if !d.trim().is_empty() {
                cmd.env("MOON_INPUT_DEVICE", d);
            }
            match cmd.spawn() {
                Ok(child) => {
                    voice_pid.set(Some(child.id()));
                    status.set("Voice mode: hold CTRL+SPACE to talk".to_string());
                }
                Err(e) => status.set(format!("Voice mode failed: {e}")),
            }
        }
    };

    rsx! {
        style { {include_str!("app.css")} }
        div { class: "shell",
            header { class: "topbar",
                div { class: "brand", "IGRIS" }
                div { class: "subtitle", "loyal shadow knight • local voice agent" }
                div { class: "status", "{status}" }
            }

            main { class: "main",
                section { class: "chat",
                    div { class: "log",
                        for (who, text) in transcript() {
                            div { class: if who == "IGRIS" { "msg igris" } else { "msg you" },
                                div { class: "who", "{who}" }
                                div { class: "body", "{text}" }
                            }
                        }
                    }
                    div { class: "composer",
                        input {
                            class: "input",
                            placeholder: "Command me...",
                            value: draft(),
                            oninput: move |e| draft.set(e.value()),
                            onkeydown: move |e| {
                                if e.key() == Key::Enter { send(()) }
                            },
                        }
                        button { class: "send", disabled: busy(), onclick: move |_| send(()), "Send" }
                    }
                }

                aside { class: "side",
                    h3 { "Controls" }
                    button { class: if voice_pid().is_some() { "voice active" } else { "voice" },
                        onclick: toggle_voice,
                        if voice_pid().is_some() { "Stop voice mode" } else { "Start voice mode" }
                    }
                    p { class: "hint", "Hold CTRL+SPACE while voice mode is running." }

                    h3 { "Settings" }
                    label { "Model" }
                    select {
                        value: model(),
                        onchange: move |e| model.set(e.value()),
                        option { value: "lfm3", "LFM3-1.7B (default)" }
                        option { value: "qwen", "Qwen3.5-4B" }
                    }
                    label { "Microphone device (optional)" }
                    input {
                        class: "input",
                        placeholder: "Microphone Array",
                        value: device(),
                        oninput: move |e| device.set(e.value()),
                    }
                    p { class: "note", "No memory or reminder tools exist in the MCP-only build." }
                }
            }
        }
    }
}
