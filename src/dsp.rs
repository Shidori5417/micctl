use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use crate::sfx;
use crate::state::{
    get_daemon_pid_file, get_filter_conf_file, get_monitor_pid_file, get_playback_pid_file,
    get_systemd_service_file, State,
};

static CACHED_NODE_ID: AtomicU32 = AtomicU32::new(0);
static MANAGED_CHILDREN: Mutex<Vec<Child>> = Mutex::new(Vec::new());

fn reap_finished_children() {
    if let Ok(mut children) = MANAGED_CHILDREN.lock() {
        children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }
}

fn track_child(child: Child) {
    if let Ok(mut children) = MANAGED_CHILDREN.lock() {
        children.retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        children.push(child);
    }
}

const RNNOISE_CANDIDATE_PATHS: &[&str] = &[
    "/usr/lib/ladspa/librnnoise_ladspa.so",
    "/usr/lib64/ladspa/librnnoise_ladspa.so",
    "/usr/local/lib/ladspa/librnnoise_ladspa.so",
];

pub fn find_rnnoise_plugin() -> Option<&'static str> {
    for p in RNNOISE_CANDIDATE_PATHS {
        if Path::new(p).exists() {
            return Some(*p);
        }
    }
    None
}

pub fn send_notification(title: &str, message: &str, urgency: &str) {
    // Try notify-send with synchronous hint to prevent spamming notification bubbles in Hyprland
    let status = Command::new("notify-send")
        .args([
            "-a",
            "micctl",
            "-h",
            "string:x-canonical-private-synchronous:micctl",
            "-u",
            urgency,
            title,
            message,
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    if status.is_err() {
        let urg = match urgency {
            "critical" => notify_rust::Urgency::Critical,
            "low" => notify_rust::Urgency::Low,
            _ => notify_rust::Urgency::Normal,
        };
        let _ = notify_rust::Notification::new()
            .appname("micctl")
            .summary(title)
            .body(message)
            .urgency(urg)
            .show();
    }
}

pub fn get_capture_node_id() -> Option<u32> {
    let cached = CACHED_NODE_ID.load(Ordering::Relaxed);
    if cached > 0 {
        return Some(cached);
    }

    let output = Command::new("pw-dump").output().ok()?;
    if !output.status.success() {
        return None;
    }

    let json_val: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let arr = json_val.as_array()?;

    for obj in arr {
        if let Some(props) = obj.get("info").and_then(|i| i.get("props")) {
            if props.get("node.name").and_then(|n| n.as_str()) == Some("micctl_capture") {
                if let Some(id) = obj.get("id").and_then(|i| i.as_u64()) {
                    let id_u32 = id as u32;
                    CACHED_NODE_ID.store(id_u32, Ordering::Relaxed);
                    return Some(id_u32);
                }
            }
        }
    }

    None
}

pub fn invalidate_cached_node_id() {
    CACHED_NODE_ID.store(0, Ordering::Relaxed);
}

/// Ultra-fast (0-5ms) zero-lag in-memory PipeWire kernel param update.
pub fn update_live_eq(bass: f64, mid: f64, treble: f64) -> bool {
    let mut node_id = match get_capture_node_id() {
        Some(id) => id,
        None => return false,
    };

    let props_str = format!(
        r#"{{ "params": [ "eq_bass:Gain", {:.1}, "eq_mid:Gain", {:.1}, "eq_treble:Gain", {:.1} ] }}"#,
        bass, mid, treble
    );

    let res = Command::new("pw-cli")
        .args(["s", &node_id.to_string(), "Props", &props_str])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    if let Ok(st) = res {
        if st.success() {
            return true;
        }
    }

    // If failed, cache might be invalid (e.g. node restarted)
    invalidate_cached_node_id();
    node_id = match get_capture_node_id() {
        Some(id) => id,
        None => return false,
    };

    let retry_res = Command::new("pw-cli")
        .args(["s", &node_id.to_string(), "Props", &props_str])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    retry_res.map(|s| s.success()).unwrap_or(false)
}

struct FilterNode {
    node_type: &'static str,
    name: &'static str,
    plugin: Option<&'static str>,
    label: &'static str,
    control: String,
}

pub fn generate_filter_conf(state: &State) -> String {
    let mut nodes: Vec<FilterNode> = Vec::new();
    let fx = state.fx_mode.as_str();

    match fx {
        "ultra_nuke" => {
            // Ultra Nuke / Kıyamet Modu: Multi-stage sub bass saturation (+50 dB total boost)
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "u_sub60",
                plugin: None,
                label: "bq_lowshelf",
                control: r#"{ "Freq" = 60.0 "Q" = 2.5 "Gain" = 18.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "u_bass100",
                plugin: None,
                label: "bq_lowshelf",
                control: r#"{ "Freq" = 100.0 "Q" = 2.0 "Gain" = 18.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "u_bass160",
                plugin: None,
                label: "bq_lowshelf",
                control: r#"{ "Freq" = 160.0 "Q" = 1.5 "Gain" = 15.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "u_mid_dist",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 1400.0 "Q" = 2.5 "Gain" = 15.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "u_high_air",
                plugin: None,
                label: "bq_highshelf",
                control: r#"{ "Freq" = 5000.0 "Q" = 1.0 "Gain" = 10.0 }"#.into(),
            });
        }
        "nuke" => {
            // Standard Nuke Mode
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "nuke_sub",
                plugin: None,
                label: "bq_lowshelf",
                control: r#"{ "Freq" = 80.0 "Q" = 2.0 "Gain" = 15.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "nuke_bass",
                plugin: None,
                label: "bq_lowshelf",
                control: r#"{ "Freq" = 150.0 "Q" = 1.5 "Gain" = 15.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "nuke_mid",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 1200.0 "Q" = 2.0 "Gain" = 12.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "nuke_high",
                plugin: None,
                label: "bq_highshelf",
                control: r#"{ "Freq" = 4500.0 "Q" = 1.0 "Gain" = 8.0 }"#.into(),
            });
        }
        "robot" => {
            // Metallic Robot / Cybernetic Dalek Mode
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "rob_hp",
                plugin: None,
                label: "bq_highpass",
                control: r#"{ "Freq" = 180.0 "Q" = 1.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "rob_res1",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 450.0 "Q" = 7.0 "Gain" = 14.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "rob_res2",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 950.0 "Q" = 8.0 "Gain" = 16.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "rob_res3",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 1900.0 "Q" = 7.0 "Gain" = 14.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "rob_lp",
                plugin: None,
                label: "bq_lowpass",
                control: r#"{ "Freq" = 3600.0 "Q" = 1.0 }"#.into(),
            });
        }
        "rabbit" => {
            // Rabbit / Chipmunk / Helium Mode
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "rab_hp",
                plugin: None,
                label: "bq_highpass",
                control: r#"{ "Freq" = 550.0 "Q" = 1.5 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "rab_cut_bass",
                plugin: None,
                label: "bq_lowshelf",
                control: r#"{ "Freq" = 400.0 "Q" = 0.707 "Gain" = -18.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "rab_nasal",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 2600.0 "Q" = 3.0 "Gain" = 14.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "rab_squeak",
                plugin: None,
                label: "bq_highshelf",
                control: r#"{ "Freq" = 4800.0 "Q" = 1.5 "Gain" = 16.0 }"#.into(),
            });
        }
        "demon" => {
            // Demon / Monster Deep Growl Mode
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "dem_sub",
                plugin: None,
                label: "bq_lowshelf",
                control: r#"{ "Freq" = 75.0 "Q" = 2.0 "Gain" = 18.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "dem_growl",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 190.0 "Q" = 2.5 "Gain" = 14.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "dem_lp",
                plugin: None,
                label: "bq_lowpass",
                control: r#"{ "Freq" = 1100.0 "Q" = 1.2 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "dem_cut_high",
                plugin: None,
                label: "bq_highshelf",
                control: r#"{ "Freq" = 1800.0 "Q" = 0.707 "Gain" = -16.0 }"#.into(),
            });
        }
        "walkie_talkie" => {
            // Walkie-Talkie / Megaphone Mode
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "hp_radio",
                plugin: None,
                label: "bq_highpass",
                control: r#"{ "Freq" = 500.0 "Q" = 1.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "lp_radio",
                plugin: None,
                label: "bq_lowpass",
                control: r#"{ "Freq" = 3200.0 "Q" = 1.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "peak_radio1",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 1800.0 "Q" = 3.0 "Gain" = 10.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "peak_radio2",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 2600.0 "Q" = 2.5 "Gain" = 6.0 }"#.into(),
            });
        }
        "telephone" => {
            // Vintage Telephone Mode
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "hp_phone",
                plugin: None,
                label: "bq_highpass",
                control: r#"{ "Freq" = 300.0 "Q" = 1.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "lp_phone",
                plugin: None,
                label: "bq_lowpass",
                control: r#"{ "Freq" = 3400.0 "Q" = 1.0 }"#.into(),
            });
            nodes.push(FilterNode {
                node_type: "builtin",
                name: "peak_phone",
                plugin: None,
                label: "bq_peaking",
                control: r#"{ "Freq" = 1200.0 "Q" = 1.5 "Gain" = 6.0 }"#.into(),
            });
        }
        _ => {
            // Standard Studio EQ Chain (dynamically adjustable via pw-cli Props)
            if state.lowcut {
                nodes.push(FilterNode {
                    node_type: "builtin",
                    name: "eq_hp",
                    plugin: None,
                    label: "bq_highpass",
                    control: r#"{ "Freq" = 80.0 "Q" = 0.707 }"#.into(),
                });
            }

            nodes.push(FilterNode {
                node_type: "builtin",
                name: "eq_bass",
                plugin: None,
                label: "bq_lowshelf",
                control: format!(
                    r#"{{ "Freq" = {:.1} "Q" = 0.707 "Gain" = {:.1} }}"#,
                    state.bass_freq, state.bass
                ),
            });

            nodes.push(FilterNode {
                node_type: "builtin",
                name: "eq_mid",
                plugin: None,
                label: "bq_peaking",
                control: format!(
                    r#"{{ "Freq" = {:.1} "Q" = 1.0 "Gain" = {:.1} }}"#,
                    state.mid_freq, state.mid
                ),
            });

            nodes.push(FilterNode {
                node_type: "builtin",
                name: "eq_treble",
                plugin: None,
                label: "bq_highshelf",
                control: format!(
                    r#"{{ "Freq" = {:.1} "Q" = 0.707 "Gain" = {:.1} }}"#,
                    state.treble_freq, state.treble
                ),
            });

            if state.noise_suppression && find_rnnoise_plugin().is_some() {
                // Insert RNNoise after low-cut
                let insert_idx = if state.lowcut { 1 } else { 0 };
                nodes.insert(
                    insert_idx,
                    FilterNode {
                        node_type: "ladspa",
                        name: "rnnoise",
                        plugin: Some("librnnoise_ladspa"),
                        label: "noise_suppressor_stereo",
                        control: r#"{ "VAD Threshold (%)" = 50.0 }"#.into(),
                    },
                );
            }
        }
    }

    let mut links = Vec::new();
    for i in 0..nodes.len().saturating_sub(1) {
        links.push(format!(
            r#"{{ output = "{}:Out" input = "{}:In" }}"#,
            nodes[i].name,
            nodes[i + 1].name
        ));
    }

    let mut nodes_str = String::new();
    for n in &nodes {
        nodes_str.push_str("                    {\n");
        nodes_str.push_str(&format!(
            "                        type    = {}\n",
            n.node_type
        ));
        nodes_str.push_str(&format!("                        name    = {}\n", n.name));
        if let Some(p) = n.plugin {
            nodes_str.push_str(&format!("                        plugin  = \"{}\"\n", p));
        }
        nodes_str.push_str(&format!("                        label   = {}\n", n.label));
        nodes_str.push_str(&format!(
            "                        control = {}\n",
            n.control
        ));
        nodes_str.push_str("                    }\n");
    }

    let mut links_str = String::new();
    for link in &links {
        links_str.push_str(&format!("                    {}\n", link));
    }

    format!(
        r#"# micctl auto-generated configuration
context.properties = {{
    log.level = 0
}}

context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}}

context.modules = [
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-adapter }}
    {{ name = libpipewire-module-filter-chain
        args = {{
            node.description = "Enhanced Microphone (micctl)"
            media.name       = "micctl Virtual Source"
            filter.graph = {{
                nodes = [
{}                ]
                links = [
{}                ]
            }}
            audio.channels = 2
            audio.position = [ FL FR ]
            capture.props = {{
                node.name    = "micctl_capture"
                node.passive = true
            }}
            playback.props = {{
                node.name        = "micctl_source"
                node.description = "Enhanced Microphone (micctl)"
                media.class      = "Audio/Source"
            }}
        }}
    }}
]
"#,
        nodes_str, links_str
    )
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid <= 1 || pid > i32::MAX as u32 {
        return false;
    }
    let proc_path = format!("/proc/{}", pid);
    if !Path::new(&proc_path).exists() {
        return false;
    }
    // Check if not zombie
    if let Ok(stat) = fs::read_to_string(format!("{}/stat", proc_path)) {
        let parts: Vec<&str> = stat.split_whitespace().collect();
        if parts.len() > 2 && parts[2] == "Z" {
            return false;
        }
    }
    true
}

fn pid_matches_cmdline(pid: u32, program: &str) -> bool {
    if !is_pid_alive(pid) {
        return false;
    }
    let Ok(cmdline) = fs::read(format!("/proc/{}/cmdline", pid)) else {
        return false;
    };
    let Ok(executable) = fs::read_link(format!("/proc/{pid}/exe")) else {
        return false;
    };
    executable.file_name().is_some_and(|name| name == program)
        && matches_managed_args(program, &cmdline)
}

fn matches_managed_args(program: &str, cmdline: &[u8]) -> bool {
    let args: Vec<_> = cmdline.split(|&byte| byte == 0).skip(1).collect();
    match program {
        "pipewire" => {
            use std::os::unix::ffi::OsStrExt;
            let config = get_filter_conf_file();
            args.windows(2)
                .any(|pair| pair == [b"-c".as_slice(), config.as_os_str().as_bytes()])
        }
        "pw-loopback" => args
            .windows(2)
            .any(|pair| pair == [b"-C".as_slice(), b"micctl_source"]),
        "mpv" => args.contains(&b"--audio-device=pulse/micctl_soundboard".as_slice()),
        _ => false,
    }
}

// Recover managed helpers left behind without a PID file.
fn stop_orphans(program: &str) {
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            if let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) {
                send_signal_if_valid(pid, program, libc::SIGTERM);
            }
        }
    }
}

fn read_validated_pid(pid_file: &Path, program: &str) -> Option<u32> {
    let content = fs::read_to_string(pid_file).ok()?;
    let pid = content.trim().parse::<u32>().ok()?;
    if pid_matches_cmdline(pid, program) {
        Some(pid)
    } else {
        None
    }
}

fn send_signal_if_valid(pid: u32, program: &str, sig: libc::c_int) -> bool {
    if pid_matches_cmdline(pid, program) {
        // SAFETY: `pid` is validated to be in `2..=i32::MAX` and its `/proc/<pid>/cmdline`
        // and the executable/arguments identify the managed helper.
        unsafe { libc::kill(pid as i32, sig) == 0 }
    } else {
        false
    }
}

pub fn stop_child_gracefully(child: &mut std::process::Child) {
    let pid = child.id();
    if pid > 1 && pid <= i32::MAX as u32 {
        unsafe {
            libc::kill(pid as i32, libc::SIGTERM);
        }
    }
    let _ = child.wait();
}

fn resolve_test_wav_dir(runtime_dir: Option<OsString>, fallback_dir: PathBuf) -> PathBuf {
    if let Some(dir) = runtime_dir.filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    let _ = builder.create(&fallback_dir);
    fallback_dir
}

pub fn test_wav_path() -> PathBuf {
    let fallback = directories::BaseDirs::new()
        .map(|d| d.cache_dir().join("micctl"))
        .unwrap_or_else(crate::state::get_config_dir);
    let dir = resolve_test_wav_dir(std::env::var_os("XDG_RUNTIME_DIR"), fallback);
    dir.join(format!("micctl_test_{}.wav", std::process::id()))
}

pub fn is_daemon_running() -> bool {
    reap_finished_children();
    let pid_file = get_daemon_pid_file();
    if !pid_file.exists() {
        return false;
    }
    if read_validated_pid(&pid_file, "pipewire").is_some() {
        return true;
    }
    let _ = fs::remove_file(pid_file);
    false
}

pub fn get_daemon_pid() -> Option<u32> {
    let pid_file = get_daemon_pid_file();
    if !pid_file.exists() {
        return None;
    }
    if let Some(pid) = read_validated_pid(&pid_file, "pipewire") {
        return Some(pid);
    }
    let _ = fs::remove_file(pid_file);
    None
}

pub fn write_config(state: &State) -> std::io::Result<()> {
    crate::state::ensure_dirs()?;
    let content = generate_filter_conf(state);
    fs::write(get_filter_conf_file(), content)
}

pub fn apply_gain(gain_pct: u32) {
    let pct = gain_pct.min(200);
    let _ = Command::new("pactl")
        .args(["set-source-volume", "micctl_source", &format!("{}%", pct)])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn is_muted() -> bool {
    if let Ok(out) = Command::new("pactl")
        .args(["get-source-mute", "micctl_source"])
        .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout).to_lowercase();
        return stdout.contains("yes");
    }
    false
}

pub fn set_mute(val: Option<bool>) -> bool {
    let arg = match val {
        None => "toggle",
        Some(true) => "1",
        Some(false) => "0",
    };
    let _ = Command::new("pactl")
        .args(["set-source-mute", "micctl_source", arg])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let muted = is_muted();
    let status_str = if muted {
        "Susturuldu (Muted)"
    } else {
        "Açıldı (Unmuted)"
    };
    send_notification("🎙️ Mikrofon", status_str, "normal");
    muted
}

pub fn get_default_source() -> String {
    if let Ok(out) = Command::new("pactl").arg("get-default-source").output() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    "Bilinmiyor".to_string()
}

pub fn set_as_default_mic() -> bool {
    Command::new("pactl")
        .args(["set-default-source", "micctl_source"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn ensure_soundboard() {
    let sinks_out = Command::new("pactl")
        .args(["list", "sinks", "short"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();

    if !sinks_out.contains("micctl_soundboard") {
        let _ = Command::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                "sink_name=micctl_soundboard",
                "sink_properties=device.description=micctl_Soundboard",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        thread::sleep(Duration::from_millis(100));
    }

    // 1. Link soundboard to microphone capture node (Discord/app sees it)
    let _ = Command::new("pw-link")
        .args(["micctl_soundboard:monitor_FL", "micctl_capture:input_FL"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = Command::new("pw-link")
        .args(["micctl_soundboard:monitor_FR", "micctl_capture:input_FR"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    // 2. Link soundboard to user's headphones / default sink (User hears it)
    if let Ok(out) = Command::new("pactl").arg("get-default-sink").output() {
        let def_sink = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !def_sink.is_empty() && def_sink != "micctl_soundboard" {
            let _ = Command::new("pw-link")
                .args([
                    "micctl_soundboard:monitor_FL",
                    &format!("{}:playback_FL", def_sink),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = Command::new("pw-link")
                .args([
                    "micctl_soundboard:monitor_FR",
                    &format!("{}:playback_FR", def_sink),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

pub fn play_audio_to_mic(file_path: &Path, volume: u32) -> bool {
    let p = match file_path.canonicalize() {
        Ok(path) => path,
        Err(_) => return false,
    };
    if !p.exists() {
        return false;
    }

    ensure_soundboard();
    stop_audio_playback();

    let mut cmd = Command::new("mpv");
    cmd.args([
        "--no-config",
        "--keep-open=no",
        "--no-video",
        "--audio-device=pulse/micctl_soundboard",
        &format!("--volume={}", volume.clamp(10, 150)),
    ])
    .arg(&p);
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    if let Ok(child_proc) = cmd.spawn() {
        let pid = child_proc.id();
        track_child(child_proc);
        let _ = fs::write(get_playback_pid_file(), pid.to_string());
        true
    } else {
        false
    }
}

pub fn stop_audio_playback() -> bool {
    let pid_file = get_playback_pid_file();
    if pid_file.exists() {
        if let Some(pid) = read_validated_pid(&pid_file, "mpv") {
            send_signal_if_valid(pid, "mpv", libc::SIGTERM);
        }
        let _ = fs::remove_file(&pid_file);
    }

    stop_orphans("mpv");
    reap_finished_children();

    true
}

pub fn is_audio_playing() -> bool {
    reap_finished_children();
    let pid_file = get_playback_pid_file();
    if !pid_file.exists() {
        return false;
    }
    if read_validated_pid(&pid_file, "mpv").is_some() {
        return true;
    }
    let _ = fs::remove_file(pid_file);
    false
}

pub fn play_sfx(name: &str) {
    let _ = sfx::ensure_sounds();
    if let Some(path) = sfx::get_sound_path(name) {
        if path.exists() {
            play_audio_to_mic(&path, 100);
        }
    }
}

pub fn start_daemon(state: &State) -> bool {
    invalidate_cached_node_id();
    if is_daemon_running() {
        ensure_soundboard();
        return true;
    }

    if write_config(state).is_err() {
        return false;
    }

    let conf_path = get_filter_conf_file();
    let mut cmd = Command::new("pipewire");
    cmd.arg("-c").arg(&conf_path);
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    if let Ok(proc) = cmd.spawn() {
        let pid = proc.id();
        track_child(proc);
        let _ = fs::write(get_daemon_pid_file(), pid.to_string());

        // Wait until micctl_source appears in pactl list sources
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(100));
            if let Ok(out) = Command::new("pactl")
                .args(["list", "sources", "short"])
                .output()
            {
                let text = String::from_utf8_lossy(&out.stdout);
                if text.contains("micctl_source") {
                    apply_gain(state.gain);
                    ensure_soundboard();
                    return true;
                }
            }
        }
    }

    false
}

pub fn stop_daemon() -> bool {
    invalidate_cached_node_id();
    if let Some(pid) = get_daemon_pid() {
        send_signal_if_valid(pid, "pipewire", libc::SIGTERM);
        for _ in 0..15 {
            if !is_pid_alive(pid) {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        if is_pid_alive(pid) {
            send_signal_if_valid(pid, "pipewire", libc::SIGKILL);
        }
        let _ = fs::remove_file(get_daemon_pid_file());
    }
    stop_orphans("pipewire");

    stop_monitoring();
    stop_audio_playback();
    reap_finished_children();
    true
}

pub fn restart_daemon(state: &State) -> bool {
    stop_daemon();
    thread::sleep(Duration::from_millis(100));
    start_daemon(state)
}

pub fn is_monitoring() -> bool {
    reap_finished_children();
    let pid_file = get_monitor_pid_file();
    if !pid_file.exists() {
        return false;
    }
    if read_validated_pid(&pid_file, "pw-loopback").is_some() {
        return true;
    }
    let _ = fs::remove_file(pid_file);
    false
}

pub fn start_monitoring() -> bool {
    if is_monitoring() {
        return true;
    }
    let mut cmd = Command::new("pw-loopback");
    cmd.args(["-C", "micctl_source"]);
    cmd.stdout(Stdio::null());
    cmd.stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    if let Ok(proc) = cmd.spawn() {
        let pid = proc.id();
        track_child(proc);
        let _ = fs::write(get_monitor_pid_file(), pid.to_string());
        true
    } else {
        false
    }
}

pub fn stop_monitoring() -> bool {
    let pid_file = get_monitor_pid_file();
    if pid_file.exists() {
        if let Some(pid) = read_validated_pid(&pid_file, "pw-loopback") {
            send_signal_if_valid(pid, "pw-loopback", libc::SIGTERM);
        }
        let _ = fs::remove_file(&pid_file);
    }
    stop_orphans("pw-loopback");
    reap_finished_children();
    true
}

pub fn is_systemd_enabled() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-enabled", "micctl"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains("enabled"))
        .unwrap_or(false)
}

/// Quotes and escapes an argument for a systemd `ExecStart=` command line.
///
/// Follows `systemd.syntax(7)` / `systemd.service(5)` rules:
/// `%` is doubled to avoid specifier expansion, `$` is doubled to avoid
/// environment variable expansion, and quotes/backslashes/control characters
/// are C-escaped inside double quotes.
pub(crate) fn quote_systemd_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            '%' => out.push_str("%%"),
            '$' => out.push_str("$$"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn format_systemd_exec_path(path: &str) -> String {
    let is_simple = !path.is_empty()
        && path.starts_with('/')
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.' | b'+'));
    if is_simple {
        path.to_string()
    } else {
        quote_systemd_arg(path)
    }
}

fn resolve_executable_in_path(program: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    for dir in std::env::split_paths(path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(program);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn find_pipewire_binary() -> PathBuf {
    resolve_executable_in_path("pipewire", std::env::var_os("PATH").as_deref())
        .unwrap_or_else(|| PathBuf::from("/usr/bin/pipewire"))
}

pub(crate) fn render_systemd_service(
    pipewire_bin: &Path,
    conf_path: &Path,
) -> std::io::Result<String> {
    let pipewire_str = pipewire_bin.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "pipewire yolu geçerli UTF-8 değil",
        )
    })?;
    let conf_str = conf_path.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "yapılandırma yolu geçerli UTF-8 değil",
        )
    })?;

    Ok(format!(
        r#"[Unit]
Description=micctl Microphone DSP Filter Chain Service
After=pipewire.service
PartOf=pipewire.service

[Service]
Type=simple
ExecStart={} -c {}
Restart=on-failure
RestartSec=1

[Install]
WantedBy=pipewire.service
"#,
        format_systemd_exec_path(pipewire_str),
        quote_systemd_arg(conf_str)
    ))
}

fn write_unit_if_changed(svc_file: &Path, content: &str) -> std::io::Result<bool> {
    if let Some(parent) = svc_file.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::read_to_string(svc_file).ok().as_deref() == Some(content) {
        return Ok(false);
    }
    fs::write(svc_file, content)?;
    Ok(true)
}

pub fn ensure_systemd_service_file() -> std::io::Result<()> {
    let svc_file = get_systemd_service_file();
    let pipewire_bin = find_pipewire_binary();
    let conf_path = get_filter_conf_file();
    let content = render_systemd_service(&pipewire_bin, &conf_path)?;
    if write_unit_if_changed(&svc_file, &content)? {
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
    }
    Ok(())
}

pub fn set_systemd_autostart(enable: bool) -> bool {
    if enable && !get_filter_conf_file().exists() {
        let st = crate::state::load_state();
        let _ = write_config(&st);
    }
    let _ = ensure_systemd_service_file();
    let action = if enable { "enable" } else { "disable" };
    Command::new("systemctl")
        .args(["--user", action, "micctl"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_args_require_exact_routing() {
        assert!(!matches_managed_args(
            "mpv",
            b"mpv\0movie-with-micctl_soundboard\0"
        ));
        assert!(matches_managed_args(
            "mpv",
            b"mpv\0--audio-device=pulse/micctl_soundboard\0sound.wav\0"
        ));
        assert!(!matches_managed_args("pipewire", b"pipewire\0"));
        assert!(!matches_managed_args(
            "pw-loopback",
            b"pw-loopback\0-C\0other_micctl_source\0"
        ));
    }

    #[test]
    fn pid_validation_rejects_invalid_and_mismatched() {
        assert!(!is_pid_alive(0));
        assert!(!is_pid_alive(1));
        assert!(!is_pid_alive(u32::MAX));
        assert!(!is_pid_alive(i32::MAX as u32 + 1));
        assert!(!pid_matches_cmdline(0, "pipewire"));
        assert!(!pid_matches_cmdline(1, "init"));

        let self_pid = std::process::id();
        assert!(!pid_matches_cmdline(
            self_pid,
            "definitely-not-this-test-binary-xyz"
        ));
    }

    #[test]
    fn systemd_unit_quotes_spaces_and_special_chars() {
        let bin = Path::new("/usr/bin/pipewire");
        let conf = Path::new("/home/alice/My Config/100% $HOME \"a\"\\b/filter-chain.conf");
        let unit = render_systemd_service(bin, conf).expect("unit should render");

        assert!(unit.contains(
            r#"ExecStart=/usr/bin/pipewire -c "/home/alice/My Config/100%% $$HOME \"a\"\\b/filter-chain.conf""#
        ));
        assert!(unit.contains("WantedBy=pipewire.service"));
    }

    #[test]
    fn systemd_unit_quotes_pipewire_binary_with_spaces() {
        let bin = Path::new("/opt/my pipewire/bin/pipewire");
        let conf = Path::new("/home/alice/.config/micctl/filter-chain.conf");
        let unit = render_systemd_service(bin, conf).expect("unit should render");

        assert!(unit.contains(
            r#"ExecStart="/opt/my pipewire/bin/pipewire" -c "/home/alice/.config/micctl/filter-chain.conf""#
        ));
    }

    #[test]
    fn systemd_unit_rejects_non_utf8_paths() {
        use std::os::unix::ffi::OsStrExt;
        let bad = Path::new(OsStr::from_bytes(b"/tmp/bad\xff/filter-chain.conf"));
        assert!(render_systemd_service(Path::new("/usr/bin/pipewire"), bad).is_err());
    }

    #[test]
    fn systemd_unit_rewrites_only_when_content_differs() {
        let base = std::env::temp_dir().join(format!(
            "micctl_unit_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        let svc_file = base.join("systemd").join("user").join("micctl.service");

        let first = render_systemd_service(
            Path::new("/usr/bin/pipewire"),
            Path::new("/home/alice/My Config/micctl/filter-chain.conf"),
        )
        .expect("render");
        assert!(write_unit_if_changed(&svc_file, &first).expect("write initial"));
        assert_eq!(fs::read_to_string(&svc_file).expect("read"), first);

        // Identical content should not trigger rewrite.
        assert!(!write_unit_if_changed(&svc_file, &first).expect("skip identical"));

        // Updated content should overwrite stale unit.
        let updated = render_systemd_service(
            Path::new("/usr/local/bin/pipewire"),
            Path::new("/home/alice/New Config/micctl/filter-chain.conf"),
        )
        .expect("render updated");
        assert!(write_unit_if_changed(&svc_file, &updated).expect("rewrite changed"));
        assert_eq!(
            fs::read_to_string(&svc_file).expect("read updated"),
            updated
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_executable_finds_executable_in_path() {
        let base = std::env::temp_dir().join(format!(
            "micctl_path_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        let non_exec_dir = base.join("noexec");
        let exec_dir = base.join("bin");
        fs::create_dir_all(&non_exec_dir).expect("mkdir noexec");
        fs::create_dir_all(&exec_dir).expect("mkdir bin");

        let non_exec_bin = non_exec_dir.join("pipewire");
        fs::write(&non_exec_bin, b"not executable").expect("write non_exec");
        fs::set_permissions(&non_exec_bin, fs::Permissions::from_mode(0o644)).expect("chmod 644");

        let exec_bin = exec_dir.join("pipewire");
        fs::write(&exec_bin, b"#!/bin/sh\n").expect("write exec");
        fs::set_permissions(&exec_bin, fs::Permissions::from_mode(0o755)).expect("chmod 755");

        let path_env = std::env::join_paths([Path::new("relative/dir"), &non_exec_dir, &exec_dir])
            .expect("join PATH");
        assert_eq!(
            resolve_executable_in_path("pipewire", Some(path_env.as_os_str())),
            Some(exec_bin)
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_wav_dir_prefers_xdg_runtime_and_avoids_tmp_fallback() {
        let base = std::env::temp_dir().join(format!(
            "micctl_wav_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        ));
        let fallback = base.join("cache").join("micctl");

        assert_eq!(
            resolve_test_wav_dir(Some(OsString::from("/run/user/1000")), fallback.clone()),
            PathBuf::from("/run/user/1000")
        );

        // Empty or missing XDG_RUNTIME_DIR uses user-private fallback directory.
        let resolved = resolve_test_wav_dir(Some(OsString::new()), fallback.clone());
        assert_eq!(resolved, fallback);
        assert!(resolved.is_dir());
        let mode = fs::metadata(&resolved)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tracked_children_are_reaped_after_exit() {
        let child = Command::new("/bin/true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn /bin/true");
        let pid = child.id();
        track_child(child);

        let mut reaped = false;
        for _ in 0..50 {
            reap_finished_children();
            if !Path::new(&format!("/proc/{pid}")).exists() {
                reaped = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(reaped, "child process {pid} should be reaped cleanly");
    }
}
