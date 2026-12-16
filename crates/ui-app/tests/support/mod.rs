use dioxus::core::{AttributeValue, Mutation, VirtualDom};

pub fn render(mut dom: VirtualDom) -> (Vec<String>, Vec<String>) {
    let (mut classes, mut texts) = (Vec::new(), Vec::new());
    for edit in dom.rebuild_to_vec().edits {
        match edit {
            Mutation::SetAttribute {
                name: "class",
                value: AttributeValue::Text(value),
                ..
            } => classes.push(value),
            Mutation::CreateTextNode { value, .. } => texts.push(value),
            _ => {}
        }
    }
    (classes, texts)
}
