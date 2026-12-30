use std::any::Any;
use std::rc::Rc;

use dioxus::core::{ElementId, Event, VirtualDom};
use dioxus::html::geometry::{ClientPoint, ElementPoint, PagePoint, PixelsSize, ScreenPoint};
use dioxus::html::input_data::{MouseButton, MouseButtonSet};
use dioxus::html::*;

pub fn click(dom: &VirtualDom, element: ElementId) {
    dispatch(dom, element, "click", (), true);
}

#[allow(dead_code)]
pub fn click_with_modifiers(
    dom: &VirtualDom,
    element: ElementId,
    modifiers: Modifiers,
) -> Event<PlatformEventData> {
    dispatch(dom, element, "click", modifiers, true)
}

pub fn dispatch(
    dom: &VirtualDom,
    element: ElementId,
    name: &str,
    payload: impl Any,
    bubbles: bool,
) -> Event<PlatformEventData> {
    set_event_converter(Box::new(TestEventConverter));
    let data = PlatformEventData::new(Box::new(payload));
    let event = Event::new(Rc::new(data), bubbles);
    dom.runtime()
        .handle_event(name, event.clone().into_any(), element);
    event
}

// The headless build does not enable Dioxus's serialized HTML event converter.
struct TestEventConverter;

macro_rules! unused_events {
    ($($convert:ident -> $data:ty),+ $(,)?) => {
        $(
            fn $convert(&self, _: &PlatformEventData) -> $data {
                unreachable!("event is unsupported by this fixture");
            }
        )+
    };
}

impl HtmlEventConverter for TestEventConverter {
    fn convert_mouse_data(&self, data: &PlatformEventData) -> MouseData {
        MouseData::new(ClickData(
            data.downcast::<Modifiers>().copied().unwrap_or_default(),
        ))
    }

    fn convert_keyboard_data(&self, data: &PlatformEventData) -> KeyboardData {
        if let Some(builder) = data.downcast::<Box<dyn Fn() -> KeyboardData>>() {
            builder()
        } else {
            KeyboardData::new(KeyData(data.downcast::<Key>().unwrap().clone()))
        }
    }

    fn convert_mounted_data(&self, data: &PlatformEventData) -> MountedData {
        data.downcast::<Box<dyn Fn() -> MountedData>>().unwrap()()
    }

    fn convert_form_data(&self, data: &PlatformEventData) -> FormData {
        FormData::new(ValueData(data.downcast::<String>().unwrap().clone()))
    }

    fn convert_focus_data(&self, _: &PlatformEventData) -> FocusData {
        FocusData::new(TestFocus)
    }

    fn convert_resize_data(&self, data: &PlatformEventData) -> ResizeData {
        ResizeData::new(*data.downcast::<ResizeMeasurements>().unwrap())
    }

    fn convert_pointer_data(&self, data: &PlatformEventData) -> PointerData {
        PointerData::new(
            data.downcast::<TestPointerData>()
                .copied()
                .unwrap_or_default(),
        )
    }

    unused_events! {
        convert_animation_data -> AnimationData,
        convert_cancel_data -> CancelData,
        convert_clipboard_data -> ClipboardData,
        convert_composition_data -> CompositionData,
        convert_drag_data -> DragData,
        convert_image_data -> ImageData,
        convert_media_data -> MediaData,
        convert_scroll_data -> ScrollData,
        convert_selection_data -> SelectionData,
        convert_toggle_data -> ToggleData,
        convert_touch_data -> TouchData,
        convert_transition_data -> TransitionData,
        convert_visible_data -> VisibleData,
        convert_wheel_data -> WheelData,
    }
}

struct ClickData(Modifiers);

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
        self.0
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

struct KeyData(Key);

impl ModifiersInteraction for KeyData {
    fn modifiers(&self) -> Modifiers {
        Modifiers::empty()
    }
}

impl HasKeyboardData for KeyData {
    fn key(&self) -> Key {
        self.0.clone()
    }

    fn code(&self) -> Code {
        Code::Unidentified
    }

    fn location(&self) -> Location {
        Location::Standard
    }

    fn is_auto_repeating(&self) -> bool {
        false
    }

    fn is_composing(&self) -> bool {
        false
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct ValueData(String);

impl HasFileData for ValueData {
    fn files(&self) -> Vec<FileData> {
        Vec::new()
    }
}

impl HasFormData for ValueData {
    fn value(&self) -> String {
        self.0.clone()
    }

    fn valid(&self) -> bool {
        true
    }

    fn values(&self) -> Vec<(String, FormValue)> {
        Vec::new()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

struct TestFocus;

impl HasFocusData for TestFocus {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Clone, Copy)]
struct ResizeMeasurements {
    content: Option<PixelsSize>,
    border: PixelsSize,
}

impl HasResizeData for ResizeMeasurements {
    fn get_content_box_size(&self) -> ResizeResult<PixelsSize> {
        self.content.ok_or(ResizeError::NotSupported)
    }

    fn get_border_box_size(&self) -> ResizeResult<PixelsSize> {
        Ok(self.border)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Clone, Copy, Default)]
struct TestPointerData {
    pointer_id: i32,
    x: f64,
    y: f64,
    button: Option<MouseButton>,
}

impl InteractionLocation for TestPointerData {
    fn client_coordinates(&self) -> ClientPoint {
        ClientPoint::new(self.x, self.y)
    }

    fn page_coordinates(&self) -> PagePoint {
        PagePoint::new(self.x, self.y)
    }

    fn screen_coordinates(&self) -> ScreenPoint {
        ScreenPoint::new(self.x, self.y)
    }
}

impl InteractionElementOffset for TestPointerData {
    fn element_coordinates(&self) -> ElementPoint {
        ElementPoint::zero()
    }
}

impl ModifiersInteraction for TestPointerData {
    fn modifiers(&self) -> Modifiers {
        Modifiers::empty()
    }
}

impl PointerInteraction for TestPointerData {
    fn held_buttons(&self) -> MouseButtonSet {
        MouseButtonSet::empty()
    }

    fn trigger_button(&self) -> Option<MouseButton> {
        self.button
    }
}

impl HasPointerData for TestPointerData {
    fn pointer_id(&self) -> i32 {
        self.pointer_id
    }

    fn width(&self) -> f64 {
        1.0
    }

    fn height(&self) -> f64 {
        1.0
    }

    fn pressure(&self) -> f32 {
        0.5
    }

    fn tangential_pressure(&self) -> f32 {
        0.0
    }

    fn tilt_x(&self) -> i32 {
        0
    }

    fn tilt_y(&self) -> i32 {
        0
    }

    fn twist(&self) -> i32 {
        0
    }

    fn pointer_type(&self) -> String {
        "mouse".into()
    }

    fn is_primary(&self) -> bool {
        true
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[allow(dead_code)]
pub fn double_click(dom: &VirtualDom, element: ElementId) {
    dispatch(dom, element, "dblclick", (), true);
}

#[allow(dead_code)]
pub fn pointer_down(
    dom: &VirtualDom,
    element: ElementId,
    pointer_id: i32,
    x: f64,
    y: f64,
) -> Event<PlatformEventData> {
    dispatch(
        dom,
        element,
        "pointerdown",
        TestPointerData {
            pointer_id,
            x,
            y,
            button: Some(MouseButton::Primary),
        },
        true,
    )
}

#[allow(dead_code)]
pub fn pointer_move(
    dom: &VirtualDom,
    element: ElementId,
    pointer_id: i32,
    x: f64,
    y: f64,
) -> Event<PlatformEventData> {
    dispatch(
        dom,
        element,
        "pointermove",
        TestPointerData {
            pointer_id,
            x,
            y,
            button: None,
        },
        true,
    )
}

#[allow(dead_code)]
pub fn pointer_up(
    dom: &VirtualDom,
    element: ElementId,
    pointer_id: i32,
    x: f64,
    y: f64,
) -> Event<PlatformEventData> {
    dispatch(
        dom,
        element,
        "pointerup",
        TestPointerData {
            pointer_id,
            x,
            y,
            button: Some(MouseButton::Primary),
        },
        true,
    )
}

#[allow(dead_code)]
pub fn resize_event(
    dom: &VirtualDom,
    grid: ElementId,
    content: Option<(f64, f64)>,
    border: (f64, f64),
) {
    let measurements = ResizeMeasurements {
        content: content.map(|(w, h)| PixelsSize::new(w, h)),
        border: PixelsSize::new(border.0, border.1),
    };
    dispatch(dom, grid, "resize", measurements, false);
}
