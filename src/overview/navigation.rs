//! Navigation is local to the output displaying the overview.
use super::*;
use crate::hyprland::{dispatch, lua_string};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arrow {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Clone, Deserialize)]
pub(super) struct Space {
    #[serde(flatten)]
    pub workspace: Workspace,
    #[serde(default, rename = "tiledLayout")]
    pub layout: String,
}

fn step(key: Arrow, index: usize, count: usize) -> Option<usize> {
    match key {
        Arrow::Up => index.checked_sub(1),
        Arrow::Down => Some(index + 1).filter(|next| *next < count),
        Arrow::Left | Arrow::Right => None,
    }
}

fn toggle(special: &str) -> Result<()> {
    let name = special
        .strip_prefix("special:")
        .context("invalid special workspace")?;
    let name = if name == "special" { "" } else { name };
    dispatch(
        &format!("hl.dsp.workspace.toggle_special({})", lua_string(name)),
        &format!("togglespecialworkspace {name}"),
        &|| true,
    )
}

/// The workspaces of a monitor from top to bottom, and which one is current.
pub(super) type Destination = (Vec<Space>, usize);

fn query(name: &str) -> Result<(Monitor, Destination)> {
    let monitors: Vec<Monitor> = query_json("monitors")?;
    let m = monitors
        .into_iter()
        .find(|m| m.name == name)
        .context("output removed")?;
    let mut spaces: Vec<Space> = query_json("workspaces")?;
    spaces.retain(|s| s.workspace.monitor == name);
    spaces.sort_by_key(|s| s.workspace.id);
    let active = if m.special.name.is_empty() {
        &m.active
    } else {
        &m.special
    };
    let index = spaces
        .iter()
        .position(|s| s.workspace.name == active.name)
        .context("active workspace missing")?;
    Ok((m, (spaces, index)))
}

pub(super) fn here(name: &str) -> Result<Destination> {
    query(name).map(|(_, here)| here)
}

/// Go to the workspace above or below. Left and Right only select, see [`State::select`].
pub(super) fn navigate(name: &str, key: Arrow) -> Result<Option<Destination>> {
    // Refresh the layout on each key press. It can change while the overview is open.
    let (m, (spaces, index)) = query(name)?;
    let Some(next) = step(key, index, spaces.len()) else {
        return Ok(None);
    };
    if !m.focused {
        focus_monitor(name)?;
    }
    let target = &spaces[next].workspace;
    if !m.special.name.is_empty() {
        toggle(&m.special.name)?
    }
    if target.name.starts_with("special:") {
        toggle(&target.name)?
    } else if target.name != m.active.name {
        let selector = if target.id > 0 {
            target.id.to_string()
        } else {
            format!("name:{}", target.name)
        };
        dispatch(
            &format!("hl.dsp.focus({{ workspace = {} }})", lua_string(&selector)),
            &format!("workspace {selector}"),
            &|| true,
        )?;
    }
    // Hyprland may delete an empty workspace as soon as we leave it.
    if spaces[index].workspace.windows == 0 {
        return here(name).map(Some);
    }
    Ok(Some((spaces, next)))
}

/// Have these windows jump instead of gliding until the overview closes. Hyprland undoes it by
/// itself, also when the overview gets killed. It scrolls to its focused window each time that a
/// property changes, so do this before anything that has to stay.
pub(super) fn hold_still(windows: &[String]) -> Result<()> {
    let windows = windows.join("', 'address:");
    crate::hyprland::eval(&format!(
        "local overview
        for _, layer in ipairs(hl.get_layers()) do
            if layer.pid == {} and layer.namespace == 'mithshell-overview' then
                overview = layer.address
            end
        end
        if not overview then error('no overview') end
        local function still(value)
            for _, window in ipairs({{ 'address:{windows}' }}) do
                pcall(hl.dispatch, hl.dsp.window.set_prop({{ window = window, prop = 'no_anim', value = value }}))
            end
        end
        still('1')
        local closed
        closed = hl.on('layer.closed', function(layer)
            if layer.address ~= overview then return end
            -- The last jump needs a frame.
            hl.timer(function()
                closed:remove()
                still('unset')
            end, {{ timeout = 50, type = 'oneshot' }})
        end)",
        std::process::id()
    ))
}

/// Move a scrolling layout's windows sideways. Does nothing while another monitor has the focus,
/// because Hyprland would scroll that one.
pub(super) fn scroll(monitor: &str, by: f64) -> Result<()> {
    crate::hyprland::eval(&format!(
        "if hl.get_active_monitor().name == {} then hl.dispatch(hl.dsp.layout('move {}')) end",
        lua_string(monitor),
        by.round()
    ))
}

pub(super) fn focus(address: &str) -> Result<()> {
    dispatch(
        &format!("hl.dsp.focus({{ window = 'address:{address}' }})"),
        &format!("focuswindow address:{address}"),
        &|| true,
    )
}

pub(super) fn focus_monitor(name: &str) -> Result<()> {
    dispatch(
        &format!("hl.dsp.focus({{ monitor = {} }})", lua_string(name)),
        &format!("focusmonitor {name}"),
        &|| true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arrows_stop_at_edges() {
        assert_eq!(step(Arrow::Up, 0, 9), None);
        assert_eq!(step(Arrow::Down, 8, 9), None);
        assert_eq!(step(Arrow::Up, 4, 9), Some(3));
        assert_eq!(step(Arrow::Down, 4, 9), Some(5));
    }
}
