//! The proposals of agents and the findings of reviews in the window (ADR 35,
//! ADR 36).

use gpui::{App, Div, FontWeight, MouseButton, MouseDownEvent, div, prelude::*, px, rgb, rgba};
use pathos_window::WindowAction;
use pathos_window::layout::{self, TIMELINE_TOP};
use pathos_window::view_model::{ProposalView, anchor_label};
use silon_gpui::Dispatcher;
use silon_ui::Theme;

use crate::theme::{ACCENT, CONTROL_BORDER, SOFT_TEXT, key_cap};

/// The most changes a proposal shows; the rest are counted.
const SHOWN_CHANGES: usize = 8;

/// The oldest pending proposal at the top right of the lanes, with where it
/// points if it is a finding, the changes it makes, the number of proposals
/// and the keys that apply or dismiss it. A finding without commands can only
/// be dismissed.
pub fn proposal_card(
    proposal: &ProposalView,
    width: f32,
    dispatcher: Dispatcher<WindowAction>,
    cx: &App,
) -> Div {
    let theme = Theme::of(cx);
    let (left, card_width) = layout::proposal_span(width);
    let more = proposal.changes.len().saturating_sub(SHOWN_CHANGES);
    let header = div()
        .flex()
        .justify_between()
        .text_size(px(10.0))
        .text_color(theme.colors.text_muted)
        .child(if proposal.anchor.is_some() {
            "REVIEW FINDING"
        } else {
            "AGENT PROPOSAL"
        })
        .children((proposal.pending > 1).then(|| format!("1 OF {}", proposal.pending)));
    let summary = (!proposal.summary.is_empty()).then(|| {
        div()
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .child(proposal.summary.clone())
    });
    let anchor = proposal.anchor.map(|anchor| {
        div()
            .text_size(px(11.0))
            .text_color(rgb(SOFT_TEXT))
            .child(anchor_label(&anchor))
    });
    let changes = (!proposal.changes.is_empty()).then(|| {
        div()
            .flex()
            .flex_col()
            .gap_0p5()
            .p_2()
            .rounded(theme.radius_sm)
            .bg(theme.colors.background)
            .font_family(theme.font_mono.clone())
            .text_size(px(11.0))
            .text_color(rgb(SOFT_TEXT))
            .children(
                proposal
                    .changes
                    .iter()
                    .take(SHOWN_CHANGES)
                    .map(|change| div().child(change.clone())),
            )
            .children((more > 0).then(|| div().child(format!("and {more} more"))))
    });
    let button = |label: &'static str, key: &'static str, primary: bool| {
        let button = div()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded(theme.radius_md)
            .border_1()
            .text_sm()
            .child(label)
            .child(key_cap(key, cx));
        if primary {
            button
                .bg(rgba(ACCENT << 8 | 0x29))
                .border_color(rgba(ACCENT << 8 | 0xb3))
        } else {
            button
                .bg(theme.colors.neutral)
                .border_color(rgb(CONTROL_BORDER))
                .text_color(rgb(SOFT_TEXT))
        }
    };
    let dismiss = dispatcher.clone();
    let apply = dispatcher;
    let buttons = div()
        .flex()
        .justify_end()
        .gap_2()
        .child(button("Dismiss", "Esc", false).on_mouse_down(
            MouseButton::Left,
            move |_: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                dismiss.dispatch(WindowAction::DismissProposal, cx);
            },
        ))
        .children(proposal.has_commands.then(|| {
            button("Apply", "Enter", true).on_mouse_down(
                MouseButton::Left,
                move |_: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    apply.dispatch(WindowAction::ApplyProposal, cx);
                },
            )
        }));
    div()
        .absolute()
        .top(px(TIMELINE_TOP + 12.0))
        .left(px(left))
        .w(px(card_width))
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(px(8.0))
        .border_1()
        .border_color(theme.colors.border)
        .bg(theme.colors.surface)
        .shadow_lg()
        .child(header)
        .children(anchor)
        .children(summary)
        .children(changes)
        .child(buttons)
        // A click on the card is not a click on the lanes under it.
        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx| {
            cx.stop_propagation();
        })
}
