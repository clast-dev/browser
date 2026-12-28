//! The address bar's suggestions, drawn over the page.

use std::rc::Rc;

use gpui::{
    App, IntoElement, MouseButton, Pixels, ScrollHandle, SharedString, Window, div, prelude::*,
};

use crate::suggest::Suggestion;
use crate::ui::theme;

const ROW: f32 = 40.;
/// Above and below the rows.
const INSET: f32 = 4.;

type Pick = Rc<dyn Fn(&Suggestion, &mut Window, &mut App)>;

/// `rows` in a list at most `room` high; `selected` is the one the arrows
/// chose. A press picks: the field loses the focus after it, and the list goes
/// with that.
pub(super) fn list(
    rows: &[Suggestion],
    selected: Option<usize>,
    room: Pixels,
    scroll: &ScrollHandle,
    pick: Pick,
) -> impl IntoElement + use<> {
    let height = theme::ui(ROW * rows.len() as f32 + INSET * 2.);
    div()
        .id("suggestions")
        .debug_selector(|| "suggestions".into())
        .occlude()
        .h(height.min(room))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .p(theme::ui(INSET))
        .bg(theme::SURFACE)
        .border_1()
        .border_color(theme::LINE_STRONG)
        .rounded(theme::RADIUS_SM)
        .shadow_lg()
        .role(gpui::Role::List)
        .aria_label("Suggestions")
        .children(rows.iter().enumerate().map(|(at, suggestion)| {
            let (kind, title, detail) = words(suggestion);
            let picked = suggestion.clone();
            let pick = pick.clone();
            let line = |text: SharedString| div().truncate().child(text);
            div()
                .id(("suggestion", at))
                .debug_selector(move || format!("suggestion-{at}"))
                .h(theme::ui(ROW))
                .flex_none()
                .px(theme::ui(8.))
                .flex()
                .items_center()
                .gap(theme::ui(8.))
                .rounded(theme::RADIUS_XS)
                .cursor_pointer()
                .map(|row| match selected == Some(at) {
                    true => row.bg(theme::SURFACE_3),
                    false => row.hover(|row| row.bg(theme::SURFACE_2)),
                })
                .role(gpui::Role::ListItem)
                .aria_label(format!("{kind}, {title}, {detail}"))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                    pick(&picked, window, cx);
                })
                .child(
                    div()
                        .flex_none()
                        .w(theme::ui(52.))
                        .text_size(theme::ui(theme::TEXT_XS))
                        .text_color(theme::FG_2)
                        .child(kind),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(line(title).text_color(theme::FG))
                        .child(
                            line(detail)
                                .text_size(theme::ui(theme::TEXT_XS))
                                .text_color(theme::FG_2),
                        ),
                )
        }))
}

/// What a row is, its title and what stands under that.
fn words(suggestion: &Suggestion) -> (&'static str, SharedString, SharedString) {
    let (kind, title, detail) = match suggestion {
        Suggestion::Tab { title, url, .. } => ("Tab", title.clone(), url.clone()),
        Suggestion::History { title, url } => ("History", title.clone(), url.clone()),
        Suggestion::Search { query, url } => ("Search", query.clone(), url.clone()),
        Suggestion::Setting { entry, checked } => {
            let state = checked.map(|on| if on { "On. " } else { "Off. " });
            let detail = format!("{}{}", state.unwrap_or_default(), entry.hint);
            ("Settings", entry.title.clone(), detail)
        }
        Suggestion::Prefix(prefix) => ("Prefix", prefix.label().to_owned(), prefix.description()),
    };
    let title = if title.is_empty() {
        detail.clone()
    } else {
        title
    };
    (kind, title.into(), detail.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_without_a_title_is_named_by_its_address() {
        let page = |title: &str| Suggestion::History {
            title: title.into(),
            url: "https://example.test/".into(),
        };
        assert_eq!(words(&page("Atlas")).1, "Atlas");
        assert_eq!(words(&page("")).1, "https://example.test/");
    }
}
