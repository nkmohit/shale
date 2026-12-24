//! Shared guidance for a model whose provider cannot take requests yet: the notice above the
//! Chat and Arena composers, and the deep link to one provider's card in Settings.

use gpui_kit::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, h_flex};
use gpui_kit::{
    AnyElement, App, Bounds, Context, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
    div, point, prelude::FluentBuilder as _, px,
};
use shale_core::{ProviderId, ProviderKind};

use crate::fallback::CardModel;
use crate::state::{AppMode, ModelPickerTarget, SettingsTab, short_model_label};
use crate::theme::{ShalePalette, UiFontScale};
use crate::views::ShaleRootView;
use crate::views::a11y::{AccessRole, AccessibleElementExt as _};
use crate::views::composer::BANNER_TEXT_MIN_WIDTH;

/// Extra bottom inset for toasts while a setup notice makes the composer card taller, so a
/// missing-key toast never covers the notice's own actions.
pub(crate) const PROVIDER_NOTICE_TOAST_INSET: f32 = 40.0;

/// Gap left above a provider card when Settings scrolls it into view.
const PROVIDER_CARD_REVEAL_MARGIN: Pixels = px(24.);

/// The provider that needs attention and the model slot that "Switch model" should change.
pub(crate) struct ProviderSetupTarget {
    pub(crate) provider_id: Option<ProviderId>,
    pub(crate) provider: ProviderKind,
    pub(crate) picker: ModelPickerTarget,
    /// Offers a new scan for local runtimes, which are otherwise only probed at startup.
    pub(crate) offer_rescan: bool,
}

/// Labels the button that opens a provider's card: local runtimes have no key to add.
#[must_use]
pub(crate) const fn provider_setup_action_label(provider: ProviderKind) -> &'static str {
    if provider.requires_api_key() {
        "Add API key"
    } else {
        "Provider settings"
    }
}

impl ShaleRootView {
    /// Opens Settings → Providers with the card for this provider scrolled into view and its
    /// API key field focused, ready for a paste.
    ///
    /// Without a `provider_id` (errors record only the kind) the first provider of that kind that
    /// still needs a key is used, so a configured sibling is never opened by mistake.
    pub(crate) fn open_provider_settings(
        &mut self,
        provider_id: Option<ProviderId>,
        provider: ProviderKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let providers = &self.state.providers;
        let target = provider_id
            .filter(|id| providers.iter().any(|c| c.id == *id && c.kind == provider))
            .or_else(|| {
                providers
                    .iter()
                    .find(|c| c.kind == provider && !self.state.is_provider_configured(c))
                    .or_else(|| providers.iter().find(|c| c.kind == provider))
                    .map(|c| c.id)
            });
        self.state.settings_tab = SettingsTab::Providers;
        self.set_mode(AppMode::Settings, window, cx);
        self.pending_provider_reveal = target;
        if provider.requires_api_key()
            && let Some(input) = target
                .and_then(|id| self.provider_key_inputs.get(&id))
                .cloned()
        {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        cx.notify();
    }

    /// Scrolls Settings so the just-measured provider card is visible, once per deep link.
    pub(crate) fn finish_provider_reveal(&mut self, card: Bounds<Pixels>, cx: &mut Context<Self>) {
        if self.pending_provider_reveal.take().is_none() {
            return;
        }
        let handle = &self.settings_scroll_handle;
        let offset = handle.offset();
        let wanted = offset.y + handle.bounds().top() + PROVIDER_CARD_REVEAL_MARGIN - card.top();
        let y = wanted.max(-handle.max_offset().y).min(px(0.));
        handle.set_offset(point(offset.x, y));
        cx.notify();
    }

    /// Renders the warning strip shown at the top of a composer card, with one action to set the
    /// provider up and one to pick another model.
    pub(crate) fn render_provider_setup_notice(
        &self,
        id_prefix: &'static str,
        message: String,
        target: ProviderSetupTarget,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let ProviderSetupTarget {
            provider_id,
            provider,
            picker,
            offer_rescan,
        } = target;
        let scanning = self.state.local_discovery_in_progress;
        let actions = h_flex()
            .gap(px(6.))
            .items_center()
            .flex_wrap()
            .justify_end()
            .when(offer_rescan, |this| {
                this.child(
                    Button::new(SharedString::from(format!("{id_prefix}-rescan")))
                        .outline()
                        .xsmall()
                        .label(if scanning { "Scanning..." } else { "Rescan" })
                        .disabled(scanning)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.trigger_local_runtime_discovery(cx);
                        })),
                )
            })
            .child(
                Button::new(SharedString::from(format!("{id_prefix}-setup-provider")))
                    .outline()
                    .xsmall()
                    .label(provider_setup_action_label(provider))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_provider_settings(provider_id, provider, window, cx);
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("{id_prefix}-switch-model")))
                    .ghost()
                    .xsmall()
                    .label("Switch model")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_model_picker(picker, window, cx);
                    })),
            );
        notice_strip(
            SharedString::from(format!("{id_prefix}-provider-setup")),
            "Provider setup",
            message,
            actions.into_any_element(),
            cx,
        )
    }

    /// Renders the strip shown while the open chat runs on a model that Shale chose in place of
    /// the default: one click goes to `target`, the other keeps the current model for good.
    pub(crate) fn render_stand_in_notice(
        &self,
        target: CardModel,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let (provider_id, provider, model_id) = target;
        let current = (
            self.state.active_provider_id,
            self.state.active_provider,
            self.state.active_model_id.clone(),
        );
        let message = format!(
            "Shale chose {} because your default model had no API key. If you switch, {} receives this whole chat.",
            short_model_label(&current.2),
            self.state.provider_label(provider_id, provider),
        );
        let actions = h_flex()
            .gap(px(6.))
            .items_center()
            .flex_wrap()
            .justify_end()
            .child(
                Button::new("composer-stand-in-return")
                    .outline()
                    .xsmall()
                    .label(format!("Use {}", short_model_label(&model_id)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choose_chat_model((provider_id, provider, model_id.clone()), cx);
                    })),
            )
            .child(
                Button::new("composer-stand-in-keep")
                    .ghost()
                    .xsmall()
                    .label(format!("Keep {}", short_model_label(&current.2)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choose_chat_model(current.clone(), cx);
                    })),
            );
        notice_strip(
            "composer-stand-in".into(),
            "Model of this chat",
            message,
            actions.into_any_element(),
            cx,
        )
    }

    /// Records a model the user chose for the open chat and for new chats.
    fn choose_chat_model(
        &mut self,
        (provider_id, provider, model_id): CardModel,
        cx: &mut Context<Self>,
    ) {
        self.state
            .select_model_with_provider(provider_id, provider, model_id);
        self.bind_active_conversation();
        self.persist_preferences();
        cx.notify();
    }
}

/// Lays out a warning strip at the top of a composer card: icon, message, then `actions`.
/// `name` is its short name for screen readers, which read the message as a text of its own.
fn notice_strip(
    id: SharedString,
    name: &'static str,
    message: String,
    actions: AnyElement,
    cx: &App,
) -> impl IntoElement + use<> {
    let p = ShalePalette::from_app(cx);
    let ui = UiFontScale::from_app(cx);
    let text_id = SharedString::from(format!("{id}-text"));
    h_flex()
        .id(id)
        .test_support()
        .role(AccessRole::Group)
        .aria_label(name)
        .px(px(12.))
        .py(px(6.))
        .bg(p.warning.opacity(0.10))
        .border_b_1()
        .border_color(p.warning.opacity(0.35))
        .items_center()
        .justify_between()
        // In a narrow column the buttons go below the text.
        .flex_wrap()
        .gap(px(8.))
        .child(
            h_flex()
                .flex_1()
                .min_w(ui.px(BANNER_TEXT_MIN_WIDTH))
                .gap(px(8.))
                .items_center()
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .small()
                        .text_color(p.warning),
                )
                .child(
                    div()
                        .id(text_id)
                        .test_support()
                        .a11y_static_text(message.clone())
                        .flex_1()
                        .min_w_0()
                        .text_size(ui.px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.warning_on_tint)
                        .child(message),
                ),
        )
        .child(div().ml_auto().max_w_full().child(actions))
}
