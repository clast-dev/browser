//! The search engine list in Settings → Search (#415).

use super::*;
use crate::search_engines::{self as model, Engine, Fields, State};

/// The card's error key.
const ENGINES: &str = "search-engines";

pub(super) struct EnginesUi {
    pub(super) list: Result<Vec<Engine>, String>,
    form: Option<Form>,
    name: Entity<InputState>,
    keyword: Entity<InputState>,
    url: Entity<InputState>,
    suggest: Entity<InputState>,
    pub(super) subscriptions: Vec<Subscription>,
}

/// The open form: a new engine's, or that of the engine at this URL.
struct Form {
    own: Option<String>,
}

impl EnginesUi {
    pub(super) fn new(window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let mut subscriptions = Vec::new();
        let mut input = |placeholder: &'static str| {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            subscriptions.push(
                cx.subscribe_in(&input, window, |view, _, event, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        view.save_engine(window, cx);
                    }
                }),
            );
            input
        };
        Self {
            list: Ok(Vec::new()),
            form: None,
            name: input("Name"),
            keyword: input("Keyword, like yt (optional)"),
            url: input("https://example.com/search?q=%s"),
            suggest: input("Suggestions URL with %s (optional)"),
            subscriptions,
        }
    }

    fn fields(&self, cx: &gpui::App) -> Fields {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        Fields {
            name: text(&self.name),
            url: text(&self.url),
            keyword: text(&self.keyword),
            suggest: text(&self.suggest),
        }
    }
}

/// How the list shows a preset of `search.engine`.
fn preset_label(preset: &str) -> &str {
    match preset {
        "google" => "Google",
        "duckduckgo" => "DuckDuckGo",
        "bing" => "Bing",
        "brave" => "Brave",
        "kagi" => "Kagi",
        "ecosia" => "Ecosia",
        other => other,
    }
}

fn small_button(id: &str, label: &'static str, name: &str) -> Button {
    Button::new(SharedString::from(format!("engine-{label}-{id}")))
        .ghost()
        .xsmall()
        .label(label)
        .accessibility_label(format!("{label} {name}"))
}

fn engine_row(name: String, tags: Vec<String>, url: &str, buttons: gpui::Div) -> gpui::Div {
    let note = |text: String| {
        div()
            .text_size(theme::ui(theme::TEXT_XS))
            .text_color(theme::FG_3)
            .child(text)
    };
    div()
        .flex()
        .items_center()
        .gap_4()
        .px(theme::ui(14.))
        .py(theme::ui(8.))
        .border_b_1()
        .border_color(theme::LINE)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().truncate().text_color(theme::FG).child(name))
                        .children(tags.into_iter().map(|tag| note(tag).flex_shrink_0())),
                )
                .when(!url.is_empty(), |row| {
                    row.child(note(url.to_owned()).truncate())
                }),
        )
        .child(buttons.flex().flex_shrink_0().items_center().gap_1())
}

fn heading(title: &'static str, hint: &'static str) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme::ui(2.))
        .child(div().text_color(theme::FG).child(title))
        .child(
            div()
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(theme::FG_3)
                .child(hint),
        )
}

impl SettingsView {
    fn edit_engines(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        write: impl FnOnce(&Path) -> Result<(), String>,
    ) -> bool {
        self.edit(ENGINES, window, cx, write)
    }

    /// Opens the form for a new engine, or for the one given.
    fn open_engine_form(
        &mut self,
        engine: Option<Fields>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.errors.remove(ENGINES);
        let own = engine.as_ref().map(|engine| engine.url.clone());
        let fields = engine.unwrap_or_default();
        let engines = &mut self.engines;
        engines.form = Some(Form { own });
        for (input, text) in [
            (&engines.name, &fields.name),
            (&engines.keyword, &fields.keyword),
            (&engines.url, &fields.url),
            (&engines.suggest, &fields.suggest),
        ] {
            show(input, text, window, cx);
        }
        engines.name.update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    fn save_engine(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.engines.form else {
            return;
        };
        let (own, fields) = (form.own.clone(), self.engines.fields(cx));
        if self.edit_engines(window, cx, |dir| model::save(dir, own.as_deref(), &fields)) {
            self.engines.form = None;
            self.focus.focus(window, cx);
        }
    }

    /// The name of the default, or its template when it is in no list.
    pub(super) fn default_engine_label(&self, value: &str) -> String {
        let listed = self.engines.list.iter().flatten();
        listed
            .filter(|engine| engine.active())
            .find(|engine| engine.fields.url == value)
            .map_or_else(
                || preset_label(value).to_owned(),
                |engine| engine.fields.name.clone(),
            )
    }

    pub(super) fn engines_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let engines = match &self.engines.list {
            Ok(engines) => engines,
            Err(error) => return problem(error.clone()),
        };
        let default = self.value(Key::SearchEngine).unwrap_or_default();
        let default_button = |value: &str, name: &str, cx: &mut Context<Self>| {
            let chosen = value == default;
            let value = value.to_owned();
            small_button(
                &value,
                if chosen { "Default" } else { "Make default" },
                name,
            )
            .selected(chosen)
            .disabled(chosen)
            .on_click(cx.listener(move |view, _, window, cx| {
                view.edit_engines(window, cx, |dir| model::set_default(dir, &value));
            }))
        };
        let presets: Vec<_> = service::SEARCH_ENGINES
            .iter()
            .map(|preset| {
                let name = preset_label(preset);
                let buttons = div().child(default_button(preset, name, cx));
                engine_row(name.into(), vec!["Built in".into()], "", buttons)
            })
            .collect();
        let active: Vec<_> = engines
            .iter()
            .filter(|engine| engine.active())
            .map(|engine| {
                let fields = engine.fields.clone();
                let buttons = div()
                    .child(default_button(&fields.url, &fields.name, cx))
                    .child(
                        small_button(&fields.url, "Edit", &fields.name).on_click(cx.listener({
                            let fields = fields.clone();
                            move |view, _, window, cx| {
                                view.open_engine_form(Some(fields.clone()), window, cx);
                            }
                        })),
                    )
                    .child(Self::remove_engine_button(&fields, cx));
                let tags = (!fields.keyword.is_empty()).then(|| fields.keyword.clone());
                engine_row(
                    fields.name,
                    tags.into_iter().collect(),
                    &fields.url,
                    buttons,
                )
            })
            .collect();
        let found: Vec<_> = engines
            .iter()
            .filter(|engine| matches!(engine.state, State::Found(_)))
            .map(|engine| {
                let fields = engine.fields.clone();
                let buttons = div()
                    .child(
                        small_button(&fields.url, "Enable", &fields.name).on_click(cx.listener({
                            let fields = fields.clone();
                            // Saving the form, which asks for a keyword,
                            // enables it.
                            move |view, _, window, cx| {
                                view.open_engine_form(Some(fields.clone()), window, cx);
                            }
                        })),
                    )
                    .child(Self::remove_engine_button(&fields, cx));
                engine_row(fields.name, Vec::new(), &fields.url, buttons)
            })
            .collect();
        let error = self.errors.get(ENGINES).map(|error| {
            div()
                .px(theme::ui(14.))
                .py(theme::ui(8.))
                .text_size(theme::ui(theme::TEXT_XS))
                .text_color(theme::NEGATIVE)
                .child(error.clone())
        });
        let header = div()
            .flex()
            .items_center()
            .gap_4()
            .px(theme::ui(14.))
            .py(theme::ui(10.))
            .child(heading(
                settings_search::ENGINES_TITLE,
                settings_search::ENGINES_HINT,
            ))
            .child(
                Button::new("add-engine")
                    .small()
                    .label("Add engine")
                    .on_click(cx.listener(|view, _, window, cx| {
                        view.open_engine_form(None, window, cx);
                    })),
            );
        card()
            .child(self.mark_row(Target::Engines, header))
            .children(
                self.engines
                    .form
                    .as_ref()
                    .map(|form| Self::engine_form(&self.engines, form, cx)),
            )
            .children(error)
            .children(presets)
            .children(active)
            .when(!found.is_empty(), |card| {
                card.child(
                    div()
                        .flex()
                        .px(theme::ui(14.))
                        .py(theme::ui(10.))
                        .border_b_1()
                        .border_color(theme::LINE)
                        .child(heading(
                            "Found on sites you visited",
                            "Not used until you enable them. Clearing the history removes them.",
                        )),
                )
                .children(found)
            })
            .into_any_element()
    }

    fn remove_engine_button(fields: &Fields, cx: &mut Context<Self>) -> Button {
        let url = fields.url.clone();
        small_button(&url.clone(), "Remove", &fields.name).on_click(cx.listener(
            move |view, _, window, cx| {
                let now = crate::sessions::unix_ms();
                let removed = view.edit_engines(window, cx, |dir| model::remove(dir, &url, now));
                if removed
                    && let Some(form) = &view.engines.form
                    && form.own.as_ref() == Some(&url)
                {
                    view.engines.form = None;
                }
            },
        ))
    }

    fn engine_form(engines: &EnginesUi, form: &Form, cx: &mut Context<Self>) -> gpui::Div {
        let field = |input: &Entity<InputState>| {
            div().flex_1().child(
                Input::new(input)
                    .small()
                    .bg(theme::BG)
                    .border_color(theme::LINE)
                    .rounded(theme::RADIUS_SM),
            )
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .px(theme::ui(14.))
            .py(theme::ui(10.))
            .border_y_1()
            .border_color(theme::LINE)
            .bg(theme::SURFACE_2)
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(field(&engines.name))
                    .child(field(&engines.keyword)),
            )
            .child(div().flex().child(field(&engines.url)))
            .child(div().flex().child(field(&engines.suggest)))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("save-engine")
                            .primary()
                            .small()
                            .label(if form.own.is_some() { "Save" } else { "Add" })
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.save_engine(window, cx);
                            })),
                    )
                    .child(
                        Button::new("cancel-engine")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.engines.form = None;
                                view.errors.remove(ENGINES);
                                cx.notify();
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::super::tests::{OFFER, open};
    use super::*;

    #[gpui::test]
    fn the_form_adds_edits_and_refuses_engines(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (view, cx) = open(OFFER, dir.path(), cx);
        let url = "https://wiki.example/?q=%s";
        let wiki = |keyword: &str| Fields {
            name: "Wiki".into(),
            url: url.into(),
            keyword: keyword.into(),
            suggest: String::new(),
        };
        view.update_in(cx, |view, window, cx| {
            let mut fill = |view: &mut SettingsView, own: Option<Fields>, fields: Fields| {
                view.open_engine_form(own, window, cx);
                show(&view.engines.name, &fields.name, window, cx);
                show(&view.engines.keyword, &fields.keyword, window, cx);
                show(&view.engines.url, &fields.url, window, cx);
                view.save_engine(window, cx);
                (view.engines.form.is_some(), view.error(ENGINES).cloned())
            };
            let mut bad = wiki("w");
            bad.url = "https://wiki.example/".into();
            let (open, error) = fill(view, None, bad);
            assert!(open && error.unwrap().contains("%s"));
            assert_eq!(fill(view, None, wiki("w")), (false, None));
            assert_eq!(fill(view, Some(wiki("w")), wiki("wiki")), (false, None));
            let list = view.engines.list.as_ref().unwrap();
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].fields, wiki("wiki"));

            assert_eq!(view.default_engine_label("google"), "Google");
            assert_eq!(view.default_engine_label(url), "Wiki");
            assert!(view.edit_engines(window, cx, |dir| model::set_default(dir, url)));
            assert_eq!(view.value(Key::SearchEngine), Some(url));
        });
    }
}
