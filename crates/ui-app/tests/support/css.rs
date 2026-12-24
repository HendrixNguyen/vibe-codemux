pub const FLEET_CSS: &str = include_str!("../../assets/fleet.css");

pub fn assert_class(class: &str) {
    let mut selector = String::from(".");
    for character in class.chars() {
        if character == ',' {
            // Tailwind's minifier writes the comma as a CSS code point escape.
            selector.push_str("\\2c ");
        } else {
            if matches!(character, '/' | ':' | '.' | '[' | ']' | '(' | ')') {
                selector.push('\\');
            }
            selector.push(character);
        }
    }
    assert!(
        FLEET_CSS.match_indices(&selector).any(|(start, matched)| {
            FLEET_CSS[start + matched.len()..].starts_with(['{', ',', ':', '['])
        }),
        "missing selector for {class}"
    );
}

#[allow(dead_code)]
pub fn assert_ticket_lane_animation() -> usize {
    assert!(FLEET_CSS.contains("@media (prefers-reduced-motion:no-preference){.ticket-lane-item{animation:ticket-lane-enter .16s ease-out}}"));
    FLEET_CSS.find("@keyframes ticket-lane-enter").unwrap()
}

#[allow(dead_code)]
pub fn assert_terminal_animations() {
    let css = FLEET_CSS;
    let lane = assert_ticket_lane_animation();
    let blink = css.find("@media (prefers-reduced-motion:no-preference){.terminal-cursor{animation:terminal-cursor-blink 1.1s step-end infinite}}").unwrap();
    let keyframes = css.find("@keyframes terminal-cursor-blink").unwrap();
    assert!(lane < blink && blink < keyframes);
    assert_eq!(css.matches("animation:terminal-cursor-blink").count(), 1);
}
