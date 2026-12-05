//! The current project's Open Artifact library. The daemon owns the files
//! and editors. CodeAny lists them and opens their editor in its browser.

use std::path::Path;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _,
    button::{Button, ButtonVariants as _},
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use serde::Deserialize;

use super::{
    Extension, Host, Manifest, Request, Surface, SurfaceContext, SurfaceView, empty_state,
};
use crate::i18n::t;
use crate::style::{AppButtonStyle as _, layout, size::TEXT};

#[derive(Default)]
pub struct Artifacts;

impl Extension for Artifacts {
    fn manifest(&self) -> &Manifest {
        static MANIFEST: Manifest = Manifest {
            id: "artifacts",
            name: "Artifacts",
            icon: IconName::Layers,
            key: 'A',
        };
        &MANIFEST
    }

    fn build(
        &self,
        ctx: &SurfaceContext,
        host: Host,
        _: &mut Window,
        cx: &mut App,
    ) -> Box<dyn Surface> {
        Box::new(cx.new(|_| ArtifactsView {
            host,
            location: ctx.clone(),
            result: None,
            request: None,
            active: false,
        }))
    }
}

#[derive(Deserialize)]
struct ArtifactPage {
    artifacts: Vec<Artifact>,
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Artifact {
    title: String,
    #[serde(rename = "type")]
    kind: String,
    view_url: String,
}

fn list(project: &Path, cursor: Option<String>) -> Result<ArtifactPage, String> {
    let cli = agl::shellenv::which("open-artifact")
        .ok_or_else(|| t("Install the Open Artifact CLI to view artifacts.").to_string())?;
    let args =
        serde_json::json!({ "action": "list", "scope": "mine", "limit": 50, "cursor": cursor });
    let output = crate::command(cli)
        .args(["artifact", &args.to_string()])
        .current_dir(project)
        .env("PATH", super::shell_path())
        .env("OPEN_ARTIFACT_HARNESS", "codeany")
        .env_remove("OPEN_ARTIFACT_SESSION")
        .output()
        .map_err(|err| format!("Open Artifact: {err}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        if !detail.trim().is_empty() {
            return Err(detail.trim().to_string());
        }
        let error: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        return Err(error["error"]["message"]
            .as_str()
            .unwrap_or(t("Could not load artifacts."))
            .into());
    }
    serde_json::from_slice(&output.stdout).map_err(|err| format!("Open Artifact: {err}"))
}

fn editor_url(value: &str) -> Option<String> {
    let url = url::Url::parse(value).ok()?;
    (url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && url.port().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url
            .path()
            .strip_prefix("/a/")
            .is_some_and(|id| !id.is_empty() && !id.contains('/')))
    .then(|| url.into())
}

struct ArtifactsView {
    host: Host,
    location: SurfaceContext,
    result: Option<Result<ArtifactPage, String>>,
    request: Option<Task<()>>,
    active: bool,
}

impl ArtifactsView {
    fn load(&mut self, cursor: Option<String>, cx: &mut Context<Self>) {
        if !self.active || self.location.machine.is_some() || self.request.is_some() {
            return;
        }
        let Some(project) = self.location.project.clone() else {
            return;
        };
        let append = cursor.is_some();
        self.request = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { list(&project, cursor) })
                .await;
            this.update(cx, |this, cx| {
                this.request = None;
                match (&mut this.result, result) {
                    (Some(Ok(current)), Ok(page)) if append => {
                        current.artifacts.extend(page.artifacts);
                        current.next_cursor = page.next_cursor;
                    }
                    (_, result) => this.result = Some(result),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}

impl SurfaceView for ArtifactsView {
    fn set_context(&mut self, ctx: &SurfaceContext, _: &mut Window, cx: &mut Context<Self>) {
        if self.location.project != ctx.project || self.location.machine != ctx.machine {
            self.location = ctx.clone();
            self.request = None;
            self.result = None;
            self.load(None, cx);
            cx.notify();
        }
    }

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.active = active;
        if active {
            self.load(None, cx);
        }
    }

    fn refresh(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.load(None, cx);
    }
}

impl Render for ArtifactsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let loading = self.request.is_some();
        let body = if self.location.machine.is_some() {
            empty_state(t("Artifacts are available for local projects."), cx).into_any_element()
        } else if self.location.project.is_none() {
            empty_state(t("Open a project first"), cx).into_any_element()
        } else {
            match &self.result {
                None => empty_state(t("Loading artifacts…"), cx).into_any_element(),
                Some(Err(error)) => empty_state(error.clone(), cx).into_any_element(),
                Some(Ok(page)) if page.artifacts.is_empty() => empty_state(
                    t("No artifacts yet. Ask your agent to create one with /open-artifact."),
                    cx,
                )
                .into_any_element(),
                Some(Ok(page)) => div()
                    .id("artifact-list")
                    .size_full()
                    .overflow_y_scroll()
                    .p(layout::SPACE_3)
                    .flex()
                    .flex_col()
                    .gap(layout::SPACE_1)
                    .children(page.artifacts.iter().enumerate().map(|(ix, artifact)| {
                        let url = editor_url(&artifact.view_url);
                        Button::new(("artifact", ix))
                            .ghost()
                            .w_full()
                            .disabled(url.is_none())
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(layout::SPACE_2)
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_size(TEXT)
                                            .child(artifact.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(TEXT)
                                            .text_color(theme.muted_foreground)
                                            .child(artifact.kind.clone()),
                                    ),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(url) = &url {
                                    // Switching panels deactivates this view. Do it after the click releases it.
                                    let url = url.clone();
                                    let host = this.host.clone();
                                    window.defer(cx, move |window, cx| {
                                        host.request(Request::OpenUrl(url), window, cx);
                                    });
                                }
                            }))
                    }))
                    .when_some(page.next_cursor.clone(), |list, cursor| {
                        list.child(
                            Button::new("artifacts-next")
                                .ghost()
                                .app_label(t("Load more artifacts"))
                                .disabled(loading)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.load(Some(cursor.clone()), cx)
                                })),
                        )
                    })
                    .into_any_element(),
            }
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .when(
                self.location.machine.is_none() && self.location.project.is_some(),
                |this| {
                    this.child(
                        div()
                            .flex_none()
                            .flex()
                            .justify_end()
                            .px(layout::SPACE_2)
                            .py_1()
                            .child(
                                Button::new("artifacts-refresh")
                                    .ghost()
                                    .app_label(t("Refresh"))
                                    .disabled(loading)
                                    .on_click(cx.listener(|this, _, _, cx| this.load(None, cx))),
                            ),
                    )
                },
            )
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::editor_url;

    #[test]
    fn accepts_only_local_artifact_editor_urls() {
        assert!(editor_url("http://127.0.0.1:41827/a/art_test").is_some());
        for url in [
            "https://example.com/a/art_test",
            "http://127.0.0.1:41827/settings",
            "http://127.0.0.1:41827/a/art_test/extra",
            "http://user@127.0.0.1:41827/a/art_test",
        ] {
            assert!(editor_url(url).is_none());
        }
    }
}
