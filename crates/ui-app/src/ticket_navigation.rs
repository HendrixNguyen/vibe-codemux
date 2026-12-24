use dioxus::prelude::*;

use crate::chrome::InputMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Previous,
    Next,
}

/// Shared focus state for editable controls in the workspace.
/// Editable controls should set it on focus and clear it when focus leaves.
#[derive(Clone, Copy, PartialEq)]
pub struct TextInputFocus(pub Signal<bool>);

pub fn is_activation_key(key: &Key) -> bool {
    *key == Key::Enter || matches!(key, Key::Character(text) if text == " ")
}

pub(crate) fn has_activation_modifiers(modifiers: Modifiers) -> bool {
    modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::META | Modifiers::SHIFT)
}

pub fn stop_activation_keydown(event: KeyboardEvent) {
    if try_consume_context::<Signal<InputMode>>()
        .is_some_and(|mode| *mode.peek() == InputMode::PtyPassthrough)
    {
        return;
    }
    if is_activation_key(&event.key()) {
        event.stop_propagation();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavKeyEvent<'a> {
    pub key: &'a str,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    pub is_composing: bool,
    pub in_text_input: bool,
}

/// Returns whether the target owns text editing keystrokes.
pub fn is_text_input_target(tag_name: Option<&str>, is_content_editable: bool) -> bool {
    is_content_editable
        || tag_name.is_some_and(|tag| {
            let tag = tag.trim();
            ["input", "textarea", "select"]
                .iter()
                .any(|name| tag.eq_ignore_ascii_case(name))
        })
}

pub fn navigation_direction(mode: InputMode, event: NavKeyEvent<'_>) -> Option<Direction> {
    if mode != InputMode::Normal
        || event.ctrl
        || event.alt
        || event.meta
        || event.is_composing
        || event.in_text_input
    {
        return None;
    }
    match event.key {
        "j" | "ArrowDown" => Some(Direction::Next),
        "k" | "ArrowUp" => Some(Direction::Previous),
        _ => None,
    }
}

fn selected_index<S: AsRef<str>>(visible: &[S], selected: Option<&str>) -> Option<usize> {
    let selected = selected?;
    visible.iter().position(|id| id.as_ref() == selected)
}

pub fn selected_ticket<'a, S: AsRef<str>>(
    visible: &'a [S],
    selected: Option<&str>,
) -> Option<&'a str> {
    visible
        .get(selected_index(visible, selected).unwrap_or(0))
        .map(AsRef::as_ref)
}

/// Retain the selected ID if visible and persist the first visible ID as the fallback.
pub fn reconcile_selection<S: AsRef<str>>(
    visible: &[S],
    mut selected_signal: Signal<Option<String>>,
) -> Option<String> {
    let selected = selected_ticket(visible, selected_signal.peek().as_deref()).map(str::to_owned);
    if *selected_signal.peek() != selected {
        selected_signal.set(selected.clone());
    }
    selected
}

pub fn move_selection<'a, S: AsRef<str>>(
    visible: &'a [S],
    selected: Option<&str>,
    direction: Direction,
) -> Option<&'a str> {
    let Some(index) = selected_index(visible, selected) else {
        return visible.first().map(AsRef::as_ref);
    };
    let next = match direction {
        Direction::Previous => index.saturating_sub(1),
        Direction::Next => (index + 1).min(visible.len() - 1),
    };
    Some(visible[next].as_ref())
}

pub fn key_name(key: &Key) -> Option<&str> {
    match key {
        Key::ArrowDown => Some("ArrowDown"),
        Key::ArrowUp => Some("ArrowUp"),
        Key::Character(text) => Some(text.as_str()),
        _ => None,
    }
}

/// Returns whether the key was handled, including when selection clamps at an edge.
pub fn apply_navigation_key<S: AsRef<str>>(
    visible: &[S],
    effective_selected: Option<&str>,
    mut selected_signal: Signal<Option<String>>,
    mode: InputMode,
    event: NavKeyEvent<'_>,
) -> bool {
    let Some(direction) = navigation_direction(mode, event) else {
        return false;
    };
    let Some(next_id) = move_selection(visible, effective_selected, direction) else {
        return false;
    };
    if selected_signal.peek().as_deref() != Some(next_id) {
        selected_signal.set(Some(next_id.to_owned()));
    }
    true
}

pub fn handle_navigation_keydown(
    event: &KeyboardEvent,
    visible: &[String],
    effective_selected: Option<&str>,
    selected_signal: Signal<Option<String>>,
    mode: InputMode,
    in_text_input: bool,
) -> bool {
    let key = event.key();
    let Some(key) = key_name(&key) else {
        return false;
    };
    let modifiers = event.modifiers();
    let handled = apply_navigation_key(
        visible,
        effective_selected,
        selected_signal,
        mode,
        NavKeyEvent {
            key,
            ctrl: modifiers.contains(Modifiers::CONTROL),
            alt: modifiers.contains(Modifiers::ALT),
            meta: modifiers.contains(Modifiers::META),
            is_composing: event.data().is_composing(),
            in_text_input,
        },
    );
    if handled {
        event.prevent_default();
    }
    handled
}

/// Attach to editable controls to keep their key events within the control.
pub fn stop_text_input_keydown(event: KeyboardEvent) {
    event.stop_propagation();
}
