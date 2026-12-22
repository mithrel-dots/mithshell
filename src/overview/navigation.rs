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

#[derive(Deserialize)]
struct Entry {
    #[serde(flatten)]
    space: Workspace,
    #[serde(default, rename = "tiledLayout")]
    layout: String,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Workspace(usize),
    Window(&'static str),
}

fn action(key: Arrow, index: usize, count: usize, layout: &str) -> Option<Action> {
    match key {
        Arrow::Up if index > 0 => Some(Action::Workspace(index - 1)),
        Arrow::Down if index + 1 < count => Some(Action::Workspace(index + 1)),
        Arrow::Left if layout == "scrolling" => Some(Action::Window("left")),
        Arrow::Right if layout == "scrolling" => Some(Action::Window("right")),
        _ => None,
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

pub(super) type Destination = (Vec<Workspace>, usize);

// Refresh the layout on each key press. It can change while the overview is open.
pub(super) fn navigate(name: &str, key: Arrow) -> Result<Option<Destination>> {
    let monitors: Vec<Monitor> = query_json("monitors")?;
    let m = monitors
        .into_iter()
        .find(|m| m.name == name)
        .context("output removed")?;
    let mut entries: Vec<Entry> = query_json("workspaces")?;
    entries.retain(|e| e.space.monitor == name);
    entries.sort_by_key(|e| e.space.id);
    let active = if m.special.name.is_empty() {
        &m.active
    } else {
        &m.special
    };
    let index = entries
        .iter()
        .position(|e| e.space.name == active.name)
        .context("workspace removed")?;
    let Some(step) = action(key, index, entries.len(), &entries[index].layout) else {
        return Ok(None);
    };
    if !m.focused {
        dispatch(
            &format!("hl.dsp.focus({{ monitor = {} }})", lua_string(name)),
            &format!("focusmonitor {name}"),
            &|| true,
        )?;
    }
    let next = match step {
        Action::Window(direction) => {
            dispatch(
                &format!("hl.dsp.layout('focus {direction}')"),
                &format!("layoutmsg focus {direction}"),
                &|| true,
            )?;
            index
        }
        Action::Workspace(next) => {
            let target = &entries[next].space;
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
            if entries[index].space.windows == 0 {
                let mut spaces: Vec<Workspace> = query_json("workspaces")?;
                spaces.retain(|w| w.monitor == name);
                spaces.sort_by_key(|w| w.id);
                let current = spaces
                    .iter()
                    .position(|w| w.name == target.name)
                    .context("destination workspace removed")?;
                return Ok(Some((spaces, current)));
            }
            next
        }
    };
    Ok(Some((entries.into_iter().map(|e| e.space).collect(), next)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn arrows_stop_at_edges_and_respect_layout() {
        assert_eq!(action(Arrow::Up, 0, 9, "scrolling"), None);
        assert_eq!(action(Arrow::Down, 8, 9, "dwindle"), None);
        assert_eq!(
            action(Arrow::Up, 4, 9, "dwindle"),
            Some(Action::Workspace(3))
        );
        assert_eq!(
            action(Arrow::Down, 4, 9, "scrolling"),
            Some(Action::Workspace(5))
        );
        for key in [Arrow::Left, Arrow::Right] {
            assert_eq!(action(key, 2, 9, "dwindle"), None);
            assert_eq!(action(key, 2, 9, ""), None);
        }
        assert_eq!(
            action(Arrow::Left, 0, 9, "scrolling"),
            Some(Action::Window("left"))
        );
        assert_eq!(
            action(Arrow::Right, 0, 9, "scrolling"),
            Some(Action::Window("right"))
        );
    }
}
