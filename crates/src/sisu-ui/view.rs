use gpui::{Context, Div, Entity, SharedString, Stateful, Styled, div, prelude::*, px, rgb, rgba};
use sisu::sisu_specs::{ApiProvider, CredentialSource, Language, LocalProvider};

use crate::input::TextInput;
use crate::timeline::{code_block, retrieval_view, short_id};
use crate::{Activity, ClosePanel, FocusNext, FocusPrevious, Panel, Provider, RunPrompt, SisuApp};

pub(crate) const BACKGROUND: u32 = 0x2D2D2E;
pub(crate) const FOREGROUND: u32 = 0xF9F9F7;
pub(crate) const ACCENT: u32 = 0xCC7D5E;
pub(crate) const DIM: u32 = 0xBDBAB5;
pub(crate) const SURFACE: u32 = 0x343435;
pub(crate) const BORDER: u32 = 0x494848;
pub(crate) const SUCCESS: u32 = 0xB1D0BD;
pub(crate) const ERROR: u32 = 0xF1AFA1;
const DRAWER: u32 = 0x303031;
const ACCENT_TEXT: u32 = 0x1D1714;

pub(crate) fn button(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Stateful<Div> {
    button_frame(id, label)
        .hover(|style| style.bg(rgb(0x414142)))
        .focus(|style| style.bg(rgb(0x414142)))
}

fn button_frame(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .min_h(px(30.))
        .px_2()
        .py_1()
        .text_sm()
        .text_color(rgb(FOREGROUND))
        .cursor_pointer()
        .focusable()
        .tab_index(0)
        .child(label.into())
}

fn primary(id: &'static str, label: &'static str) -> Stateful<Div> {
    button_frame(id, label)
        .px_4()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .bg(rgb(ACCENT))
        .text_color(rgb(ACCENT_TEXT))
        .hover(|style| style.bg(rgb(0xDD997D)))
        .focus(|style| style.bg(rgb(0xDD997D)))
}

fn selected(style: Stateful<Div>) -> Stateful<Div> {
    style.bg(rgb(0x4D3933)).text_color(rgb(0xF4C0AA))
}

fn label(text: impl Into<SharedString>) -> Div {
    div()
        .text_sm()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text.into())
}

fn hint(text: impl Into<SharedString>) -> Div {
    div().text_xs().text_color(rgb(DIM)).child(text.into())
}

fn field(title: impl Into<SharedString>, input: &Entity<TextInput>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .min_w_0()
        .child(hint(title))
        .child(input.clone())
}

fn section() -> Div {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .py_4()
        .border_b_1()
        .border_color(rgb(BORDER))
}

impl SisuApp {
    pub(crate) fn render_window(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.workspace.as_ref().map(|workspace| &workspace.state);
        let workspace_loaded = self.workspace.is_some();
        let mut window = div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(rgb(BACKGROUND))
            .text_color(rgb(FOREGROUND))
            .font_family(self.font.clone())
            .on_action(cx.listener(|app, _: &RunPrompt, _, cx| {
                if app.panel.is_none() {
                    app.run(cx);
                }
            }))
            .on_action(cx.listener(|app, _: &ClosePanel, window, cx| app.close_panel(window, cx)))
            .on_action(cx.listener(|_, _: &FocusNext, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &FocusPrevious, window, cx| window.focus_prev(cx)))
            .child(self.top_bar(cx))
            .child(
                div()
                    .id("timeline")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.timeline_scroll)
                    .child(
                        div()
                            .w_full()
                            .max_w(px(808.))
                            .mx_auto()
                            .px_6()
                            .py_6()
                            .flex()
                            .flex_col()
                            .gap_7()
                            .children(self.timeline.render(
                                cx,
                                state,
                                workspace_loaded,
                                &self.telemetry,
                                &self.code_font,
                            )),
                    ),
            )
            .child(self.composer(cx));
        if let Some(panel) = self.panel {
            window = window.child(self.drawer(panel, cx));
        }
        window
    }

    fn top_bar(&self, cx: &Context<Self>) -> Div {
        let name = self
            .workspace
            .as_ref()
            .map(|workspace| {
                workspace
                    .root
                    .file_name()
                    .unwrap_or(workspace.root.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            })
            .unwrap_or_else(|| "Open workspace".to_owned());
        let mut workspace = button("workspace", name)
            .gap_1()
            .max_w(px(210.))
            .truncate()
            .child(hint("⌄"));
        if self.busy || self.activity != Activity::Idle {
            workspace = workspace.opacity(0.55);
        } else {
            workspace = workspace.on_click(cx.listener(|app, _, _, cx| app.pick(true, cx)));
        }
        div()
            .h(px(48.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(label("sisu").text_xs().px_1())
            .child(div().w_px().h_4().mx_1().bg(rgb(BORDER)))
            .child(workspace)
            .child(div().flex_1())
            .child(
                button("history", "History")
                    .when(self.panel == Some(Panel::History), selected)
                    .on_click(cx.listener(|app, _, window, cx| {
                        app.toggle_panel(Panel::History, window, cx)
                    })),
            )
            .child(
                button("settings", "Settings")
                    .when(self.panel == Some(Panel::Settings), selected)
                    .on_click(cx.listener(|app, _, window, cx| {
                        app.toggle_panel(Panel::Settings, window, cx)
                    })),
            )
    }

    fn composer(&self, cx: &Context<Self>) -> Div {
        let action = match self.activity {
            Activity::Running => {
                primary("stop", "Stop").on_click(cx.listener(|app, _, _, cx| app.stop(cx)))
            }
            Activity::Stopping => button("stopping", "Stopping…")
                .text_color(rgb(DIM))
                .cursor_default(),
            Activity::Idle if self.busy => primary("run-busy", "Run").opacity(0.5).cursor_default(),
            Activity::Idle => {
                primary("run", "Run").on_click(cx.listener(|app, _, _, cx| app.run(cx)))
            }
        };
        let mut inner = div()
            .w_full()
            .max_w(px(808.))
            .mx_auto()
            .px_6()
            .py_3()
            .gap_2()
            .flex()
            .flex_col();
        if let Some((error, notice)) = &self.notice {
            inner = inner.child(
                div()
                    .text_sm()
                    .text_color(rgb(if *error { ERROR } else { SUCCESS }))
                    .child(notice.clone()),
            );
        }
        inner = inner.child(self.prompt.clone()).child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(hint("Verify").flex_shrink_0())
                .child(
                    hint(self.verifier_preview(cx))
                        .font_family(self.code_font.clone())
                        .flex_1()
                        .min_w_0()
                        .line_clamp(1),
                )
                .child(action),
        );
        div().border_t_1().border_color(rgb(BORDER)).child(inner)
    }

    fn drawer(&self, panel: Panel, cx: &Context<Self>) -> Div {
        let title = match panel {
            Panel::History => "History",
            Panel::Settings => "Settings",
        };
        let mut body = div()
            .id(match panel {
                Panel::History => "history-scroll",
                Panel::Settings => "settings-scroll",
            })
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_5()
            .pb_5();
        if let Some((error, notice)) = &self.notice {
            body = body.child(
                div()
                    .py_3()
                    .text_sm()
                    .text_color(rgb(if *error { ERROR } else { SUCCESS }))
                    .child(notice.clone()),
            );
        }
        body = body.child(match panel {
            Panel::Settings => self.settings_body(cx),
            Panel::History => self.history_body(cx),
        });
        div()
            .absolute()
            .top(px(48.))
            .left_0()
            .right_0()
            .bottom_0()
            .child(
                div()
                    .id("drawer-backdrop")
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .bg(rgba(0x1313138A))
                    .occlude()
                    .on_click(cx.listener(|app, _, window, cx| app.close_panel(window, cx))),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(450.))
                    .bg(rgb(DRAWER))
                    .occlude()
                    .shadow_lg()
                    .border_l_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_5()
                            .py_3()
                            .border_b_1()
                            .border_color(rgb(BORDER))
                            .child(label(title).text_base())
                            .child(button("close-drawer", "Close").on_click(
                                cx.listener(|app, _, window, cx| app.close_panel(window, cx)),
                            )),
                    )
                    .child(body),
            )
    }

    fn provider_group(
        &self,
        cx: &Context<Self>,
        group: &'static str,
        providers: impl IntoIterator<Item = Provider>,
    ) -> Div {
        let controls = div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(providers.into_iter().map(|provider| {
                let name = provider.name();
                button(format!("provider-{group}-{name}"), name)
                    .when(self.settings.provider == Some(provider), selected)
                    .on_click(cx.listener(move |app, _, _, cx| app.select_provider(provider, cx)))
            }));
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(hint(group))
            .child(controls)
    }

    fn settings_body(&self, cx: &Context<Self>) -> Div {
        let local = [
            LocalProvider::Ollama,
            LocalProvider::LlamaCpp,
            LocalProvider::OpenAiCompat,
        ];
        let mut model = section()
            .child(label("Model"))
            .child(self.provider_group(cx, "Local", local.into_iter().map(Provider::Local)))
            .child(self.provider_group(
                cx,
                "API",
                ApiProvider::ALL.iter().copied().map(Provider::Api),
            ))
            .when(self.settings.provider.is_some(), |model| {
                model
                    .child(field("Model name", &self.settings.model))
                    .child(field("Endpoint (optional)", &self.settings.endpoint))
            });
        if let Some(Provider::Api(provider)) = self.settings.provider {
            let status = self
                .providers
                .iter()
                .find(|status| status.provider == provider);
            let (summary, saved) = match status.and_then(|status| status.source.as_ref()) {
                Some(CredentialSource::EnvVar(name)) => {
                    (format!("Configured through {name}"), false)
                }
                Some(CredentialSource::GlobalCredentialsFile(_)) => {
                    ("Saved in Sisu credentials".into(), true)
                }
                _ => ("API key required".into(), false),
            };
            let enabled = self.activity == Activity::Idle && !self.busy;
            let mut save = button("save-key", "Save API key");
            if enabled {
                save = save.on_click(cx.listener(|app, _, _, cx| app.credential(false, cx)));
            } else {
                save = save.opacity(0.5);
            }
            let mut buttons = div().flex().gap_2().child(save);
            if saved {
                let mut remove = button("remove-key", "Remove saved key").text_color(rgb(ERROR));
                if enabled {
                    remove = remove.on_click(cx.listener(|app, _, _, cx| app.credential(true, cx)));
                } else {
                    remove = remove.opacity(0.5);
                }
                buttons = buttons.child(remove);
            }
            model = model
                .child(field(summary, &self.settings.key))
                .child(buttons);
        }

        let mut limits = section().child(label("Run options")).child(
            div()
                .flex()
                .gap_3()
                .child(field("Temperature", &self.settings.temperature).flex_1())
                .child(field("Output tokens", &self.settings.max_tokens).flex_1()),
        );
        if self.settings.provider == Some(Provider::Local(LocalProvider::Ollama)) {
            limits = limits.child(field("Ollama context size", &self.settings.num_ctx));
        }
        limits = limits
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(field("Milestone limit", &self.settings.max_milestones).flex_1())
                    .child(field("Repair attempts", &self.settings.max_retries).flex_1()),
            )
            .child(
                toggle(
                    "judge",
                    "Judge verified milestones",
                    self.settings.options.judge,
                )
                .on_click(cx.listener(|app, _, _, cx| {
                    app.settings.options.judge = !app.settings.options.judge;
                    cx.notify();
                })),
            )
            .child(
                toggle(
                    "continue",
                    "Continue after milestone failure",
                    self.settings.options.continue_on_failure,
                )
                .on_click(cx.listener(|app, _, _, cx| {
                    app.settings.options.continue_on_failure =
                        !app.settings.options.continue_on_failure;
                    cx.notify();
                })),
            )
            .child(
                toggle(
                    "untargeted",
                    "Allow edits outside planned files",
                    self.settings.options.allow_untargeted_edits,
                )
                .on_click(cx.listener(|app, _, _, cx| {
                    app.settings.options.allow_untargeted_edits =
                        !app.settings.options.allow_untargeted_edits;
                    cx.notify();
                })),
            );

        let languages = [
            (None, "Auto"),
            (Some(Language::Python), "Python"),
            (Some(Language::TypeScript), "TypeScript"),
            (Some(Language::Rust), "Rust"),
        ];
        let verification = section()
            .child(label("Verification"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .children(languages.into_iter().map(|(language, name)| {
                        button(format!("language-{name}"), name)
                            .when(self.settings.language == language, selected)
                            .on_click(cx.listener(move |app, _, _, cx| {
                                app.settings.language = language;
                                cx.notify();
                            }))
                    })),
            )
            .child(field("Commands · one per line", &self.settings.verifiers));
        div()
            .flex()
            .flex_col()
            .child(model)
            .child(verification)
            .child(limits)
            .child(self.shards(cx))
    }

    fn shards(&self, cx: &Context<Self>) -> Div {
        let mut pack = button("pack-shards", "Pack JSONL");
        if self.activity == Activity::Idle && !self.busy {
            pack = pack.on_click(cx.listener(|app, _, _, cx| app.pick(false, cx)));
        } else {
            pack = pack.opacity(0.5);
        }
        let mut shards = section().child(
            div()
                .flex()
                .justify_between()
                .items_center()
                .child(label("Shards"))
                .child(pack),
        );
        if let Some(workspace) = &self.workspace {
            for id in &workspace.active_shards {
                let available = workspace.shards.iter().any(|shard| &shard.shard_id == id);
                shards = shards.child(hint(format!(
                    "{id} · {}",
                    if available {
                        "Active"
                    } else {
                        "Missing archive"
                    }
                )));
            }
            for shard in &workspace.shards {
                if !workspace.active_shards.contains(&shard.shard_id) {
                    shards = shards.child(hint(format!("{} · Available", shard.shard_id)));
                }
            }
            for dependency in &workspace.dependencies {
                let summary = dependency.outcome.matched_shard_id().map_or_else(
                    || dependency.outcome.to_string(),
                    |id| format!("{} → {id}", dependency.dependency.name),
                );
                shards = shards.child(hint(summary));
            }
            if workspace.shards.is_empty()
                && workspace.active_shards.is_empty()
                && workspace.dependencies.is_empty()
            {
                shards = shards.child(hint("No shards found for this workspace."));
            }
        } else {
            shards = shards.child(hint("Select a workspace to see matching shards."));
        }
        shards
    }

    fn history_body(&self, cx: &Context<Self>) -> Div {
        let Some(workspace) = &self.workspace else {
            return div().py_4().child(hint(
                "Open a workspace to see its snapshots and retrieval activity.",
            ));
        };
        let mut snapshots = section().child(label("Shadow snapshots"));
        if workspace.clean == Some(false) {
            snapshots = snapshots.child(hint(
                "The working tree has changes since the last snapshot.",
            ));
        }
        if workspace.history.is_empty() {
            snapshots = snapshots.child(hint("No snapshots yet."));
        }
        for entry in &workspace.history {
            let commit = entry.commit.clone();
            let current = self
                .history_diff
                .as_ref()
                .is_some_and(|(selected, _)| *selected == commit);
            let mut row = button(format!("commit-{commit}"), "")
                .w_full()
                .justify_start()
                .gap_3()
                .when(current, selected)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .items_start()
                        .child(div().text_sm().line_clamp(1).child(entry.subject.clone()))
                        .child(hint(format!(
                            "{} · {}",
                            short_id(&entry.commit),
                            entry
                                .timestamp
                                .split('T')
                                .next()
                                .unwrap_or(&entry.timestamp)
                        ))),
                )
                .child(hint("Diff"));
            if self.activity == Activity::Idle && !self.busy {
                row = row
                    .on_click(cx.listener(move |app, _, _, cx| app.load_diff(commit.clone(), cx)));
            }
            snapshots = snapshots.child(row);
            if current {
                if let Some(base) = &entry.base {
                    snapshots = snapshots.child(hint(format!(
                        "{} → {}",
                        short_id(base),
                        short_id(&entry.commit)
                    )));
                }
                snapshots = snapshots.child(
                    match self
                        .history_diff
                        .as_ref()
                        .and_then(|(_, data)| data.as_deref())
                    {
                        Some("") => hint("No file changes in this snapshot.").into_any_element(),
                        Some(patch) => code_block(patch, &self.code_font, true),
                        None => hint("Loading diff…").into_any_element(),
                    },
                );
            }
        }
        for warning in &workspace.warnings {
            snapshots = snapshots.child(hint(warning.clone()));
        }
        let mut retrieval = section().child(label("Retrieval activity"));
        if self.telemetry.is_empty() {
            retrieval = retrieval.child(hint("No retrieval activity yet."));
        }
        for row in self.telemetry.values().rev().take(50) {
            retrieval = retrieval.child(retrieval_view(row));
        }
        div().flex().flex_col().child(snapshots).child(retrieval)
    }
}

fn toggle(id: &'static str, text: &'static str, active: bool) -> Stateful<Div> {
    button(id, if active { "✓" } else { "○" })
        .justify_start()
        .gap_2()
        .child(div().child(text))
        .when(active, selected)
}
