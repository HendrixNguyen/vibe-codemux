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
