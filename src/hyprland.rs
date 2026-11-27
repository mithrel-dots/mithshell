use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use async_channel::Sender;
use log::{debug, warn};

use crate::state::{ActiveWindow, HyprlandClient, HyprlandMonitor, HyprlandSnapshot, Workspace};

#[derive(Debug)]
pub enum HyprlandUpdate {
    Snapshot(HyprlandSnapshot),
    Unavailable(String),
}

pub fn snapshot() -> Result<HyprlandSnapshot> {
    let mut monitors: Vec<HyprlandMonitor> = query_json("monitors")?;
    let workspaces: Vec<Workspace> = query_json("workspaces")?;
    let clients: Vec<HyprlandClient> = query_json("clients")?;
    let active_window_value: serde_json::Value = query_json("activewindow")?;
    let active_window = if active_window_value
        .as_object()
        .is_none_or(serde_json::Map::is_empty)
    {
        None
    } else {
        Some(
            serde_json::from_value::<ActiveWindow>(active_window_value)
                .context("failed to decode active Hyprland window")?,
        )
    };

    for monitor in &mut monitors {
        monitor.fullscreen = monitor_has_fullscreen_client(monitor, &clients);
    }

    Ok(HyprlandSnapshot {
        monitors,
        workspaces,
        active_window,
    })
}

fn monitor_has_fullscreen_client(monitor: &HyprlandMonitor, clients: &[HyprlandClient]) -> bool {
    clients.iter().any(|client| {
        let workspace_visible = client.workspace.matches(&monitor.active_workspace)
            || client.workspace.matches(&monitor.special_workspace);
        client.monitor == monitor.id && workspace_visible && client.fullscreen & 0b10 != 0
    })
}

pub fn start_listener(sender: Sender<HyprlandUpdate>) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        while !sender.is_closed() {
            let result = connect_events().and_then(|stream| {
                run_events(
                    stream,
                    || {
                        let snapshot = snapshot().context("failed to refresh Hyprland snapshot")?;
                        let _ = sender.send_blocking(HyprlandUpdate::Snapshot(snapshot));
                        Ok(())
                    },
                    || sender.is_closed(),
                )
            });
            if sender.is_closed() {
                return;
            }
            match result {
                Ok(()) => {
                    warn!("Hyprland event socket disconnected; reconnecting");
                    thread::sleep(Duration::from_secs(1));
                }
                Err(error) => {
                    if sender
                        .send_blocking(HyprlandUpdate::Unavailable(format!("{error:#}")))
                        .is_err()
                    {
                        return;
                    }
                    thread::sleep(Duration::from_secs(2));
                }
            }
        }
    })
}

fn connect_events() -> Result<UnixStream> {
    let path = socket_path(".socket2.sock")?;
    let stream = UnixStream::connect(&path)
        .with_context(|| format!("failed to connect to {}", path.display()))?;
    debug!("listening for Hyprland events on {}", path.display());
    Ok(stream)
}

const MAX_BURST_EVENTS: usize = 256;

fn run_events(
    stream: UnixStream,
    mut refresh: impl FnMut() -> Result<()>,
    closed: impl Fn() -> bool,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    let mut events = BufReader::new(stream);
    let mut line = Vec::new();
    // Subscribe first so changes during the initial snapshot remain queued.
    if closed() {
        return Ok(());
    }
    refresh()?;
    while !closed() {
        match events.read_until(b'\n', &mut line) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error).context("failed to read Hyprland events"),
        }
        if !line.ends_with(b"\n") || !refreshing_event(&line) {
            line.clear();
            continue;
        }
        line.clear();

        events.get_ref().set_nonblocking(true)?;
        let pending = drain_pending_events(&mut events, &mut line);
        // Publish even if the drain hit EOF. Events arriving during refresh stay queued.
        refresh()?;
        if !pending.context("failed to drain Hyprland events")? {
            return Ok(());
        }
        events.get_ref().set_nonblocking(false)?;
    }
    Ok(())
}

fn drain_pending_events(
    events: &mut BufReader<UnixStream>,
    line: &mut Vec<u8>,
) -> io::Result<bool> {
    // Bound each drain so even a continuously busy socket gets regular snapshots.
    for _ in 1..MAX_BURST_EVENTS {
        match events.read_until(b'\n', line) {
            Ok(0) => return Ok(false),
            Ok(_) => line.clear(),
            // read_until retains any partial event for the next blocking read.
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

pub fn switch_workspace(monitor: &str, workspace: i64) -> Result<()> {
    dispatch(
        &format!("hl.dsp.focus({{ monitor = {} }})", lua_string(monitor)),
        &format!("focusmonitor {monitor}"),
    )?;
    dispatch(
        &format!("hl.dsp.focus({{ workspace = '{workspace}' }})"),
        &format!("workspace {workspace}"),
    )?;
    Ok(())
}

fn dispatch(lua: &str, legacy: &str) -> Result<()> {
    if request(&format!("dispatch {lua}")).is_ok() {
        return Ok(());
    }
    request(&format!("dispatch {legacy}")).map(|_| ())
}

fn lua_string(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn query_json<T: serde::de::DeserializeOwned>(command: &str) -> Result<T> {
    let response = request(&format!("j/{command}"))?;
    serde_json::from_str(&response)
        .with_context(|| format!("failed to decode Hyprland `{command}` response"))
}

fn request(request: &str) -> Result<String> {
    let path = socket_path(".socket.sock")?;
    let mut stream = UnixStream::connect(&path)
        .with_context(|| format!("failed to connect to {}", path.display()))?;
    stream
        .write_all(request.as_bytes())
        .with_context(|| format!("failed to write Hyprland request `{request}`"))?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .context("failed to finish Hyprland request")?;

    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .context("failed to read Hyprland response")?;
    if response.starts_with("error") {
        bail!("Hyprland rejected `{request}`: {response}");
    }
    Ok(response)
}

fn socket_path(socket_name: &str) -> Result<PathBuf> {
    let runtime = env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let signature = env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
        .context("HYPRLAND_INSTANCE_SIGNATURE is not set")?;
    Ok(PathBuf::from(runtime)
        .join("hypr")
        .join(signature)
        .join(socket_name))
}

fn refreshing_event(line: &[u8]) -> bool {
    const EVENTS: &[&[u8]] = &[
        b"workspace>>",
        b"workspacev2>>",
        b"focusedmon>>",
        b"focusedmonv2>>",
        b"activespecial>>",
        b"activespecialv2>>",
        b"activewindow>>",
        b"activewindowv2>>",
        b"openwindow>>",
        b"closewindow>>",
        b"movewindow>>",
        b"movewindowv2>>",
        b"fullscreen>>",
        b"createworkspace>>",
        b"createworkspacev2>>",
        b"destroyworkspace>>",
        b"destroyworkspacev2>>",
        b"configreloaded>>",
    ];
    EVENTS.iter().any(|event| line.starts_with(event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn ignores_pointer_and_layout_events() {
        assert!(refreshing_event(b"workspacev2>>3,3"));
        assert!(refreshing_event(b"activewindow>>kitty,shell"));
        assert!(refreshing_event(b"activespecial>>special:magic,DP-1"));
        assert!(refreshing_event(b"activespecialv2>>-99,special:magic,DP-1"));
        assert!(refreshing_event(b"createworkspacev2>>3,3"));
        assert!(refreshing_event(b"fullscreen>>1"));
        assert!(!refreshing_event(b"mousemove>>300,200"));
    }

    #[test]
    fn coalesces_queued_events_and_preserves_new_events_through_disconnect() {
        let (stream, peer) = UnixStream::pair().unwrap();
        let mut peer = Some(peer);
        let mut snapshots = 0;
        let reads = Cell::new(0);
        run_events(
            stream,
            || {
                snapshots += 1;
                match snapshots {
                    1 => peer
                        .as_mut()
                        .unwrap()
                        .write_all(b"workspace>>3\nworkspacev2>>3,3\nmousemove>>1,2\ndestroywork")
                        .unwrap(),
                    2 => peer
                        .take()
                        .unwrap()
                        .write_all(b"spacev2>>3,3\nmousemove>>2,3\n")
                        .unwrap(),
                    3 => {}
                    _ => panic!("extra snapshot"),
                }
                Ok(())
            },
            || {
                reads.set(reads.get() + 1);
                reads.get() > 6
            },
        )
        .unwrap();
        assert_eq!(snapshots, 3);
    }

    #[test]
    fn refreshes_before_draining_an_entire_backlog() {
        let (stream, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(&b"workspace>>3\n".repeat(MAX_BURST_EVENTS + 1))
            .unwrap();
        drop(peer);
        let mut snapshots = 0;
        run_events(
            stream,
            || {
                snapshots += 1;
                Ok(())
            },
            || false,
        )
        .unwrap();
        assert_eq!(snapshots, 3);
    }

    #[test]
    fn detects_only_the_fullscreen_bit_on_visible_workspaces() {
        let monitor = HyprlandMonitor {
            id: 1,
            name: "DP-1".into(),
            focused: true,
            active_workspace: crate::state::WorkspaceRef {
                id: 4,
                name: "4".into(),
            },
            special_workspace: crate::state::WorkspaceRef {
                id: -99,
                name: "special:magic".into(),
            },
            fullscreen: false,
        };
        let client = |workspace, fullscreen| HyprlandClient {
            monitor: 1,
            workspace: crate::state::WorkspaceRef {
                id: workspace,
                name: workspace.to_string(),
            },
            fullscreen,
        };

        assert!(!monitor_has_fullscreen_client(&monitor, &[client(4, 0)]));
        assert!(!monitor_has_fullscreen_client(&monitor, &[client(4, 1)]));
        assert!(monitor_has_fullscreen_client(&monitor, &[client(4, 2)]));
        assert!(monitor_has_fullscreen_client(&monitor, &[client(4, 3)]));
        assert!(monitor_has_fullscreen_client(&monitor, &[client(-99, 2)]));
        assert!(!monitor_has_fullscreen_client(&monitor, &[client(8, 2)]));
    }

    #[test]
    fn decodes_workspaces_without_numeric_ids_and_preserves_monitor_focus() {
        let monitors = serde_json::from_value(serde_json::json!([
            {
                "id": 1, "name": "DP-1", "focused": true,
                "activeWorkspace": {"address": "16", "id": 16, "type": "normal", "name": "16"},
                "specialWorkspace": {"address": "", "type": "", "name": ""}
            },
            {
                "id": 2, "name": "DP-2", "focused": false,
                "activeWorkspace": {"address": "19", "id": 19, "type": "normal", "name": "19"},
                "specialWorkspace": {"address": "", "type": "", "name": ""}
            }
        ]))
        .unwrap();
        let workspaces = serde_json::from_value(serde_json::json!([
            {"address": "16", "id": 16, "type": "normal", "name": "16", "monitor": "DP-1", "windows": 1},
            {"address": "special:chat", "type": "special", "name": "special:chat", "monitor": "DP-1", "windows": 1}
        ])).unwrap();
        let clients: Vec<HyprlandClient> = serde_json::from_value(serde_json::json!([
            {"monitor": 1, "workspace": {"address": "special:chat", "type": "special", "name": "special:chat"}, "fullscreen": 2}
        ])).unwrap();
        let active_window = serde_json::from_value(serde_json::json!({
            "class": "kitty", "title": "chat", "monitor": 1,
            "workspace": {"address": "special:chat", "type": "special", "name": "special:chat"}
        }))
        .unwrap();
        let snapshot = HyprlandSnapshot {
            monitors,
            workspaces,
            active_window: Some(active_window),
        };
        assert_eq!(snapshot.focused_monitor().unwrap().name, "DP-1");
        assert_eq!(snapshot.workspaces_for("DP-1").len(), 1);
        assert!(!monitor_has_fullscreen_client(
            &snapshot.monitors[0],
            &clients
        ));
    }

    #[test]
    fn matches_idless_special_workspaces_by_name_for_fullscreen_detection() {
        let mut monitor: HyprlandMonitor = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "DP-1", "focused": true,
            "activeWorkspace": {"id": 16, "name": "16"},
            "specialWorkspace": {"address": "special:chat", "type": "special", "name": "special:chat"}
        })).unwrap();
        let clients: Vec<HyprlandClient> = serde_json::from_value(serde_json::json!([
            {"monitor": 1, "workspace": {"address": "special:chat", "type": "special", "name": "special:chat"}, "fullscreen": 2}
        ])).unwrap();
        assert!(monitor_has_fullscreen_client(&monitor, &clients));
        monitor.special_workspace.name = "special:other".into();
        assert!(!monitor_has_fullscreen_client(&monitor, &clients));
        monitor.special_workspace = crate::state::WorkspaceRef::default();
        assert!(!monitor_has_fullscreen_client(&monitor, &clients));
    }

    #[test]
    fn escapes_lua_dispatch_strings() {
        assert_eq!(lua_string("DP-1"), "'DP-1'");
        assert_eq!(lua_string("odd\\'name"), "'odd\\\\\\'name'");
    }
}
