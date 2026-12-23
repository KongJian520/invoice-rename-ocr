use crate::gui::theme::Palette;
use gpui::{AnyElement, Rgba, div, prelude::*, px, rgb};
use gpui_base::{Button, h_flex, v_flex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToastKind {
    Error,
    Success,
    Info,
}

#[derive(Clone, Debug)]
pub(super) struct ToastItem {
    pub(super) id: u64,
    pub(super) kind: ToastKind,
    pub(super) message: String,
}

pub(super) fn badge(label: impl Into<String>, bg: Rgba, fg: Rgba) -> AnyElement {
    div()
        .px(px(6.))
        .py(px(2.))
        .rounded(px(4.))
        .bg(bg)
        .text_color(fg)
        .text_xs()
        .child(label.into())
        .into_any_element()
}

pub(super) fn format_file_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(super) fn toast_card(
    toast: &ToastItem,
    p: Palette,
    on_close: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let (bg, border, text_color, title) = match toast.kind {
        ToastKind::Error => (
            p.danger_bg,
            p.danger_border,
            p.toast_error_text,
            Some("错误 · 需手动关闭"),
        ),
        ToastKind::Success => (p.toast_ok_bg, p.success, p.toast_ok_text, None),
        ToastKind::Info => (p.bg_elevated, p.border, p.text_primary, None),
    };

    let mut content = v_flex().flex_1().min_w_0().gap(px(2.));
    if let Some(t) = title {
        content = content.child(div().text_xs().text_color(p.danger).child(t));
    }
    content = content.child(
        div()
            .text_xs()
            .text_color(text_color)
            .child(toast.message.clone()),
    );

    h_flex()
        .w(px(320.))
        .items_start()
        .gap_2()
        .px_3()
        .py(px(10.))
        .rounded(px(10.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .shadow_lg()
        .child(content)
        .child(
            Button::new(("close-toast", toast.id))
                .px(px(6.))
                .py(px(2.))
                .rounded(px(4.))
                .text_xs()
                .text_color(text_color)
                .hover(|s| s.bg(rgb(0x404040)))
                .on_click(on_close)
                .child("×"),
        )
        .into_any_element()
}
