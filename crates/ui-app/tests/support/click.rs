use std::any::Any;
use std::rc::Rc;

use dioxus::core::{ElementId, Event, VirtualDom};
use dioxus::html::geometry::{ClientPoint, ElementPoint, PagePoint, ScreenPoint};
use dioxus::html::input_data::{MouseButton, MouseButtonSet};
use dioxus::html::*;

pub fn click(dom: &VirtualDom, element: ElementId) {
    set_event_converter(Box::new(ClickConverter));
    let data = PlatformEventData::new(Box::new(()));
    dom.runtime()
        .handle_event("click", Event::new(Rc::new(data), true).into_any(), element);
}

// The headless build does not enable Dioxus's serialized HTML event converter.
struct ClickConverter;

macro_rules! unused_events {
    ($($convert:ident -> $data:ty),+ $(,)?) => {
        $(
            fn $convert(&self, _: &PlatformEventData) -> $data {
                unreachable!("only click events are dispatched by this fixture");
            }
        )+
    };
}

impl HtmlEventConverter for ClickConverter {
    fn convert_mouse_data(&self, _: &PlatformEventData) -> MouseData {
        MouseData::new(ClickData)
    }

    unused_events! {
        convert_animation_data -> AnimationData,
        convert_cancel_data -> CancelData,
        convert_clipboard_data -> ClipboardData,
        convert_composition_data -> CompositionData,
        convert_drag_data -> DragData,
        convert_focus_data -> FocusData,
        convert_form_data -> FormData,
        convert_image_data -> ImageData,
        convert_keyboard_data -> KeyboardData,
        convert_media_data -> MediaData,
        convert_mounted_data -> MountedData,
        convert_pointer_data -> PointerData,
        convert_resize_data -> ResizeData,
        convert_scroll_data -> ScrollData,
        convert_selection_data -> SelectionData,
        convert_toggle_data -> ToggleData,
        convert_touch_data -> TouchData,
        convert_transition_data -> TransitionData,
        convert_visible_data -> VisibleData,
        convert_wheel_data -> WheelData,
    }
}

struct ClickData;

impl HasMouseData for ClickData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl InteractionLocation for ClickData {
    fn client_coordinates(&self) -> ClientPoint {
        ClientPoint::zero()
    }

    fn page_coordinates(&self) -> PagePoint {
        PagePoint::zero()
    }

    fn screen_coordinates(&self) -> ScreenPoint {
        ScreenPoint::zero()
    }
}

impl InteractionElementOffset for ClickData {
    fn element_coordinates(&self) -> ElementPoint {
        ElementPoint::zero()
    }
}

impl ModifiersInteraction for ClickData {
    fn modifiers(&self) -> Modifiers {
        Modifiers::empty()
    }
}

impl PointerInteraction for ClickData {
    fn held_buttons(&self) -> MouseButtonSet {
        MouseButtonSet::empty()
    }

    fn trigger_button(&self) -> Option<MouseButton> {
        Some(MouseButton::Primary)
    }
}
