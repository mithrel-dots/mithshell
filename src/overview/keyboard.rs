//! Layer-shell handles focus. Only the overview connection listens for keys.
use super::navigation::Arrow;
use super::*;
use wayland_client::protocol::{wl_keyboard as keyboard, wl_seat as seat};

#[derive(Default)]
pub(super) struct Input {
    pub arrows: std::collections::VecDeque<Arrow>,
    pub enabled: bool,
    pub dismiss: bool,
    pub focus_lost: bool,
    keyboard: Option<keyboard::WlKeyboard>,
}

impl Dispatch<seat::WlSeat, ()> for State {
    fn event(s: &mut Self, seat: &seat::WlSeat, event: seat::Event, _: &(), _: &Connection, q: &Q) {
        if let seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
        {
            if caps.contains(seat::Capability::Keyboard) {
                s.input
                    .keyboard
                    .get_or_insert_with(|| seat.get_keyboard(q, ()));
            } else if let Some(keyboard) = s.input.keyboard.take() {
                keyboard.release();
                s.input.focus_lost = true;
                s.input.dismiss = true;
            }
        }
    }
}

impl Dispatch<keyboard::WlKeyboard, ()> for State {
    fn event(
        s: &mut Self,
        _: &keyboard::WlKeyboard,
        event: keyboard::Event,
        _: &(),
        _: &Connection,
        _: &Q,
    ) {
        s.input.handle(event);
    }
}

impl Input {
    // Preserve key order even if Enter arrives during a slide. A focus
    // transfer, unlike a close key, must never trigger further navigation.
    pub fn finish(
        &mut self,
        name: &str,
        mut navigate: impl FnMut(&str, Arrow) -> Result<Option<navigation::Destination>>,
    ) -> Result<()> {
        if !self.focus_lost {
            for key in self.arrows.drain(..) {
                navigate(name, key)?;
            }
        }
        Ok(())
    }

    fn handle(&mut self, event: keyboard::Event) {
        self.focus_lost |= matches!(event, keyboard::Event::Leave { .. });
        if self.focus_lost {
            self.arrows.clear();
        }
        if !self.dismiss
            && let keyboard::Event::Key {
                key,
                state: WEnum::Value(keyboard::KeyState::Pressed),
                ..
            } = event
            && let Some(direction) = arrow(key)
        {
            self.arrows.push_back(direction);
        }
        self.dismiss |= dismisses(event);
    }
}

fn arrow(key: u32) -> Option<Arrow> {
    match key {
        103 => Some(Arrow::Up),
        108 => Some(Arrow::Down),
        105 => Some(Arrow::Left),
        106 => Some(Arrow::Right),
        _ => None,
    }
}

fn dismisses(event: keyboard::Event) -> bool {
    // Linux evdev Escape, Return and keypad Enter. Ignore inherited held keys, releases and text input.
    matches!(
        event,
        keyboard::Event::Key {
            key: 1 | 28 | 96,
            state: WEnum::Value(keyboard::KeyState::Pressed),
            ..
        } | keyboard::Event::Leave { .. }
    )
}

pub(super) fn bind(
    globals: &wayland_client::globals::GlobalList,
    q: &Q,
    s: &mut State,
) -> Result<()> {
    let _: seat::WlSeat = globals
        .bind(q, 3..=7, ())
        .context("overview keyboard seat")?;
    s.input.enabled = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maps_evdev_arrows() {
        assert_eq!(
            [103, 108, 105, 106].map(arrow),
            [Arrow::Up, Arrow::Down, Arrow::Left, Arrow::Right].map(Some)
        );
        assert_eq!(arrow(30), None);
    }
    #[test]
    fn escape_press_dismisses_and_typing_is_ignored() {
        let key = |key, state| keyboard::Event::Key {
            serial: 0,
            time: 0,
            key,
            state: WEnum::Value(state),
        };
        for end in [1, 28, 96] {
            let mut input = Input::default();
            for code in [108, 108, end, 103] {
                input.handle(key(code, keyboard::KeyState::Pressed));
            }
            assert!(input.dismiss);
            let mut moves = Vec::new();
            input
                .finish("test", |_, key| {
                    moves.push(key);
                    Ok(None)
                })
                .unwrap();
            assert_eq!(moves, [Arrow::Down, Arrow::Down]);
            assert!(input.arrows.is_empty());
        }
        assert!(dismisses(key(1, keyboard::KeyState::Pressed)));
        assert!(!dismisses(key(1, keyboard::KeyState::Released)));
        assert!(!dismisses(key(30, keyboard::KeyState::Pressed)));
    }
}
