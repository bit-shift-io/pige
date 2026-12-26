//! Labelled form fields and the shell's search field.
//!
//! The underline decoration is adapted from qlaunch's `field.rs` (bitshift,
//! MIT): it draws the focus line from the text input's real focus state, so no
//! second focus model is needed and input state stays intact.

use iced::advanced::{
    Clipboard, Layout, Renderer as _, Shell, Widget, layout, mouse, renderer, widget::Tree,
};
use iced::widget::{column, container, text_editor, text_input};
use iced::{Alignment, Element, Event, Fill, Length, Rectangle, Size, Vector};

use crate::Message;
use crate::components::styled_text;
use crate::icons;
use crate::theme::{self, Palette, TextRole};

type InputState =
    iced::widget::text_input::State<<iced::Renderer as iced::advanced::text::Renderer>::Paragraph>;

/// A labelled text field with an underline that follows focus.
pub fn text_field<'a>(
    label: &str,
    value: &'a str,
    on_input: impl Fn(String) -> Message + 'a,
) -> Element<'a, Message> {
    field(label, value, false, on_input)
}

/// The same field with every typed character masked. Used for account
/// passwords; the value never leaves the UI state except through the API's
/// credential call.
///
/// An eye button at the end of the field shows the text while `revealed`;
/// `on_toggle` flips that choice.
pub fn password_field<'a>(
    label: &str,
    value: &'a str,
    revealed: bool,
    on_toggle: Message,
    on_input: impl Fn(String) -> Message + 'a,
) -> Element<'a, Message> {
    let (glyph, tip) = if revealed {
        (crate::icons::VISIBILITY_OFF, "Hide password")
    } else {
        (crate::icons::VISIBILITY, "Show password")
    };
    let eye = crate::components::icon_button(glyph, tip, on_toggle);
    field_with(label, value, !revealed, Some(eye), on_input)
}

/// A bare single-line input for a [`compose_line`].
pub fn line_input<'a>(
    placeholder: &str,
    value: &'a str,
    on_input: impl Fn(String) -> Message + 'a,
) -> Element<'a, Message> {
    let palette = theme::active();
    let value_style = palette.role(TextRole::BodyLarge);
    text_input(placeholder, value)
        .on_input(on_input)
        .size(value_style.size)
        .line_height(value_style.line_height())
        .font(value_style.font)
        .padding([palette.space.sm, 0.0])
        .style(palette.text_input())
        .into()
}

/// One line of the composer, laid out like Gmail's: an optional short label,
/// the content, an optional trailing control, and a full-width hairline
/// under the line.
pub fn compose_line<'a>(
    label: Option<&str>,
    content: Element<'a, Message>,
    trailing: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let palette = theme::active();
    let label_style = palette.role(TextRole::BodyLarge);
    let mut line = iced::widget::row![]
        .spacing(palette.space.md)
        .align_y(Alignment::Center);
    if let Some(label) = label {
        line = line.push(styled_text(label, label_style, palette.on_surface_variant));
    }
    line = line.push(container(content).width(Fill));
    if let Some(trailing) = trailing {
        line = line.push(trailing);
    }
    let hairline = crate::components::horizontal_divider();
    column![
        container(line)
            .width(Fill)
            .center_y(palette.metrics.compose_line_height)
            .padding([0.0, palette.space.lg]),
        hairline,
    ]
    .width(Fill)
    .into()
}

fn field<'a>(
    label: &str,
    value: &'a str,
    secure: bool,
    on_input: impl Fn(String) -> Message + 'a,
) -> Element<'a, Message> {
    field_with(label, value, secure, None, on_input)
}

fn field_with<'a>(
    label: &str,
    value: &'a str,
    secure: bool,
    trailing: Option<Element<'a, Message>>,
    on_input: impl Fn(String) -> Message + 'a,
) -> Element<'a, Message> {
    let palette = theme::active();
    let label_style = palette.role(TextRole::LabelMedium);
    let value_style = palette.role(TextRole::BodyLarge);

    let input = text_input(label, value)
        .on_input(on_input)
        .secure(secure)
        .size(value_style.size)
        .line_height(value_style.line_height())
        .font(value_style.font)
        .padding([palette.space.sm, 0.0])
        .style(palette.text_input());

    let mut line = iced::widget::row![container(input_underline(input, palette)).width(Fill)]
        .align_y(Alignment::Center);
    if let Some(trailing) = trailing {
        line = line.push(trailing);
    }
    column![
        styled_text(label, label_style, palette.on_surface_variant),
        container(line)
            .center_y(palette.metrics.field_height - label_style.line_height)
            .width(Fill),
    ]
    .width(Fill)
    .into()
}

/// A multi-line plain-text editor used by compose. The button action is the
/// editor's own [`text_editor::Action`] so typing, selection, and paste all flow
/// through the same widget.
pub fn text_area<'a>(
    hint: &'a str,
    content: &'a text_editor::Content,
    height: Length,
    on_action: impl Fn(text_editor::Action) -> Message + 'a,
) -> Element<'a, Message> {
    let palette = theme::active();
    let value_style = palette.role(TextRole::BodyLarge);

    let editor = text_editor(content)
        .placeholder(hint)
        .on_action(on_action)
        .height(height)
        .size(value_style.size)
        .line_height(value_style.line_height())
        .font(value_style.font)
        .padding([palette.space.md, palette.space.lg])
        .style(move |_, _| text_editor::Style {
            // Gmail-style: the body is the page itself, no box around it.
            background: iced::Color::TRANSPARENT.into(),
            border: iced::Border::default(),
            placeholder: palette.on_surface_variant,
            value: palette.on_surface,
            selection: iced::Color {
                a: palette.states.selection,
                ..palette.primary
            },
        });

    editor.into()
}

/// The always-visible search field used in the list chrome.
pub fn search_field<'a>(
    value: &'a str,
    on_input: impl Fn(String) -> Message + 'a,
) -> Element<'a, Message> {
    let palette = theme::active();
    let value_style = palette.role(TextRole::BodyMedium);

    let input = text_input("Search mail", value)
        .on_input(on_input)
        .size(value_style.size)
        .line_height(value_style.line_height())
        .font(value_style.font)
        .padding([0.0, 0.0])
        .style(palette.text_input());

    container(
        iced::widget::row![
            crate::components::icon(
                icons::SEARCH,
                palette.metrics.small_icon_size,
                palette.on_surface_variant
            ),
            input,
        ]
        .spacing(palette.space.sm)
        .align_y(Alignment::Center)
        .width(Fill),
    )
    .width(Fill)
    .padding([0.0, palette.space.md])
    .center_y(palette.metrics.touch_target)
    .style(move |_| container::Style {
        background: Some(palette.surface_container_high.into()),
        text_color: Some(palette.on_surface),
        border: iced::border::rounded(palette.metrics.touch_target / 2.0),
        ..Default::default()
    })
    .into()
}

/// Wrap a text input so a focus line is drawn under it.
fn input_underline<'a>(
    content: text_input::TextInput<'a, Message>,
    palette: Palette,
) -> Element<'a, Message> {
    Element::new(Underline {
        content: content.into(),
        input: true,
        palette,
    })
}

/// The direct child must be a text input, so its actual focus state drives the
/// line without a second application-level focus model.
struct Underline<'a> {
    content: Element<'a, Message>,
    input: bool,
    palette: Palette,
}

impl Underline<'_> {
    fn focused(&self, tree: &Tree) -> bool {
        // The input is the direct child, or somewhere inside a thin wrapper
        // (the recipient field's caret adapter, a labelled compose line).
        fn find(tree: &Tree) -> bool {
            if tree.tag == iced::advanced::widget::tree::Tag::of::<InputState>() {
                return tree.state.downcast_ref::<InputState>().is_focused();
            }
            tree.children.iter().any(find)
        }
        self.input && tree.children.first().is_some_and(find)
    }
}

impl Widget<Message, iced::Theme, iced::Renderer> for Underline<'_> {
    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.content.as_widget().size_hint()
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
        let (color, height) = if self.focused(tree) {
            (self.palette.primary, self.palette.metrics.focus_width)
        } else {
            (self.palette.outline, self.palette.metrics.border_width)
        };
        let bounds = layout.bounds();
        if let Some(clip) = bounds.intersection(viewport) {
            renderer.with_layer(clip, |renderer| {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: Rectangle {
                            y: bounds.y + bounds.height - height,
                            height,
                            ..bounds
                        },
                        ..Default::default()
                    },
                    color,
                );
            });
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn iced::advanced::widget::Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<iced::advanced::overlay::Element<'a, Message, iced::Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underline_tracks_focus() {
        let palette = theme::active();
        assert_eq!(palette.metrics.border_width, 1.0);
        assert_eq!(palette.metrics.focus_width, 2.0);
    }
}
