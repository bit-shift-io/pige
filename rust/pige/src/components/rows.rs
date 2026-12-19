//! Message-list rows, folder rows and section headers.
//!
//! These builders take plain view data. They never take a model snapshot, so a
//! screen can build one without a renderer and the tests can exercise their
//! data directly.

use iced::widget::{button, column, container, row, space, stack};
use iced::{Color, Element, Fill};

use crate::Message;
use crate::components::edge_strip::{Side, edge_strip};
use crate::components::{avatar, label, styled_text};
use crate::icons;
use crate::theme::{self, Palette, TextRole};

/// One conversation row in the message list.
#[derive(Debug, Clone, PartialEq)]
pub struct ListRow {
    pub initials: String,
    pub avatar_color: Color,
    pub sender: String,
    pub date: String,
    pub subject: String,
    pub snippet: String,
    pub unread: bool,
    pub has_attachment: bool,
    pub count: u32,
    /// The account's accent colour, drawn as a full-height strip on the row
    /// surface's left edge, behind the content.
    pub account_color: Option<Color>,
}

/// The icon a navigation folder draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderKind {
    All,
    Inbox,
    Starred,
    Sent,
    Drafts,
    Outbox,
    Archive,
    Spam,
    Trash,
    Custom,
    Important,
    /// The fold/unfold row for an account's less-used folders.
    More,
    Less,
    Settings,
}

impl FolderKind {
    /// The Material glyph this folder uses.
    pub fn glyph(self) -> char {
        match self {
            FolderKind::All => icons::ALL_INBOX,
            FolderKind::Inbox => icons::INBOX,
            FolderKind::Starred => icons::STAR,
            FolderKind::Sent => icons::SEND,
            FolderKind::Drafts => icons::DRAFTS,
            FolderKind::Outbox => icons::OUTBOX,
            FolderKind::Archive => icons::ARCHIVE,
            FolderKind::Spam => icons::REPORT,
            FolderKind::Trash => icons::DELETE,
            FolderKind::Custom => icons::FOLDER,
            FolderKind::Important => icons::LABEL,
            FolderKind::More => icons::EXPAND_MORE,
            FolderKind::Less => icons::EXPAND_LESS,
            FolderKind::Settings => icons::SETTINGS,
        }
    }
}

/// One folder in the navigation pane.
#[derive(Debug, Clone, PartialEq)]
pub struct FolderView {
    pub name: String,
    pub kind: FolderKind,
    pub unread: u32,
}

fn badge(count: u32, palette: Palette) -> Element<'static, Message> {
    container(styled_text(
        count.to_string(),
        palette.role(TextRole::LabelSmall),
        palette.on_secondary_container,
    ))
    .padding([0.0, palette.space.xs])
    .center_y(palette.metrics.badge_height)
    .style(move |_| container::Style {
        background: Some(palette.secondary_container.into()),
        text_color: Some(palette.on_secondary_container),
        border: iced::border::rounded(palette.metrics.badge_height / 2.0),
        ..Default::default()
    })
    .into()
}

fn tile_style(
    palette: Palette,
    selected: bool,
) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let background = if selected {
            palette.secondary_container
        } else if hovered {
            palette.surface_container_high
        } else {
            Color::TRANSPARENT
        };
        button::Style {
            background: Some(background.into()),
            text_color: if selected {
                palette.on_secondary_container
            } else {
                palette.on_surface
            },
            border: iced::border::rounded(palette.radius.sm),
            ..Default::default()
        }
    }
}

/// The surface a message row draws on. Plain rows sit directly on the pane;
/// cards use the shared raised surface from the Settings sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowSurface {
    Plain,
    Card,
}

/// A three-line conversation row on the plain pane surface.
pub fn list_row<'a>(item: ListRow, on_press: Message) -> Element<'a, Message> {
    list_row_on(item, on_press, RowSurface::Plain)
}

/// The same row, raised onto the shared card surface.
pub fn list_row_card<'a>(item: ListRow, on_press: Message) -> Element<'a, Message> {
    list_row_on(item, on_press, RowSurface::Card)
}

fn list_row_on<'a>(item: ListRow, on_press: Message, surface: RowSurface) -> Element<'a, Message> {
    let palette = theme::active();
    let sender_style = palette.role(TextRole::LabelLarge);
    let subject_style = palette.role(TextRole::BodyMedium);
    let snippet_style = palette.role(TextRole::BodySmall);
    let date_style = palette.role(TextRole::LabelMedium);

    let primary = palette.on_surface;
    let secondary = palette.on_surface_variant;
    let sender_color = if item.unread { primary } else { secondary };
    let subject_color = if item.unread { primary } else { secondary };

    // The date stays in the top row's own column, so it is always flush with
    // the right edge. The paperclip shares the subject line (its right edge,
    // directly under the date) instead of stacking under the date: stacking
    // made the sender row two lines tall and opened a gap above the subject.
    let top = row![
        label::fitted(item.sender.clone(), sender_style, sender_color, false, None),
        styled_text(item.date.clone(), date_style, secondary),
    ]
    .align_y(iced::Alignment::Start)
    .spacing(palette.space.xs)
    .width(Fill);

    // The conversation count floats over the lower lines so it cannot push
    // the date inward. (Unread is the right edge strip; it needs no room from
    // the text.) Reserve a little room at the end of those lines so text
    // ellipsizes before it runs underneath the badge.
    let indicators_width = if item.count > 1 {
        palette.space.lg
    } else {
        0.0
    };
    let mut subject_row = row![label::fitted(
        item.subject.clone(),
        subject_style,
        subject_color,
        false,
        None
    )]
    .align_y(iced::Alignment::Center)
    .spacing(palette.space.xs)
    .width(Fill);
    if item.has_attachment {
        subject_row = subject_row.push(crate::components::icon(
            icons::ATTACH_FILE,
            palette.metrics.small_icon_size,
            secondary,
        ));
    }
    if indicators_width > 0.0 {
        subject_row = subject_row.push(space().width(indicators_width));
    }

    let mut snippet_row = row![label::fitted(
        item.snippet.clone(),
        snippet_style,
        secondary,
        false,
        None
    )]
    .width(Fill);
    if indicators_width > 0.0 {
        snippet_row = snippet_row.push(space().width(indicators_width));
    }

    let lines = column![top, subject_row, snippet_row]
        .spacing(0)
        .width(Fill);

    let avatar = avatar::avatar(
        &item.initials,
        item.avatar_color,
        palette.metrics.avatar_size,
    );

    let base = row![avatar, lines]
        .spacing(palette.space.md)
        .align_y(iced::Alignment::Center)
        .width(Fill);

    let indicators: Element<'a, Message> = if item.count > 1 {
        container(badge(item.count, palette))
            .width(Fill)
            .height(Fill)
            .align_x(iced::alignment::Horizontal::Right)
            .align_y(iced::alignment::Vertical::Center)
            .into()
    } else {
        space().into()
    };

    // The content sizes the row; the surface (card or plain pane) wraps it,
    // so the padding sits inside the surface while the edge strips sit
    // outside it, flush with the surface's very edge.
    let content = container(stack![base, indicators]).width(Fill);
    let content = match surface {
        RowSurface::Plain => content
            .padding([0.0, palette.space.lg])
            .center_y(palette.metrics.list_row_height),
        RowSurface::Card => content.padding(palette.space.lg),
    };

    // Edge strips draw under the content: the account colour on the left
    // edge, and for unread rows the accent on the right edge (replacing the
    // old floating dot). They are clipped to the surface's rounded shape, so
    // on a card they follow its corners and read as part of it.
    let radius = match surface {
        RowSurface::Plain => 0.0,
        RowSurface::Card => palette.radius.md,
    };
    let mut layered = stack![content];
    if let Some(color) = item.account_color {
        layered = layered.push_under(edge_strip(color, Side::Left, radius));
    }
    if item.unread {
        layered = layered.push_under(edge_strip(palette.primary, Side::Right, radius));
    }

    let inner = container(layered).width(Fill);
    let inner = match surface {
        RowSurface::Plain => inner.style(move |_| container::Style {
            background: Some(
                if item.unread {
                    palette.surface_container
                } else {
                    Color::TRANSPARENT
                }
                .into(),
            ),
            text_color: Some(palette.on_surface),
            ..Default::default()
        }),
        RowSurface::Card => inner.style(move |_| crate::components::card_style(palette)),
    };

    button(inner)
        .width(Fill)
        .padding(0)
        .style(tile_style(palette, false))
        .on_press(on_press)
        .into()
}

/// One folder in the navigation pane.
pub fn folder_row<'a>(
    folder: FolderView,
    selected: bool,
    on_press: Message,
) -> Element<'a, Message> {
    let palette = theme::active();
    let label_style = palette.role(TextRole::BodyMedium);
    let color = if selected {
        palette.on_secondary_container
    } else {
        palette.on_surface_variant
    };

    let mut content = row![
        crate::components::icon(folder.kind.glyph(), palette.metrics.nav_icon_size, color),
        styled_text(folder.name, label_style, color).width(Fill),
    ]
    .spacing(palette.space.md)
    .align_y(iced::Alignment::Center)
    .width(Fill);

    if folder.unread > 0 {
        content = content.push(badge(folder.unread, palette));
    }

    button(
        container(content)
            .width(Fill)
            .padding([0.0, palette.space.md])
            .center_y(palette.metrics.folder_row_height),
    )
    .width(Fill)
    .padding(0)
    .style(tile_style(palette, selected))
    .on_press(on_press)
    .into()
}

/// A collapsible account section header with its unread roll-up.
pub fn section_header<'a>(
    label: &str,
    collapsed: bool,
    unread: u32,
    on_toggle: Message,
) -> Element<'a, Message> {
    let palette = theme::active();
    let style = palette.role(TextRole::TitleSmall);
    let mut content =
        row![styled_text(label.to_string(), style, palette.on_surface_variant).width(Fill),]
            .spacing(palette.space.sm)
            .align_y(iced::Alignment::Center)
            .width(Fill);

    if unread > 0 {
        content = content.push(badge(unread, palette));
    }
    content = content.push(crate::components::icon(
        if collapsed {
            icons::EXPAND_MORE
        } else {
            icons::EXPAND_LESS
        },
        palette.metrics.nav_icon_size,
        palette.on_surface_variant,
    ));

    button(
        container(content)
            .width(Fill)
            .padding([0.0, palette.space.md])
            .center_y(palette.metrics.section_header_height),
    )
    .width(Fill)
    .padding(0)
    .style(move |_, status| {
        let alpha = match status {
            button::Status::Hovered => palette.states.hover,
            button::Status::Pressed => palette.states.pressed,
            _ => 0.0,
        };
        button::Style {
            background: Some(
                Color {
                    a: alpha,
                    ..palette.on_surface
                }
                .into(),
            ),
            text_color: palette.on_surface_variant,
            border: iced::border::rounded(palette.radius.sm),
            ..Default::default()
        }
    })
    .on_press(on_toggle)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_folder_kind_has_an_icon() {
        for kind in [
            FolderKind::All,
            FolderKind::Inbox,
            FolderKind::Starred,
            FolderKind::Sent,
            FolderKind::Drafts,
            FolderKind::Outbox,
            FolderKind::Archive,
            FolderKind::Spam,
            FolderKind::Trash,
            FolderKind::Custom,
            FolderKind::Important,
            FolderKind::More,
            FolderKind::Less,
            FolderKind::Settings,
        ] {
            assert!(kind.glyph() as u32 >= 0xe000);
        }
    }

    #[test]
    fn list_rows_are_plain_data() {
        let row = ListRow {
            initials: "AB".into(),
            avatar_color: Color::from_rgb8(0x67, 0x50, 0xa4),
            sender: "Ada Lovelace".into(),
            date: "09:41".into(),
            subject: "Analytical engines".into(),
            snippet: "A short preview of the latest message.".into(),
            unread: true,
            has_attachment: true,
            count: 3,
            account_color: Some(Color::from_rgb8(0x00, 0x89, 0x7b)),
        };
        assert_eq!(row.count, 3);
        assert!(row.unread);
    }

    /// The paperclip shares the subject line. If it stacked under the date, the
    /// sender row would be two lines tall and the subject would sit lower than
    /// in a row without an attachment.
    #[test]
    #[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
    fn a_paperclip_does_not_push_the_subject_down() {
        use iced::advanced::widget::Operation;
        use iced::advanced::{Layout, layout, renderer::Headless, widget::Tree};
        use iced::{Font, Rectangle, Size};

        #[derive(Default)]
        struct Texts(Vec<(String, Rectangle)>);
        impl Operation for Texts {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) {
                operate(self);
            }
            fn text(&mut self, _id: Option<&iced::widget::Id>, bounds: Rectangle, text: &str) {
                self.0.push((text.to_string(), bounds));
            }
        }

        let renderer = futures::executor::block_on(<iced::Renderer as Headless>::new(
            Font::DEFAULT,
            16.0.into(),
            None,
        ))
        .expect("headless wgpu adapter");

        let subject_y = |has_attachment: bool| {
            let mut element = list_row(
                ListRow {
                    initials: "AL".into(),
                    avatar_color: Color::from_rgb8(0x67, 0x50, 0xa4),
                    sender: "Ada Lovelace".into(),
                    date: "09:41".into(),
                    subject: "Analytical engines".into(),
                    snippet: "A short preview.".into(),
                    unread: false,
                    has_attachment,
                    count: 0,
                    account_color: None,
                },
                Message::Noop,
            );
            let mut tree = Tree::new(&element);
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(500.0, 500.0)),
            );
            let mut texts = Texts::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut texts);
            texts
                .0
                .iter()
                .find(|(value, _)| value == "Analytical engines")
                .expect("the subject text is laid out")
                .1
                .y
        };

        let without = subject_y(false);
        let with = subject_y(true);
        assert!(
            (with - without).abs() < 0.5,
            "paperclip shifted the subject: without={without}, with={with}"
        );
    }
}

/// A list of message rows in the user's chosen [`ListStyle`]: plain rows,
/// rows with hairlines between them, or spaced cards. The conversation list,
/// drafts and search results all draw through this so they match. With a
/// `motion`, each row follows the list's elastic overscroll. `footer` (such
/// as "Load older") goes after the last row.
pub(crate) fn message_rows<'a>(
    rows: Vec<(ListRow, Message)>,
    style: pige_core::settings::ListStyle,
    motion: Option<&crate::components::elastic_scroll::Motion>,
    footer: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    use pige_core::settings::ListStyle;
    let palette = theme::active();
    let mut list = column![]
        .spacing(if style == ListStyle::Cards {
            palette.space.sm
        } else {
            0.0
        })
        .width(Fill);
    let last = rows.len().saturating_sub(1);
    for (index, (row, message)) in rows.into_iter().enumerate() {
        let row = match style {
            ListStyle::Cards => list_row_card(row, message),
            _ => list_row(row, message),
        };
        list = list.push(match motion {
            Some(motion) => crate::components::elastic_scroll::row(row, motion),
            None => row,
        });
        if style == ListStyle::Divider && index < last {
            list = list.push(crate::components::horizontal_divider());
        }
    }
    if let Some(footer) = footer {
        list = list.push(footer);
    }
    if style == ListStyle::Cards {
        container(list)
            .padding([palette.space.md, palette.space.lg])
            .width(Fill)
            .into()
    } else {
        list.into()
    }
}
