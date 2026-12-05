use gpui::{
    AnyWindowHandle, App, Context, Entity, FocusHandle, Focusable, IntoElement, Render,
    Subscription, TaskExt as _, TitlebarOptions, WeakEntity, Window, WindowKind, WindowOptions,
    prelude::*,
};
use release_channel::ReleaseChannel;
use ui::prelude::*;
use util::ResultExt as _;
use workspace::{MultiWorkspace, Panel as _, Workspace, client_side_decorations};

use crate::{AgentPanel, ToggleCompanionWindow};

/// How many frames of the workspace window to wait for an element focused from the companion
/// window to show up there, since that window may not have drawn it yet.
const FOCUS_TRANSFER_FRAMES: usize = 3;

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &ToggleCompanionWindow, _window, cx| {
            let Some(multi_workspace) = workspace
                .multi_workspace()
                .and_then(|multi_workspace| multi_workspace.upgrade())
            else {
                return;
            };
            // Toggling the companion window updates every workspace of the window, including the
            // one handling this action, and closes the companion window when the action runs in
            // it.
            cx.defer(move |cx| AgentCompanionWindow::toggle(multi_workspace, cx));
        });
    })
    .detach();
}

/// Brings the companion window of `workspace`'s window to the front and focuses its agent panel.
/// Returns false when there's no companion window or agent panel, so the panel is focused in its
/// dock instead.
pub(crate) fn focus_agent_panel(workspace: &Workspace, cx: &mut App) -> bool {
    let Some((_, companion_window)) = companion_window_of(workspace, cx) else {
        return false;
    };
    let Some(agent_panel) = workspace.panel::<AgentPanel>(cx) else {
        return false;
    };
    // The action may run in the companion window, which can't be updated again while it handles
    // the action.
    cx.defer(move |cx| {
        companion_window
            .update(cx, |_, window, cx| {
                window.activate_window();
                let focus_handle = agent_panel.read(cx).activation_focus_handle(cx);
                window.focus(&focus_handle, cx);
            })
            .log_err();
    });
    true
}

/// Moves the focus between the companion window's agent panel and the workspace window.
/// Returns false when there's no companion window, so the panel's dock handles the toggle.
pub(crate) fn toggle_focus(workspace: &Workspace, window: &Window, cx: &mut App) -> bool {
    let Some((multi_workspace, companion_window)) = companion_window_of(workspace, cx) else {
        return false;
    };
    let agent_panel_focused = window.window_handle() == companion_window
        && workspace
            .panel::<AgentPanel>(cx)
            .is_some_and(|agent_panel| agent_panel.focus_handle(cx).contains_focused(window, cx));
    if !agent_panel_focused {
        return focus_agent_panel(workspace, cx);
    }

    let main_window = multi_workspace.read(cx).window_handle();
    cx.defer(move |cx| {
        main_window
            .update(cx, |_, window, cx| {
                window.activate_window();
                multi_workspace.update(cx, |multi_workspace, cx| {
                    multi_workspace.focus_active_workspace(window, cx);
                });
            })
            .log_err();
    });
    true
}

fn companion_window_of(
    workspace: &Workspace,
    cx: &App,
) -> Option<(Entity<MultiWorkspace>, AnyWindowHandle)> {
    let multi_workspace = workspace.multi_workspace()?.upgrade()?;
    let companion_window = multi_workspace.read(cx).companion_window()?;
    Some((multi_workspace, companion_window))
}

/// A secondary window showing a window's threads sidebar and its active workspace's agent
/// panel, so they can be placed on another display than the rest of the workspace.
pub struct AgentCompanionWindow {
    multi_workspace: WeakEntity<MultiWorkspace>,
    window_handle: AnyWindowHandle,
    _focus_lost_subscription: Subscription,
}

impl AgentCompanionWindow {
    fn toggle(multi_workspace: Entity<MultiWorkspace>, cx: &mut App) {
        if let Some(companion_window) = multi_workspace.read(cx).companion_window() {
            companion_window
                .update(cx, |_, window, _| window.remove_window())
                .log_err();
            return;
        }

        let app_id = ReleaseChannel::global(cx).app_id();
        let companion_window = cx.open_window(
            WindowOptions {
                titlebar: Some(TitlebarOptions {
                    title: Some("Zed — Agent".into()),
                    ..Default::default()
                }),
                focus: true,
                show: true,
                is_movable: true,
                kind: WindowKind::Normal,
                window_background: cx.theme().window_background_appearance(),
                app_id: Some(app_id.to_owned()),
                ..Default::default()
            },
            {
                let multi_workspace = multi_workspace.downgrade();
                move |window, cx| {
                    let companion = cx.new(|cx| Self::new(multi_workspace.clone(), window, cx));
                    if let Some(multi_workspace) = multi_workspace.upgrade() {
                        // Registering here rather than once the window has opened keeps the
                        // workspace window from rendering the sidebar and the agent panel too in
                        // the meantime, and lets a second, quick toggle replace this window.
                        multi_workspace.update(cx, |multi_workspace, cx| {
                            multi_workspace.set_companion_window(Some(window.window_handle()), cx);
                        });
                        if let Some(agent_panel) = multi_workspace.read(cx).panel::<AgentPanel>(cx)
                        {
                            let focus_handle = agent_panel.read(cx).activation_focus_handle(cx);
                            window.focus(&focus_handle, cx);
                        }
                    }
                    companion
                }
            },
        );
        companion_window.detach_and_log_err(cx);
    }

    fn new(
        multi_workspace: WeakEntity<MultiWorkspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|this: &mut Self, cx| {
            if let Some(multi_workspace) = this.multi_workspace.upgrade() {
                multi_workspace.update(cx, |multi_workspace, cx| {
                    // A companion window that a newer one replaced must not close that one.
                    if multi_workspace.companion_window() == Some(this.window_handle) {
                        multi_workspace.set_companion_window(None, cx);
                    }
                });
            }
        })
        .detach();
        let focus_lost_subscription = cx.on_focus_lost(window, Self::focus_lost);
        Self {
            multi_workspace,
            window_handle: window.window_handle(),
            _focus_lost_subscription: focus_lost_subscription,
        }
    }

    /// Workspace actions run from this window, like toggling the project panel, focus elements
    /// that only the workspace window renders. Without moving the focus there, neither window
    /// would have a focused element and keyboard shortcuts would stop working.
    fn focus_lost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return;
        };
        let main_window = multi_workspace.read(cx).window_handle();
        let companion_window = window.window_handle();
        let fallback = multi_workspace
            .read(cx)
            .panel::<AgentPanel>(cx)
            .map(|agent_panel| agent_panel.read(cx).activation_focus_handle(cx));
        let Some(focus_handle) = window.focused(cx) else {
            if let Some(fallback) = fallback {
                window.focus(&fallback, cx);
            }
            return;
        };
        cx.defer(move |cx| {
            move_focus_to_main_window(
                main_window,
                companion_window,
                focus_handle,
                fallback,
                FOCUS_TRANSFER_FRAMES,
                cx,
            );
        });
    }
}

fn move_focus_to_main_window(
    main_window: AnyWindowHandle,
    companion_window: AnyWindowHandle,
    focus_handle: FocusHandle,
    fallback: Option<FocusHandle>,
    frames_left: usize,
    cx: &mut App,
) {
    main_window
        .update(cx, |_, window, cx| {
            if focus_handle.is_rendered(window) {
                window.activate_window();
                window.focus(&focus_handle, cx);
            } else if frames_left > 0 {
                window.on_next_frame(move |_, cx| {
                    cx.defer(move |cx| {
                        move_focus_to_main_window(
                            main_window,
                            companion_window,
                            focus_handle,
                            fallback,
                            frames_left - 1,
                            cx,
                        );
                    });
                });
            } else if let Some(fallback) = fallback {
                cx.defer(move |cx| {
                    companion_window
                        .update(cx, |_, window, cx| window.focus(&fallback, cx))
                        .log_err();
                });
            }
        })
        .log_err();
}

impl Render for AgentCompanionWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_font = theme_settings::setup_ui_font(window, cx);
        let colors = cx.theme().colors();
        let border_color = colors.border;
        let root = h_flex()
            .size_full()
            .font(ui_font)
            .text_color(colors.text)
            .bg(colors.panel_background);

        let Some(multi_workspace) = self.multi_workspace.upgrade() else {
            return client_side_decorations(root, window, cx);
        };
        let (sidebar, workspace) = {
            let multi_workspace = multi_workspace.read(cx);
            let sidebar = multi_workspace
                .sidebar()
                .filter(|_| {
                    multi_workspace.sidebar_open() && multi_workspace.multi_workspace_enabled(cx)
                })
                .map(|sidebar| (sidebar.to_any(), sidebar.width(cx)));
            (sidebar, multi_workspace.workspace().clone())
        };
        let agent_panel = workspace.read(cx).panel::<AgentPanel>(cx);
        let key_context = workspace.read(cx).key_context(cx);
        // The workspace's and the threads sidebar's actions, such as the agent panel's, are
        // registered while rendering the workspace window, so this window has to register them
        // too.
        let root = workspace.update(cx, |workspace, cx| workspace.actions(root, window, cx));
        let root = multi_workspace.update(cx, |multi_workspace, cx| {
            multi_workspace.sidebar_actions(root, cx)
        });

        client_side_decorations(
            root.key_context(key_context)
                .when_some(sidebar, |this, (sidebar, width)| {
                    this.child(
                        div()
                            .h_full()
                            .w(width)
                            .flex_none()
                            .border_r_1()
                            .border_color(border_color)
                            .child(sidebar),
                    )
                })
                .child(div().h_full().flex_1().min_w_0().children(agent_panel)),
            window,
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{init_test, register_test_sidebar};
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use project::Project;
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use workspace::{
        OpenMode, PathList, ToggleWorkspaceSidebar, multi_workspace_for_window,
        multi_workspace_window,
    };

    async fn setup(
        cx: &mut TestAppContext,
    ) -> (
        Entity<MultiWorkspace>,
        Entity<Workspace>,
        Entity<AgentPanel>,
        VisualTestContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            agent::ThreadStore::init_global(cx);
            language_model::LanguageModelRegistry::test(cx);
            crate::thread_metadata_store::ThreadMetadataStore::init_global(cx);
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));
        fs.insert_tree("/project", json!({ "file.txt": "" })).await;
        fs.insert_tree("/other_project", json!({ "file.txt": "" }))
            .await;
        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;

        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let multi_workspace = window.root(cx).unwrap();
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());

        let mut cx = VisualTestContext::from_window(window.into(), cx);
        register_test_sidebar(true, &mut cx);
        let agent_panel = workspace.update_in(&mut cx, |workspace, window, cx| {
            let agent_panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(agent_panel.clone(), window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
            agent_panel
        });
        multi_workspace.update(&mut cx, |multi_workspace, cx| {
            multi_workspace.open_sidebar(cx)
        });
        cx.run_until_parked();

        (multi_workspace, workspace, agent_panel, cx)
    }

    fn toggle_companion_window(
        multi_workspace: &Entity<MultiWorkspace>,
        cx: &mut VisualTestContext,
    ) -> Option<AnyWindowHandle> {
        cx.update(|_, cx| AgentCompanionWindow::toggle(multi_workspace.clone(), cx));
        cx.run_until_parked();
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.companion_window())
    }

    fn agent_panel_in_dock(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> bool {
        workspace.read_with(cx, |workspace, cx| {
            workspace.all_docks().iter().any(|dock| {
                dock.read(cx)
                    .visible_panel()
                    .is_some_and(|panel| panel.persistent_name() == AgentPanel::persistent_name())
            })
        })
    }

    #[gpui::test]
    async fn test_companion_window_takes_over_sidebar_and_agent_panel(cx: &mut TestAppContext) {
        let (multi_workspace, workspace, _, mut cx) = setup(cx).await;
        let main_window = cx.update(|window, _| window.window_handle());
        assert!(agent_panel_in_dock(&workspace, &mut cx));
        assert!(multi_workspace.read_with(&cx, |multi_workspace, cx| {
            multi_workspace.sidebar_render_state(cx).open
        }));

        let companion_window = toggle_companion_window(&multi_workspace, &mut cx)
            .expect("toggling should open a companion window");
        assert!(
            !agent_panel_in_dock(&workspace, &mut cx),
            "the companion window should render the agent panel instead of its dock"
        );
        assert!(
            !multi_workspace.read_with(&cx, |multi_workspace, cx| {
                multi_workspace.sidebar_render_state(cx).open
            }),
            "the companion window should render the threads sidebar instead of the main window"
        );
        companion_window
            .update(&mut cx, |_, window, cx| {
                assert_eq!(
                    multi_workspace_window(window, cx).map(AnyWindowHandle::from),
                    Some(main_window),
                    "the companion window should resolve to the window it belongs to"
                );
                assert_eq!(
                    multi_workspace_for_window(window, cx),
                    Some(multi_workspace.clone())
                );
                assert_eq!(Workspace::for_window(window, cx), Some(workspace.clone()));
            })
            .unwrap();

        assert_eq!(toggle_companion_window(&multi_workspace, &mut cx), None);
        assert!(
            companion_window.update(&mut cx, |_, _, _| ()).is_err(),
            "toggling again should close the companion window"
        );
        assert!(agent_panel_in_dock(&workspace, &mut cx));
        assert!(multi_workspace.read_with(&cx, |multi_workspace, cx| {
            multi_workspace.sidebar_render_state(cx).open
        }));
    }

    #[gpui::test]
    async fn test_opening_project_from_companion_window_uses_main_window(cx: &mut TestAppContext) {
        let (multi_workspace, _, _, mut cx) = setup(cx).await;
        let companion_window = toggle_companion_window(&multi_workspace, &mut cx).unwrap();
        let window_count = cx.windows().len();

        let workspace = companion_window
            .update(&mut cx, |_, window, cx| {
                multi_workspace.update(cx, |multi_workspace, cx| {
                    multi_workspace.find_or_create_local_workspace(
                        PathList::new(&[PathBuf::from("/other_project")]),
                        None,
                        None,
                        OpenMode::Activate,
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap();
        cx.run_until_parked();

        assert_eq!(
            cx.windows().len(),
            window_count,
            "no new window should open"
        );
        assert_eq!(
            multi_workspace.read_with(&cx, |multi_workspace, _| multi_workspace
                .workspace()
                .clone()),
            workspace,
            "the project should open in the window the companion window belongs to"
        );
    }

    #[gpui::test]
    async fn test_workspace_added_while_companion_window_is_open_hides_agent_panel(
        cx: &mut TestAppContext,
    ) {
        let (multi_workspace, _, _, mut cx) = setup(cx).await;
        toggle_companion_window(&multi_workspace, &mut cx).unwrap();
        let workspace = multi_workspace
            .update_in(&mut cx, |multi_workspace, window, cx| {
                multi_workspace.find_or_create_local_workspace(
                    PathList::new(&[PathBuf::from("/other_project")]),
                    None,
                    None,
                    OpenMode::Activate,
                    None,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            let agent_panel = cx.new(|cx| AgentPanel::new(workspace, window, cx));
            workspace.add_panel(agent_panel, window, cx);
            workspace.focus_panel::<AgentPanel>(window, cx);
        });
        cx.run_until_parked();
        assert!(
            !agent_panel_in_dock(&workspace, &mut cx),
            "a workspace added while the companion window is open should hide its agent panel too"
        );
        toggle_companion_window(&multi_workspace, &mut cx);
        assert!(agent_panel_in_dock(&workspace, &mut cx));
    }

    #[gpui::test]
    async fn test_companion_window_handles_sidebar_actions(cx: &mut TestAppContext) {
        let (multi_workspace, _, _, mut cx) = setup(cx).await;
        let companion_window = toggle_companion_window(&multi_workspace, &mut cx).unwrap();
        assert!(
            multi_workspace.read_with(&cx, |multi_workspace, _| multi_workspace.sidebar_open())
        );

        VisualTestContext::from_window(companion_window, &cx)
            .dispatch_action(ToggleWorkspaceSidebar);
        cx.run_until_parked();
        assert!(
            !multi_workspace.read_with(&cx, |multi_workspace, _| multi_workspace.sidebar_open()),
            "the companion window should handle the threads sidebar's actions"
        );
    }

    #[gpui::test]
    async fn test_focus_moves_to_main_window_when_its_element_is_focused(cx: &mut TestAppContext) {
        let (multi_workspace, workspace, _, mut cx) = setup(cx).await;
        let main_window = cx.update(|window, _| window.window_handle());
        let companion_window = toggle_companion_window(&multi_workspace, &mut cx).unwrap();
        let pane_focus_handle = workspace.read_with(&cx, |workspace, cx| {
            workspace.active_pane().focus_handle(cx)
        });
        companion_window
            .update(&mut cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        assert!(
            !main_window
                .update(&mut cx, |_, window, _| window.is_window_active())
                .unwrap()
        );

        companion_window
            .update(&mut cx, |_, window, cx| {
                window.focus(&pane_focus_handle, cx);
                window.refresh();
            })
            .unwrap();
        cx.run_until_parked();

        main_window
            .update(&mut cx, |_, window, cx| {
                assert!(
                    window.is_window_active(),
                    "focusing an element that only the main window renders should bring that \
                     window to the front"
                );
                assert!(pane_focus_handle.contains_focused(window, cx));
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_opening_companion_window_moves_zoomed_agent_panel(cx: &mut TestAppContext) {
        let (multi_workspace, workspace, agent_panel, mut cx) = setup(cx).await;
        agent_panel.update_in(&mut cx, |agent_panel, window, cx| {
            agent_panel.toggle_zoom(&workspace::ToggleZoom, window, cx);
        });
        cx.run_until_parked();
        assert!(workspace.read_with(&cx, |workspace, _| workspace.zoomed_item().is_some()));

        toggle_companion_window(&multi_workspace, &mut cx);
        assert!(
            workspace.read_with(&cx, |workspace, _| workspace.zoomed_item().is_none()),
            "the main window shouldn't keep rendering the agent panel zoomed"
        );

        toggle_companion_window(&multi_workspace, &mut cx);
        assert!(
            workspace.read_with(&cx, |workspace, _| workspace.zoomed_item().is_some()),
            "the agent panel's zoom should apply again once it's back in its dock"
        );
    }

    #[gpui::test]
    async fn test_toggling_twice_quickly_keeps_one_companion_window(cx: &mut TestAppContext) {
        let (multi_workspace, workspace, _, mut cx) = setup(cx).await;
        let window_count = cx.windows().len();

        cx.update(|_, cx| {
            AgentCompanionWindow::toggle(multi_workspace.clone(), cx);
            AgentCompanionWindow::toggle(multi_workspace.clone(), cx);
        });
        cx.run_until_parked();

        assert_eq!(cx.windows().len(), window_count + 1);
        let companion_window = multi_workspace
            .read_with(&cx, |multi_workspace, _| multi_workspace.companion_window())
            .expect("a companion window should stay open");
        assert!(companion_window.update(&mut cx, |_, _, _| ()).is_ok());
        assert!(!agent_panel_in_dock(&workspace, &mut cx));
    }

    #[gpui::test]
    async fn test_toggle_focus_moves_between_windows(cx: &mut TestAppContext) {
        let (multi_workspace, workspace, agent_panel, mut cx) = setup(cx).await;
        let main_window = cx.update(|window, _| window.window_handle());
        let companion_window = toggle_companion_window(&multi_workspace, &mut cx).unwrap();
        main_window
            .update(&mut cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();

        workspace.update_in(&mut cx, |workspace, window, cx| {
            AgentPanel::toggle_focus(workspace, &zed_actions::assistant::ToggleFocus, window, cx);
        });
        cx.run_until_parked();
        companion_window
            .update(&mut cx, |_, window, cx| {
                assert!(window.is_window_active());
                assert!(agent_panel.focus_handle(cx).contains_focused(window, cx));
            })
            .unwrap();

        companion_window
            .update(&mut cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    AgentPanel::toggle(workspace, &zed_actions::assistant::Toggle, window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        main_window
            .update(&mut cx, |_, window, cx| {
                assert!(window.is_window_active());
                let pane_focus_handle = workspace.read(cx).active_pane().focus_handle(cx);
                assert!(pane_focus_handle.contains_focused(window, cx));
            })
            .unwrap();
        assert!(
            workspace.read_with(&cx, |workspace, cx| {
                workspace.all_docks().iter().any(|dock| {
                    let dock = dock.read(cx);
                    dock.is_open()
                        && dock.active_panel().is_some_and(|panel| {
                            panel.persistent_name() == AgentPanel::persistent_name()
                        })
                })
            }),
            "toggling from the companion window shouldn't close the agent panel's dock"
        );
    }

    #[gpui::test]
    async fn test_companion_window_refocuses_agent_panel_when_focus_is_cleared(
        cx: &mut TestAppContext,
    ) {
        let (multi_workspace, _, agent_panel, mut cx) = setup(cx).await;
        let companion_window = toggle_companion_window(&multi_workspace, &mut cx).unwrap();

        companion_window
            .update(&mut cx, |_, window, cx| window.blur(cx))
            .unwrap();
        cx.run_until_parked();

        companion_window
            .update(&mut cx, |_, window, cx| {
                assert!(agent_panel.focus_handle(cx).contains_focused(window, cx));
            })
            .unwrap();
    }
}
