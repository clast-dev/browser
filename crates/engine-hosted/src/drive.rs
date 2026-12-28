//! [`DriveInput`] and [`Popup`] between the engine interface and the wire.

use clast_browser_engine::{Bounds, DriveInput, Popup, PopupOption};
use clast_browser_protocol as wire;

pub(crate) fn wire_input(input: &DriveInput) -> wire::DriveInput {
    use wire::DriveInput as W;
    match input.clone() {
        DriveInput::Click {
            at: [x, y],
            count,
            extend,
        } => W::Click {
            x,
            y,
            count,
            extend,
        },
        DriveInput::RightClick { at: [x, y] } => W::RightClick { x, y },
        DriveInput::Wheel([x, y], [delta_x, delta_y]) => W::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        },
        DriveInput::Down { at: [x, y], count } => W::Down { x, y, count },
        DriveInput::Move {
            at: [x, y],
            pressed,
        } => W::Move { x, y, pressed },
        // The service's own release has no press to count.
        DriveInput::Up { at: [x, y], count } => W::Up {
            x,
            y,
            count: count.max(1),
        },
        DriveInput::Scale(scale) => W::Scale { scale },
        DriveInput::Text(text) => W::Text { text },
        DriveInput::Key(chord) => W::Key {
            key: chord.to_string(),
        },
        DriveInput::Compose { text, selection } => W::Compose {
            text,
            selection: selection.map(|range| range.map(|i| i as u32)),
        },
        DriveInput::Paste(text) => W::Paste { text },
        DriveInput::Copy { cut } => W::Copy { cut },
        DriveInput::Choose { popup, index } => W::Choose { popup, index },
        DriveInput::Color { popup, value } => W::Color { popup, value },
        DriveInput::Back => W::Back,
        DriveInput::Forward => W::Forward,
        DriveInput::Navigate(url) => W::Navigate { url },
        DriveInput::Reload => W::Reload,
        DriveInput::Stop => W::Stop,
    }
}

pub(crate) fn engine_popup(popup: wire::Popup) -> Popup {
    let bounds = |b: wire::Bounds| Bounds {
        x: b.x,
        y: b.y,
        width: b.width,
        height: b.height,
    };
    match popup {
        wire::Popup::Select {
            id,
            bounds: b,
            options,
            selected,
        } => Popup::Select {
            id,
            bounds: bounds(b),
            options: options
                .into_iter()
                .map(|o| PopupOption {
                    index: o.index,
                    label: o.label,
                    value: o.value,
                    disabled: o.disabled,
                    group: o.group,
                })
                .collect(),
            selected,
        },
        wire::Popup::Color {
            id,
            bounds: b,
            value,
        } => Popup::Color {
            id,
            bounds: bounds(b),
            value,
        },
    }
}
