//! Settings of the local Ollama runtime.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::{Context, IntoElement, ParentElement as _, SharedString, Styled as _, div, px};
use shale_core::{AppCommand, KeepLoaded, OllamaSettings, ProviderId, ProviderKind};

use crate::theme::ShalePalette;
use crate::views::ShaleRootView;

impl ShaleRootView {
    /// Context size, residency and the unload button of an Ollama card. Changes are
    /// saved at once, like other preferences.
    pub(super) fn render_ollama_runtime_settings(
        &self,
        provider_id: ProviderId,
        id_slug: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        const CONTEXT_SIZES: [(Option<u32>, &str); 8] = [
            (None, "Default"),
            (Some(4_096), "4k"),
            (Some(8_192), "8k"),
            (Some(16_384), "16k"),
            (Some(32_768), "32k"),
            (Some(65_536), "64k"),
            (Some(131_072), "128k"),
            (Some(262_144), "256k"),
        ];
        const KEEP_LOADED: [(KeepLoaded, &str); 5] = [
            (KeepLoaded::ServerDefault, "Default"),
            (KeepLoaded::Minutes(10), "10 min"),
            (KeepLoaded::Minutes(60), "1 hour"),
            (KeepLoaded::Forever, "Forever"),
            (KeepLoaded::UnloadAfterReply, "Unload after reply"),
        ];
        let p = ShalePalette::from_app(cx);
        let current = self
            .state
            .ollama
            .get(&provider_id)
            .copied()
            .unwrap_or_default();
        let option = |group: &str, title: &str, label: &'static str, updated: OllamaSettings| {
            let button = Button::new(SharedString::from(format!(
                "provider-{group}-{}-{id_slug}",
                label.to_lowercase().replace(' ', "-")
            )))
            .xsmall()
            .label(label)
            .accessibility_label(format!("{title}: {label}"));
            let button = if updated == current {
                button.primary()
            } else {
                button.outline()
            };
            button.on_click(cx.listener(move |this, _, _, cx| {
                this.state.ollama.insert(provider_id, updated);
                this.persist_preferences();
                cx.notify();
            }))
        };
        let sizes = CONTEXT_SIZES.map(|(context_tokens, label)| {
            let updated = OllamaSettings {
                context_tokens,
                ..current
            };
            option("context", "Context size", label, updated)
        });
        let residency = KEEP_LOADED.map(|(keep_loaded, label)| {
            let updated = OllamaSettings {
                keep_loaded,
                ..current
            };
            option("keep", "Keep model loaded", label, updated)
        });
        let group = |title: &'static str, help: &'static str| {
            v_flex()
                .gap(px(5.))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(p.muted_foreground)
                        .child(title),
                )
                .child(div().text_size(px(11.)).text_color(p.tertiary).child(help))
        };
        v_flex()
            .gap(px(10.))
            .child(
                group(
                    "Context size",
                    "Tokens the model can see at once, up to its own limit. Larger sizes need more memory. Default lets Ollama or your server's configuration choose. Another choice reloads a model that is loaded with a different size, also for other programs.",
                )
                .child(h_flex().gap(px(4.)).flex_wrap().children(sizes)),
            )
            .child(
                group(
                    "Keep model loaded",
                    "How long a model stays in memory after a reply. Default is the server's own time, normally 5 minutes. Unload after reply leaves models alone that were already loaded before Shale used them.",
                )
                .child(h_flex().gap(px(4.)).flex_wrap().children(residency)),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        Button::new(SharedString::from(format!("provider-unload-{id_slug}")))
                            .outline()
                            .xsmall()
                            .label("Unload all models now")
                            .on_click(cx.listener(move |this, _, _, _| {
                                this.emit_command(AppCommand::UnloadLocalModels {
                                    provider_id: Some(provider_id),
                                    provider: ProviderKind::Ollama,
                                    model_id: None,
                                });
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(p.tertiary)
                            .child("Also closes models that other programs use on this server."),
                    ),
            )
    }
}
