use std::time::Duration;

/// Home starts without a page. Tests of page behavior create one explicitly.
pub async fn open_first_tab(
    cx: &mut gpui::AsyncApp,
    shell: &gpui::Entity<clast_browser_shell::Shell>,
    handle: gpui::WindowHandle<gpui_component::Root>,
) {
    use gpui::AppContext as _;
    let start = std::time::Instant::now();
    while !cx.read_entity(shell, |shell, _| shell.workspace_token().is_some()) {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "waiting for Home"
        );
        cx.background_executor()
            .timer(Duration::from_millis(25))
            .await;
    }
    // The menu opens a foreground tab even for a profile window that is
    // not on screen yet. An agent's SelectTab requires an already mounted view.
    handle
        .update(cx, |_, window, cx| {
            let action = cx
                .get_menus()
                .unwrap()
                .into_iter()
                .find(|menu| menu.name == "File")
                .unwrap()
                .items
                .into_iter()
                .find_map(|item| match item {
                    gpui::OwnedMenuItem::Action { name, action, .. }
                        if name == "New WebKit Tab" =>
                    {
                        Some(action)
                    }
                    _ => None,
                })
                .expect("New WebKit Tab");
            assert!(window.is_action_available(action.as_ref(), cx));
            window.dispatch_action(action, cx);
        })
        .unwrap();
}
