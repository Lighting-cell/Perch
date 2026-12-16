use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

pub fn matches(spec: &str, key: KeyEvent) -> bool {
    let Some((modifiers, code)) = parse(spec) else {
        return false;
    };
    let relevant = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT;
    if key.modifiers.intersection(relevant) != modifiers {
        return false;
    }
    match (key.code, code) {
        (KeyCode::Char(left), KeyCode::Char(right)) => left.eq_ignore_ascii_case(&right),
        (left, right) => left == right,
    }
}

fn parse(spec: &str) -> Option<(KeyModifiers, KeyCode)> {
    let parts: Vec<&str> = spec
        .split('+')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let (&name, modifiers) = parts.split_last()?;
    let mut mods = KeyModifiers::empty();
    for modifier in modifiers {
        match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= KeyModifiers::CONTROL,
            "alt" => mods |= KeyModifiers::ALT,
            "shift" => mods |= KeyModifiers::SHIFT,
            _ => return None,
        }
    }
    let lower = name.to_ascii_lowercase();
    let code = match lower.as_str() {
        "enter" | "return" => KeyCode::Enter,
        "esc" | "escape" => KeyCode::Esc,
        "tab" => KeyCode::Tab,
        "space" => KeyCode::Char(' '),
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" => KeyCode::PageUp,
        "pagedown" => KeyCode::PageDown,
        _ => {
            if let Some(number) = lower
                .strip_prefix('f')
                .and_then(|value| value.parse::<u8>().ok())
                .filter(|value| (1..=12).contains(value))
            {
                KeyCode::F(number)
            } else {
                let mut chars = name.chars();
                let character = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                KeyCode::Char(character.to_ascii_lowercase())
            }
        }
    };
    Some((mods, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn matches_simple_and_modified_keys() {
        assert!(matches("n", key(KeyCode::Char('n'), KeyModifiers::NONE)));
        assert!(!matches(
            "n",
            key(KeyCode::Char('n'), KeyModifiers::CONTROL)
        ));
        assert!(matches(
            "ctrl+f",
            key(KeyCode::Char('f'), KeyModifiers::CONTROL)
        ));
        assert!(matches(
            "ctrl+shift+a",
            key(
                KeyCode::Char('A'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT
            )
        ));
        assert!(matches("f6", key(KeyCode::F(6), KeyModifiers::NONE)));
        assert!(!matches(
            "bad+key",
            key(KeyCode::Char('n'), KeyModifiers::NONE)
        ));
    }
}
